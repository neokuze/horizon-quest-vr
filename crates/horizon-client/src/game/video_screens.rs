//! Video screens, from a Paper server running HorizonVR (`packaging/paper-vr`, `Screens.java`):
//! screen cloth hung in item frames makes a screen as big as the frames' rectangle, and the
//! server tells this client on `horizon:screens` where each screen of its world is and what it
//! plays (a link, when it was at 0 or where it stands paused, its volume). The nearest few play
//! here, in step with the server's clock: on Android the activity's `ScreenVideo` decodes each
//! link and hands its frames over, drawn into an atlas slot and over the screen's frames; its
//! sound fades with distance. Elsewhere nothing plays yet and the frames show the cloth.

use super::Game;
use horizon_client::hud::{VIDEO_SLOT_SIZE, VIDEO_SLOTS, video_slot_sprite};
use horizon_client::mesher::Vertex;
use horizon_protocol::buf::Reader;
use std::time::{Duration, Instant};

pub(super) const CHANNEL: &str = "horizon:screens";
/// Screens farther than this from the eyes don't play.
const RANGE: f64 = 48.0;
/// Out of step by more than this, a player seeks to where the server says it is.
const DRIFT_MS: i64 = 1500;
/// How often a player's position is checked against the server's.
const SYNC_EVERY: Duration = Duration::from_secs(2);

/// A screen as the server describes it.
#[derive(Clone, Debug, PartialEq)]
struct Info {
    name: String,
    /// The top-left frame's block.
    pos: [i32; 3],
    /// The frames' facing (2 north, 3 south, 4 west, 5 east).
    facing: u8,
    width: u8,
    height: u8,
    url: String,
    /// The server's time (epoch ms) when the video was at 0, while playing.
    started_at: i64,
    /// Where it stands paused (ms), or negative while playing.
    paused_at: i64,
    volume: u8,
}

impl Info {
    fn key(&self) -> (String, [i32; 3]) {
        (self.name.clone(), self.pos)
    }
    fn normal(&self) -> glam::DVec3 {
        match self.facing {
            2 => glam::DVec3::NEG_Z,
            3 => glam::DVec3::Z,
            4 => glam::DVec3::NEG_X,
            _ => glam::DVec3::X,
        }
    }
    /// Right, as seen facing the wall: up × the facing.
    fn right(&self) -> glam::DVec3 {
        glam::DVec3::Y.cross(self.normal())
    }
    /// The screen's corners (top left, top right, bottom right, bottom left), a hair in front of
    /// the frames' faces.
    fn corners(&self) -> [glam::DVec3; 4] {
        let n = self.normal();
        let r = self.right();
        let centre = glam::DVec3::from(self.pos.map(f64::from)) + glam::DVec3::splat(0.5);
        let tl = centre - n * (0.5 - 1.0 / 16.0 - 0.003) - r * 0.5 + glam::DVec3::Y * 0.5;
        let w = r * f64::from(self.width);
        let h = glam::DVec3::Y * f64::from(self.height);
        [tl, tl + w, tl + w - h, tl - h]
    }
    fn centre(&self) -> glam::DVec3 {
        let c = self.corners();
        (c[0] + c[2]) / 2.0
    }
    /// Whether the frame at `pos` facing `facing` is one of this screen's.
    fn covers(&self, pos: [i32; 3], facing: u8) -> bool {
        if facing != self.facing
            || pos[1] > self.pos[1]
            || pos[1] <= self.pos[1] - i32::from(self.height)
        {
            return false;
        }
        let r = self.right();
        let (rx, rz) = (r.x.round() as i32, r.z.round() as i32);
        let along = (pos[0] - self.pos[0]) * rx + (pos[2] - self.pos[2]) * rz;
        // Along the facing: frames on the same wall only.
        let depth = if rx == 0 {
            pos[0] - self.pos[0]
        } else {
            pos[2] - self.pos[2]
        };
        depth == 0 && (0..i32::from(self.width)).contains(&along)
    }
    /// Where the video should be now (ms), with the server's clock `now`.
    fn position(&self, now: i64) -> i64 {
        if self.paused_at >= 0 {
            self.paused_at
        } else {
            (now - self.started_at).max(0)
        }
    }
}

