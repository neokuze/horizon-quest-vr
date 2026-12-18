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
    crate::xr_settings::get().questcraft && xr_active()
}

/// Switch between QuestCraft and Precision mode; returns the new one (true: QuestCraft).
pub fn toggle_xr_controller_mode() -> bool {
    let mut now = false;
    crate::xr_settings::update(|s| {
        s.questcraft = !s.questcraft;
        now = s.questcraft;
    });
    XR_MODE_NOTICE.store(true, Ordering::Relaxed);
    xr_vibrate(XrHand::Both, 0.5, 0.08);
    now
}

static XR_MODE_NOTICE: AtomicBool = AtomicBool::new(false);

/// The mode switched (holding ☰) since the last call: the game says which on the action bar.
pub fn take_xr_mode_notice() -> bool {
    XR_MODE_NOTICE.swap(false, Ordering::Relaxed)
}

/// Which controller vibrates: the main hand's (the game's Main Hand), the other, or both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XrHand {
    Main,
    Off,
    Both,
}

static XR_VIBRATIONS: Mutex<Vec<(XrHand, f32, f32)>> = Mutex::new(Vec::new());

/// Vibrate a controller at `amplitude` (0 to 1) for `seconds`, unless VR's vibration is off.
pub fn xr_vibrate(hand: XrHand, amplitude: f32, seconds: f32) {
    if crate::xr_settings::get().haptics {
        lock(&XR_VIBRATIONS).push((hand, amplitude, seconds));
    }
}

/// The vibrations asked for since the last call, as (controller: 0 left, 1 right, amplitude,
/// seconds).
pub fn take_xr_vibrations() -> Vec<(usize, f32, f32)> {
    let main = usize::from(!crate::xr_settings::main_hand_left());
    let mut out = Vec::new();
    for (hand, amplitude, seconds) in std::mem::take(&mut *lock(&XR_VIBRATIONS)) {
        match hand {
            XrHand::Main => out.push((main, amplitude, seconds)),
            XrHand::Off => out.push((1 - main, amplitude, seconds)),
            XrHand::Both => out.extend([(0, amplitude, seconds), (1, amplitude, seconds)]),
        }
    }
    out
}

static XR_FEEDBACK: Mutex<(Option<u32>, Option<f32>)> = Mutex::new((None, None));

/// Once a frame in VR: the mining's ticks on its block and the player's health. A tap in the
/// main hand every fourth tick of mining, and both hands buzz when the health drops.
pub fn xr_feel(mining_ticks: Option<u32>, health: Option<f32>) {
    if !xr_active() {
        return;
    }
    let mut last = lock(&XR_FEEDBACK);
    if let Some(ticks) = mining_ticks
        && last.0 != Some(ticks)
        && ticks % 4 == 1
    {
        xr_vibrate(XrHand::Main, 0.25, 0.02);
    }
    if let (Some(now), Some(before)) = (health, last.1)
        && now < before - 0.01
    {
        let strength = (0.4 + (before - now) / 10.0).min(1.0);
        xr_vibrate(XrHand::Both, strength, 0.12);
    }
    *last = (mining_ticks, health);
}

static XR_HEAD_ROTATION: Mutex<[f32; 4]> = Mutex::new([0.0, 0.0, 0.0, 1.0]);

/// Crouching with the body: the head's height against the height it stands at.
struct BodyCrouch {
    /// The standing head height (the tracking space's y): the highest lately, sinking slowly
    /// (5 cm a second standing, half a centimetre crouched) so a recentred or seated player
    /// is measured again.
    standing: Option<f32>,
    crouched: bool,
    at: Option<std::time::Instant>,
}

static XR_BODY_CROUCH: Mutex<BodyCrouch> = Mutex::new(BodyCrouch {
    standing: None,
    crouched: false,
    at: None,
});

/// The head 30 cm under its standing height crouches; back within 20 cm stands.
const CROUCH_DROP: f32 = 0.30;
const STAND_DROP: f32 = 0.20;

