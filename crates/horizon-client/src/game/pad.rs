//! Controllers through gilrs (Horizon's own; docs/controllers.md): the
//! active pad's state each loop iteration, its button edges dispatched as
//! the vanilla key mappings they are bound to, the left stick as an analog
//! move vector and the right stick turning the view. `horizon-ctl pad`
//! injects a virtual pad on top of the real one.
use super::event_loop::EventLoopCtl;
use super::{Game, Screen};
use horizon_client::actions::Action;
use horizon_client::held::Source;
use horizon_client::{
    Result,
    controller_notice::{Notice, NoticeId, Priority},
    controller_ui::Device,
    gamepad::{
        self, Button, Edges, GlyphOf, GlyphStyle, HealthWatch, MenuJob, PadState, Route, Rumble,
    },
    keymapping::SNEAK,
    pad_glyph::{Glyph, Glyphs},
};
use horizon_client_input::radial;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use winit::event::MouseButton;
use winit::keyboard::KeyCode;

pub(super) const HELP: &[&str] = &[
    "pad BUTTON down|up|tap         a virtual controller button (south east west north lb rb lt rt select start ls rs up down left right)",
    "pad stick left|right X Y       tilt a virtual stick (-1..1, up positive); 0 0 centres it",
    "pad trigger left|right VALUE   pull a virtual trigger (0..1)",
    "pad release                    centre and release the virtual controller (as an unplug: the radial menu cancels)",
    "pad focus true|false           the window gains or loses the focus, as a window focus event does",
    "pad status                     connected controllers, the active one and its state",
    "pad connection connected [FAMILY]|disconnected   as if a controller (PlayStation unless FAMILY) came or went at this game's own reader",
    "pad family xbox|playstation|nintendo|auto   the pad playing is that family's (its glyphs; a Nintendo one's letters)",
];

/// A pad family `pad` names; `auto` is a pad of no known maker.
fn style_named(name: &str) -> Result<GlyphStyle> {
    GlyphStyle::ALL
        .into_iter()
        .find(|style| style.name() == name)
        .ok_or_else(|| {
            format!("family must be xbox, playstation, nintendo or auto, not {name}").into()
        })
}