/// A player in one of the atlas's video slots.
struct Slot {
    key: (String, [i32; 3]),
    url: String,
    playing: Option<bool>,
    synced: Option<Instant>,
    volume: f32,
    /// The newest frame went into the atlas: the screen draws it.
    shown: bool,
    rgba: Vec<u8>,
}

#[derive(Default)]
pub(super) struct VideoScreens {
    list: Vec<Info>,
    /// The server's clock minus this one's (ms).
    offset_ms: i64,
    slots: [Option<Slot>; VIDEO_SLOTS],
}

fn local_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn read(data: &[u8]) -> Option<(i64, Vec<Info>)> {
    let mut r = Reader::new(data);
    if r.u8().ok()? != 0 {
        return None;
    }
    let now = r.i64().ok()?;
    let count = r.count(4096).ok()?;
    let mut list = Vec::with_capacity(count);
    for _ in 0..count {
        list.push(Info {
            name: r.string(256).ok()?,
            pos: [r.i32().ok()?, r.i32().ok()?, r.i32().ok()?],
            facing: r.u8().ok()?,
            width: r.u8().ok()?,
            height: r.u8().ok()?,
            url: r.string(1024).ok()?,
            started_at: r.i64().ok()?,
            paused_at: r.i64().ok()?,
            volume: r.u8().ok()?,
        });
    }
    Some((now, list))
}

/// Whether videos play: Android only for now, and the VR page's switch.
fn enabled() -> bool {
    cfg!(target_os = "android") && horizon_client_render::xr_settings::get().screens
}

