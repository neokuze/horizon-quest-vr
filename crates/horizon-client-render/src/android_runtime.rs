// Adapted from Starling (https://github.com/starling-client/starling, `android` branch at
// 150a414b09a1, the input part of `crates/horizon-client-render/src/android_runtime.rs`), written
// by Vasysik and the Starling contributors. Copyright (c) 2026 Ludovic Marie and the Horizon
// contributors, under the same MIT license as Horizon (LICENSE at the repository root).

//! The Android input runtime: which input device is in charge, the connected
//! controllers and the keypad profile, held once for the whole process. The
//! Android event backend, the options screen and the game all reach the same
//! state through these functions, from whichever thread delivers the event.
//!
//! Pure state over [`android_gamepad`](crate::android_gamepad) and
//! [`keypad`](crate::keypad): nothing here talks to the OS, so it builds and is
//! tested on every platform; only the Android build feeds it.
use crate::android_gamepad::{Devices, InputMode, Selection};
use crate::gamepad::PadState;
use crate::keypad::{Keypad, Settings};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use winit::event::{DeviceEvent, ElementState};
use winit::keyboard::KeyCode;

static SELECTION: LazyLock<Mutex<Selection>> = LazyLock::new(Mutex::default);
static GAMEPADS: LazyLock<Mutex<Devices>> = LazyLock::new(Mutex::default);
static KEYPAD: LazyLock<Mutex<Keypad>> = LazyLock::new(Mutex::default);
static KEYPAD_ENABLED: AtomicBool = AtomicBool::new(false);
static XR_PAD: LazyLock<Mutex<PadState>> = LazyLock::new(Mutex::default);
static XR_POINTER: LazyLock<Mutex<XrPointer>> = LazyLock::new(Mutex::default);
static XR_LOOK: LazyLock<Mutex<XrLook>> = LazyLock::new(Mutex::default);

/// VR's look: the head's own yaw and pitch (Minecraft's degrees, from where the headset
/// faced at start), and the body's yaw that the stick turns.
#[derive(Default)]
struct XrLook {
    head: Option<[f32; 2]>,
    /// The right controller's aim (yaw, pitch as for the head), for QuestCraft mode.
    aim: Option<[f32; 2]>,
    body: Option<f32>,
    /// The player's yaw as last set here, to find the stick's turn since.
    last: Option<f32>,
}

/// The head's yaw and pitch this frame (Minecraft's degrees: yaw grows turning right,
/// pitch grows looking down); `None` when the headset doesn't track.
pub fn set_xr_head(head: Option<[f32; 2]>) {
    lock(&XR_LOOK).head = head;
}

/// The right controller's aim this frame, as for [`set_xr_head`].
pub fn set_xr_aim(aim: Option<[f32; 2]>) {
    lock(&XR_LOOK).aim = aim;
}

/// QuestCraft mode by default, so VR plays with the hands from the start.
static XR_CONTROLLER_MODE: AtomicBool = AtomicBool::new(true);
static XR_MENU: AtomicBool = AtomicBool::new(false);

/// A screen is open (pause, inventory, a container...): VR shows it on a panel in the room.
pub fn set_xr_menu(open: bool) {
    XR_MENU.store(open, Ordering::Relaxed);
}

pub fn xr_menu_open() -> bool {
    XR_MENU.load(Ordering::Relaxed)
}

/// VR's QuestCraft mode: the right controller aims, breaks and places, without the
/// crosshair (the default); otherwise (Precision mode) the head does, with the crosshair.
pub fn xr_controller_mode() -> bool {
    XR_CONTROLLER_MODE.load(Ordering::Relaxed) && xr_active()
}

/// Switch between QuestCraft and Precision mode; returns the new one (true: QuestCraft).
pub fn toggle_xr_controller_mode() -> bool {
    !XR_CONTROLLER_MODE.fetch_xor(true, Ordering::Relaxed)
}