/// The headset's height in its space this frame (the eyes' y).
pub fn set_xr_head_height(y: f32) {
    let mut c = lock(&XR_BODY_CROUCH);
    let now = std::time::Instant::now();
    let dt = c.at.map_or(0.0, |t| now.duration_since(t).as_secs_f32().min(0.5));
    c.at = Some(now);
    let sink = if c.crouched { 0.005 } else { 0.05 };
    let standing = c.standing.map_or(y, |h| (h - sink * dt).max(y));
    c.standing = Some(standing);
    let drop = standing - y;
    c.crouched = if c.crouched {
        drop > STAND_DROP
    } else {
        drop > CROUCH_DROP
    };
}

/// The player crouches for real (QuestCraft mode, with the VR page's Crouch With Your Body).
pub fn xr_body_crouched() -> bool {
    xr_active()
        && xr_controller_mode()
        && crate::xr_settings::get().body_crouch
        && lock(&XR_BODY_CROUCH).crouched
}

/// The headset's orientation (x, y, z, w) in its space this frame.
pub fn set_xr_head_rotation(q: [f32; 4]) {
    *lock(&XR_HEAD_ROTATION) = q;
}

/// VR's pose for others to see (Vivecraft's network): the head and the main and off hands, each
/// as a position from the eyes and an orientation, in the world's axes (turned with the body);
/// `None` outside VR. The hands are `None` where a controller doesn't track.
pub fn xr_world_pose() -> Option<(glam::Quat, [Option<glam::Mat4>; 2])> {
    if !xr_active() {
        return None;
    }
    let body = xr_body_yaw()?;
    let turn = crate::camera::view_matrix(body, 0.0).inverse();
    let [x, y, z, w] = *lock(&XR_HEAD_ROTATION);
    let head = glam::Quat::from_mat4(&turn) * glam::Quat::from_xyzw(x, y, z, w);
    let hands = xr_hand_matrices_any(true);
    let main = usize::from(!crate::xr_settings::main_hand_left());
    Some((head.normalize(), [hands[main], hands[1 - main]]))
}

/// Snap turning: turn the body by `degrees` (positive to the right) at once.
pub fn xr_turn_body(degrees: f32) {
    if let Some(body) = lock(&XR_LOOK).body.as_mut() {
        *body += degrees;
    }
}

/// VR: the player's look from the head (Vivecraft-like): the body's yaw, which the stick
/// and the game turn, plus the head's; the head's pitch alone. Takes the player's yaw and
/// pitch as the game left them and returns the ones to use, or `None` outside VR.
pub fn xr_look(yaw: f32, _pitch: f32) -> Option<(f32, f32)> {
    let mut look = lock(&XR_LOOK);
    let [head_yaw, head_pitch] = look.head?;
    // The player looks (and walks) where the head does; QuestCraft mode aims from the hand
    // (`Game::aim`), not by turning the player.
    let turned = look
        .last
        .map_or(0.0, |last| (yaw - last + 180.0).rem_euclid(360.0) - 180.0);
    let body = look.body.get_or_insert(yaw - head_yaw);
    *body += turned;
    // A bow or crossbow aimed with the hand turns the player its way (`xr_aim_weapon`), a
    // moment past the shot too: the shot, whenever in the frame it comes, flies that way.
    let weapon = lock(&XR_WEAPON_AIM)
        .filter(|(_, until)| std::time::Instant::now() < *until)
        .map(|(dir, _)| dir);
    let (yaw, pitch) = match weapon {
        Some(dir) => (
            *body + dir.x.atan2(-dir.z).to_degrees(),
            -dir.y.clamp(-1.0, 1.0).asin().to_degrees(),
        ),
        None => (*body + head_yaw, head_pitch),
    };
    look.last = Some(yaw);
    Some((yaw, pitch.clamp(-90.0, 90.0)))
}