impl Game<'_> {
    /// The server's screens in this world.
    pub(super) fn video_screens_packet(&mut self, data: &[u8]) {
        let Some((now, list)) = read(data) else {
            log::warn!("Horizon: a bad horizon:screens packet");
            return;
        };
        self.video_screens.offset_ms = now - local_ms();
        self.video_screens.list = list;
    }

    /// A new connection: no screens until the server says.
    pub(super) fn video_screens_reset(&mut self) {
        self.video_screens.list.clear();
        for i in 0..VIDEO_SLOTS {
            self.close_video_slot(i);
        }
    }

    fn close_video_slot(&mut self, i: usize) {
        if self.video_screens.slots[i].take().is_some() {
            player::command(i, player::CLOSE, "", 0.0);
        }
    }

    /// Once a tick on a server: the nearest screens with a link get a player each, kept in step
    /// with the server and as loud as they are near.
    pub(super) fn tick_video_screens(&mut self) {
        let eye = self.eye_position().map(glam::DVec3::from);
        let (Some(eye), true) = (eye, enabled()) else {
            for i in 0..VIDEO_SLOTS {
                self.close_video_slot(i);
            }
            return;
        };
        let vs = &mut self.video_screens;
        let mut wanted: Vec<(f64, &Info)> = vs
            .list
            .iter()
            .filter(|s| !s.url.is_empty())
            .map(|s| (s.centre().distance(eye), s))
            .filter(|(d, _)| *d <= RANGE)
            .collect();
        wanted.sort_by(|a, b| a.0.total_cmp(&b.0));
        wanted.truncate(VIDEO_SLOTS);
        let wanted: Vec<(f64, Info)> = wanted.into_iter().map(|(d, s)| (d, s.clone())).collect();
        let now = local_ms() + vs.offset_ms;
        // Players no screen wants any more stop.
        for i in 0..VIDEO_SLOTS {
            let keep = vs.slots[i]
                .as_ref()
                .is_some_and(|slot| wanted.iter().any(|(_, s)| s.key() == slot.key));
            if !keep && vs.slots[i].take().is_some() {
                player::command(i, player::CLOSE, "", 0.0);
            }
        }
        for (distance, info) in wanted {
            let at = match vs
                .slots
                .iter()
                .position(|s| s.as_ref().is_some_and(|s| s.key == info.key()))
            {
                Some(at) => at,
                None => {
                    let Some(free) = vs.slots.iter().position(Option::is_none) else {
                        continue;
                    };
                    free
                }
            };
            let aspect = f32::from(info.width) / f32::from(info.height.max(1));
            let slot = vs.slots[at].get_or_insert_with(|| Slot {
                key: info.key(),
                url: String::new(),
                playing: None,
                synced: None,
                volume: -1.0,
                shown: false,
                rgba: vec![0; (VIDEO_SLOT_SIZE.0 * VIDEO_SLOT_SIZE.1 * 4) as usize],
            });
            if slot.url != info.url {
                player::command(at, player::OPEN, &info.url, aspect);
                player::command(at, player::SEEK, "", info.position(now) as f32);
                slot.url = info.url.clone();
                slot.playing = None;
                slot.synced = Some(Instant::now());
                slot.shown = false;
            }
            player::command(at, player::ASPECT, "", aspect);
            let playing = info.paused_at < 0;
            if slot.playing != Some(playing) {
                slot.playing = Some(playing);
                player::command(
                    at,
                    if playing { player::PLAY } else { player::PAUSE },
                    "",
                    0.0,
                );
                slot.synced = None;
            }
            if slot.synced.is_none_or(|t| t.elapsed() >= SYNC_EVERY) {
                slot.synced = Some(Instant::now());
                let position = player::command(at, player::POSITION, "", 0.0);
                let length = player::command(at, player::DURATION, "", 0.0);
                // A live stream (no length) plays as it comes.
                if position >= 0 && length > 0 {
                    let target = info.position(now).min(i64::from(length));
                    if (i64::from(position) - target).abs() > DRIFT_MS {
                        player::command(at, player::SEEK, "", target as f32);
                    }
                }
            }
            // Full within 4 blocks, silent past 32.
            let near = (1.0 - (distance - 4.0) / 28.0).clamp(0.0, 1.0) as f32;
            let volume = near * f32::from(info.volume.min(100)) / 100.0;
            if (volume - slot.volume).abs() >= 0.02 {
                slot.volume = volume;
                player::command(at, player::VOLUME, "", volume);
            }
        }
    }

    /// Whether the frame at `pos` facing `facing` is under a screen showing its video: its item
    /// isn't drawn.
    pub(super) fn video_screen_covers(&self, pos: [i32; 3], facing: u8) -> bool {
        let vs = &self.video_screens;
        vs.slots.iter().flatten().filter(|s| s.shown).any(|slot| {
            vs.list
                .iter()
                .any(|s| s.key() == slot.key && s.covers(pos, facing))
        })
    }

    /// The playing screens over their frames, each with its newest frame put in its atlas slot.
    pub(super) fn video_screen_geometry(&mut self, camera: glam::DVec3, out: &mut Vec<Vertex>) {
        let (w, h) = (self.gui.atlas.width as f32, self.gui.atlas.height as f32);
        for i in 0..VIDEO_SLOTS {
            let Some(rect) =
                video_slot_sprite(i).and_then(|s| self.gui.atlas.sprites.get(s).copied())
            else {
                continue;
            };
            let Some(slot) = self.video_screens.slots[i].as_mut() else {
                continue;
            };
            if player::frame(i, &mut slot.rgba) {
                slot.shown = true;
                self.map_patches.push(horizon_client::font::Patch {
                    x: (rect.u0 * w).round() as u32,
                    y: (rect.v0 * h).round() as u32,
                    width: VIDEO_SLOT_SIZE.0,
                    height: VIDEO_SLOT_SIZE.1,
                    rgba: slot.rgba.clone(),
                });
            }
            if !slot.shown {
                continue;
            }
            let Some(info) = self.video_screens.list.iter().find(|s| s.key() == slot.key) else {
                continue;
            };
            let corners = info.corners().map(|c| (c - camera).as_vec3().to_array());
            let uv = [
                [rect.u0, rect.v0],
                [rect.u1, rect.v0],
                [rect.u1, rect.v1],
                [rect.u0, rect.v1],
            ];
            // Full bright: a screen gives its own light.
            let light = 240 | 240 << 8;
            for order in [[0, 1, 2, 3], [3, 2, 1, 0]] {
                for k in order {
                    out.push(Vertex {
                        normal: [0; 4],
                        pos: corners[k],
                        uv: uv[k],
                        layer: 0,
                        color: 0xFFFF_FFFF,
                        light,
                        glint_uv: [0.0, 0.0],
                    });
                }
            }
        }
    }
}