/// VR: the player's look from the head (Vivecraft-like): the body's yaw, which the stick
/// and the game turn, plus the head's; the head's pitch alone. Takes the player's yaw and
/// pitch as the game left them and returns the ones to use, or `None` outside VR.
pub fn xr_look(yaw: f32, _pitch: f32) -> Option<(f32, f32)> {
    let mut look = lock(&XR_LOOK);
    let [head_yaw, head_pitch] = look.head?;
    // The player looks (and walks) where the head does; QuestCraft mode aims from the hand
    // (`Game::aim`), not by turning the player.
    let turned = look.last.map_or(0.0, |last| (yaw - last + 180.0).rem_euclid(360.0) - 180.0);
    let body = look.body.get_or_insert(yaw - head_yaw);
    *body += turned;
    let yaw = *body + head_yaw;
    look.last = Some(yaw);
    Some((yaw, head_pitch.clamp(-90.0, 90.0)))
}

static XR_ROOM: LazyLock<Mutex<[f64; 2]>> = LazyLock::new(Mutex::default);

/// VR room-scale: the head's walk across the room since the last frame, in the world's
/// x and z (blocks), added up until the game takes it.
pub fn add_xr_room_move(dx: f64, dz: f64) {
    let mut room = lock(&XR_ROOM);
    room[0] += dx;
    room[1] += dz;
}

/// The room walk since the last call (see [`add_xr_room_move`]).
pub fn take_xr_room_move() -> [f64; 2] {
    std::mem::take(&mut *lock(&XR_ROOM))
}

static XR_HANDS: LazyLock<Mutex<[Option<[f32; 7]>; 2]>> = LazyLock::new(Mutex::default);

/// Each controller's aim this frame (left, right): position (metres, from the head's
/// centre) then orientation (x, y, z, w), in the headset's space.
pub fn set_xr_hands(hands: [Option<[f32; 7]>; 2]) {
    *lock(&XR_HANDS) = hands;
}

/// QuestCraft mode: where each controller is (left, right) as camera-relative world
/// matrices (the aim's space: -Z where it points), turned with the body; `None` outside
/// that mode or for a controller that doesn't track.
pub fn xr_hand_matrices() -> [Option<glam::Mat4>; 2] {
    if !xr_controller_mode() {
        return [None; 2];
    }
    let Some(body) = xr_body_yaw() else {
        return [None; 2];
    };
    let tracking_to_world = crate::camera::view_matrix(body, 0.0).inverse();
    lock(&XR_HANDS).map(|hand| {
        hand.map(|[x, y, z, qx, qy, qz, qw]| {
            tracking_to_world
                * glam::Mat4::from_rotation_translation(
                    glam::Quat::from_xyzw(qx, qy, qz, qw),
                    glam::Vec3::new(x, y, z),
                )
        })
    })
}

static XR_SWING: LazyLock<Mutex<Swing>> = LazyLock::new(Mutex::default);

/// Vivecraft's swing: the tool's tip (30 cm out of the right controller) and how fast it went
/// over the last third of a second; a smack is faster than 2.5 m/s.
#[derive(Default)]
struct Swing {
    tips: std::collections::VecDeque<(std::time::Instant, glam::Vec3)>,
    fast: bool,
    pending: bool,
    attack_until: Option<std::time::Instant>,
}

/// The right controller's tool tip this frame (the headset's space, metres).
pub fn add_xr_swing_tip(tip: Option<glam::Vec3>) {
    let mut s = lock(&XR_SWING);
    let now = std::time::Instant::now();
    let Some(tip) = tip else {
        s.tips.clear();
        return;
    };
    s.tips.push_back((now, tip));
    while s.tips.front().is_some_and(|(t, _)| now - *t > std::time::Duration::from_millis(330)) {
        s.tips.pop_front();
    }
    let path: f32 = s.tips.iter().zip(s.tips.iter().skip(1)).map(|(a, b)| a.1.distance(b.1)).sum();
    let span = s.tips.front().map_or(0.0, |(t, _)| (now - *t).as_secs_f32());
    let fast = span > 0.05 && path / span > 2.5;
    if fast && !s.fast {
        s.pending = true;
    }
    s.fast = fast;
}

