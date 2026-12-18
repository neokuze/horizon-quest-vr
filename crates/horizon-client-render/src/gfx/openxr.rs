//! Render the game into an SDR texture for each OpenXR view.

use super::{Frame, Opened, Renderer, Result, View, surface_setup};
use horizon_hdr::openxr as xr;
use std::sync::{Arc, Mutex};
use winit::platform::android::activity::AndroidApp;
use winit::window::Window;

pub(super) type Shared = Arc<Mutex<Presenter>>;

thread_local! {
    static ACTIVITY: std::cell::RefCell<Option<AndroidApp>> = const { std::cell::RefCell::new(None) };
}

/// Register the NativeActivity while the Android event loop is running.
pub fn set_openxr_activity(activity: Option<AndroidApp>) {
    ACTIVITY.set(activity);
}

pub(super) fn open(window: &Arc<Window>, layers: u32) -> Result<(Opened, Shared)> {
    let activity = ACTIVITY
        .with(|activity| activity.borrow().clone())
        .ok_or("no Android activity")?;
    let xr::Gpu {
        instance,
        adapter,
        device,
        queue,
        presenter,
    } = xr::open(activity, |adapter| {
        super::describe_adapter(adapter);
        super::check_layers(adapter, layers)?;
        Ok(surface_setup::device_descriptor(adapter))
    })?;
    let device_lost = surface_setup::watch_device(&device);
    let surface = instance.create_surface(window.clone())?;
    let configured = surface_setup::set_up_surface(
        &surface,
        &adapter,
        &device,
        &device_lost,
        surface.get_capabilities(&adapter),
        window.inner_size(),
        None,
        true,
    )?;
    if !configured.0.format.add_srgb_suffix().is_srgb() {
        return Err("window format cannot produce an sRGB OpenXR image".into());
    }
    let presenter = Presenter {
        xr: presenter,
        target: None,
        hud: None,
        menu_since: None,
        menu_toggled: false,
        room_centre: None,
        y_since: None,
        y_held: false,
        snap_latched: false,
        snapped_at: None,
    };
    let opened = Opened {
        instance,
        surface: Some(surface),
        adapter,
        device,
        queue,
        device_lost,
        configured: Some(configured),
    };
    Ok((opened, Arc::new(Mutex::new(presenter))))
}

pub(super) struct Presenter {
    xr: xr::Presenter,
    target: Option<wgpu::Texture>,
    /// The HUD and menus' own transparent frame, shown on a panel in front of the head.
    hud: Option<wgpu::Texture>,
    /// Since when ☰ is held, and whether this hold already switched the mode.
    menu_since: Option<std::time::Instant>,
    menu_toggled: bool,
    /// The head's centre in the room at the last frame (room-scale).
    room_centre: Option<[f32; 3]>,
    /// Since when Y is held, and whether this hold already opened the chat.
    y_since: Option<std::time::Instant>,
    y_held: bool,
    /// Snap turning: the stick has turned once and must come back before the next step, and
    /// when the last step was (the vignette shows a moment).
    snap_latched: bool,
    snapped_at: Option<std::time::Instant>,
}

impl Presenter {
    pub(super) fn has_session(&self) -> bool {
        self.xr.has_session()
    }

    pub(super) fn resume(&mut self) -> Result<()> {
        self.xr.resume()
    }

    pub(super) fn suspend(&mut self) {
        self.xr.suspend();
        self.target = None;
        self.hud = None;
    }

    pub(super) fn fallback(&mut self, error: &dyn std::error::Error) {
        self.xr.fallback(error);
        self.target = None;
        self.hud = None;
    }

