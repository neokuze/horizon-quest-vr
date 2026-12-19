package dev.horizonlab.horizon;

import android.graphics.SurfaceTexture;
import android.media.AudioAttributes;
import android.media.MediaPlayer;
import android.opengl.EGL14;
import android.opengl.EGLConfig;
import android.opengl.EGLContext;
import android.opengl.EGLDisplay;
import android.opengl.EGLSurface;
import android.opengl.GLES11Ext;
import android.opengl.GLES20;
import android.os.Handler;
import android.os.HandlerThread;
import android.util.Log;
import android.view.Surface;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.FloatBuffer;

/**
 * A video screen's player (game/video_screens.rs): MediaPlayer decodes a link into a
 * SurfaceTexture on this player's own GL context and thread; each new frame is drawn letterboxed
 * into a W x H RGBA image (top row first), which the game copies into its atlas slot. The sound
 * plays through MediaPlayer, at the volume the game sets from the player's distance.
 */
final class ScreenVideo {
    static final int W = 512;
    static final int H = 288;
    private static final String TAG = "HorizonVideo";
    private static final ScreenVideo[] SLOTS = new ScreenVideo[4];

    static final int OPEN = 0;
    static final int PLAY = 1;
    static final int PAUSE = 2;
    static final int SEEK = 3;
    static final int VOLUME = 4;
    static final int CLOSE = 5;
    static final int POSITION = 6;
    static final int DURATION = 7;
    static final int ASPECT = 8;

    /** Runs a command on slot {@code slot}; POSITION and DURATION answer in ms (-1: not yet, -2: failed). */
    static synchronized int command(int slot, int op, String url, float value) {
        if (slot < 0 || slot >= SLOTS.length) {
            return -2;
        }
        ScreenVideo v = SLOTS[slot];
        if (op == OPEN) {
            if (v != null && v.url.equals(url)) {
                return 0;
            }
            if (v != null) {
                v.close();
            }
            SLOTS[slot] = new ScreenVideo(slot, url, value);
            return 0;
        }
        if (v == null) {
            return -2;
        }
        v.touched = System.currentTimeMillis();
        switch (op) {
            case PLAY:
                v.play(true);
                return 0;
            case PAUSE:
                v.play(false);
                return 0;
            case SEEK:
                v.seek((int) value);
                return 0;
            case VOLUME:
                v.volume(value);
                return 0;
            case CLOSE:
                v.close();
                SLOTS[slot] = null;
                return 0;
            case POSITION:
                return v.failed ? -2 : v.prepared ? v.position() : -1;
            case DURATION:
                return v.failed ? -2 : v.prepared ? v.duration : -1;
            case ASPECT:
                v.aspect = value;
                return 0;
            default:
                return -2;
        }
    }

    /** Copies slot {@code slot}'s newest frame into {@code dst} (W * H * 4 bytes): 1 if there was one. */
    static int frame(int slot, ByteBuffer dst) {
        ScreenVideo v;
        synchronized (ScreenVideo.class) {
            v = slot >= 0 && slot < SLOTS.length ? SLOTS[slot] : null;
        }
        if (v == null || dst.capacity() < W * H * 4) {
            return 0;
        }
        v.touched = System.currentTimeMillis();
        synchronized (v.lock) {
            if (!v.fresh) {
                return 0;
            }
            v.fresh = false;
            v.pixels.rewind();
            dst.rewind();
            dst.put(v.pixels);
            return 1;
        }
    }

