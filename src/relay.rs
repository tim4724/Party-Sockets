use crate::{
    Config,
    metrics::Counters,
    protocol::{controller, room_code},
    socket::{Backlog, Peer, Text},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
    rc::Rc,
    time::Duration,
};
use tokio::time::Instant;

pub struct Relay {
    pub rooms: HashMap<String, Room>,
    pub counters: Counters,
    pub draining: bool,
    pub queued: Rc<Backlog>,
    pub started: Instant,
    slots: usize,
}

impl Default for Relay {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            rooms: HashMap::new(),
            counters: Counters::default(),
            draining: false,
            queued: Rc::default(),
            slots: 0,
        }
    }
}

pub struct Room {
    pub limit: u64,
    pub origin: String,
    pub url: Option<String>,
    // Only online peers participate in fanout. Historical IDs stay stable
    // through reconnects without leaving holes in the active set.
    pub active: BTreeMap<usize, Rc<Peer>>,
    ids: HashMap<ClientKey, usize>,
    state: Option<Text>,
    expires: Option<Instant>,
}

pub struct Slot {
    code: String,
    index: usize,
    prefix: Box<str>,
}

impl Slot {
    fn new(code: String, index: usize) -> Self {
        let prefix = format!(r#"{{"type":"message","from":{index},"data":"#).into_boxed_str();
        Self {
            code,
            index,
            prefix,
        }
    }
}

impl Room {
    fn broadcast(&self, except: Option<usize>, text: Text) {
        for (&index, peer) in &self.active {
            if Some(index) != except {
                peer.text(text.clone());
            }
        }
    }

    fn remember(&mut self, client: ClientKey) -> usize {
        let index = self.ids.len();
        self.ids.insert(client, index);
        index
    }

    pub fn info(&self) -> Value {
        let mut info =
            json!({"clients":self.active.len(),"maxClients":self.limit,"origin":self.origin});
        if let Some(url) = &self.url {
            info["url"] = json!(url);
        }
        info
    }
}

// A clientId is a bearer secret. Store fixed-size digests so large IDs
// cannot pin large buffers in a room after a disconnect. Never reuse slots.
type ClientKey = [u8; 32];
const MAX_ROOM_SLOTS: usize = 8192;
const MAX_SLOTS: usize = 262_144; // 32 MiB at 128 bytes per map entry

fn integer(v: &Value) -> Option<u64> {
    safe_number(v.as_f64()?)
}
fn safe_number(n: f64) -> Option<u64> {
    (n.fract() == 0. && (0.0..=9_007_199_254_740_991.).contains(&n)).then_some(n as u64)
}

// On the hot path validate and borrow the JSON payload without building a
// tree. Missing "to" means broadcast, explicit null is an invalid target.
#[derive(Deserialize)]
struct Envelope<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(borrow, default, deserialize_with = "present")]
    to: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "present")]
    data: Option<&'a RawValue>,
}
fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<&'de RawValue>, D::Error> {
    <&RawValue>::deserialize(d).map(Some)
}

// The limit applies to JSON.stringify(data), not whitespace or the
// sender's numeric spelling. In particular 1.0 counts as one byte.
fn snapshot_json(value: &Value) -> String {
    struct JsNumbers;
    impl serde_json::ser::Formatter for JsNumbers {
        fn write_f64<W: ?Sized + std::io::Write>(
            &mut self,
            w: &mut W,
            n: f64,
        ) -> std::io::Result<()> {
            w.write_all(ryu_js::Buffer::new().format_finite(n).as_bytes())
        }
        fn write_i64<W: ?Sized + std::io::Write>(
            &mut self,
            w: &mut W,
            n: i64,
        ) -> std::io::Result<()> {
            self.write_f64(w, n as f64)
        }
        fn write_u64<W: ?Sized + std::io::Write>(
            &mut self,
            w: &mut W,
            n: u64,
        ) -> std::io::Result<()> {
            self.write_f64(w, n as f64)
        }
    }
    let mut output = Vec::new();
    value
        .serialize(&mut serde_json::Serializer::with_formatter(
            &mut output,
            JsNumbers,
        ))
        .unwrap();
    String::from_utf8(output).unwrap()
}