/// A smack started since the last call.
pub fn take_xr_swing() -> bool {
    std::mem::take(&mut lock(&XR_SWING).pending)
}

/// The smack reached something: attack (the right trigger) for a moment.
pub fn xr_attack_for(duration: std::time::Duration) {
    lock(&XR_SWING).attack_until = Some(std::time::Instant::now() + duration);
}

static XR_CHAT: AtomicBool = AtomicBool::new(false);

/// Y held: open the chat (with the on-screen keyboard).
pub fn request_xr_chat() {
    XR_CHAT.store(true, Ordering::Relaxed);
}

/// The chat was asked for since the last call.
pub fn take_xr_chat() -> bool {
    XR_CHAT.swap(false, Ordering::Relaxed)
}

/// A VR headset is tracking this frame.
pub fn xr_active() -> bool {
    lock(&XR_LOOK).head.is_some()
}

/// The body's yaw in VR, which the eyes' views turn with (the head's turn on top).
pub fn xr_body_yaw() -> Option<f32> {
    lock(&XR_LOOK).body
}

/// The VR laser on the menu panel, as the game reads it once per frame.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct XrPointer {
    /// Where it points, 0..1 across and down the frame; `None` off the panel.
    pub at: Option<[f32; 2]>,
    /// The trigger was pulled (`Some(true)`) or let go (`Some(false)`) since the last read.
    pub click: Option<bool>,
    /// The same for the grip, the right mouse button.
    pub right_click: Option<bool>,
    /// The other hand's trigger is held: Shift.
    pub shift: bool,
    held: bool,
    right_held: bool,
}

/// The laser this frame: where it meets the panel and whether its trigger is held.
pub fn set_xr_pointer(pointer: Option<([f32; 2], bool, bool, bool)>) {
    let mut p = lock(&XR_POINTER);
    let held = pointer.is_some_and(|(_, held, _, _)| held);
    let right_held = pointer.is_some_and(|(_, _, right, _)| right);
    p.at = pointer.map(|(at, ..)| at);
    p.shift = pointer.is_some_and(|(.., shift)| shift);
    if held != p.held {
        p.held = held;
        p.click = Some(held);
    }
    if right_held != p.right_held {
        p.right_held = right_held;
        p.right_click = Some(right_held);
    }
}

/// VR: the laser's Shift (the other hand's trigger) is held over a menu.
pub fn xr_shift() -> bool {
    let p = lock(&XR_POINTER);
    p.shift && p.at.is_some()
}

/// The laser since the last call; its click is reported once.
pub fn take_xr_pointer() -> XrPointer {
    let mut p = lock(&XR_POINTER);
    let out = *p;
    p.click = None;
    p.right_click = None;
    out
}

/// The VR controllers as a pad (see [`set_xr_pad`]).
pub fn xr_pad() -> PadState {
    let mut pad = *lock(&XR_PAD);
    if lock(&XR_SWING).attack_until.is_some_and(|t| std::time::Instant::now() < t) {
        pad.triggers[1] = 1.0;
    }
    pad
}

/// The VR headset's controllers (OpenXR) as a pad, set once per frame by the renderer. Using
/// them makes the controller the input in charge, as a connected pad does.
pub fn set_xr_pad(state: PadState) {
    let used = state.buttons != 0
        || state.triggers.iter().any(|t| *t > 0.3)
        || state.left.iter().chain(&state.right).any(|v| v.abs() > 0.3);
    if used {
        note_input(InputMode::Controller);
    }
    *lock(&XR_PAD) = state;
}

/// A lock that a panic elsewhere never makes unusable: the state stays
/// consistent between calls, so input keeps working.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The input mode picked in the options.
pub fn input_mode() -> InputMode {
    lock(&SELECTION).mode()
}

/// The device in charge now (never `Auto`).
pub fn active_input() -> InputMode {
    lock(&SELECTION).active()
}