    private final int slot;
    private final String url;
    /** When the game last asked for this player: one it forgets (it left the server) closes. */
    private volatile long touched = System.currentTimeMillis();
    private final HandlerThread thread;
    private final Handler handler;
    private final Object lock = new Object();
    private final ByteBuffer pixels = ByteBuffer.allocateDirect(W * H * 4).order(ByteOrder.nativeOrder());
    private final ByteBuffer scratch = ByteBuffer.allocateDirect(W * H * 4).order(ByteOrder.nativeOrder());
    private final float[] transform = new float[16];
    private boolean fresh;
    private volatile boolean prepared;
    private volatile boolean failed;
    private volatile boolean wantPlay;
    private volatile int duration = -1;
    private volatile int pendingSeek = -1;
    private volatile float volume = 1f;
    private volatile float aspect;
    private volatile int videoW = 16;
    private volatile int videoH = 9;
    private volatile boolean closed;

    private EGLDisplay display = EGL14.EGL_NO_DISPLAY;
    private EGLContext context = EGL14.EGL_NO_CONTEXT;
    private EGLSurface surface = EGL14.EGL_NO_SURFACE;
    private int oes;
    private int target;
    private int fbo;
    private int program;
    private SurfaceTexture texture;
    private Surface output;
    private MediaPlayer player;

    private ScreenVideo(int slot, String url, float aspect) {
        this.slot = slot;
        this.url = url;
        this.aspect = aspect > 0f ? aspect : 16f / 9f;
        thread = new HandlerThread("HorizonVideo");
        thread.start();
        handler = new Handler(thread.getLooper());
        handler.post(this::start);
        handler.postDelayed(this::watchdog, 2000);
    }

    private void watchdog() {
        if (closed) {
            return;
        }
        if (System.currentTimeMillis() - touched > 3000) {
            synchronized (ScreenVideo.class) {
                if (SLOTS[slot] == this) {
                    SLOTS[slot] = null;
                }
            }
            close();
            return;
        }
        handler.postDelayed(this::watchdog, 1000);
    }

    private void start() {
        try {
            setupGl();
            texture = new SurfaceTexture(oes);
            texture.setOnFrameAvailableListener(t -> draw(), handler);
            output = new Surface(texture);
            player = new MediaPlayer();
            player.setAudioAttributes(new AudioAttributes.Builder()
                    .setUsage(AudioAttributes.USAGE_GAME)
                    .setContentType(AudioAttributes.CONTENT_TYPE_MOVIE)
                    .build());
            player.setSurface(output);
            player.setVolume(volume, volume);
            player.setOnVideoSizeChangedListener((mp, w, h) -> {
                if (w > 0 && h > 0) {
                    videoW = w;
                    videoH = h;
                }
            });
            player.setOnErrorListener((mp, what, extra) -> {
                Log.w(TAG, "can't play " + url + ": " + what + "/" + extra);
                failed = true;
                return true;
            });
            player.setOnPreparedListener(mp -> {
                duration = mp.getDuration() > 0 ? mp.getDuration() : -1;
                prepared = true;
                if (pendingSeek >= 0 && duration > 0) {
                    mp.seekTo(pendingSeek);
                }
                pendingSeek = -1;
                if (wantPlay) {
                    mp.start();
                }
            });
            player.setDataSource(url);
            player.prepareAsync();
        } catch (Exception e) {
            Log.w(TAG, "can't open " + url, e);
            failed = true;
        }
    }

    private void play(boolean on) {
        wantPlay = on;
        handler.post(() -> {
            if (player == null || !prepared) {
                return;
            }
            if (on && !player.isPlaying()) {
                player.start();
            } else if (!on && player.isPlaying()) {
                player.pause();
            }
        });
    }

    private void seek(int ms) {
        if (!prepared) {
            pendingSeek = ms;
            return;
        }
        handler.post(() -> {
            if (player != null && duration > 0) {
                player.seekTo(Math.min(ms, Math.max(0, duration - 500)));
            }
        });
    }

    private void volume(float v) {
        float clamped = Math.max(0f, Math.min(1f, v));
        if (Math.abs(clamped - volume) < 0.01f) {
            return;
        }
        volume = clamped;
        handler.post(() -> {
            if (player != null) {
                player.setVolume(clamped, clamped);
            }
        });
    }

