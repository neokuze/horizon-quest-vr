//! VR swings (QuestCraft mode): the hands hit what they physically reach, Vivecraft-like.
//!
//! Every frame, each hand that swings (the main one, the other too when ambidextrous) is a
//! weapon from the controller out to its tip, its length by what the main hand holds. While the
//! tip moves faster than a smack (2.5 m/s, half again in creative):
//! - a creature inside the box swept from the hand to the tip, this frame's and the last one's,
//!   is hit, once a swing, and not through a wall between the head and the hand;
//! - else the block the tip's path enters from outside is dug a few ticks' worth, more for a
//!   harder swing (`remote::xr_dig_paused` keeps the dig between swings). A sword only cuts
//!   what breaks at once.
//!
//! The hit goes through the game's own attack: the strike target (`pad::xr_strike_target`)
//! points the aim at it from the swinging hand while the attack is held a moment.

use super::*;
use horizon_client_render::android_runtime as xr;
use horizon_core::geometry::{Aabb, Vec3 as GVec3};
use std::time::Duration;

/// A smack: the tip faster than this, in metres a second (Vivecraft's, at 30 cm out).
const SPEED: f32 = 2.5;

/// One hand's swing between frames.
#[derive(Default)]
struct HandSwing {
    /// Where the weapon's reach ended last frame (for creatures) and where its blade ended
    /// (for blocks), in the world.
    last_tip: Option<[f64; 3]>,
    last_blade: Option<[f64; 3]>,
    /// The weapon hit something last frame: it acts again once it's out.
    solid: bool,
    /// The creatures this swing went through already.
    hit: Vec<u32>,
}

static HANDS: std::sync::Mutex<[Option<HandSwing>; 2]> = std::sync::Mutex::new([None, None]);