/// The controllers and the state the game last acted on.
#[derive(Default)]
pub(super) struct Pads {
    /// Splitscreen: this player's pad, read by `PadRouter` for every game, instead of the pads.
    pub(super) feed: Option<PadState>,
    /// The pad behind `feed`.
    feed_source: Option<PadId>,
    /// The real controllers and the DualSense's output.
    #[cfg(feature = "controllers")]
    devices: hardware::Devices,
    /// The virtual pad of `horizon-ctl pad`.
    pub(super) injected: PadState,
    /// The virtual pad was in use at the last poll.
    virtual_input: bool,
    /// Buttons a `pad ... tap` releases at the next poll.
    pub(super) taps: Vec<Button>,
    pub(super) edges: Edges,
    activity: gamepad::Activity,
    context: Option<Context>,
    blocked_sticks: [bool; 2],
    /// Releases use the action that received the press, even after a rebind.
    actions: [Vec<&'static str>; 16],
    /// The game tick each button went down in, and releases held back until
    /// a tick has passed: vanilla samples keys once per tick, so a click
    /// shorter than that (a quick stick click for sprint) would be lost.
    pressed_at: [Option<u64>; 16],
    late_releases: Vec<Button>,
    /// The merged state of the last poll.
    pub(super) state: PadState,
    /// The hardware's buttons at the last poll, for `input-log`'s `pad`
    /// events: the merged state hides which source moved.
    last_hardware: PadState,
    /// The pad drove the game last (the mouse and keyboard hand control back).
    pub(super) in_use: bool,
    /// A key or mouse button was pressed in play since the pad was last touched: the keyboard and
    /// mouse have it, though only moving the mouse takes the pad out of use.
    pub(super) keyboard_took_over: bool,
    pub(super) style: GlyphStyle,
    /// The controller driving this player, or else the first one its own reader sees.
    pub(super) device: Option<Device>,
    /// Controllers that came and went at this game's own reader since the last poll.
    connections: Vec<Connection>,
    /// The cursor the pad drives in menus.
    pub(super) menu: super::pad_menu::MenuCursor,
    /// The radial menu while its opener is held, and the page it stays on.
    pub(super) radial: radial::RadialMenu,
    /// What the radial menu ran, for `pad status`.
    radial_runs: RadialRuns,
    /// The moments the radial menu's overlay moves from (`radial_overlay::Look`).
    pub(super) radial_look: horizon_client_render::radial_overlay::Look,
    /// The player's skin for the overlay's Emote face, read as it opens.
    radial_face: Option<String>,
    /// The D-pad's quiet after the menu closed on a D-pad opener.
    radial_settle: radial::DpadSettle,
    /// The narrator said the page shown, and the slot selected.
    radial_page_said: bool,
    radial_said: radial::Settle<(usize, usize)>,
    /// A page turn's second tick, when the pages went round an end.
    radial_rumble_due: Option<(Instant, Rumble)>,
    /// The furthest each stick leant (left, right) between the last two polls, from the pad's
    /// own events: a flick out and back between two frames still reaches the radial menu.
    peaks: [[f32; 2]; 2],
    /// With Either selecting: the stick that last leant past its select tilt (0 left, 1 right),
    /// and whether each was past it at the last poll.
    radial_either: Option<usize>,
    radial_over: [bool; 2],
    /// While the radial menu is open with Either: each stick has been at rest since the open, so
    /// it may take over. A thumb still on the walking stick can't commit for the other.
    radial_rested: [bool; 2],
    /// The last vibration asked for, for `pad status`.
    last_rumble: Option<(&'static str, gamepad::Pulse)>,
    /// The drop button, while it is held in play.
    held_drop: Option<gamepad::HeldDrop>,
    /// The drop about to happen is the pad's stack form: it has no Control for `drop_whole_stack`.
    /// On a server the drop waits for the tick.
    pub(super) drop_stack: bool,
    /// The player's health between polls (a drop is damage taken).
    health: HealthWatch,
    /// The gameplay guide's facts and the tick they were read in.
    guide_facts: Option<(u64, horizon_client::gameplay_guide::Facts)>,
    /// The guide's rows as last drawn.
    pub(super) guide_shown: Vec<guide::Shown>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Context {
    screen: u64,
    focus_navigation: bool,
    focused: bool,
    osk: bool,
    dialog: bool,
    enabled: bool,
}

mod capture;
mod guide;
#[cfg(feature = "controllers")]
mod hardware;
#[cfg(test)]
mod parity_tests;
mod radial_play;
pub(super) use hardware::{PadId, PadRouter};

/// How many of the radial menu's last actions `pad status` lists.
const RADIAL_RUNS_KEPT: usize = 16;

/// What the radial menu ran: how many actions in all, and the last few, last one last.
#[derive(Default)]
struct RadialRuns {
    count: u64,
    last: std::collections::VecDeque<&'static str>,
}
impl RadialRuns {
    fn push(&mut self, action: &'static str) {
        self.count += 1;
        if self.last.len() == RADIAL_RUNS_KEPT {
            self.last.pop_front();
        }
        self.last.push_back(action);
    }
}

/// The volume of a UI button's click (`AbstractButton.playDownSound`).
const UI_CLICK_VOLUME: f32 = 0.25;

/// How long the death screen's confirm ignores cancelling (`ConfirmScreen`).
const DEATH_CONFIRM_WAIT: Duration = Duration::from_secs(1);

/// A controller coming or going, for this player's notice (`pad_connection_notice`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Connection {
    /// A controller of this glyph family connected.
    Connected(GlyphStyle),
    /// One disconnected; `active`: it was driving this player.
    Disconnected { active: bool },
}

/// What a controller did since the last frame.
#[cfg_attr(not(feature = "controllers"), allow(dead_code))]
pub(in crate::game) enum PadEvent {
    Press(PadId, Button),
    /// Disconnected (out of battery, unplugged, out of range).
    Gone(PadId),
    /// Connected again under the same id (Windows keeps it; macOS gives a new one). On Linux
    /// gilrs gives a new device the slot of a disconnected one of the same model, so there this
    /// can be another controller of that model.
    Back(PadId),
}

/// A build without the `controllers` feature (the server build, which must not need libudev): no
/// hardware pads, only `horizon-ctl pad`'s virtual one.
#[cfg(not(feature = "controllers"))]
mod hardware {
    use super::{super::Game, Pads};
    use horizon_client::gamepad::{PadState, Pulse, Rumble};
    use serde_json::{Value, json};

    impl Pads {
        /// On Android, the controllers the activity's input events report (`android_input`).
        pub(super) fn read(&mut self) -> PadState {
            #[cfg(target_os = "android")]
            return crate::game::android_input::pad_state();
            #[cfg(not(target_os = "android"))]
            PadState::default()
        }
        pub(in crate::game) fn release_hardware(&mut self) {}
    }

    pub(in crate::game) type PadId = usize;
    #[derive(Default)]
    pub(in crate::game) struct PadRouter {}
    impl PadRouter {
        pub(in crate::game) fn adopt(&mut self, _: &mut Pads) {}
        pub(in crate::game) fn hand_back(&mut self, _: &mut Pads) {}
        pub(in crate::game) fn events(&mut self) -> Vec<super::PadEvent> {
            Vec::new()
        }
        pub(in crate::game) fn device(
            &self,
            _: PadId,
        ) -> Option<horizon_client::controller_ui::Device> {
            None
        }
        pub(in crate::game) fn lend_output(&mut self, _: &mut Pads, _: PadId) {}
        pub(in crate::game) fn reclaim_output(&mut self, _: &mut Pads) {}
        pub(in crate::game) fn play_rumbles(&mut self, _: &mut Pads, _: Option<PadId>) {}
        pub(in crate::game) fn report_status(&self, _: &mut Pads, _: Option<PadId>) {}
        pub(in crate::game) fn connected(&self, _: PadId) -> bool {
            false
        }
        pub(in crate::game) fn uuid(&self, _: PadId) -> [u8; 16] {
            [0; 16]
        }
        pub(in crate::game) fn state(&self, _: PadId) -> PadState {
            PadState::default()
        }
        pub(in crate::game) fn peaks(&self, _: PadId) -> [[f32; 2]; 2] {
            [[0.0; 2]; 2]
        }
        pub(in crate::game) fn name(&self, _: PadId) -> String {
            String::new()
        }
        pub(in crate::game) fn style(&self, _: PadId) -> horizon_client::gamepad::GlyphStyle {
            horizon_client::gamepad::GlyphStyle::Auto
        }
    }

    impl Game<'_> {
        pub(super) fn pad_output_off(&mut self) {}
        pub(super) fn pad_output_frame(&mut self) {}
        pub(in crate::game) fn pad_close_output(&mut self) {}
        pub(super) fn pad_vibrate(&mut self, _: Rumble, _: Pulse) {}
        pub(super) fn pad_devices_status(&self) -> Value {
            json!({ "backend": false, "controllers": [] })
        }
    }
}

impl Pads {
    /// The digital buttons the person's pad changed since the last poll.
    pub(super) fn hardware_edges(&mut self, hardware: PadState) -> Vec<(Button, bool)> {
        let edges = Button::ALL
            .into_iter()
            .filter_map(|button| {
                let was = self.last_hardware.held(button);
                let now = hardware.held(button);
                (was != now).then_some((button, now))
            })
            .collect();
        self.last_hardware = hardware;
        edges
    }

    /// A replay's pad button, in place of `pad`'s line.
    pub(super) fn inject_button(&mut self, button: Button, down: bool) {
        self.injected.set(button, down);
    }
    /// Splitscreen: this player's pad state, from `source`. Another pad, or
    /// none: the old one's A going away isn't a release.
    /// `peaks`: the furthest its sticks leant since the last feed (`Pads::peaks`).
    pub(super) fn feed_from(
        &mut self,
        source: Option<PadId>,
        state: PadState,
        peaks: [[f32; 2]; 2],
    ) {
        self.peaks = peaks;
        if self.feed_source != source {
            self.feed_source = source;
            self.menu.armed = None;
            self.radial.cancel();
            self.menu.stop_craft();
        }
        self.feed = Some(state);
    }
    /// The device the controller settings name: a real one, else `horizon-ctl`'s virtual pad.
    pub(super) fn device_or_virtual(&self) -> Option<Device> {
        self.device.clone().or_else(|| {
            self.in_use.then(|| Device {
                name: "Virtual controller".to_owned(),
                vendor: None,
                product: None,
            })
        })
    }
    /// A replay ended: let go of everything it held.
    pub(super) fn clear_injected(&mut self) {
        self.menu.armed = None;
        self.radial.cancel();
        self.menu.stop_craft();
        self.injected = PadState::default();
    }

