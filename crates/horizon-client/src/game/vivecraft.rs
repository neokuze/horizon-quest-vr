//! Vivecraft's network (`vivecraft:data`), so VR players show as VR players on servers that run
//! Vivecraft's server plugin: this window says whether it plays in VR, sends its head and hands
//! each tick while it does, and keeps the other VR players' poses the server relays, which bend
//! their models' arms toward their hands (`Extra::vr_hands`). Written from the protocol's packet
//! layout only (the payload's first byte names it, floats are big-endian, quaternions w first);
//! no Vivecraft code.

use super::Game;
use horizon_protocol::buf::{Reader, Writer};
use horizon_protocol::packets::configuration::CustomPayload;
use horizon_protocol::packets::play::Serverbound as S;
use std::collections::HashMap;
use std::time::{Duration, Instant};

pub(super) const CHANNEL: &str = "vivecraft:data";
/// What this client says it is, before ` VR` or ` NONVR` (no spaces in it).
const VERSION: &str = "Horizon-26.3-vr";
/// The network versions this client speaks: only the first after the legacy one (a whole
/// player state in one packet, switching VR on and off), whose packets it knows.
const PROTOCOL: i32 = 0;

/// The payloads' ids (their first byte).
mod id {
    pub const VERSION: u8 = 0;
    pub const REQUEST_DATA: u8 = 1;
    pub const WORLD_SCALE: u8 = 5;
    pub const UBER: u8 = 8;
    pub const HEIGHT: u8 = 12;
    pub const NETWORK_VERSION: u8 = 15;
    pub const IS_VR_ACTIVE: u8 = 17;
    pub const PLAYER_STATE: u8 = 18;
}

/// A VR player's hands as the server relays them: where each is from the player's feet (world
/// axes, blocks), main hand first.
#[derive(Clone, Copy, Debug)]
struct Relayed {
    hands: [[f32; 3]; 2],
    left_handed: bool,
    at: Instant,
}

#[derive(Default)]
pub(super) struct Vivecraft {
    /// The channel and our version went to the server.
    hello_sent: bool,
    /// The server answered: it runs Vivecraft's plugin.
    server_has: bool,
    /// It asked for the VR data.
    wants_data: bool,
    /// The scales went once.
    scales_sent: bool,
    /// VR as last told.
    vr_told: Option<bool>,
    players: HashMap<u128, Relayed>,
}

/// A pose: where from the feet, then the orientation (w, x, y, z).
fn pose(w: &mut Writer, at: glam::Vec3, rotation: glam::Quat) {
    for v in [
        at.x, at.y, at.z, rotation.w, rotation.x, rotation.y, rotation.z,
    ] {
        w.f32(v);
    }
}

fn read_pose(r: &mut Reader) -> Option<[f32; 3]> {
    let at = [r.f32().ok()?, r.f32().ok()?, r.f32().ok()?];
    for _ in 0..4 {
        r.f32().ok()?;
    }
    Some(at)
}