impl Relay {
    pub fn message(&mut self, cfg: &Config, peer: &Rc<Peer>, slot: &mut Option<Slot>, input: &str) {
        // A read already pending in select! may win after another task has
        // replaced this socket. Revoke its authority before dispatch.
        if peer.is_closing() {
            return;
        }
        let envelope = if slot.is_some() && input.trim_start().starts_with('{') {
            serde_json::from_str::<Envelope>(input).ok()
        } else {
            None
        };
        if let (Some(s), Some(Envelope { kind, data, to })) = (slot.as_ref(), envelope.as_ref())
            && kind == "send"
        {
            let target = to.map(|v| {
                // Ordinary peer indices are short unsigned decimal integers.
                // Keep integral JSON floats and exponents compatible with Bun.
                v.get()
                    .parse::<u64>()
                    .ok()
                    .filter(|n| *n <= 9_007_199_254_740_991)
                    .or_else(|| {
                        serde_json::from_str::<f64>(v.get())
                            .ok()
                            .and_then(safe_number)
                    })
            });
            return self.send(peer, s, target, data.map(RawValue::get));
        }
        let Ok(msg) = serde_json::from_str::<Value>(input) else {
            // RawValue validates JSON without building a recursive tree.
            // Retain valid deeply nested data and escaped lone surrogates
            // that cannot be represented by serde_json::Value.
            if let (Some(s), Some(Envelope { kind, data, .. })) = (slot.as_ref(), envelope)
                && kind == "set_state"
            {
                return self.set_state(peer, s, data.map(RawValue::get));
            }
            return peer.error("Invalid JSON");
        };
        let Some(kind) = msg["type"].as_str() else {
            return peer.error("Expected an object with a string type");
        };
        match kind {
            "create" | "join" => {
                if kind == "create" && self.draining {
                    return peer.error("Server draining");
                }
                if slot.is_some() {
                    return peer.error("Already in a room");
                }
                let Some(id) = msg["clientId"].as_str().filter(|s| !s.is_empty()) else {
                    return peer.error("clientId is required");
                };
                if kind == "create" {
                    self.create(cfg, peer, slot, id, &msg);
                } else {
                    self.join(peer, slot, id, &msg);
                }
            }
            "send" | "set_state" | "close_room" => {
                let Some(s) = slot else {
                    return peer.error("Not in a room");
                };
                if kind == "send" {
                    return self.send(
                        peer,
                        s,
                        msg.get("to").map(integer),
                        msg.get("data").map(Value::to_string).as_deref(),
                    );
                }
                if kind == "close_room" {
                    if s.index != 0 {
                        return peer.error("Only the host can close the room");
                    }
                    return self.close_room(&s.code);
                }
                self.set_state(peer, s, msg.get("data").map(snapshot_json).as_deref());
            }
            _ => peer.error("Unknown message type"),
        }
    }