    /// Whether a held button's press went to `action`, including releases delayed until the next
    /// simulation tick. What the press reached, not what the button is bound to now: a press the
    /// radial menu swallowed holds nothing, while a sneak held since before the menu opened is
    /// still held through it.
    pub(super) fn holds_action(&self, action: &str) -> bool {
        Button::ALL.into_iter().any(|button| {
            self.actions[button as usize].contains(&action)
                && (self.edges.is_held(button) || self.late_releases.contains(&button))
        })
    }

    /// A new player entity took over (spawn, respawn, a server joined, a
    /// dimension change): its health is not compared with the old one's.
    /// The radial menu closes with it, in `Game::pad_player_replaced`.
    pub(super) fn player_replaced(&mut self) {
        self.health.forget();
    }

    /// The active pad is a Nintendo one going by its letters.
    fn by_letter(&self, settings: &gamepad::PadSettings) -> bool {
        settings.by_letter(self.style)
    }
}

impl Game<'_> {
    /// The glyph for what a button does, in this player's glyphs (`ui.options.pad_glyphs`, a
    /// Nintendo pad's letters included): the way gameplay asks for one. None while an action is
    /// unbound.
    pub(super) fn glyph(&self, of: impl Into<GlyphOf>) -> Option<Glyph> {
        Glyph::of(
            of.into(),
            &self.settings.controller,
            self.ui.options.pad_glyphs,
        )
    }

    /// A menu job's glyph in this player's glyphs.
    pub(super) fn menu_glyph(&self, job: MenuJob) -> Glyph {
        Glyph::menu(job, self.ui.options.pad_glyphs)
    }

    fn pad_context(&self) -> Context {
        Context {
            screen: self.key_screen(),
            focus_navigation: self.pad_navigation_mode(),
            focused: self.focused,
            osk: self.pad_keyboard_captures(),
            dialog: self.dialog_open() || self.code_of_conduct.is_some(),
            enabled: self.settings.controller.enabled,
        }
    }