/// The activity's video players (`HorizonActivity.videoCommand`, `videoFrame`).
mod player {
    pub const OPEN: i32 = 0;
    pub const PLAY: i32 = 1;
    pub const PAUSE: i32 = 2;
    pub const SEEK: i32 = 3;
    pub const VOLUME: i32 = 4;
    pub const CLOSE: i32 = 5;
    pub const POSITION: i32 = 6;
    pub const DURATION: i32 = 7;
    pub const ASPECT: i32 = 8;

    #[cfg(target_os = "android")]
    fn with_activity<R: Default>(
        what: &str,
        f: impl FnOnce(&mut jni::JNIEnv, &jni::objects::JObject) -> jni::errors::Result<R>,
    ) -> R {
        let Some(app) = super::super::ANDROID_APP.get() else {
            return R::default();
        };
        // SAFETY: the VM and activity pointers android-activity hands out live as long as the app.
        let result = (|| -> jni::errors::Result<R> {
            let vm = unsafe { jni::JavaVM::from_raw(app.vm_as_ptr().cast())? };
            let mut env = vm.attach_current_thread_permanently()?;
            let activity = unsafe { jni::objects::JObject::from_raw(app.activity_as_ptr().cast()) };
            // The game thread never returns to Java: free this call's local references.
            env.with_local_frame(8, |env| f(env, &activity))
        })();
        result.unwrap_or_else(|e| {
            log::warn!("Horizon: video {what}: {e}");
            R::default()
        })
    }

    #[cfg(target_os = "android")]
    pub fn command(slot: usize, op: i32, url: &str, value: f32) -> i32 {
        use jni::objects::JValue;
        with_activity("command", |env, activity| {
            let url = env.new_string(url)?;
            env.call_method(
                activity,
                "videoCommand",
                "(IILjava/lang/String;F)I",
                &[
                    JValue::Int(slot as i32),
                    JValue::Int(op),
                    JValue::Object(&url),
                    JValue::Float(value),
                ],
            )?
            .i()
        })
    }

    /// Copies the slot's newest frame into `rgba`: whether there was one.
    #[cfg(target_os = "android")]
    pub fn frame(slot: usize, rgba: &mut [u8]) -> bool {
        use jni::objects::JValue;
        with_activity("frame", |env, activity| {
            // SAFETY: `rgba` outlives the call, and Java only writes within its length.
            let buffer = unsafe { env.new_direct_byte_buffer(rgba.as_mut_ptr(), rgba.len())? };
            let copied = env
                .call_method(
                    activity,
                    "videoFrame",
                    "(ILjava/nio/ByteBuffer;)I",
                    &[JValue::Int(slot as i32), JValue::Object(&buffer)],
                )?
                .i()?;
            Ok(copied == 1)
        })
    }

    #[cfg(not(target_os = "android"))]
    pub fn command(_slot: usize, _op: i32, _url: &str, _value: f32) -> i32 {
        -2
    }

    #[cfg(not(target_os = "android"))]
    pub fn frame(_slot: usize, _rgba: &mut [u8]) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(facing: u8) -> Info {
        Info {
            name: "screen1".into(),
            pos: [10, 70, 20],
            facing,
            width: 3,
            height: 2,
            url: String::new(),
            started_at: 0,
            paused_at: -1,
            volume: 100,
        }
    }

    #[test]
    fn a_screen_covers_its_rectangle_to_the_viewers_right_and_down() {
        // Facing south, the viewer looks north: right is east (+x).
        let s = screen(3);
        assert!(s.covers([12, 69, 20], 3));
        assert!(!s.covers([9, 70, 20], 3));
        assert!(!s.covers([10, 71, 20], 3));
        assert!(!s.covers([10, 70, 21], 3));
        assert!(!s.covers([10, 70, 20], 2));
        // Facing west, the viewer looks east: right is south (+z).
        let s = screen(4);
        assert!(s.covers([10, 70, 22], 4));
        assert!(!s.covers([10, 70, 19], 4));
    }
}