    fn set_state(&mut self, peer: &Peer, s: &Slot, data: Option<&str>) {
        if s.index != 0 {
            return peer.error("Only the host can set state");
        }
        let Some(data) = data else {
            return peer.error("State data is required");
        };
        if data.len() > 16384 {
            return peer.error("State too large");
        }
        let Some(room) = self.rooms.get_mut(&s.code) else {
            return peer.error("Room not found");
        };
        let state = Text::frame(&[r#"{"type":"state","data":"#, data, "}"]);
        if !self.queued.can_send(&state, room.active.len() - 1) {
            return peer.error("Server busy");
        }
        room.state = Some(state.clone());
        room.broadcast(Some(0), state);
    }

    fn create(
        &mut self,
        cfg: &Config,
        peer: &Rc<Peer>,
        slot: &mut Option<Slot>,
        id: &str,
        msg: &Value,
    ) {
        let Some(limit) = integer(&msg["maxClients"]).filter(|n| *n > 0) else {
            return peer.error("maxClients must be a positive safe integer");
        };
        let code = loop {
            let code = room_code(cfg.region_idx);
            if !self.rooms.contains_key(&code) {
                break code;
            }
        };
        let url = match msg.get("url") {
            None => None,
            Some(Value::String(s)) => match controller(s, &code, &cfg.instance) {
                Ok(url) => Some(url),
                Err(e) => return peer.error(&e),
            },
            Some(_) => return peer.error("url must be a string"),
        };
        if self.slots >= MAX_SLOTS {
            return peer.error("Server full");
        }
        let mut reply = json!({"type":"created","room":code,"instance":cfg.instance,
                        "region":cfg.region,"index":0});
        if let Some(url) = &url {
            reply["url"] = json!(url);
        }
        let mut room = Room {
            limit,
            origin: peer.origin.clone(),
            url,
            active: BTreeMap::from([(0, peer.clone())]),
            ids: HashMap::new(),
            state: None,
            expires: None,
        };
        room.remember(Sha256::digest(id).into());
        self.slots += 1;
        self.counters.origin(&peer.origin).rooms += 1;
        self.rooms.insert(code.clone(), room);
        *slot = Some(Slot::new(code, 0));
        peer.text(reply.to_string().into());
    }

    fn join(&mut self, peer: &Rc<Peer>, slot: &mut Option<Slot>, id: &str, msg: &Value) {
        let Some(code) = msg["room"].as_str().filter(|s| !s.is_empty()) else {
            return peer.error("room is required");
        };
        let Some(room) = self.rooms.get_mut(code) else {
            return peer.error("Room not found");
        };
        let key: ClientKey = Sha256::digest(id).into();
        let existing = room.ids.get(&key).copied();
        if room.active.len() as u64 >= room.limit
            && !existing.is_some_and(|i| room.active.contains_key(&i))
        {
            return peer.error("Room is full");
        }
        let index = match existing {
            Some(i) => i,
            None => {
                if room.ids.len() >= MAX_ROOM_SLOTS {
                    return peer.error("Room slot limit reached");
                }
                if self.slots >= MAX_SLOTS {
                    return peer.error("Server full");
                }
                self.slots += 1;
                room.remember(key)
            }
        };
        let old = room.active.insert(index, peer.clone());
        if index == 0 {
            room.expires = None;
        }
        *slot = Some(Slot::new(code.into(), index));
        let peers: Vec<_> = room.active.keys().filter(|&&i| i != index).collect();
        let mut reply = json!({"type":"joined","room":code,"index":index,"peers":peers});
        if let Some(url) = &room.url {
            reply["url"] = json!(url);
        }
        peer.text(reply.to_string().into());
        if let Some(state) = &room.state {
            peer.text(state.clone());
        }
        if let Some(old) = old {
            old.close(4000, "replaced");
        } else {
            room.broadcast(
                Some(index),
                format!(r#"{{"type":"peer_joined","index":{index}}}"#).into(),
            );
        }
    }

    fn send(&self, peer: &Peer, s: &Slot, target: Option<Option<u64>>, data: Option<&str>) {
        let Some(room) = self.rooms.get(&s.code) else {
            return peer.error("Room not found");
        };
        let index = s.index;
        let recipient = match target {
            None => None,
            Some(to) => match to.and_then(|i| room.active.get(&(i as usize))) {
                Some(recipient) => Some(recipient),
                None => return peer.error("Target peer not found"),
            },
        };
        let payload = match data {
            Some(data) => Text::frame(&[&s.prefix, data, "}"]),
            None => format!(r#"{{"type":"message","from":{index}}}"#).into(),
        };
        let count = if recipient.is_some() {
            1
        } else {
            room.active.len() - 1
        };
        if !self.queued.can_send(&payload, count) {
            return peer.error("Server busy");
        }
        match recipient {
            Some(peer) => peer.text(payload),
            None => room.broadcast(Some(index), payload),
        }
    }

    pub fn leave(&mut self, peer: &Rc<Peer>, slot: Slot) {
        let Slot { code, index, .. } = slot;
        let Some(room) = self.rooms.get_mut(&code) else {
            return;
        };
        // A replaced socket can finish closing after its replacement joined.
        if !room.active.get(&index).is_some_and(|p| Rc::ptr_eq(p, peer)) {
            return;
        }
        room.active.remove(&index);
        if room.active.is_empty() {
            return self.close_room(&code);
        }
        if index == 0 {
            room.expires = Some(Instant::now() + Duration::from_secs(120));
        }
        room.broadcast(
            None,
            format!(r#"{{"type":"peer_left","index":{index}}}"#).into(),
        );
    }

    fn close_room(&mut self, code: &str) {
        if let Some(room) = self.rooms.remove(code) {
            self.slots -= room.ids.len();
            for peer in room.active.values() {
                peer.close(4001, "room closed");
            }
        }
    }

    pub fn expire(&mut self, now: Instant) {
        let expired: Vec<_> = self
            .rooms
            .iter()
            .filter(|(_, r)| r.expires.is_some_and(|t| t <= now))
            .map(|(code, _)| code.clone())
            .collect();
        for code in expired {
            self.close_room(&code);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_history_is_bounded_per_room_and_reconnects_still_work() {
        let cfg = Config::load();
        let mut relay = Relay::default();
        let peer = |relay: &Relay| Rc::new(Peer::new("game".into(), relay.queued.clone()));
        let host = peer(&relay);
        let mut owner = None;
        let id = "x".repeat(1024 * 1024);
        let create = json!({"type":"create","clientId":id,"maxClients":2});
        relay.message(&cfg, &host, &mut owner, &create.to_string());
        let code = owner.unwrap().code;
        let room = relay.rooms.get_mut(&code).unwrap();
        assert_eq!(room.ids.len(), 1);
        assert_eq!(std::mem::size_of_val(room.ids.keys().next().unwrap()), 32);
        for i in 1..MAX_ROOM_SLOTS {
            room.remember(Sha256::digest(i.to_le_bytes()).into());
            relay.slots += 1;
        }
        let mut slot = None;
        let join = |client: &str| json!({"type":"join","clientId":client,"room":code}).to_string();
        let guest = peer(&relay);
        relay.message(&cfg, &guest, &mut slot, &join("new"));
        assert!(slot.is_none());
        relay.message(&cfg, &guest, &mut slot, &join(&id));
        assert_eq!(slot.unwrap().index, 0);
        assert!(host.is_closing());
        let mut other = None;
        let second = peer(&relay);
        relay.message(&cfg, &second, &mut other, &create.to_string());
        assert_eq!(relay.rooms.len(), 2);
        relay.close_room(&code);
        assert_eq!(relay.slots, 1);
    }

    #[test]
    fn pending_read_from_replaced_host_cannot_close_the_room() {
        let cfg = Config::load();
        let mut relay = Relay::default();
        let old = Rc::new(Peer::new("game".into(), relay.queued.clone()));
        let new = Rc::new(Peer::new("game".into(), relay.queued.clone()));
        let mut stale = None;
        let mut current = None;
        relay.message(
            &cfg,
            &old,
            &mut stale,
            r#"{"type":"create","clientId":"host","maxClients":1}"#,
        );
        let code = stale.as_ref().unwrap().code.clone();
        let join = json!({"type":"join","clientId":"host","room":code});
        relay.message(&cfg, &new, &mut current, &join.to_string());
        relay.message(&cfg, &old, &mut stale, r#"{"type":"close_room"}"#);
        relay.leave(&old, stale.unwrap());
        assert!(Rc::ptr_eq(&relay.rooms[&code].active[&0], &new));
        relay.message(&cfg, &new, &mut current, r#"{"type":"close_room"}"#);
        assert!(relay.rooms.is_empty());
    }

    #[test]
    fn reclaim_cancels_expiry_and_next_disconnect_rearms_it() {
        let cfg = Config::load();
        let mut relay = Relay::default();
        let host = Rc::new(Peer::new("game".into(), relay.queued.clone()));
        let guest = Rc::new(Peer::new("game".into(), relay.queued.clone()));
        let mut creator = None;
        let mut player = None;
        relay.message(
            &cfg,
            &host,
            &mut creator,
            r#"{"type":"create","clientId":"host","maxClients":2}"#,
        );
        let code = creator.as_ref().unwrap().code.clone();
        let join = |id: &str| json!({"type":"join","clientId":id,"room":code}).to_string();
        relay.message(&cfg, &guest, &mut player, &join("guest"));
        relay.leave(&host, creator.take().unwrap());
        let original = relay.rooms[&code].expires.unwrap();
        relay.expire(original - Duration::from_millis(1));
        relay.message(&cfg, &host, &mut creator, &join("host"));
        relay.expire(original);
        assert_eq!(relay.rooms[&code].active.len(), 2);
        relay.leave(&host, creator.unwrap());
        relay.expire(original + Duration::from_secs(120));
        assert!(relay.rooms.is_empty());
        assert_eq!(relay.slots, 0);
    }
}