    /// Once per loop iteration: read the pads and act on button changes.
    pub(super) fn poll_pads(&mut self, event_loop: &dyn EventLoopCtl) {
        #[cfg(target_os = "android")]
        self.xr_pointer_frame(event_loop);
        // VR: the player looks where the head does; the stick turns the body.
        #[cfg(target_os = "android")]
        if let Some((yaw, pitch)) =
            horizon_client_render::android_runtime::xr_look(self.yaw, self.pitch)
        {
            self.yaw = yaw;
            self.pitch = pitch;
        }
        // VR: the main hand follows the game's (the VR page flips it), the mode's switch shows on
        // the action bar, and the controllers buzz with mining and damage.
        #[cfg(target_os = "android")]
        {
            use horizon_client_render::{android_runtime as xr, xr_settings};
            if xr_settings::take_main_hand_flip() {
                self.settings.main_hand_left = !self.settings.main_hand_left;
                self.settings.save(&Self::options_path());
                self.apply_settings();
            }
            xr_settings::set_main_hand_left(self.settings.main_hand_left);
            if xr::take_xr_mode_notice() {
                let key = if xr_settings::get().questcraft {
                    "horizon.vr.mode.questcraft.now"
                } else {
                    "horizon.vr.mode.precision.now"
                };
                self.titles
                    .set_overlay(horizon_client::text::Text::translate(key, &[]), false);
            }
            xr::xr_feel(
                self.mining.as_ref().map(|m| m.ticks),
                self.player.as_ref().map(|p| p.health.health()),
            );
            self.xr_gestures();
        }
        // VR: Y held opens the chat, its keyboard with it (`pad_open_keyboard`); over a menu it
        // brings the keyboard up for the text field in focus, as a tap on it does.
        #[cfg(target_os = "android")]
        if horizon_client_render::android_runtime::take_xr_chat() {
            if self.pad_in_menu() {
                self.touch_ime_summon();
            } else {
                self.open_chat("", false);
            }
        }
        // VR swing (Vivecraft): a smack that reaches a block or a creature within arm's
        // length of the hand hits it, as the trigger held for a moment.
        #[cfg(target_os = "android")]
        if let Some(hand) = horizon_client_render::android_runtime::take_xr_swing()
            && !self.pad_in_menu()
        {
            use horizon_client_render::android_runtime as xr;
            // What this hand's smack reaches, aimed from it (the other hand too, when
            // ambidextrous); the item is still the main hand's, as the server knows it.
            xr::xr_probe_hand(Some(hand));
            let main = usize::from(!horizon_client_render::xr_settings::main_hand_left());
            let buzz = if hand == main {
                xr::XrHand::Main
            } else {
                xr::XrHand::Off
            };
            // Vivecraft's reaches from the hand, by what it holds: the weapon's length for
            // blocks (its tip must get there), and for creatures the entity reach less the
            // arm (2.5 blocks with a sword, 62% of it with a tool, 16% with anything else).
            let held = self.held().map(|s| s.item.to_string());
            let (weapon, creature) = match held.as_deref() {
                Some(id)
                    if id.ends_with("_sword")
                        || id.ends_with("_spear")
                        || id == "minecraft:trident"
                        || id == "minecraft:mace" =>
                {
                    (0.6, 2.5)
                }
                Some(id)
                    if ["_pickaxe", "_axe", "_shovel", "_hoe"]
                        .iter()
                        .any(|t| id.ends_with(t))
                        || id == "minecraft:shears" =>
                {
                    (0.35, 1.55)
                }
                Some(_) => (0.1, 0.4),
                None => (0.0, 0.3),
            };
            // A little past the tip: the controller sits inside the hand.
            let block_reach: f64 = weapon + 0.15;
            // From this hand's own ray (`pick` keeps the tick's hit, the main hand's).
            let block = self
                .aim()
                .is_some_and(|(origin, dir)| self.clip_ray(origin, dir, block_reach).is_some());
            // A creature the blade passes near (Vivecraft's weapon sweeps, it doesn't point):
            // the nearest whose box, widened by the swing's slack, the line from the hand out
            // to the reach goes through; the hit then goes to it (`xr_strike_target`).
            let swept = self.xr_swept_creature(creature);
            if let Some(center) = swept {
                *XR_STRIKE
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some((center, Instant::now() + Duration::from_millis(350)));
            }
            let creature = swept.is_some()
                || self
                    .pick_entity_hit_at()
                    .is_some_and(|(distance, id)| id.is_some() && distance <= creature);
            let reached = block || creature;
            xr::xr_probe_hand(None);
            if creature {
                xr::xr_vibrate(buzz, 0.9, 0.08);
            } else if block {
                xr::xr_vibrate(buzz, 0.45, 0.04);
            }
            if reached {
                xr::xr_attack_for(hand, std::time::Duration::from_millis(300));
            }
        }
        // VR room-scale: the head's walk across the room moves the player.
        #[cfg(target_os = "android")]
        {
            // A centimetre at a time (the head's tremble is no step); held back while the
            // player is in the air, and dropped while running (the stick moves then).
            use horizon_client_render::android_runtime::{add_xr_room_move, take_xr_room_move};
            let [dx, dz] = take_xr_room_move();
            if dx.hypot(dz) < 0.01 || !self.vr_room_move(dx, dz) {
                let running = self.player.as_ref().is_some_and(|p| p.sprinting);
                if !running {
                    add_xr_room_move(dx, dz);
                }
            }
        }
        // VR's own body in first person: no head (the eyes are in it), no arms (the hand's).
        #[cfg(target_os = "android")]
        {
            let hidden = if self.vr_body() && self.camera_type.first_person() {
                3
            } else {
                0
            };
            if let Some(m) = self.player_model.as_mut() {
                m.extra.vr_hidden = hidden;
            }
        }
        self.pad.virtual_input = self.pad.injected != PadState::default();
        let context = self.pad_context();
        if let Some(old) = self.pad.context.filter(|old| *old != context) {
            if old.screen != context.screen {
                self.pad_remember_focus(old.screen);
            }
            self.pad_cancel_inputs(event_loop);
        }
        self.pad.context = Some(context);
        // Controllers off: the touch controls still drive the virtual pad, and
        // its buttons go through the same edge handling as a real pad's.
        let touch_only = !self.settings.controller.enabled;
        if touch_only {
            self.pad_output_off();
            if self.pad.injected == PadState::default() && self.pad.taps.is_empty() {
                self.pad_cancel_inputs(event_loop);
                // The radial menu closed with the pad: its overlay fades out, as for a cancel.
                self.pad
                    .radial_look
                    .observe(None, std::time::Instant::now());
                self.pad.state = PadState::default();
                self.pad.in_use = false;
                // The keyboard's menu focus follows its widget all the same.
                self.pad_menu_frame(event_loop);
                return;
            }
        }
        let hardware = match self.pad.feed {
            // Touch only: the touch controls' virtual pad, no hardware read.
            _ if touch_only => PadState::default(),
            // A scripted run leaves the person's pad at rest and unread, as the window drops
            // their keys and mouse: a read makes a newly touched pad the active one, which lets
            // go of the run's A held in a menu. A held button lets go as the run starts and is
            // held again after it.
            _ if self.scripted_run() => PadState::default(),
            Some(state) => state,
            None => self.pad.read(),
        };
        // A Nintendo pad going by its letters is read that way: its own, or the one
        // splitscreen's router feeds this player.
        let hardware = if self.pad.by_letter(&self.settings.controller) {
            hardware.by_letter()
        } else {
            hardware
        };
        // A person's pad, for `input-log` and the repro recording; the virtual
        // pad is an agent's `pad` line and is recorded as that.
        let hardware_edges = self.pad.hardware_edges(hardware);
        for (button, down) in hardware_edges {
            self.note_input(
                super::input_trace::InputOrigin::User,
                super::input_trace::TraceKind::Pad {
                    button: button.name().to_owned(),
                    action: if down { "down" } else { "up" }.to_owned(),
                },
            );
        }
        for change in std::mem::take(&mut self.pad.connections) {
            self.pad_connection_notice(change);
        }
        self.ui.options.pad_glyphs = Glyphs::of(&self.settings.controller, self.pad.style);
        self.ui.options.pad_driving = self.pad.in_use && self.pad_focus_mode();
        let mut state = hardware.merge(&self.pad.injected);
        let activity = self.pad.activity.observe(&state, &self.settings.controller);
        for (i, (stick, deadzone)) in [
            (&mut state.left, self.settings.controller.move_deadzone),
            (&mut state.right, self.settings.controller.look_deadzone),
        ]
        .into_iter()
        .enumerate()
        {
            if gamepad::radial(*stick, deadzone) == [0.0; 2] {
                self.pad.blocked_sticks[i] = false;
            }
            if self.pad.blocked_sticks[i] || !self.pad_focused() {
                *stick = [0.0; 2];
                self.pad.peaks[i] = [0.0; 2];
            }
        }
        for button in std::mem::take(&mut self.pad.taps) {
            self.pad.injected.set(button, false);
        }
        let threshold = self.settings.controller.trigger_threshold;
        let edges = self.pad.edges.update(&state, threshold);
        // On Android the touch controls drive the virtual pad: only the hardware one counts.
        let hardware_active = hardware.active(&self.settings.controller);
        if activity && self.pad_focused() {
            self.last_input = Instant::now();
            // Touch is not a controller: no pad cursor, glyphs or pad keyboard for it.
            if !touch_only && (hardware_active || !cfg!(target_os = "android")) {
                self.pad.in_use = true;
                self.pad.keyboard_took_over = false;
            }
        }
        if hardware_active && cfg!(target_os = "android") {
            self.touch.hardware = true;
        }
        self.pad.state = state;
        self.pad_radial_frame();
        self.pad_drop_frame();
        if !touch_only {
            self.pad_output_frame();
        }
        // Damage from any source, here or on a server; nothing counts on
        // the title screen.
        let health = self
            .player
            .as_ref()
            .filter(|_| self.title.is_none())
            .map(|p| p.health.health());
        if let Some(damage) = self.pad.health.observe(health) {
            self.pad_rumble(Rumble::Hurt(damage));
        }
        let ticking = self.title.is_none() && self.screen == Screen::Playing && !self.pause;
        let mut due = Vec::new();
        for button in std::mem::take(&mut self.pad.late_releases) {
            if !ticking || self.pad.pressed_at[button as usize] != Some(self.ticks) {
                due.push(button);
            } else {
                self.pad.late_releases.push(button);
            }
        }
        // The steps, in order: a press in the same poll as the opener's release, held back or
        // not, gets there first, so B still cancels.
        for step in radial_play::poll_order(due, edges, self.pad_radial_captures()) {
            let (button, down) = match step {
                radial_play::PollStep::Late(button) => {
                    self.pad_button_logged(event_loop, button, false);
                    continue;
                }
                radial_play::PollStep::Edge(button, down) => (button, down),
            };
            self.pad_edge(event_loop, button, down);
            let context = self.pad_context();
            if let Some(old) = self.pad.context.filter(|old| *old != context) {
                if old.screen != context.screen {
                    self.pad_remember_focus(old.screen);
                }
                self.pad_cancel_inputs(event_loop);
                self.pad.context = Some(context);
                break;
            }
        }
        self.pad_menu_frame(event_loop);
    }