    pub(super) fn render(
        &mut self,
        renderer: &mut Renderer,
        frame: &Frame,
    ) -> Result<Option<bool>> {
        if !self.has_session() {
            return Ok(None);
        }
        renderer.frame_gen.stop();
        renderer.queue.wait();
        // The frame is drawn at an eye's size, not the window's (four times the pixels).
        if let Some([width, height]) = self.xr.eye_size()
            && (renderer.config.width, renderer.config.height) != (width, height)
        {
            log::info!("Horizon OpenXR: drawing at the eyes' {width}x{height}");
            renderer.resize(width, height);
        }
        let queue = (*renderer.queue).clone();
        let config = &renderer.config;
        let aspect = config.width as f32 / config.height as f32;
        let mut controllers = self.xr.controllers();
        // Holding ☰ switches QuestCraft and Precision mode; a short press is still Start (pause),
        // sent when it lets go.
        if controllers.menu {
            let since = *self.menu_since.get_or_insert_with(std::time::Instant::now);
            if !self.menu_toggled && since.elapsed() >= std::time::Duration::from_millis(800) {
                self.menu_toggled = true;
                let questcraft = crate::android_runtime::toggle_xr_controller_mode();
                log::info!(
                    "Horizon OpenXR: {} mode",
                    if questcraft {
                        "QuestCraft"
                    } else {
                        "Precision"
                    }
                );
            }
            controllers.menu = false;
        } else if self.menu_since.take().is_some() && !std::mem::take(&mut self.menu_toggled) {
            controllers.menu = true;
        }
        // Holding Y opens the chat and its keyboard; a short press is still Y (the inventory),
        // sent when it lets go.
        crate::android_runtime::note_xr_y(controllers.y);
        if controllers.y {
            let since = *self.y_since.get_or_insert_with(std::time::Instant::now);
            if !self.y_held && since.elapsed() >= std::time::Duration::from_millis(600) {
                self.y_held = true;
                crate::android_runtime::request_xr_chat();
            }
            controllers.y = false;
        } else if self.y_since.take().is_some() && !std::mem::take(&mut self.y_held) {
            controllers.y = true;
        }
        for (hand, amplitude, seconds) in crate::android_runtime::take_xr_vibrations() {
            self.xr.vibrate(hand, amplitude, seconds);
        }
        let settings = crate::xr_settings::get();
        // The main hand (the game's Main Hand): its controller aims, swings and attacks.
        let main = usize::from(!crate::xr_settings::main_hand_left());
        if main == 0 {
            controllers.triggers.swap(0, 1);
        }
        // The right stick turned off: it neither turns nor clicks (the body turns the player).
        if !settings.right_stick {
            controllers.right_stick = [0.0; 2];
            controllers.stick_clicks[1] = false;
        }
        // Snap turning: a push of the right stick turns the body one step; it comes back to
        // the middle before the next.
        if let crate::xr_settings::Turn::Snap(step) = settings.turn {
            let x = controllers.right_stick[0];
            if !self.snap_latched && x.abs() > 0.7 {
                self.snap_latched = true;
                self.snapped_at = Some(std::time::Instant::now());
                crate::android_runtime::xr_turn_body(f32::from(step) * x.signum());
            } else if x.abs() < 0.3 {
                self.snap_latched = false;
            }
            controllers.right_stick[0] = 0.0;
        }
        let moving = controllers.left_stick[0].hypot(controllers.left_stick[1]) > 0.15
            || controllers.right_stick[0].abs() > 0.15
            || self
                .snapped_at
                .is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(250));
        let vignette = settings.vignette && moving;
        // The main controller's aim, as yaw and pitch like the head's.
        let aim = self.xr.aims()[main].map(|pose| {
            let q = pose.orientation;
            let f = glam::Quat::from_xyzw(q.x, q.y, q.z, q.w) * glam::Vec3::NEG_Z;
            [
                f.x.atan2(-f.z).to_degrees(),
                -f.y.clamp(-1.0, 1.0).asin().to_degrees(),
            ]
        });
        crate::android_runtime::set_xr_aim(aim);
        // Room-scale (Vivecraft-like): the head's own walk moves the player, turned with the
        // body into the world. A jump of half a metre or more is a recentre, not a step.
        let centre = self.xr.head_centre();
        if let (Some(now), Some(before)) = (centre, self.room_centre) {
            let (dx, dz) = (now[0] - before[0], now[2] - before[2]);
            if dx.hypot(dz) < 0.5 {
                let body = crate::android_runtime::xr_body_yaw().unwrap_or(frame.yaw);
                let step = crate::camera::view_matrix(body, 0.0)
                    .inverse()
                    .transform_vector3(glam::Vec3::new(dx, 0.0, dz));
                crate::android_runtime::add_xr_room_move(f64::from(step.x), f64::from(step.z));
            }
        }
        self.room_centre = centre;
        // QuestCraft mode: the controllers, for the game to build the hands at.
        crate::android_runtime::set_xr_hands(self.xr.aims().map(|aim| {
            aim.map(|pose| {
                let (p, q) = (pose.position, pose.orientation);
                [p.x, p.y, p.z, q.x, q.y, q.z, q.w]
            })
        }));
        // The swings' tool tips, 30 cm out of the controllers (QuestCraft mode): the main
        // hand's, and the other's too when ambidextrous.
        for (hand, aim) in self.xr.aims().into_iter().enumerate() {
            let swings = crate::android_runtime::xr_controller_mode()
                && (hand == main || settings.ambidextrous);
            let tip = aim.filter(|_| swings).map(|pose| {
                let (p, q) = (pose.position, pose.orientation);
                glam::Vec3::new(p.x, p.y, p.z)
                    + glam::Quat::from_xyzw(q.x, q.y, q.z, q.w) * glam::Vec3::new(0.0, 0.0, -0.3)
            });
            crate::android_runtime::add_xr_swing_tip(hand, tip);
        }
        // The game now builds the hands at the controllers (`xr_hand_matrices`).
        renderer.xr_hand = None;
        crate::android_runtime::set_xr_pad(pad_from(controllers));
        crate::android_runtime::set_xr_pointer(
            self.xr.pointer().map(|p| (p.at, p.click, p.right, p.shift)),
        );
        // What the HUD shows outside menus (in the HUD frame's pixels): the hotbar with the
        // bars above it for the wrist (182 by 52 GUI pixels at the bottom's centre), the
        // crosshair (16 square at the centre) while the head aims, and the band above the
        // hotbar with the chat's lines and the action bar.
        let ui = {
            let (w, h) = (renderer.config.width as f32, renderer.config.height as f32);
            let s = frame.hud.scale.max(1.0);
            let rect = |x: f32, y: f32, rw: f32, rh: f32| {
                let x = x.clamp(0.0, w - 1.0);
                let y = y.clamp(0.0, h - 1.0);
                xr::Rect2Di {
                    offset: xr::Offset2Di {
                        x: x as i32,
                        y: y as i32,
                    },
                    extent: xr::Extent2Di {
                        width: rw.min(w - x).max(1.0) as i32,
                        height: rh.min(h - y).max(1.0) as i32,
                    },
                }
            };
            let menu = frame.title || crate::android_runtime::xr_menu_open();
            let (bar_w, bar_h) = (182.0 * s, 52.0 * s);
            xr::Ui {
                menu,
                hotbar: Some(rect((w - bar_w) * 0.5, h - bar_h, bar_w, bar_h)),
                crosshair: (!menu && !crate::android_runtime::xr_controller_mode()).then(|| {
                    let c = 16.0 * s;
                    (rect((w - c) * 0.5, (h - c) * 0.5, c, c), 2.3 * c / w)
                }),
                // The chat's lines end `XR_CHAT_LIFT` above vanilla's 40 from the bottom,
                // clear of the wrist's crop; ten lines and their backgrounds above that.
                vignette,
                chat: (!menu).then(|| {
                    let bottom = h - (40.0 + crate::chat::XR_CHAT_LIFT) * s;
                    // The whole width: the action bar (centred, 68 up) shows there too.
                    let ch = 100.0 * s;
                    rect(0.0, bottom - ch, w, ch + 2.0 * s)
                }),
            }
        };
        let mut eye_calls = 0u32;
        // Both callbacks draw with the renderer, one after the other.
        let state = std::cell::RefCell::new((renderer, &mut self.target, &mut self.hud));
        self.xr.render(
            &queue,
            frame.title,
            aspect,
            ui,
            |located, size| {
                let mut state = state.borrow_mut();
                let (renderer, target, _) = &mut *state;
                // A flat panel (title screen, lost tracking) keeps its HUD; stereo eyes leave
                // it to the HUD panel.
                let eye_index = eye_calls;
                eye_calls += 1;
                let hud_apart = located.is_some();
                let view = match located {
                    Some(located) => {
                        let p = located.pose.position;
                        let q = located.pose.orientation;
                        let fov = located.fov;
                        let orientation = glam::Quat::from_xyzw(q.x, q.y, q.z, q.w);
                        if eye_index % 2 == 0 {
                            // OpenXR looks down -Z with +X right: turning right is
                            // Minecraft's growing yaw, looking up its falling pitch.
                            let f = orientation * glam::Vec3::NEG_Z;
                            let yaw = f.x.atan2(-f.z).to_degrees();
                            let pitch = -f.y.clamp(-1.0, 1.0).asin().to_degrees();
                            crate::android_runtime::set_xr_head(Some([yaw, pitch]));
                            crate::android_runtime::set_xr_head_rotation([q.x, q.y, q.z, q.w]);
                            crate::android_runtime::set_xr_head_height(p.y);
                        }
                        // The eyes turn with the body; the head's own turn is the pose's.
                        let body = crate::android_runtime::xr_body_yaw().unwrap_or(frame.yaw);
                        View::tracked(
                            [body, 0.0],
                            glam::Vec3::new(p.x, p.y, p.z),
                            glam::Quat::from_xyzw(q.x, q.y, q.z, q.w),
                            [
                                fov.angle_left,
                                fov.angle_right,
                                fov.angle_down,
                                fov.angle_up,
                            ],
                            size[0] as f32 / size[1] as f32,
                            frame.depth_far,
                        )
                    }
                    None => renderer.screen_view(
                        frame.fov_degrees,
                        frame.yaw,
                        frame.pitch,
                        frame.depth_far,
                    ),
                };
                let config = &renderer.config;
                if target.as_ref().is_none_or(|target| {
                    target.width() != config.width
                        || target.height() != config.height
                        || target.format() != config.format
                }) {
                    let mut config = config.clone();
                    config.usage |=
                        wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_SRC;
                    config.view_formats.push(config.format.add_srgb_suffix());
                    **target = Some(Renderer::offscreen_target(&renderer.device, &config));
                }
                let texture = target.as_ref().unwrap();
                let drawn = renderer.draw_xr_view(frame, view, texture, hud_apart)?;
                renderer.queue.wait();
                Ok(drawn.then(|| texture.clone()))
            },
            || {
                let mut state = state.borrow_mut();
                let (renderer, _, hud) = &mut *state;
                if frame.title || frame.hud.vertices.is_empty() {
                    return Ok(None);
                }
                let config = &renderer.config;
                let format = renderer.output.frame.overlay_format;
                if hud.as_ref().is_none_or(|hud| {
                    hud.width() != config.width
                        || hud.height() != config.height
                        || hud.format() != format
                }) {
                    let srgb = format.add_srgb_suffix();
                    let view_formats: &[wgpu::TextureFormat] =
                        if srgb == format { &[] } else { &[srgb] };
                    **hud = Some(renderer.device.create_texture(&wgpu::TextureDescriptor {
                        label: Some("OpenXR HUD panel"),
                        size: wgpu::Extent3d {
                            width: config.width,
                            height: config.height,
                            depth_or_array_layers: 1,
                        },
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format,
                        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                            | wgpu::TextureUsages::TEXTURE_BINDING
                            | wgpu::TextureUsages::COPY_SRC,
                        view_formats,
                    }));
                }
                let texture = hud.as_ref().unwrap().clone();
                renderer.draw_xr_hud(frame, &texture);
                renderer.queue.wait();
                Ok(Some(texture))
            },
        )
    }
}