/// Where a bow or crossbow points (the tracking space, as the hands' positions), until when.
static XR_WEAPON_AIM: Mutex<Option<(glam::Vec3, std::time::Instant)>> = Mutex::new(None);

/// The game aims a bow or crossbow along `dir` this frame: the player turns that way (in
/// [`xr_look`]) until a quarter second after the last call.
pub fn xr_aim_weapon(dir: glam::Vec3) {
    let dir = dir.normalize_or_zero();
    if dir != glam::Vec3::ZERO {
        *lock(&XR_WEAPON_AIM) = Some((
            dir,
            std::time::Instant::now() + std::time::Duration::from_millis(250),
        ));
    }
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
    let test = xr_test();
    // A test with no tracked head (nobody wears the headset) stands in a head looking ahead
    // for as long as it lasts.
    static TEST_HEAD: AtomicBool = AtomicBool::new(false);
    {
        let mut look = lock(&XR_LOOK);
        if test.is_some() && look.head.is_none() {
            look.head = Some([0.0, 0.0]);
            TEST_HEAD.store(true, Ordering::Relaxed);
        } else if test.is_none() && TEST_HEAD.swap(false, Ordering::Relaxed) {
            look.head = None;
        }
    }
    let hands = test.map_or(hands, |t| t.hands);
    *lock(&XR_HANDS) = hands;
}

/// Testing over adb (`HorizonActivity`'s XR_TEST broadcast): controllers that stand in for
/// the real ones, where they are and how far their triggers are pulled, until when.
#[derive(Clone, Copy)]
struct XrTest {
    hands: [Option<[f32; 7]>; 2],
    triggers: [f32; 2],
    until: std::time::Instant,
}

static XR_TEST: Mutex<Option<XrTest>> = Mutex::new(None);

/// Stand-in controllers for `ms` milliseconds (left, right: position from the head's centre
/// then orientation x, y, z, w, as [`set_xr_hands`] takes them; triggers left, right).
pub fn set_xr_test(hands: [Option<[f32; 7]>; 2], triggers: [f32; 2], ms: u64) {
    *lock(&XR_TEST) = Some(XrTest {
        hands,
        triggers,
        until: std::time::Instant::now() + std::time::Duration::from_millis(ms),
    });
}

fn xr_test() -> Option<XrTest> {
    lock(&XR_TEST).filter(|t| std::time::Instant::now() < t.until)
}

/// QuestCraft mode: where each controller is (left, right) as camera-relative world
/// matrices (the aim's space: -Z where it points), turned with the body; `None` outside
/// that mode or for a controller that doesn't track.
pub fn xr_hand_matrices() -> [Option<glam::Mat4>; 2] {
    xr_hand_matrices_any(false)
}

/// The main hand's controller matrix (the game's Main Hand), as [`xr_hand_matrices`].
pub fn xr_main_hand_matrix() -> Option<glam::Mat4> {
    xr_hand_matrices()[usize::from(!crate::xr_settings::main_hand_left())]
}