    fn pad_edge(&mut self, event_loop: &dyn EventLoopCtl, button: Button, down: bool) {
        let ticking = self.title.is_none() && self.screen == Screen::Playing && !self.pause;
        if down {
            // Pressed again before its held-back release went out.
            if let Some(i) = self.pad.late_releases.iter().position(|b| *b == button) {
                self.pad.late_releases.remove(i);
                self.pad_button_logged(event_loop, button, false);
            }
            self.pad.pressed_at[button as usize] = Some(self.ticks);
        } else if ticking && self.pad.pressed_at[button as usize] == Some(self.ticks) {
            self.pad.late_releases.push(button);
            return;
        }
        self.pad_button_logged(event_loop, button, down);
    }

    /// End held actions and captures before another context receives input.
    fn pad_cancel_inputs(&mut self, event_loop: &dyn EventLoopCtl) {
        // Before the releases below: a cancelled press must not click, a cancelled trigger
        // change the recipe book's category as it comes up, nor a cancelled radial menu
        // commit when its opener comes up.
        self.pad.menu.armed = None;
        self.pad.menu.trigger = None;
        self.pad.radial.cancel();
        self.direct_craft_stop();
        let held_sticks = [
            gamepad::radial(self.pad.state.left, self.settings.controller.move_deadzone)
                != [0.0; 2],
            gamepad::radial(self.pad.state.right, self.settings.controller.look_deadzone)
                != [0.0; 2],
        ];
        for (blocked, held) in self.pad.blocked_sticks.iter_mut().zip(held_sticks) {
            *blocked |= held;
        }
        self.pad.state.left = [0.0; 2];
        self.pad.state.right = [0.0; 2];
        self.pad.late_releases.clear();
        for (button, down) in self.pad.edges.cancel() {
            self.pad_button_logged(event_loop, button, down);
        }
        // A short tap may already be up in Edges but still await its simulation tick.
        for button in Button::ALL {
            for action in std::mem::take(&mut self.pad.actions[button as usize]) {
                if let Err(e) = self.pad_action(action, false) {
                    log::warn!("Horizon: releasing controller action {action}: {e}");
                }
            }
        }
        self.pad_cancel_menu(event_loop);
    }

    pub(super) fn pad_yield_input(&mut self, event_loop: &dyn EventLoopCtl) {
        if self.pad.in_use {
            self.pad.in_use = false;
            self.pad_cancel_inputs(event_loop);
        }
    }

    fn pad_button_logged(&mut self, event_loop: &dyn EventLoopCtl, button: Button, down: bool) {
        if let Err(e) = self.pad_button(event_loop, button, down) {
            log::warn!("Horizon: controller {}: {e}", button.name());
        }
    }

    /// Input from the pad counts while the window has focus, or always for
    /// the virtual pad (a script can't focus the window).
    fn pad_focused(&self) -> bool {
        self.pad_has_window() || self.pad.virtual_input
    }

    /// The window has focus, or the player lets the pad play without it (Play in Background).
    pub(super) fn pad_has_window(&self) -> bool {
        self.focused || self.settings.controller.play_in_background
    }

    /// Losing focus doesn't pause a game the pad is playing in the background.
    pub(super) fn pad_keeps_playing_unfocused(&self) -> bool {
        self.settings.controller.enabled
            && self.settings.controller.play_in_background
            && self.pad.in_use
    }

    fn pad_button(
        &mut self,
        event_loop: &dyn EventLoopCtl,
        button: Button,
        down: bool,
    ) -> Result<()> {
        if down && !self.pad_focused() {
            return Ok(());
        }
        if !down {
            self.pad_radial_button_up(button);
        }
        // While the radial menu is open its presses are its own, but for the triggers'.
        if down && self.pad_radial_captures() && self.pad_radial_button(button)? {
            return Ok(());
        }
        let playing = !self.pad_in_menu();
        // A thumb rolling off a D-pad opener: its press, and so its release, reach nothing.
        if down && playing && self.pad_radial_settling(button) {
            self.pad.actions[button as usize].clear();
            return Ok(());
        }
        if down && playing && !self.captured && self.focused {
            // Like a click into the window: take the pointer.
            self.capture(true);
        }
        if !playing {
            self.pad_menu_button(event_loop, button, down)?;
            if down {
                return Ok(());
            }
        } else if button == Button::Start {
            return if down { self.pad_back() } else { Ok(()) };
        }
        // Releases always reach the mappings, so nothing stays held when a
        // screen opened in between.
        let actions = if down {
            let mut actions = self.settings.controller.actions_of(button);
            // An opener sharing its button (marked in the binds list) has it to
            // itself wherever it can open, and gives it up elsewhere.
            if actions.contains(&gamepad::RADIAL) {
                if self.pad_radial_can_open() {
                    actions = vec![gamepad::RADIAL];
                } else {
                    actions.retain(|action| *action != gamepad::RADIAL);
                }
            }
            self.pad.actions[button as usize] = actions.clone();
            actions
        } else {
            std::mem::take(&mut self.pad.actions[button as usize])
        };
        for action in actions {
            self.pad_action(action, down)?;
        }
        Ok(())
    }