    private int position() {
        try {
            MediaPlayer p = player;
            return p == null ? -1 : p.getCurrentPosition();
        } catch (IllegalStateException e) {
            return -1;
        }
    }

    private void close() {
        closed = true;
        handler.post(() -> {
            try {
                if (player != null) {
                    player.release();
                }
                if (output != null) {
                    output.release();
                }
                if (texture != null) {
                    texture.release();
                }
                if (display != EGL14.EGL_NO_DISPLAY) {
                    EGL14.eglMakeCurrent(display, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_CONTEXT);
                    EGL14.eglDestroySurface(display, surface);
                    EGL14.eglDestroyContext(display, context);
                }
            } catch (Exception e) {
                Log.w(TAG, "close", e);
            }
            player = null;
            thread.quitSafely();
        });
    }

    private static final String VERTEX = "attribute vec2 p;\n"
            + "uniform mat4 st;\n"
            + "varying vec2 uv;\n"
            + "void main() {\n"
            + "  vec2 t = p * 0.5 + 0.5;\n"
            + "  uv = (st * vec4(t, 0.0, 1.0)).xy;\n"
            // Upside down, so glReadPixels' first row is the picture's top.
            + "  gl_Position = vec4(p.x, -p.y, 0.0, 1.0);\n"
            + "}\n";
    private static final String FRAGMENT = "#extension GL_OES_EGL_image_external : require\n"
            + "precision mediump float;\n"
            + "uniform samplerExternalOES tex;\n"
            + "varying vec2 uv;\n"
            + "void main() { gl_FragColor = vec4(texture2D(tex, uv).rgb, 1.0); }\n";
    private static final FloatBuffer QUAD = ByteBuffer.allocateDirect(8 * 4)
            .order(ByteOrder.nativeOrder())
            .asFloatBuffer()
            .put(new float[] {-1, -1, 1, -1, -1, 1, 1, 1});