/// As [`xr_hand_matrices`], in Precision mode too when `any_mode` (gestures read the hands
/// whichever hand aims).
pub fn xr_hand_matrices_any(any_mode: bool) -> [Option<glam::Mat4>; 2] {
    if !xr_active() {
        return [None; 2];
    }
    if !any_mode && !xr_controller_mode() {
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

static XR_SWING: LazyLock<Mutex<[Swing; 2]>> = LazyLock::new(Mutex::default);

/// Vivecraft's swing, per hand (left, right): the tool's tip (30 cm out of the controller) and
/// how fast it went over the last third of a second; a smack is faster than 2.5 m/s.
#[derive(Default)]
struct Swing {
    tips: std::collections::VecDeque<(std::time::Instant, glam::Vec3)>,
    fast: bool,
    pending: bool,
}

/// The hand (0 left, 1 right) whose smack reached something, and until when it attacks.
static XR_STRIKE_HAND: Mutex<Option<(usize, std::time::Instant)>> = Mutex::new(None);

/// A controller's tool tip this frame (the headset's space, metres); `None` when it doesn't
/// swing (not tracked, or not a hand that swings).
pub fn add_xr_swing_tip(hand: usize, tip: Option<glam::Vec3>) {
    let mut hands = lock(&XR_SWING);
    let s = &mut hands[hand];
    let now = std::time::Instant::now();
    let Some(tip) = tip else {
        s.tips.clear();
        s.fast = false;
        s.pending = false;
        return;
    };
    s.tips.push_back((now, tip));
    while s
        .tips
        .front()
        .is_some_and(|(t, _)| now - *t > std::time::Duration::from_millis(330))
    {
        s.tips.pop_front();
    }
    let path: f32 = s
        .tips
        .iter()
        .zip(s.tips.iter().skip(1))
        .map(|(a, b)| a.1.distance(b.1))
        .sum();
    let span = s
        .tips
        .front()
        .map_or(0.0, |(t, _)| (now - *t).as_secs_f32());
    let fast = span > 0.05 && path / span > 2.5;
    if fast && !s.fast {
        s.pending = true;
    }
    s.fast = fast;
}

/// The hand (0 left, 1 right) whose smack started since the last call, the main hand first.
pub fn take_xr_swing() -> Option<usize> {
    let main = usize::from(!crate::xr_settings::main_hand_left());
    let mut hands = lock(&XR_SWING);
    [main, 1 - main]
        .into_iter()
        .find(|&h| std::mem::take(&mut hands[h].pending))
}

/// The smack of `hand` reached something: attack (the right trigger) for a moment, aimed from
/// that hand ([`xr_strike_hand_matrix`]).
pub fn xr_attack_for(hand: usize, duration: std::time::Duration) {
    *lock(&XR_STRIKE_HAND) = Some((hand, std::time::Instant::now() + duration));
}

/// The hand a smack attacks with now, if one does.
fn xr_striking_hand() -> Option<usize> {
    lock(&XR_STRIKE_HAND)
        .filter(|(_, until)| std::time::Instant::now() < *until)
        .map(|(hand, _)| hand)
}

/// While the game checks what a smack of this hand reaches, the hand that aims.
static XR_PROBE_HAND: Mutex<Option<usize>> = Mutex::new(None);

/// Aim from `hand` (or back to the usual hand with `None`) while checking a smack's reach.
pub fn xr_probe_hand(hand: Option<usize>) {
    *lock(&XR_PROBE_HAND) = hand;
}

/// The hand that aims the attack: the one whose smack is being checked or is hitting (the off
/// hand too, when ambidextrous), else the main hand ([`xr_main_hand_matrix`]).
pub fn xr_strike_hand_matrix() -> Option<glam::Mat4> {
    match lock(&XR_PROBE_HAND).or_else(xr_striking_hand) {
        Some(hand) => xr_hand_matrices()[hand],
        None => xr_main_hand_matrix(),
    }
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
    if (p.held && !held) || (p.right_held && !right_held) {
        *lock(&XR_RELEASED) = Some(std::time::Instant::now());
    }
    if held != p.held {
        p.held = held;
        p.click = Some(held);
    }
    if right_held != p.right_held {
        p.right_held = right_held;
        p.right_click = Some(right_held);
    }
}

/// When the laser's trigger or grip was last let go.
static XR_RELEASED: Mutex<Option<std::time::Instant>> = Mutex::new(None);

/// Y is held down (it summons the keyboard; the glue reports it every frame).
static XR_Y: AtomicBool = AtomicBool::new(false);

/// Y down or up this frame, as the controller has it.
pub fn note_xr_y(held: bool) {
    if XR_Y.swap(held, Ordering::Relaxed) && !held {
        *lock(&XR_RELEASED) = Some(std::time::Instant::now());
    }
}

/// VR: the laser's trigger or grip is held on the menu panel, or Y is, or one was let go a
/// moment ago. Meta's keyboard takes a button's release as Done: shown under a held button it
/// would close at once (or press the key under the laser), so it waits for this to pass.
pub fn xr_trigger_held() -> bool {
    let p = lock(&XR_POINTER);
    p.held
        || p.right_held
        || XR_Y.load(Ordering::Relaxed)
        || lock(&XR_RELEASED).is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(350))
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
    let now = std::time::Instant::now();
    // A bow in the main hand: the other hand's trigger (use), pulled at the bow, nocks and
    // draws for as long as it stays pulled; pulled away from the bow it does nothing. The
    // main trigger doesn't attack with a bow (it would break the grass aimed at).
    // Without the realistic bow, either trigger draws while held and shoots on letting go.
    if XR_BOW.load(Ordering::Relaxed) && !crate::xr_settings::get().real_bow {
        pad.triggers[0] = pad.triggers[0].max(pad.triggers[1]);
        pad.triggers[1] = 0.0;
    } else if XR_BOW.load(Ordering::Relaxed) {
        if pad.triggers[0] <= 0.3 {
            XR_NOCKED.store(false, Ordering::Relaxed);
        } else if !XR_NOCKED.load(Ordering::Relaxed) && xr_hands_close(NOCK_REACH) {
            XR_NOCKED.store(true, Ordering::Relaxed);
        }
        if !XR_NOCKED.load(Ordering::Relaxed) {
            pad.triggers[0] = 0.0;
        }
        pad.triggers[1] = 0.0;
    }
    // A crossbow in the main hand is a gun: its own trigger loads (held) and shoots (use);
    // with it, the trigger doesn't attack. The other hand's trigger still works too.
    if XR_CROSSBOW.load(Ordering::Relaxed) {
        pad.triggers[0] = pad.triggers[0].max(pad.triggers[1]);
        pad.triggers[1] = 0.0;
    }
    if xr_striking_hand().is_some() {
        pad.triggers[1] = 1.0;
    }
    let gesture = lock(&XR_GESTURE_PRESS);
    if gesture.use_until.is_some_and(|t| now < t) {
        pad.triggers[0] = 1.0;
    }
    if gesture.inventory_until.is_some_and(|t| now < t) {
        pad.set(crate::gamepad::Button::North, true);
    }
    pad
}

/// The main hand holds a bow (QuestCraft mode): drawing it takes nocking.
static XR_BOW: AtomicBool = AtomicBool::new(false);
/// The other hand nocked an arrow and keeps its trigger pulled.
static XR_NOCKED: AtomicBool = AtomicBool::new(false);
/// How near the bow hand the string hand must be to nock, in metres (the controllers' middles:
/// a hand at the bow's grip is some 10 to 20 cm from it).
const NOCK_REACH: f32 = 0.35;

/// The main hand holds a crossbow (QuestCraft mode): its trigger loads and shoots.
static XR_CROSSBOW: AtomicBool = AtomicBool::new(false);

/// The game says, every frame, whether the main hand holds a crossbow in QuestCraft mode.
pub fn xr_crossbow_held(held: bool) {
    XR_CROSSBOW.store(held, Ordering::Relaxed);
}

/// The game says, every frame, whether the main hand holds a bow in QuestCraft mode.
pub fn xr_bow_held(held: bool) {
    XR_BOW.store(held, Ordering::Relaxed);
    if !held {
        XR_NOCKED.store(false, Ordering::Relaxed);
    }
}

/// Both hands track and are within `reach` metres of each other.
fn xr_hands_close(reach: f32) -> bool {
    match *lock(&XR_HANDS) {
        [Some([ax, ay, az, ..]), Some([bx, by, bz, ..])] => {
            glam::Vec3::new(ax, ay, az).distance(glam::Vec3::new(bx, by, bz)) < reach
        }
        _ => false,
    }
}

/// Where the main hand's controller points, in the headset's space (as the hands'
/// positions): a crossbow's aim.
pub fn xr_main_forward() -> Option<glam::Vec3> {
    let main = usize::from(!crate::xr_settings::main_hand_left());
    let [.., x, y, z, w] = lock(&XR_HANDS)[main]?;
    let forward = glam::Quat::from_xyzw(x, y, z, w) * glam::Vec3::NEG_Z;
    (forward.length_squared() > 1e-6).then_some(forward)
}

/// What the gestures press, until when.
#[derive(Default)]
struct GesturePress {
    use_until: Option<std::time::Instant>,
    inventory_until: Option<std::time::Instant>,
}

static XR_GESTURE_PRESS: Mutex<GesturePress> = Mutex::new(GesturePress {
    use_until: None,
    inventory_until: None,
});

/// A gesture holds use (the left trigger's role) a moment: food at the mouth.
pub fn xr_use_for(duration: std::time::Duration) {
    lock(&XR_GESTURE_PRESS).use_until = Some(std::time::Instant::now() + duration);
}

/// A gesture taps the inventory's button: the hand over the shoulder (the backpack).
pub fn xr_tap_inventory() {
    lock(&XR_GESTURE_PRESS).inventory_until =
        Some(std::time::Instant::now() + std::time::Duration::from_millis(120));
}

/// Where each hand (left, right) is around the head, in VR: at the mouth (in front of the
/// chin, within reach of eating) or over the shoulder behind the head (the backpack).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct XrGestures {
    pub mouth: [bool; 2],
    pub backpack: [bool; 2],
}