impl Game<'_> {
    /// The weapon's blade length (metres past the controller, for blocks) and how much further
    /// it reaches creatures, by the main hand's item: Vivecraft's lengths, and the entity reach
    /// less the arm for the rest (2.5 blocks in all with a sword, 62% of it with a tool, 16%
    /// with another item, 30 cm for a fist).
    fn xr_weapon(&self) -> (f64, f64) {
        let reach = self.entity_reach.min(6.0) - 0.5;
        match self.held().map(|s| s.item.to_string()).as_deref() {
            Some(id) if xr_blade(id) => (0.6, reach - 0.6),
            Some(id) if xr_tool(id) => (0.35, reach * 0.62 - 0.35),
            Some(_) => (0.1, reach * 0.16 - 0.1),
            None => (0.0, 0.3),
        }
    }

    /// The swings this frame (see the module).
    pub(super) fn xr_swings(&mut self) {
        let settings = horizon_client_render::xr_settings::get();
        let blocking = self
            .using
            .and_then(|(slot, _)| self.stack_in(slot))
            .is_some_and(|stack| self.blocks_attacks(stack).is_some());
        let active = xr::xr_controller_mode()
            && self.camera_entity().is_none()
            && self.screen == Screen::Playing
            && !self.pad_in_menu()
            && self.sleeping.is_none()
            && !blocking;
        let mut hands = HANDS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !active {
            *hands = [None, None];
            return;
        }
        let main = usize::from(!horizon_client_render::xr_settings::main_hand_left());
        let matrices = xr::xr_hand_matrices();
        let Some(eye) = self.eye_position() else {
            return;
        };
        let threshold = if self.creative { SPEED * 1.5 } else { SPEED };
        let (blade, reach_add) = self.xr_weapon();
        let sword = self.held().is_some_and(|s| xr_blade(&s.item));
        for hand in 0..2 {
            let swings = hand == main || settings.ambidextrous;
            let Some(m) = matrices[hand].filter(|_| swings) else {
                hands[hand] = None;
                continue;
            };
            let state = hands[hand].get_or_insert_with(HandSwing::default);
            let at = m.w_axis;
            let from = [
                eye[0] + f64::from(at.x),
                eye[1] + f64::from(at.y),
                eye[2] + f64::from(at.z),
            ];
            let d = (-m.z_axis.truncate()).normalize_or_zero();
            let dir = [f64::from(d.x), f64::from(d.y), f64::from(d.z)];
            let along =
                |length: f64| -> [f64; 3] { std::array::from_fn(|i| from[i] + dir[i] * length) };
            let speed = xr::xr_swing_speed(hand);
            let fast = speed > threshold;
            let can_act = fast && !state.solid;
            // The blade's end, and the reach's, stopped by the first block.
            let blade_end = along(blade);
            let tip = self.xr_constrain(from, along(blade + reach_add));
            // Creatures first: none through a wall between the head and the hand.
            let mut on_creature = false;
            let clear = self.xr_constrain(eye, from) == from;
            let mut swept = Aabb::new(gvec(from), gvec(tip));
            if let Some(last) = state.last_tip {
                swept = swept.union_bounds(Aabb::new(gvec(last), gvec(last)));
            }
            let mut inside = Vec::new();
            let mut nearest: Option<(f64, u32, [f64; 3])> = None;
            for mob in &self.mobs {
                if mob.removed
                    || Some(mob.id) == self.riding
                    || Some(mob.id) == self.remote_camera_id()
                {
                    continue;
                }
                let b = mob.bounds();
                if !b.intersects(swept) {
                    continue;
                }
                inside.push(mob.id);
                if state.hit.contains(&mob.id) {
                    continue;
                }
                let c = b.center();
                let distance = (0..3)
                    .map(|i| ([c.x, c.y, c.z][i] - from[i]).powi(2))
                    .sum::<f64>();
                if nearest.is_none_or(|(n, ..)| distance < n) {
                    nearest = Some((distance, mob.id, [c.x, c.y, c.z]));
                }
            }
            if can_act
                && clear
                && let Some((_, _, center)) = nearest
            {
                pad::xr_strike_at(center, Duration::from_millis(150));
                xr::xr_attack_for(hand, Duration::from_millis(100));
                xr::xr_vibrate(xr_hand(hand, main), 0.9, 0.08);
                on_creature = true;
            }
            state.hit = if fast { inside } else { Vec::new() };
            // Then blocks: the blade's path since the last frame, entered from outside.
            let mut on_block = false;
            if can_act && !on_creature {
                let start = state.last_blade.unwrap_or(blade_end);
                if let Some(hit) = self.xr_blade_hit(start, blade_end)
                    && (!sword || self.destroy_progress(hit.pos) >= 1.0)
                {
                    // Harder swings dig more: 3 ticks' worth, up to 7.
                    let ticks = 3 + (speed - threshold).clamp(0.0, 4.0) as u64;
                    let into: [f64; 3] =
                        std::array::from_fn(|i| hit.point[i] - f64::from(hit.face[i]) * 0.05);
                    pad::xr_strike_at(into, Duration::from_millis(ticks * 50 + 50));
                    xr::xr_attack_for(hand, Duration::from_millis(ticks * 50));
                    xr::xr_vibrate(xr_hand(hand, main), 0.25 + 0.05 * ticks as f32, 0.05);
                    on_block = true;
                }
            }
            state.solid = on_creature || on_block;
            state.last_tip = Some(tip);
            state.last_blade = Some(blade_end);
        }
    }

    /// `end`, or where the line from `start` to it first meets a block.
    fn xr_constrain(&self, start: [f64; 3], end: [f64; 3]) -> [f64; 3] {
        let to: [f64; 3] = std::array::from_fn(|i| end[i] - start[i]);
        let length = to.iter().map(|v| v * v).sum::<f64>().sqrt();
        if length < 1e-6 {
            return end;
        }
        let dir = to.map(|v| v / length);
        self.clip_ray(start, dir, length)
            .map_or(end, |hit| hit.point)
    }

    /// The block the blade's end went into on its way from `start` to `end`, from outside it
    /// (a blade already in a block hits nothing).
    fn xr_blade_hit(&self, start: [f64; 3], end: [f64; 3]) -> Option<Hit> {
        let mut to: [f64; 3] = std::array::from_fn(|i| end[i] - start[i]);
        let mut length = to.iter().map(|v| v * v).sum::<f64>().sqrt();
        if length < 1e-4 {
            // A blade held still pokes a hair forward.
            to = [0.0, -1e-3, 0.0];
            length = 1e-3;
        }
        let dir = to.map(|v| v / length);
        let hit = self.clip_ray(start, dir, length)?;
        let gone: f64 = (0..3).map(|i| (hit.point[i] - start[i]).powi(2)).sum();
        (gone > 1e-10).then_some(hit)
    }
}

/// A sword-like weapon: it cuts only what breaks at once.
fn xr_blade(id: &str) -> bool {
    id.ends_with("_sword")
        || id.ends_with("_spear")
        || id == "minecraft:trident"
        || id == "minecraft:mace"
}

/// A tool: Vivecraft's tools (the digging ones and the long held items).
fn xr_tool(id: &str) -> bool {
    ["_pickaxe", "_axe", "_shovel", "_hoe"]
        .iter()
        .any(|t| id.ends_with(t))
        || [
            "minecraft:shears",
            "minecraft:fishing_rod",
            "minecraft:carrot_on_a_stick",
            "minecraft:warped_fungus_on_a_stick",
            "minecraft:bone",
            "minecraft:blaze_rod",
            "minecraft:bamboo",
            "minecraft:torch",
            "minecraft:redstone_torch",
            "minecraft:stick",
            "minecraft:flint_and_steel",
            "minecraft:brush",
        ]
        .contains(&id)
        || id.ends_with("arrow")
}

fn xr_hand(hand: usize, main: usize) -> xr::XrHand {
    if hand == main {
        xr::XrHand::Main
    } else {
        xr::XrHand::Off
    }
}

fn gvec(p: [f64; 3]) -> GVec3 {
    GVec3::new(p[0], p[1], p[2])
}