    /// A bound action: a vanilla mapping acts as its default key or mouse
    /// button, like a rebound keyboard key.
    fn pad_action(&mut self, action: &str, down: bool) -> Result<()> {
        let Some(route) = gamepad::route(action) else {
            log::warn!("Horizon: controller action {action} has no handler");
            return Ok(());
        };
        match route {
            Route::Radial => {
                if down {
                    self.pad_radial_open();
                    Ok(())
                } else {
                    self.pad_radial_release()
                }
            }
            Route::HotbarStep { next } => {
                if down {
                    self.hotbar_step(next);
                }
                Ok(())
            }
            Route::Sneak
                if self.settings.controller.toggle_sneak && !self.settings.toggle_crouch =>
            {
                // A stick click flips sneaking instead of holding it, as
                // vanilla's toggle crouch does: a screen opening releases it
                // and closing restores it (ToggleKeyMapping).
                if !down {
                    return Ok(());
                }
                let screen_open = self.screen != Screen::Playing || self.title.is_some();
                let was = self.keys.held(Action::Sneak);
                self.toggles.pad_toggle(SNEAK, screen_open);
                self.sync_toggle(SNEAK);
                if !was && self.keys.held(Action::Sneak) {
                    // The pad's latch: a keyboard handoff leaves it.
                    self.keys.press(KeyCode::ShiftLeft, Source::Pad);
                    self.keys.release(&KeyCode::ShiftLeft, Source::Keyboard);
                }
                self.key_pressed(KeyCode::ShiftLeft, KeyCode::ShiftLeft)
            }
            Route::Sneak => self.mapped_key(
                KeyCode::ShiftLeft,
                down,
                false,
                KeyCode::ShiftLeft,
                Source::Pad,
            ),
            Route::Screenshot => {
                if down {
                    self.screenshot_action();
                }
                Ok(())
            }
            Route::SmoothCamera => {
                if down {
                    self.smooth_camera_action();
                }
                Ok(())
            }
            Route::Fullscreen => {
                if down {
                    self.toggle_fullscreen();
                }
                Ok(())
            }
            // KeyboardHandler: F3 alone, let go, shows or hides the debug screen.
            Route::DebugOverlay => {
                if down {
                    self.debug = !self.debug;
                }
                Ok(())
            }
            Route::Held => Ok(()),
            Route::Mouse(button) => {
                let playing = self.title.is_none() && self.screen == Screen::Playing;
                // What the window path tells mods and the click counters. Pick block isn't one
                // they count.
                if playing
                    && matches!(button, MouseButton::Left | MouseButton::Right)
                    && (down || !self.mouse_mapping_held_elsewhere(button, Source::Pad))
                {
                    self.extras_mouse(button, down);
                }
                if !down || playing {
                    self.mouse_mapping(button, down, Source::Pad)?;
                }
                Ok(())
            }
            Route::Key(KeyCode::KeyQ) => {
                self.pad.drop_stack = false;
                self.pad.held_drop = down.then(|| {
                    let delay = self.settings.controller.repeat_delay;
                    gamepad::HeldDrop::new(Instant::now(), Duration::from_secs_f32(delay))
                });
                self.mapped_key(KeyCode::KeyQ, down, false, KeyCode::KeyQ, Source::Pad)
            }
            Route::Key(key) => self.mapped_key(key, down, false, key, Source::Pad),
        }
    }

    /// Each poll: a held drop button, as a held Q's key repeats reach the mapping.
    fn pad_drop_frame(&mut self) {
        if self.pad_in_menu() || self.screen_over_playing() || self.pad_radial_captures() {
            return;
        }
        let interval = Duration::from_secs_f32(self.settings.controller.repeat_interval);
        let step = self
            .pad
            .held_drop
            .as_mut()
            .and_then(|held| held.due(Instant::now(), interval));
        let Some(step) = step else {
            return;
        };
        self.pad.drop_stack = step == gamepad::DropStep::Stack;
        if let Err(e) = self.mapped_key(KeyCode::KeyQ, true, true, KeyCode::KeyQ, Source::Pad) {
            log::warn!("Horizon: controller drop: {e}");
        }
    }

    /// B and Start: what Escape does where the pad is.
    pub(super) fn pad_back(&mut self) -> Result<()> {
        // The death confirm's buttons wait a second, as its Escape does.
        if self
            .ui
            .death_confirm
            .is_some_and(|shown| shown.elapsed() < DEATH_CONFIRM_WAIT)
        {
            return Ok(());
        }
        if self.prompt_open() {
            return self.pad_prompt_back();
        }
        // The options open over the title screen too: they come first, as
        // for the keyboard's Escape.
        if self.screen == Screen::Options {
            return self.options_key(KeyCode::Escape, None);
        }
        if let Some(title) = self.title.as_mut() {
            title.escape();
            self.save_title_options();
            return Ok(());
        }
        if self.sign_edit.is_some() {
            self.close_sign_editor();
            return Ok(());
        }
        if self.book.is_some() {
            self.close_book();
            return Ok(());
        }
        self.key_pressed(KeyCode::Escape, KeyCode::Escape)
    }

    /// The left stick as the move vector, while playing.
    pub(super) fn pad_move(&self) -> Option<[f32; 2]> {
        let settings = &self.settings.controller;
        if !settings.enabled
            || self.pad_in_menu()
            || !self.pad_focused()
            || (self.pad_radial_captures() && self.pad_radial_selects(0))
        {
            return None;
        }
        gamepad::move_vector(self.pad.state.left, settings.move_deadzone)
    }

    /// The right stick turns the view, once per frame (`Entity.turn`).
    pub(super) fn pad_look(&mut self, seconds: f32) {
        let settings = &self.settings.controller;
        if !settings.enabled
            || self.pad_in_menu()
            || self.player.is_none()
            || !self.pad_focused()
            || (self.pad_radial_captures() && self.pad_radial_selects(1))
        {
            return;
        }
        // A long frame (a hitch) must not spin the view.
        let (yaw, pitch) = gamepad::look_delta(
            self.pad.state.right,
            settings,
            seconds.min(0.1),
            self.scoping(),
        );
        if yaw == 0.0 && pitch == 0.0 {
            return;
        }
        self.look_turn(f64::from(yaw / 0.15), f64::from(pitch / 0.15));
    }

    /// Vibrate the active pad, when vibration is on and the pad is the one
    /// playing (a pad lying idle while the mouse plays stays still).
    pub(super) fn pad_rumble(&mut self, rumble: Rumble) {
        let settings = &self.settings.controller;
        if !settings.enabled || !settings.vibration || !self.pad.in_use {
            return;
        }
        let Some(pulse) = rumble.pulse() else {
            return;
        };
        self.pad.last_rumble = Some((rumble.name(), pulse));
        self.pad_vibrate(rumble, pulse);
    }