/// Pick an input mode. A change lets go of every held controller and keypad
/// input, so nothing stays pressed across the switch.
pub fn configure_input(mode: InputMode) {
    let changed = lock(&SELECTION).configure(mode);
    if changed {
        clear_gamepads();
        clear_keypad();
    }
}

/// A device of `kind` was used: in `Auto` it takes over. Returns whether it
/// may act (false when the player picked another mode). Leaving the
/// controller lets go of its held buttons.
pub fn note_input(kind: InputMode) -> bool {
    let (accepted, left_controller) = {
        let mut selection = lock(&SELECTION);
        let was = selection.active();
        let accepted = selection.note(kind);
        (
            accepted,
            accepted && was == InputMode::Controller && kind != InputMode::Controller,
        )
    };
    if left_controller {
        clear_gamepads();
    }
    accepted
}

/// A raw event of the controller with Android device id `id`: motion axes
/// and buttons by Android code. Returns whether the event was a controller's
/// (the caller then keeps it from other handlers); a meaningful one also
/// notes the controller as used. A removed device forgets every controller,
/// the platform then lists those still there ([`retain_gamepads`]).
pub fn gamepad_event(id: i32, event: &DeviceEvent) -> bool {
    let activity = {
        let mut devices = lock(&GAMEPADS);
        match *event {
            DeviceEvent::Motion { axis, value } => devices.axis(id, axis, value),
            DeviceEvent::Button { button, state } => {
                devices.key(id, button, state == ElementState::Pressed)
            }
            DeviceEvent::Removed => {
                devices.clear();
                false
            }
            _ => return false,
        }
    };
    if activity {
        note_input(InputMode::Controller);
    }
    true
}

/// Forget the controllers that are no longer connected.
pub fn retain_gamepads(ids: &[i32]) {
    lock(&GAMEPADS).retain(ids);
}

/// Let go of every controller's held input.
pub fn clear_gamepads() {
    lock(&GAMEPADS).clear();
}

/// The Android device id of the controller in charge (for its rumble), if a
/// controller is the active input.
pub fn active_gamepad_id() -> Option<i32> {
    if active_input() != InputMode::Controller {
        return None;
    }
    lock(&GAMEPADS).active_id()
}

/// The controller in charge as a pad, once per frame; nothing while another
/// device is the active input.
pub fn gamepad_state() -> PadState {
    if active_input() != InputMode::Controller {
        return PadState::default();
    }
    lock(&GAMEPADS).poll()
}

/// Use this keypad profile, on or off as it says.
pub fn configure_keypad_settings(settings: &Settings) {
    lock(&KEYPAD).configure(settings);
    KEYPAD_ENABLED.store(settings.enabled, Ordering::Relaxed);
}

/// Turn the keypad profile on or off, letting go of its held keys.
pub fn configure_keypad(enabled: bool) {
    KEYPAD_ENABLED.store(enabled, Ordering::Relaxed);
    clear_keypad();
}

pub fn keypad_enabled() -> bool {
    KEYPAD_ENABLED.load(Ordering::Relaxed)
}

/// A key event for the keypad profile. Returns true when the profile is on
/// and the key is one of its own (the caller keeps it from the game's
/// keyboard input).
pub fn keypad_key(key: KeyCode, down: bool) -> bool {
    keypad_enabled() && lock(&KEYPAD).key(key, down)
}

/// Let go of every key the keypad profile holds.
pub fn clear_keypad() {
    lock(&KEYPAD).clear();
}

/// The keypad profile's held actions as a pad, once per frame.
pub fn keypad_state() -> PadState {
    lock(&KEYPAD).poll()
}

/// The keypad profile and the controller in charge together, once per frame:
/// what the game's controller path reads on Android.
pub fn pad_state() -> PadState {
    let xr = *lock(&XR_PAD);
    keypad_state().merge(&gamepad_state()).merge(&xr)
}

#[cfg(test)]
mod tests;