/// The Touch controllers as the game's controller (QuestCraft-like): the left stick moves, the
/// right one looks, the right trigger attacks and the left one uses, A jumps, B sneaks (and backs
/// out of screens), Y opens the inventory, the grips pick the hotbar slot, and the menu button
/// (☰) is Start: the pause menu, Esc on a keyboard.
fn pad_from(c: xr::Controllers) -> crate::gamepad::PadState {
    use crate::gamepad::{Button, PadState};
    let mut pad = PadState {
        left: c.left_stick,
        // As `android_input` reads a pad: the left stick's y down, the right one's up.
        right: c.right_stick,
        triggers: c.triggers,
        ..PadState::default()
    };
    pad.set(Button::South, c.a);
    pad.set(Button::East, c.b);
    pad.set(Button::West, c.x);
    pad.set(Button::North, c.y);
    pad.set(Button::Start, c.menu);
    pad.set(Button::LeftBumper, c.grips[0]);
    pad.set(Button::RightBumper, c.grips[1]);
    // Sprint: the stick's click, or (Vivecraft's auto-sprint) the stick pushed almost all the
    // way forward.
    pad.set(
        Button::LeftStick,
        c.stick_clicks[0] || c.left_stick[1] >= 0.9,
    );
    pad.set(Button::RightStick, c.stick_clicks[1]);
    pad
}