/// The hands' gestures this frame, or `None` outside VR.
pub fn xr_gestures() -> Option<XrGestures> {
    let yaw = lock(&XR_LOOK).head?[0].to_radians();
    // The head's forward and right on the floor (the tracking space, -Z ahead at start).
    let forward = glam::Vec3::new(yaw.sin(), 0.0, -yaw.cos());
    let right = glam::Vec3::new(yaw.cos(), 0.0, yaw.sin());
    let hands = *lock(&XR_HANDS);
    let mut out = XrGestures::default();
    for (i, hand) in hands.iter().enumerate() {
        let Some([x, y, z, ..]) = *hand else { continue };
        let at = glam::Vec3::new(x, y, z);
        let (ahead, aside) = (at.dot(forward), at.dot(right));
        out.mouth[i] =
            (-0.02..0.2).contains(&ahead) && (-0.25..-0.03).contains(&y) && aside.abs() < 0.12;
        // Over the shoulder: behind the head and above the shoulders (some 20 cm under the
        // eyes), not merely beside the ear.
        out.backpack[i] = ahead < -0.12 && (-0.15..0.35).contains(&y);
    }
    Some(out)
}

/// The two hands' positions (left, right) around the head's centre, the headset's space.
pub fn xr_hand_positions() -> [Option<glam::Vec3>; 2] {
    lock(&XR_HANDS).map(|h| h.map(|[x, y, z, ..]| glam::Vec3::new(x, y, z)))
}

/// Look along `dir` (the headset's space, as the hands' positions) turned with the body: the
/// player's yaw and pitch for it, which VR's look keeps (the stick doesn't see it as a turn).
pub fn xr_look_along(dir: glam::Vec3) -> Option<(f32, f32)> {
    let dir = dir.normalize_or_zero();
    if dir == glam::Vec3::ZERO {
        return None;
    }
    let mut look = lock(&XR_LOOK);
    let body = look.body?;
    let yaw = body + dir.x.atan2(-dir.z).to_degrees();
    let pitch = -dir.y.clamp(-1.0, 1.0).asin().to_degrees();
    look.last = Some(yaw);
    Some((yaw, pitch))
}

/// The VR headset's controllers (OpenXR) as a pad, set once per frame by the renderer. Using
/// them makes the controller the input in charge, as a connected pad does.
pub fn set_xr_pad(mut state: PadState) {
    if let Some(test) = xr_test() {
        // The glue swaps the triggers for a left main hand; a test gives them as the main
        // hand's last, the same as the glue hands them on.
        state.triggers = test.triggers;
    }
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
