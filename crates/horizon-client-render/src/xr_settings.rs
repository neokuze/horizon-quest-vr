//! VR's own settings (the Quest build, feature `vr`): the control mode, turning, the comfort
//! vignette, the controllers' vibration, the guide selector and the realistic ways to play
//! (crouching with the body, the shield, the bow), each of which can be turned off, kept in `horizon-vr.txt` and set on the pause
//! menu's VR page. The main hand is the game's own setting (Skin Customization's Main Hand),
//! which the page flips through [`request_main_hand_flip`].

use horizon_hooks::pages::{Act, Label, Page, Place, Row};
use horizon_hooks::settings::Store;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// How the right stick turns the body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Turn {
    Smooth,
    /// Steps of this many degrees.
    Snap(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    /// QuestCraft mode (the hands aim); else Precision mode (the head aims).
    pub questcraft: bool,
    pub turn: Turn,
    /// Darken the view's edges while the stick moves or turns.
    pub vignette: bool,
    /// Vibrate the controllers on hits, breaking blocks and damage.
    pub haptics: bool,
    /// The guide selector: a bright line on a dark rim around the block aimed at, and a gold
    /// box around the creature aimed at (else vanilla's outline).
    pub guide: bool,
    /// Crouching for real (the head well under its standing height) sneaks, in QuestCraft mode.
    pub body_crouch: bool,
    /// The realistic shield: sneaking raises it and it guards where the arm holds it (else
    /// only use raises it, guarding where the head looks).
    pub real_shield: bool,
    /// The realistic bow: the other hand nocks at the bow and draws back (else either trigger
    /// draws while held and shoots on letting go).
    pub real_bow: bool,
    /// The right stick turns (and looks); off, it does nothing, for playing turned with the body.
    pub right_stick: bool,
    /// Either hand's swing breaks and hits (else only the main hand's).
    pub ambidextrous: bool,
    /// Immersive mode: no cursor (no outline on the block or creature aimed at) and the
    /// trigger doesn't attack or dig from afar; only a real swing that gets there hits.
    pub immersive: bool,
    /// Video screens (game/video_screens.rs) play their links; off, they show only the cloth.
    pub screens: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            questcraft: true,
            turn: Turn::Smooth,
            vignette: false,
            haptics: true,
            guide: true,
            body_crouch: true,
            real_shield: true,
            real_bow: true,
            right_stick: true,
            ambidextrous: false,
            immersive: false,
            screens: true,
        }
    }
}

static SETTINGS: Mutex<Settings> = Mutex::new(Settings {
    questcraft: true,
    turn: Turn::Smooth,
    vignette: false,
    haptics: true,
    guide: true,
    body_crouch: true,
    real_shield: true,
    real_bow: true,
    right_stick: true,
    ambidextrous: false,
    immersive: false,
    screens: true,
});

fn lock() -> MutexGuard<'static, Settings> {
    SETTINGS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The settings now.
pub fn get() -> Settings {
    *lock()
}

/// Change the settings (saved with the game's when the options close).
pub fn update(f: impl FnOnce(&mut Settings)) {
    f(&mut lock());
}

static MAIN_LEFT: AtomicBool = AtomicBool::new(false);
static MAIN_FLIP: AtomicBool = AtomicBool::new(false);

/// The game's main hand, as it is this frame (true: left).
pub fn set_main_hand_left(left: bool) {
    MAIN_LEFT.store(left, Ordering::Relaxed);
}

pub fn main_hand_left() -> bool {
    MAIN_LEFT.load(Ordering::Relaxed)
}

/// The VR page asks the game to switch its main hand.
pub fn request_main_hand_flip() {
    MAIN_FLIP.store(true, Ordering::Relaxed);
}

/// The main hand was asked to switch since the last call.
pub fn take_main_hand_flip() -> bool {
    MAIN_FLIP.swap(false, Ordering::Relaxed)
}