    private void setupGl() {
        display = EGL14.eglGetDisplay(EGL14.EGL_DEFAULT_DISPLAY);
        int[] version = new int[2];
        EGL14.eglInitialize(display, version, 0, version, 1);
        int[] attributes = {
            EGL14.EGL_RED_SIZE, 8,
            EGL14.EGL_GREEN_SIZE, 8,
            EGL14.EGL_BLUE_SIZE, 8,
            EGL14.EGL_ALPHA_SIZE, 8,
            EGL14.EGL_RENDERABLE_TYPE, EGL14.EGL_OPENGL_ES2_BIT,
            EGL14.EGL_SURFACE_TYPE, EGL14.EGL_PBUFFER_BIT,
            EGL14.EGL_NONE
        };
        EGLConfig[] configs = new EGLConfig[1];
        int[] count = new int[1];
        EGL14.eglChooseConfig(display, attributes, 0, configs, 0, 1, count, 0);
        context = EGL14.eglCreateContext(
                display, configs[0], EGL14.EGL_NO_CONTEXT, new int[] {EGL14.EGL_CONTEXT_CLIENT_VERSION, 2, EGL14.EGL_NONE}, 0);
        surface = EGL14.eglCreatePbufferSurface(
                display, configs[0], new int[] {EGL14.EGL_WIDTH, 1, EGL14.EGL_HEIGHT, 1, EGL14.EGL_NONE}, 0);
        EGL14.eglMakeCurrent(display, surface, surface, context);

        int[] ids = new int[2];
        GLES20.glGenTextures(2, ids, 0);
        oes = ids[0];
        target = ids[1];
        GLES20.glBindTexture(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, oes);
        GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES20.GL_TEXTURE_MIN_FILTER, GLES20.GL_LINEAR);
        GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES20.GL_TEXTURE_MAG_FILTER, GLES20.GL_LINEAR);
        GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES20.GL_TEXTURE_WRAP_S, GLES20.GL_CLAMP_TO_EDGE);
        GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, GLES20.GL_TEXTURE_WRAP_T, GLES20.GL_CLAMP_TO_EDGE);
        GLES20.glBindTexture(GLES20.GL_TEXTURE_2D, target);
        GLES20.glTexImage2D(GLES20.GL_TEXTURE_2D, 0, GLES20.GL_RGBA, W, H, 0, GLES20.GL_RGBA, GLES20.GL_UNSIGNED_BYTE, null);
        GLES20.glTexParameteri(GLES20.GL_TEXTURE_2D, GLES20.GL_TEXTURE_MIN_FILTER, GLES20.GL_LINEAR);
        int[] fb = new int[1];
        GLES20.glGenFramebuffers(1, fb, 0);
        fbo = fb[0];
        GLES20.glBindFramebuffer(GLES20.GL_FRAMEBUFFER, fbo);
        GLES20.glFramebufferTexture2D(GLES20.GL_FRAMEBUFFER, GLES20.GL_COLOR_ATTACHMENT0, GLES20.GL_TEXTURE_2D, target, 0);

        program = GLES20.glCreateProgram();
        GLES20.glAttachShader(program, shader(GLES20.GL_VERTEX_SHADER, VERTEX));
        GLES20.glAttachShader(program, shader(GLES20.GL_FRAGMENT_SHADER, FRAGMENT));
        GLES20.glBindAttribLocation(program, 0, "p");
        GLES20.glLinkProgram(program);
    }

    private static int shader(int kind, String source) {
        int s = GLES20.glCreateShader(kind);
        GLES20.glShaderSource(s, source);
        GLES20.glCompileShader(s);
        int[] ok = new int[1];
        GLES20.glGetShaderiv(s, GLES20.GL_COMPILE_STATUS, ok, 0);
        if (ok[0] == 0) {
            Log.w(TAG, "shader: " + GLES20.glGetShaderInfoLog(s));
        }
        return s;
    }

    private void draw() {
        if (closed || texture == null) {
            return;
        }
        try {
            texture.updateTexImage();
            texture.getTransformMatrix(transform);
            GLES20.glBindFramebuffer(GLES20.GL_FRAMEBUFFER, fbo);
            GLES20.glViewport(0, 0, W, H);
            GLES20.glClearColor(0f, 0f, 0f, 1f);
            GLES20.glClear(GLES20.GL_COLOR_BUFFER_BIT);
            // Letterboxed: the slot stretches over the screen, whose shape is `aspect`.
            float video = (float) videoW / videoH;
            int w = W, h = H;
            if (video > aspect) {
                h = Math.max(1, Math.round(H * aspect / video));
            } else {
                w = Math.max(1, Math.round(W * video / aspect));
            }
            GLES20.glViewport((W - w) / 2, (H - h) / 2, w, h);
            GLES20.glUseProgram(program);
            GLES20.glActiveTexture(GLES20.GL_TEXTURE0);
            GLES20.glBindTexture(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, oes);
            GLES20.glUniform1i(GLES20.glGetUniformLocation(program, "tex"), 0);
            GLES20.glUniformMatrix4fv(GLES20.glGetUniformLocation(program, "st"), 1, false, transform, 0);
            QUAD.position(0);
            GLES20.glVertexAttribPointer(0, 2, GLES20.GL_FLOAT, false, 0, QUAD);
            GLES20.glEnableVertexAttribArray(0);
            GLES20.glDrawArrays(GLES20.GL_TRIANGLE_STRIP, 0, 4);
            scratch.rewind();
            GLES20.glReadPixels(0, 0, W, H, GLES20.GL_RGBA, GLES20.GL_UNSIGNED_BYTE, scratch);
            synchronized (lock) {
                scratch.rewind();
                pixels.rewind();
                pixels.put(scratch);
                fresh = true;
            }
        } catch (Exception e) {
            Log.w(TAG, "frame", e);
        }
    }
}