impl Game<'_> {
    fn vivecraft_send(&self, data: Vec<u8>) {
        self.send(S::CustomPayload(CustomPayload {
            channel: CHANNEL.into(),
            data,
        }));
    }

    /// A new connection: nothing told yet.
    pub(super) fn vivecraft_reset(&mut self) {
        self.vivecraft = Vivecraft::default();
    }

    /// Once a tick on a server (not single player's own): say hello, then while in VR send the
    /// pose, and keep the relayed players' arms on their models.
    pub(super) fn tick_vivecraft(&mut self) {
        if self.remote.is_none() || self.integrated.is_some() || self.player.is_none() {
            return;
        }
        let vr_pose = horizon_client_render::android_runtime::xr_world_pose();
        let vr = vr_pose.is_some();
        if !self.vivecraft.hello_sent {
            self.vivecraft.hello_sent = true;
            // Plugin servers send on a channel only to clients that registered it.
            self.send(S::CustomPayload(CustomPayload {
                channel: "minecraft:register".into(),
                data: CHANNEL.as_bytes().to_vec(),
            }));
            let mut w = Writer::new();
            w.u8(id::VERSION);
            let kind = if vr { "VR" } else { "NONVR" };
            w.bytes(format!("{VERSION} {kind}\n{PROTOCOL}\n{PROTOCOL}").as_bytes());
            self.vivecraft_send(w.data);
            self.vivecraft.vr_told = Some(vr);
        }
        if !self.vivecraft.server_has {
            return;
        }
        if self.vivecraft.vr_told != Some(vr) {
            self.vivecraft.vr_told = Some(vr);
            let mut w = Writer::new();
            w.u8(id::IS_VR_ACTIVE);
            w.bool(vr);
            self.vivecraft_send(w.data);
        }
        if let Some((head, hands)) = vr_pose
            && self.vivecraft.wants_data
        {
            if !self.vivecraft.scales_sent {
                self.vivecraft.scales_sent = true;
                for payload in [id::WORLD_SCALE, id::HEIGHT] {
                    let mut w = Writer::new();
                    w.u8(payload);
                    w.f32(1.0);
                    self.vivecraft_send(w.data);
                }
            }
            let eye = self
                .player
                .as_ref()
                .map_or(1.62, |p| p.dimensions.eye_height);
            let eyes = glam::Vec3::new(0.0, eye, 0.0);
            let left_handed = horizon_client_render::xr_settings::main_hand_left();
            let mut w = Writer::new();
            w.u8(id::PLAYER_STATE);
            // Standing (not seated), the head, then each hand with the handedness before it.
            w.bool(false);
            pose(&mut w, eyes, head);
            for hand in hands {
                w.bool(left_handed);
                match hand {
                    Some(m) => {
                        let (_, rotation, at) = m.to_scale_rotation_translation();
                        pose(&mut w, eyes + at, rotation);
                    }
                    // A controller that doesn't track hangs at the side.
                    None => pose(&mut w, eyes - glam::Vec3::Y * 0.7, head),
                }
            }
            self.vivecraft_send(w.data);
        }
        self.vivecraft_arms();
    }

    /// A payload on `vivecraft:data` from the server.
    pub(super) fn vivecraft_packet(&mut self, data: &[u8]) {
        let mut r = Reader::new(data);
        let Ok(payload) = r.u8() else {
            return;
        };
        match payload {
            id::VERSION => {
                self.vivecraft.server_has = true;
                log::info!("Vivecraft: the server has its plugin");
            }
            id::REQUEST_DATA => self.vivecraft.wants_data = true,
            id::NETWORK_VERSION => {}
            id::UBER => {
                let Ok(uuid) = r.uuid() else { return };
                let Some(relayed) = read_state(&mut r) else {
                    return;
                };
                self.vivecraft.players.insert(uuid, relayed);
            }
            id::IS_VR_ACTIVE => {
                if let (Ok(false), Ok(uuid)) = (r.bool(), r.uuid()) {
                    self.vivecraft.players.remove(&uuid);
                }
            }
            _ => {}
        }
    }

    /// The relayed VR players' hands on their models; a player not heard from for a second
    /// drops back to the usual arms.
    fn vivecraft_arms(&mut self) {
        let now = Instant::now();
        self.vivecraft
            .players
            .retain(|_, p| now - p.at < Duration::from_secs(1));
        let Some(remote) = self.remote.as_ref() else {
            return;
        };
        let arms: HashMap<u32, [[f32; 3]; 2]> = self
            .vivecraft
            .players
            .iter()
            .filter_map(|(uuid, p)| {
                let id = remote.player_entity(*uuid)?;
                // The model's right arm first.
                let [main, off] = p.hands;
                Some((
                    id,
                    if p.left_handed {
                        [off, main]
                    } else {
                        [main, off]
                    },
                ))
            })
            .collect();
        for m in self.mobs.iter_mut() {
            m.extra.vr_hands = arms.get(&m.id).copied();
        }
    }
}

/// An uber packet's player state, after its UUID: standing or seated, the head, each hand with
/// the handedness before it; the full-body trackers (when more than the two scales follow) and
/// the scales are skipped.
fn read_state(r: &mut Reader) -> Option<Relayed> {
    r.bool().ok()?;
    read_pose(r)?;
    let left_handed = r.bool().ok()?;
    let main = read_pose(r)?;
    r.bool().ok()?;
    let off = read_pose(r)?;
    Some(Relayed {
        hands: [main, off],
        left_handed,
        at: Instant::now(),
    })
}