const FILE: &str = "horizon-vr.txt";
const KEYS: [&str; 12] = [
    "vrMode",
    "vrTurn",
    "vrVignette",
    "vrHaptics",
    "vrGuide",
    "vrBodyCrouch",
    "vrRealShield",
    "vrRealBow",
    "vrRightStick",
    "vrAmbidextrous",
    "vrImmersive",
    "vrScreens",
];

struct Lines;

impl Store for Lines {
    fn file(&self) -> &'static str {
        FILE
    }
    fn owns(&self, key: &str) -> bool {
        KEYS.contains(&key)
    }
    fn load(&self, key: &str, value: &str) {
        let mut s = lock();
        let flag = |was: bool| match value {
            "true" => true,
            "false" => false,
            _ => was,
        };
        match key {
            "vrMode" => match value {
                "questcraft" => s.questcraft = true,
                "precision" => s.questcraft = false,
                _ => {}
            },
            "vrTurn" => match value {
                "smooth" => s.turn = Turn::Smooth,
                _ => {
                    if let Ok(deg) = value.parse::<u8>()
                        && (10..=90).contains(&deg)
                    {
                        s.turn = Turn::Snap(deg);
                    }
                }
            },
            "vrVignette" => s.vignette = flag(s.vignette),
            "vrHaptics" => s.haptics = flag(s.haptics),
            "vrGuide" => s.guide = flag(s.guide),
            "vrBodyCrouch" => s.body_crouch = flag(s.body_crouch),
            "vrRealShield" => s.real_shield = flag(s.real_shield),
            "vrRealBow" => s.real_bow = flag(s.real_bow),
            "vrRightStick" => s.right_stick = flag(s.right_stick),
            "vrAmbidextrous" => s.ambidextrous = flag(s.ambidextrous),
            "vrImmersive" => s.immersive = flag(s.immersive),
            "vrScreens" => s.screens = flag(s.screens),
            _ => {}
        }
    }
    fn save(&self, line: &mut dyn FnMut(&str, &str)) {
        let s = get();
        let text = |on: bool| if on { "true" } else { "false" };
        line(
            "vrMode",
            if s.questcraft {
                "questcraft"
            } else {
                "precision"
            },
        );
        let turn = match s.turn {
            Turn::Smooth => "smooth".to_owned(),
            Turn::Snap(deg) => deg.to_string(),
        };
        line("vrTurn", &turn);
        line("vrVignette", text(s.vignette));
        line("vrHaptics", text(s.haptics));
        line("vrGuide", text(s.guide));
        line("vrBodyCrouch", text(s.body_crouch));
        line("vrRealShield", text(s.real_shield));
        line("vrRealBow", text(s.real_bow));
        line("vrRightStick", text(s.right_stick));
        line("vrAmbidextrous", text(s.ambidextrous));
        line("vrImmersive", text(s.immersive));
        line("vrScreens", text(s.screens));
    }
    fn is_default(&self) -> bool {
        get() == Settings::default()
    }
}

static STORE: Lines = Lines;

/// The pause menu's VR page.
struct VrPage;

static PAGE: VrPage = VrPage;

const ROWS: [&str; 13] = [
    "horizon.vr.mode",
    "horizon.vr.main_hand",
    "horizon.vr.turn",
    "horizon.vr.vignette",
    "horizon.vr.haptics",
    "horizon.vr.guide",
    "horizon.vr.body_crouch",
    "horizon.vr.real_shield",
    "horizon.vr.real_bow",
    "horizon.vr.right_stick",
    "horizon.vr.ambidextrous",
    "horizon.vr.immersive",
    "horizon.vr.screens",
];

