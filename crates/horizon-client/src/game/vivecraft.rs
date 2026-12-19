//! Vivecraft's network (`vivecraft:data`), so VR players show as VR players on servers that run
//! Vivecraft's server plugin: this window says whether it plays in VR, sends its head and hands
//! each tick while it does, and keeps the other VR players' poses the server relays, which bend
//! their models' arms toward their hands (`Extra::vr_hands`). Written from the protocol's packet
//! layout only (the payload's first byte names it, floats are big-endian, quaternions w first);
//! no Vivecraft code.

use super::Game;
use super::lan::LanHost;
use horizon_protocol::buf::{Reader, Writer};
use horizon_protocol::packets::configuration::CustomPayload;
use horizon_protocol::packets::play::{Clientbound as C, Serverbound as S};
use std::collections::HashMap;
use std::time::{Duration, Instant};

pub(super) const CHANNEL: &str = "vivecraft:data";
/// What this client says it is, before ` VR` or ` NONVR` (no spaces in it).
const VERSION: &str = "Horizon-26.3-vr";
/// What a Horizon server says it is.
const SERVER_VERSION: &str = "Horizon-26.3-server";
/// The largest player state relayed: a head, two hands and a few full-body trackers.
const MAX_STATE: usize = 1024;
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
    /// Hosting (a dedicated server or Open to LAN): the guests that spoke the channel, by
    /// connection.
    guests: HashMap<u32, Guest>,
}

/// A guest on the channel, as the server keeps it to relay its pose.
struct Guest {
    vr: bool,
    world_scale: f32,
    height: f32,
}

/// Testing the relay without a headset: `HORIZON_VIVECRAFT_FAKE_POSE=1` makes this window a VR
/// player whose head looks ahead and whose hands are raised above it.
fn test_vr_pose() -> Option<(glam::Quat, [Option<glam::Mat4>; 2])> {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("HORIZON_VIVECRAFT_FAKE_POSE").is_some_and(|v| v == "1")) {
        return None;
    }
    let hand = |x: f32| Some(glam::Mat4::from_translation(glam::Vec3::new(x, 0.45, 0.1)));
    Some((glam::Quat::IDENTITY, [hand(-0.3), hand(0.3)]))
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
        let vr_pose =
            horizon_client_render::android_runtime::xr_world_pose().or_else(test_vr_pose);
        let vr = vr_pose.is_some();
        if !self.vivecraft.hello_sent {
            self.vivecraft.hello_sent = true;
            // Plugin servers send on a channel only to clients that registered it.
            self.send(S::CustomPayload(CustomPayload {
                channel: "minecraft:register".into(),
                data: format!("{CHANNEL}\0{}", super::video_screens::CHANNEL).into_bytes(),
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
                if self.vivecraft.players.insert(uuid, relayed).is_none() {
                    log::info!("Vivecraft: a VR player's pose arrived ({uuid:032x})");
                }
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

impl Game<'_> {
    /// Hosting: a guest's payload on `vivecraft:data`. A hello is answered (so the guest sends
    /// its VR data), and a VR guest's pose goes to the other guests on the channel in its level
    /// as an uber packet, its scales after it, as Vivecraft's server plugin relays them.
    pub(super) fn guest_vivecraft(&mut self, host: &mut LanHost, conn: u32, data: &[u8]) {
        let Some(guest) = host.hub.guest(conn) else {
            return;
        };
        self.vivecraft
            .guests
            .retain(|c, _| host.hub.guests.iter().any(|g| g.conn == *c));
        let mut r = Reader::new(data);
        let Ok(payload) = r.u8() else {
            return;
        };
        let reply = |payload: Vec<u8>| {
            guest.send(&C::CustomPayload(CustomPayload {
                channel: CHANNEL.into(),
                data: payload,
            }));
        };
        match payload {
            id::VERSION => {
                let hello = String::from_utf8_lossy(r.bytes(r.remaining()).unwrap_or_default());
                let vr = hello.lines().next().is_some_and(|l| l.ends_with(" VR"));
                log::info!("Vivecraft: {} joined with {:?}", guest.name, hello.lines().next());
                self.vivecraft.guests.insert(
                    conn,
                    Guest {
                        vr,
                        world_scale: 1.0,
                        height: 1.0,
                    },
                );
                let mut w = Writer::new();
                w.u8(id::VERSION);
                w.bytes(SERVER_VERSION.as_bytes());
                reply(w.data);
                let mut w = Writer::new();
                w.u8(id::NETWORK_VERSION);
                w.u8(PROTOCOL as u8);
                reply(w.data);
                reply(vec![id::REQUEST_DATA]);
            }
            id::IS_VR_ACTIVE => {
                let Ok(vr) = r.bool() else { return };
                if let Some(g) = self.vivecraft.guests.get_mut(&conn) {
                    g.vr = vr;
                }
                if !vr {
                    let mut w = Writer::new();
                    w.u8(id::IS_VR_ACTIVE);
                    w.bool(false);
                    w.uuid(guest.uuid);
                    self.vivecraft_relay(host, conn, w.data);
                }
            }
            id::WORLD_SCALE | id::HEIGHT => {
                let (Ok(v), Some(g)) = (r.f32(), self.vivecraft.guests.get_mut(&conn)) else {
                    return;
                };
                if v.is_finite() && v > 0.0 {
                    if payload == id::WORLD_SCALE {
                        g.world_scale = v;
                    } else {
                        g.height = v;
                    }
                }
            }
            id::PLAYER_STATE => {
                let Some(g) = self.vivecraft.guests.get(&conn).filter(|g| g.vr) else {
                    return;
                };
                let state = &data[1..];
                // Only a state that reads whole goes on.
                if state.len() > MAX_STATE || read_state(&mut Reader::new(state)).is_none() {
                    return;
                }
                let mut w = Writer::new();
                w.u8(id::UBER);
                w.uuid(guest.uuid);
                w.bytes(state);
                w.f32(g.world_scale);
                w.f32(g.height);
                self.vivecraft_relay(host, conn, w.data);
            }
            _ => {}
        }
    }

    /// Sends `data` on the channel to every other guest in `from`'s level that registered it.
    fn vivecraft_relay(&self, host: &LanHost, from: u32, data: Vec<u8>) {
        let Some(sender) = host.hub.guest(from) else {
            return;
        };
        let packet = C::CustomPayload(CustomPayload {
            channel: CHANNEL.into(),
            data,
        });
        for g in host.hub.guests.iter().filter(|g| {
            g.conn != from
                && g.dimension == sender.dimension
                && g.channels.iter().any(|c| c == CHANNEL)
        }) {
            g.send(&packet);
        }
    }
}