    /// `horizon-ctl pad ...`.
    /// A controller came or went with no splitscreen router: say so on this view, in its one
    /// notice. Nothing here decides what the controller drives; a player who turned controllers
    /// off isn't told about them.
    fn pad_connection_notice(&mut self, change: Connection) {
        // The pad that was playing is gone: nothing is driving until another is touched.
        if matches!(change, Connection::Disconnected { active: true }) {
            self.pad.in_use = false;
        }
        if !self.settings.controller.enabled {
            return;
        }
        let split =
            |key: &str| horizon_client::lang::get(&format!("horizon.splitscreen.prompt.{key}"));
        let notice = match change {
            Connection::Connected(family) => Notice::new(
                NoticeId::Connection,
                Priority::Info,
                split("controller_connected"),
                horizon_client::lang::get("horizon.pad.notice.connected.press"),
            )
            // In the new pad's own glyphs, its letters included: pressed, it plays.
            .with_glyph(Glyph::menu(
                MenuJob::Confirm,
                Glyphs::of(&self.settings.controller, family),
            )),
            Connection::Disconnected { active } => Notice::new(
                NoticeId::Connection,
                if active {
                    Priority::Attention
                } else {
                    Priority::Info
                },
                split("controller_disconnected"),
                split("controller_disconnected.hint"),
            ),
        };
        self.split_hud.notice.raise(notice);
    }

    pub(super) fn pad_command(&mut self, words: &[&str]) -> Result<Value> {
        let arg = |i: usize| -> Result<&str> {
            words
                .get(i)
                .copied()
                .ok_or_else(|| format!("usage: {}", HELP[0]).into())
        };
        let number = |i: usize| -> Result<f32> {
            let v: f32 = arg(i)?.parse()?;
            if v.is_finite() {
                Ok(v)
            } else {
                Err("not a number".into())
            }
        };
        match arg(1)? {
            "status" => {
                let s = &self.pad.state;
                let held: Vec<&str> = Button::ALL
                    .into_iter()
                    .filter(|b| self.pad.edges.is_held(*b))
                    .map(Button::name)
                    .collect();
                let mut status = json!({
                    "enabled": self.settings.controller.enabled,
                    "glyphs": self.pad.style.name(),
                    "last_rumble": self.pad.last_rumble.map(|(why, p)| json!({
                        "reason": why, "strong": p.strong, "weak": p.weak, "ms": p.millis,
                    })),
                    "in_use": self.pad.in_use,
                    "notice": self.split_hud.notice.showing().map(|(title, body)| {
                        json!({ "title": title, "body": body })
                    }),
                    "menu": self.pad_menu_status(),
                    "radial": self.pad_radial_status(),
                    "guide": self.pad_guide_status(),
                    "held": held,
                    "left": s.left,
                    "right": s.right,
                    "triggers": s.triggers,
                });
                if let (Some(status), Value::Object(devices)) =
                    (status.as_object_mut(), self.pad_devices_status())
                {
                    status.extend(devices);
                }
                Ok(status)
            }
            "connection" => {
                let change = match arg(2)? {
                    "connected" => Connection::Connected(match words.get(3) {
                        Some(family) => style_named(family)?,
                        None => GlyphStyle::PlayStation,
                    }),
                    "disconnected" => Connection::Disconnected { active: true },
                    other => {
                        return Err(format!(
                            "connection must be connected or disconnected, not {other}"
                        )
                        .into());
                    }
                };
                self.pad.connections.push(change);
                Ok(json!({ "ok": true }))
            }
            // The pad playing poses as this family's: its glyphs, and a Nintendo one's letters.
            "family" => {
                self.pad.style = style_named(arg(2)?)?;
                Ok(json!({ "ok": true }))
            }
            "release" => {
                self.pad.menu.armed = None;
                self.pad.radial.cancel();
                self.direct_craft_stop();
                self.pad.injected = PadState::default();
                self.pad.taps.clear();
                Ok(json!({ "ok": true }))
            }
            "stick" => {
                let v = [number(3)?.clamp(-1.0, 1.0), number(4)?.clamp(-1.0, 1.0)];
                match arg(2)? {
                    "left" => self.pad.injected.left = v,
                    "right" => self.pad.injected.right = v,
                    other => return Err(format!("stick must be left or right, not {other}").into()),
                }
                Ok(json!({ "ok": true }))
            }
            "trigger" => {
                let v = number(3)?.clamp(0.0, 1.0);
                match arg(2)? {
                    "left" => self.pad.injected.triggers[0] = v,
                    "right" => self.pad.injected.triggers[1] = v,
                    other => {
                        return Err(format!("trigger must be left or right, not {other}").into());
                    }
                }
                Ok(json!({ "ok": true }))
            }
            name => {
                let button = Button::parse(name)
                    .ok_or_else(|| format!("unknown pad button {name}; {}", HELP[0]))?;
                match arg(2)? {
                    "down" => self.pad.injected.set(button, true),
                    "up" => self.pad.injected.set(button, false),
                    "tap" => {
                        self.pad.injected.set(button, true);
                        self.pad.taps.push(button);
                    }
                    other => {
                        return Err(
                            format!("pad action must be down, up or tap, not {other}").into()
                        );
                    }
                }
                Ok(json!({ "ok": true }))
            }
        }
    }
}