impl Page for VrPage {
    fn id(&self) -> &'static str {
        "horizon-vr.settings"
    }
    fn title(&self) -> &'static str {
        "horizon.vr.title"
    }
    fn place(&self) -> Place {
        Place::Pause
    }
    fn rows(&self, rows: &mut Vec<Row>) {
        let s = get();
        let turn = match s.turn {
            Turn::Smooth => Label::Key("horizon.vr.turn.smooth"),
            Turn::Snap(deg) => Label::Value(format!("{deg}°")),
        };
        rows.extend([
            Row::Cycle {
                label: ROWS[0],
                value: Label::Key(if s.questcraft {
                    "horizon.vr.mode.questcraft"
                } else {
                    "horizon.vr.mode.precision"
                }),
            },
            Row::Cycle {
                label: ROWS[1],
                value: Label::Key(if main_hand_left() {
                    "options.mainHand.left"
                } else {
                    "options.mainHand.right"
                }),
            },
            Row::Cycle {
                label: ROWS[2],
                value: turn,
            },
            Row::Toggle {
                label: ROWS[3],
                on: s.vignette,
            },
            Row::Toggle {
                label: ROWS[4],
                on: s.haptics,
            },
            Row::Toggle {
                label: ROWS[5],
                on: s.guide,
            },
            Row::Toggle {
                label: ROWS[6],
                on: s.body_crouch,
            },
            Row::Toggle {
                label: ROWS[7],
                on: s.real_shield,
            },
            Row::Toggle {
                label: ROWS[8],
                on: s.real_bow,
            },
            Row::Toggle {
                label: ROWS[9],
                on: s.right_stick,
            },
            Row::Toggle {
                label: ROWS[10],
                on: s.ambidextrous,
            },
            Row::Toggle {
                label: ROWS[11],
                on: s.immersive,
            },
            Row::Toggle {
                label: ROWS[12],
                on: s.screens,
            },
        ]);
    }
    fn act(&self, row: usize, act: Act) {
        let back = act == Act::PressBack;
        match row {
            0 => update(|s| s.questcraft = !s.questcraft),
            1 => {
                request_main_hand_flip();
                // Shown at once; the game makes it so on its next frame.
                MAIN_LEFT.store(!main_hand_left(), Ordering::Relaxed);
            }
            2 => update(|s| {
                const ORDER: [Turn; 4] =
                    [Turn::Smooth, Turn::Snap(30), Turn::Snap(45), Turn::Snap(90)];
                let at = ORDER.iter().position(|t| *t == s.turn).unwrap_or(0);
                let next = if back { at + ORDER.len() - 1 } else { at + 1 };
                s.turn = ORDER[next % ORDER.len()];
            }),
            3 => update(|s| s.vignette = !s.vignette),
            4 => update(|s| s.haptics = !s.haptics),
            5 => update(|s| s.guide = !s.guide),
            6 => update(|s| s.body_crouch = !s.body_crouch),
            7 => update(|s| s.real_shield = !s.real_shield),
            8 => update(|s| s.real_bow = !s.real_bow),
            9 => update(|s| s.right_stick = !s.right_stick),
            10 => update(|s| s.ambidextrous = !s.ambidextrous),
            11 => update(|s| s.immersive = !s.immersive),
            12 => update(|s| s.screens = !s.screens),
            _ => {}
        }
    }
    fn tooltip(&self, row: usize) -> Option<Label> {
        const TIPS: [&str; 13] = [
            "horizon.vr.mode.tooltip",
            "horizon.vr.main_hand.tooltip",
            "horizon.vr.turn.tooltip",
            "horizon.vr.vignette.tooltip",
            "horizon.vr.haptics.tooltip",
            "horizon.vr.guide.tooltip",
            "horizon.vr.body_crouch.tooltip",
            "horizon.vr.real_shield.tooltip",
            "horizon.vr.real_bow.tooltip",
            "horizon.vr.right_stick.tooltip",
            "horizon.vr.ambidextrous.tooltip",
            "horizon.vr.immersive.tooltip",
            "horizon.vr.screens.tooltip",
        ];
        TIPS.get(row).map(|k| Label::Key(k))
    }
}

/// This is the VR build (feature `vr`), which crates without the feature ask here.
pub fn vr_build() -> bool {
    cfg!(feature = "vr")
}

/// Registers the settings and the page, in the VR build only. Before the game starts.
pub fn register() -> Result<(), horizon_hooks::TooLate> {
    if cfg!(feature = "vr") {
        horizon_hooks::settings::register(&STORE)?;
        horizon_hooks::pages::register(&PAGE)?;
    }
    Ok(())
}