#[cfg(target_os = "android")]
impl Game<'_> {
    /// VR's gestures (Vivecraft's): food or a drink at the mouth is eaten (use held), the main
    /// hand reaching over the shoulder opens the inventory (the backpack), and a bow being drawn
    /// shoots from the string hand through the bow hand.
    fn xr_gestures(&mut self) {
        use horizon_client_render::{android_runtime as xr, xr_settings};
        use std::sync::atomic::{AtomicBool, Ordering};
        static IN_BACKPACK: AtomicBool = AtomicBool::new(false);
        let Some(g) = xr::xr_gestures() else {
            return;
        };
        let main = usize::from(!xr_settings::main_hand_left());
        // A hand still over the shoulder as a screen closes doesn't open the inventory again.
        if self.screen != Screen::Playing {
            IN_BACKPACK.store(g.backpack[main], Ordering::Relaxed);
            xr::xr_bow_held(false);
            xr::xr_crossbow_held(false);
            return;
        }
        let off = 1 - main;
        let edible = |stack: Option<&horizon_client::items::ItemStack>| {
            stack.is_some_and(|s| self.consumable(s).is_some())
        };
        let main_food = edible(self.held());
        let off_food = edible(self.offhand.as_ref());
        if (g.mouth[main] && main_food) || (g.mouth[off] && off_food && !main_food) {
            xr::xr_use_for(Duration::from_millis(150));
        }
        let backpack = g.backpack[main];
        if backpack && !IN_BACKPACK.swap(true, Ordering::Relaxed) {
            xr::xr_vibrate(xr::XrHand::Main, 0.35, 0.05);
            xr::xr_tap_inventory();
        } else if !backpack {
            IN_BACKPACK.store(false, Ordering::Relaxed);
        }
        // Crouching for real holds sneak, as the sneak button does.
        static BODY_SNEAK: AtomicBool = AtomicBool::new(false);
        let crouched = xr::xr_body_crouched();
        if crouched != BODY_SNEAK.swap(crouched, Ordering::Relaxed) {
            let _ = self.mapped_key(
                KeyCode::ShiftLeft,
                crouched,
                false,
                KeyCode::ShiftLeft,
                Source::Body,
            );
        }
        // The realistic shield: sneaking raises a held shield (as Bedrock does): in the main hand, or in the off
        // hand behind an empty hand or a sword, whose use doesn't do something else first.
        if xr::xr_controller_mode()
            && xr_settings::get().real_shield
            && self.keys.held(Action::Sneak)
        {
            let shield = |stack: Option<&horizon_client::items::ItemStack>| {
                stack.is_some_and(|s| self.blocks_attacks(s).is_some())
            };
            let main_free = self.held().is_none_or(|s| s.item.ends_with("_sword"));
            if shield(self.held()) || (main_free && shield(self.offhand.as_ref())) {
                xr::xr_use_for(Duration::from_millis(150));
            }
        }
        self.xr_ranged();
    }

    /// The bow and the crossbow aimed with the hands (QuestCraft mode). Both shoot where the
    /// main hand's controller points, the arm aiming as at a target. The bow: the other hand
    /// nocks at it (its trigger pulled near the bow, `xr_bow_held`), draws back and lets go.
    /// The crossbow is a gun: its hand's trigger loads it (held) and shoots it. The player
    /// turns that way while aiming (`xr_aim_weapon`), so a server shoots the same way. The
    /// controllers buzz as the string draws and kick on the shot.
    fn xr_ranged(&mut self) {
        use horizon_client_render::android_runtime as xr;
        use std::sync::Mutex;
        /// The last draw buzz, and whether the bow was drawn or a crossbow loaded last frame.
        static STATE: Mutex<(Option<Instant>, bool, bool)> = Mutex::new((None, false, false));
        let questcraft = xr::xr_controller_mode();
        let held = self.held().map(|s| s.item.to_string());
        let bow = questcraft && held.as_deref() == Some("minecraft:bow");
        xr::xr_bow_held(bow);
        xr::xr_crossbow_held(questcraft && held.as_deref() == Some("minecraft:crossbow"));
        let mut state = STATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let drawing = bow && self.using.is_some();
        let loaded = questcraft
            && held.as_deref() == Some("minecraft:crossbow")
            && self
                .held()
                .and_then(|s| s.data())
                .is_some_and(|d| !d.charged.is_empty());
        if (drawing || loaded)
            && let Some(forward) = xr::xr_main_forward()
        {
            xr::xr_aim_weapon(forward);
            if let Some((yaw, pitch)) = xr::xr_look_along(forward) {
                self.yaw = yaw;
                self.pitch = pitch;
            }
        }
        if drawing && let [Some(a), Some(b)] = xr::xr_hand_positions() {
            // Tighter as the string hand comes back from the bow (a full draw is about 60 cm).
            let pull = a.distance(b);
            if state
                .0
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(120))
            {
                state.0 = Some(Instant::now());
                let tension = (pull / 0.6).clamp(0.0, 1.0);
                xr::xr_vibrate(xr::XrHand::Off, 0.08 + 0.4 * tension, 0.02);
            }
        }
        if state.1 && !drawing {
            xr::xr_vibrate(xr::XrHand::Main, 0.7, 0.06);
        }
        state.1 = drawing;
        if state.2 && !loaded && held.as_deref() == Some("minecraft:crossbow") {
            xr::xr_vibrate(xr::XrHand::Main, 0.9, 0.08);
        }
        state.2 = loaded;
    }
}

/// A VR swing reached a creature: the middle of its box, until its hit has landed.
#[cfg(target_os = "android")]
static XR_STRIKE: std::sync::Mutex<Option<([f64; 3], Instant)>> = std::sync::Mutex::new(None);

/// Where the hand's hit goes while a VR swing's strike lasts (`Game::aim` points there).
#[cfg(target_os = "android")]
pub(super) fn xr_strike_target() -> Option<[f64; 3]> {
    let strike = *XR_STRIKE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    strike
        .filter(|(_, until)| Instant::now() < *until)
        .map(|(at, _)| at)
}

#[cfg(target_os = "android")]
impl Game<'_> {
    /// The creature a VR swing's blade sweeps past within `reach` of the hand: its box's
    /// middle. Grass and flowers don't shield it; a wall does.
    fn xr_swept_creature(&self, reach: f64) -> Option<[f64; 3]> {
        /// How far beside the blade's line a creature still gets hit, in blocks.
        const SLACK: f64 = 0.35;
        let hand = horizon_client_render::android_runtime::xr_strike_hand_matrix()?;
        let eye = self.eye_position()?;
        let at = hand.w_axis;
        let from = [
            eye[0] + f64::from(at.x),
            eye[1] + f64::from(at.y),
            eye[2] + f64::from(at.z),
        ];
        let dir = (-hand.z_axis.truncate()).normalize_or_zero();
        if dir == glam::Vec3::ZERO {
            return None;
        }
        let dir = [f64::from(dir.x), f64::from(dir.y), f64::from(dir.z)];
        let mut best: Option<(f64, [f64; 3])> = None;
        for m in &self.mobs {
            if m.removed || Some(m.id) == self.riding || Some(m.id) == self.remote_camera_id() {
                continue;
            }
            let b = m.bounds();
            let wide = b.inflate(horizon_core::geometry::Vec3::new(SLACK, SLACK, SLACK));
            if let Some(t) = super::ray_box(from, dir, reach, wide)
                && best.is_none_or(|(d, _)| t < d)
            {
                let c = b.center();
                best = Some((t, [c.x, c.y, c.z]));
            }
        }
        let (t, center) = best?;
        self.xr_before_hard_block(t).then_some(center)
    }
}
