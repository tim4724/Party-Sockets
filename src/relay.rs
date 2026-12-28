use crate::{
    Config,
    metrics::Counters,
    protocol::{controller, room_code},
    socket::{Backlog, Peer, Text},
};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
    rc::Rc,
    time::Duration,
};
use tokio::time::Instant;

#[derive(Default)]
pub struct Relay {
    pub rooms: HashMap<String, Room>,
    pub counters: Counters,
    pub draining: bool,
    pub queued: Rc<Backlog>,
    slots: usize,
    empty_rooms: usize,
    idle_since: Option<Instant>,
}

pub struct Room {
    limit: u64,
    pub origin: String,
    url: Option<String>,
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

    fn expired(&self, now: impl FnOnce() -> Instant) -> bool {
        // Avoid a clock read on every message while the host is connected.
        self.expires.is_some_and(|deadline| deadline <= now())
    }

    fn info(&self) -> Value {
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
const HOST_GRACE: Duration = Duration::from_secs(120);
const EMPTY_GRACE: Duration = Duration::from_secs(30);
// Open connections do not bound empty rooms. Each can retain a 16 KiB state.
const MAX_EMPTY_ROOMS: usize = 1024;

// Only a plain JSON integer, so 1.0 and 1e0 are rejected.
fn integer(raw: &RawValue) -> Option<u64> {
    raw.get().parse().ok().filter(|n| *n < 1 << 53)
}

#[derive(Deserialize)]
struct JsonString<'a>(#[serde(borrow)] Cow<'a, str>);

fn string(raw: &RawValue) -> Option<Cow<'_, str>> {
    serde_json::from_str::<JsonString>(raw.get())
        .ok()
        .map(|s| s.0)
}

// Keep all values borrowed, including explicit null. Only decode fields used
// by this operation. As in JSON.parse, the last occurrence of a key wins.
#[derive(Default)]
struct Envelope<'a> {
    kind: Option<&'a RawValue>,
    to: Option<&'a RawValue>,
    data: Option<&'a RawValue>,
    client_id: Option<&'a RawValue>,
    room: Option<&'a RawValue>,
    max_clients: Option<&'a RawValue>,
    url: Option<&'a RawValue>,
}

struct Fields;
impl<'de> serde::de::Visitor<'de> for Fields {
    type Value = Envelope<'de>;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a message object")
    }

    fn visit_map<M: serde::de::MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        let mut msg = Envelope::default();
        while let Some(JsonString(key)) = map.next_key()? {
            let value = Some(map.next_value::<&RawValue>()?);
            match key.as_ref() {
                "type" => msg.kind = value,
                "to" => msg.to = value,
                "data" => msg.data = value,
                "clientId" => msg.client_id = value,
                "room" => msg.room = value,
                "maxClients" => msg.max_clients = value,
                "url" => msg.url = value,
                _ => (),
            }
        }
        Ok(msg)
    }
}

fn envelope(input: &str) -> Result<Envelope<'_>, &'static str> {
    use serde::Deserializer;
    let mut de = serde_json::Deserializer::from_str(input);
    match de.deserialize_map(Fields) {
        Ok(msg) if de.end().is_ok() => Ok(msg),
        Err(e) if e.is_data() && serde_json::from_str::<&RawValue>(input).is_ok() => {
            Err("Expected an object with a string type")
        }
        _ => Err("Invalid JSON"),
    }
}

impl Relay {
    pub fn room_info(&self, code: &str) -> Option<Value> {
        let room = self.rooms.get(code)?;
        (!room.expired(Instant::now)).then(|| room.info())
    }

    pub fn message(&mut self, cfg: &Config, peer: &Rc<Peer>, slot: &mut Option<Slot>, input: &str) {
        // A read already pending in select! may win after another task has
        // replaced this socket. Revoke its authority before dispatch.
        if peer.is_closing() {
            return;
        }
        let msg = match envelope(input) {
            Ok(msg) => msg,
            Err(error) => return peer.error(error),
        };
        let Some(kind) = msg.kind.and_then(string) else {
            return peer.error("Expected an object with a string type");
        };
        match kind.as_ref() {
            "create" | "join" => {
                if kind == "create" && self.draining {
                    return peer.error("Server draining");
                }
                if slot.is_some() {
                    return peer.error("Already in a room");
                }
                let Some(id) = msg.client_id.and_then(string).filter(|s| !s.is_empty()) else {
                    return peer.error("clientId is required");
                };
                if kind == "create" {
                    self.create(cfg, peer, slot, &id, &msg);
                } else {
                    self.join(peer, slot, &id, &msg);
                }
            }
            "send" | "set_state" | "close_room" => {
                let Some(s) = slot else {
                    return peer.error("Not in a room");
                };
                match kind.as_ref() {
                    "send" => self.send(peer, s, msg.to.map(integer), msg.data.map(RawValue::get)),
                    "set_state" => self.set_state(peer, s, msg.data),
                    _ if s.index != 0 => peer.error("Only the host can close the room"),
                    _ => self.close_room(&s.code),
                }
            }
            _ => peer.error("Unknown message type"),
        }
    }

    fn set_state(&mut self, peer: &Peer, s: &Slot, data: Option<&RawValue>) {
        if s.index != 0 {
            return peer.error("Only the host can set state");
        }
        let Some(raw) = data else {
            return peer.error("State data is required");
        };
        // Retained and replayed exactly as the host sent it, like `send`.
        let data = raw.get();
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
        msg: &Envelope<'_>,
    ) {
        let Some(limit) = msg.max_clients.and_then(integer).filter(|n| *n > 0) else {
            return peer.error("maxClients must be a positive safe integer");
        };
        let code = loop {
            let code = room_code(cfg.region_idx);
            if !self.rooms.contains_key(&code) {
                break code;
            }
        };
        let url = match msg.url.map(string) {
            None => None,
            Some(Some(s)) => match controller(&s, &code, &cfg.instance) {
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

    fn join(&mut self, peer: &Rc<Peer>, slot: &mut Option<Slot>, id: &str, msg: &Envelope<'_>) {
        let Some(code) = msg.room.and_then(string).filter(|s| !s.is_empty()) else {
            return peer.error("room is required");
        };
        let code = code.as_ref();
        let Some(room) = self.rooms.get_mut(code) else {
            return peer.error("Room not found");
        };
        // A join can arrive between the deadline and the next cleanup tick.
        if room.expired(Instant::now) {
            self.close_room(code);
            return peer.error("Room not found");
        }
        let key: ClientKey = Sha256::digest(id).into();
        let existing = room.ids.get(&key).copied();
        // An absent host keeps its seat. Losing it to a guest would end the game.
        let reserved = existing != Some(0) && !room.active.contains_key(&0);
        if (room.active.len() + usize::from(reserved)) as u64 >= room.limit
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
        let was_empty = room.active.is_empty();
        if was_empty {
            self.empty_rooms -= 1;
        }
        if index == 0 {
            room.expires = None;
        } else if was_empty {
            room.expires = Some(Instant::now() + HOST_GRACE);
        }
        let old = room.active.insert(index, peer.clone());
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

    fn send(&mut self, peer: &Peer, s: &Slot, target: Option<Option<u64>>, data: Option<&str>) {
        let Some(room) = self.rooms.get(&s.code) else {
            return peer.error("Room not found");
        };
        if room.expired(Instant::now) {
            return self.close_room(&s.code);
        }
        let index = s.index;
        let recipient = match target {
            None if room.active.len() == 1 => return,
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
        if room.expired(Instant::now) {
            return self.close_room(&code);
        }
        room.active.remove(&index);
        if room.active.is_empty() {
            room.expires = Some(Instant::now() + EMPTY_GRACE);
            self.empty_rooms += 1;
            if self.empty_rooms > MAX_EMPTY_ROOMS {
                self.close_room(&code);
            }
            return;
        }
        if index == 0 {
            room.expires = Some(Instant::now() + HOST_GRACE);
        }
        room.broadcast(
            None,
            format!(r#"{{"type":"peer_left","index":{index}}}"#).into(),
        );
    }

    fn close_room(&mut self, code: &str) {
        if let Some(room) = self.rooms.remove(code) {
            // A whole game can start and finish between two cleanup ticks.
            if self.rooms.is_empty() {
                self.idle_since = Some(Instant::now());
            }
            self.slots -= room.ids.len();
            if room.active.is_empty() {
                self.empty_rooms -= 1;
            }
            for peer in room.active.values() {
                peer.close(4001, "room closed");
            }
        }
    }

    fn expire(&mut self, now: Instant) {
        let expired: Vec<_> = self
            .rooms
            .iter()
            .filter(|(_, r)| r.expired(|| now))
            .map(|(code, _)| code.clone())
            .collect();
        for code in expired {
            self.close_room(&code);
        }
    }

    /// Expire rooms and stop only when the last close frame has drained.
    pub fn tick(&mut self, now: Instant, idle_exit: Option<Duration>) -> bool {
        self.expire(now);
        if !self.rooms.is_empty() {
            return false;
        }
        let since = *self.idle_since.get_or_insert(now);
        let idle = idle_exit.is_some_and(|limit| now - since >= limit);
        (self.draining || idle) && self.queued.drained()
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

    #[tokio::test(start_paused = true)]
    async fn lookup_and_join_respect_deadlines_before_the_next_tick() {
        let cfg = Config::load();
        for grace in [EMPTY_GRACE, HOST_GRACE] {
            let mut relay = Relay::default();
            let host = Rc::new(Peer::new("game".into(), relay.queued.clone()));
            let guest = Rc::new(Peer::new("game".into(), relay.queued.clone()));
            let mut slot = None;
            relay.message(
                &cfg,
                &host,
                &mut slot,
                r#"{"type":"create","clientId":"host","maxClients":2}"#,
            );
            let code = slot.as_ref().unwrap().code.clone();
            let join = |id: &str| json!({"type":"join","clientId":id,"room":code}).to_string();
            if grace == HOST_GRACE {
                relay.message(&cfg, &guest, &mut None, &join("guest"));
            }
            relay.leave(&host, slot.take().unwrap());
            tokio::time::advance(grace - Duration::from_millis(1)).await;
            assert!(relay.room_info(&code).is_some());
            tokio::time::advance(Duration::from_millis(1)).await;
            assert!(relay.room_info(&code).is_none());
            relay.message(&cfg, &host, &mut slot, &join("host"));
            assert!(slot.is_none());
            assert!(relay.rooms.is_empty());
            assert_eq!(relay.empty_rooms, 0);
            assert_eq!(relay.slots, 0);
            assert_eq!(guest.is_closing(), grace == HOST_GRACE);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn guests_cannot_send_after_the_host_deadline_before_the_next_tick() {
        let cfg = Config::load();
        let mut relay = Relay::default();
        let peer = || Rc::new(Peer::new("game".into(), relay.queued.clone()));
        let (host, sender, recipient) = (peer(), peer(), peer());
        let mut owner = None;
        relay.message(
            &cfg,
            &host,
            &mut owner,
            r#"{"type":"create","clientId":"host","maxClients":3}"#,
        );
        let owner = owner.unwrap();
        let join = |id: &str| json!({"type":"join","clientId":id,"room":owner.code}).to_string();
        let mut slot = None;
        relay.message(&cfg, &sender, &mut slot, &join("sender"));
        relay.message(&cfg, &recipient, &mut None, &join("recipient"));
        relay.leave(&host, owner);

        let send = r#"{"type":"send","to":2,"data":"move"}"#;
        tokio::time::advance(HOST_GRACE - Duration::from_millis(1)).await;
        relay.message(&cfg, &sender, &mut slot, send);
        assert!(!sender.is_closing() && !recipient.is_closing());
        tokio::time::advance(Duration::from_millis(1)).await;
        relay.message(&cfg, &sender, &mut slot, send);
        assert!(sender.is_closing() && recipient.is_closing());
        assert!(relay.rooms.is_empty());
        assert_eq!(relay.slots, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_room_between_ticks_resets_the_idle_timer() {
        let cfg = Config::load();
        let mut relay = Relay::default();
        let timeout = Duration::from_secs(10);
        assert!(!relay.tick(Instant::now(), Some(timeout)));
        tokio::time::advance(timeout).await;
        let host = Rc::new(Peer::new("game".into(), relay.queued.clone()));
        let mut slot = None;
        relay.message(
            &cfg,
            &host,
            &mut slot,
            r#"{"type":"create","clientId":"host","maxClients":1}"#,
        );
        relay.message(&cfg, &host, &mut slot, r#"{"type":"close_room"}"#);
        drop(host);
        tokio::time::advance(timeout - Duration::from_millis(1)).await;
        assert!(!relay.tick(Instant::now(), Some(timeout)));
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(relay.tick(Instant::now(), Some(timeout)));
    }

    #[tokio::test(start_paused = true)]
    async fn empty_room_waits_briefly_and_a_returning_guest_waits_for_the_host() {
        let cfg = Config::load();
        let mut relay = Relay::default();
        let peer = Rc::new(Peer::new("game".into(), relay.queued.clone()));
        let create = r#"{"type":"create","clientId":"host","maxClients":2}"#;
        let mut slot = None;
        relay.message(&cfg, &peer, &mut slot, create);
        let code = slot.as_ref().unwrap().code.clone();
        relay.leave(&peer, slot.take().unwrap());
        tokio::time::advance(EMPTY_GRACE - Duration::from_secs(1)).await;
        relay.expire(Instant::now());

        let join = json!({"type":"join","clientId":"guest","room":code}).to_string();
        // A draining relay still lets players back in.
        relay.draining = true;
        relay.message(&cfg, &peer, &mut slot, &join);
        relay.draining = false;
        assert_eq!(
            relay.rooms[&code].expires,
            Some(Instant::now() + HOST_GRACE)
        );
        tokio::time::advance(HOST_GRACE - Duration::from_secs(1)).await;
        relay.expire(Instant::now());
        relay.leave(&peer, slot.take().unwrap());
        tokio::time::advance(EMPTY_GRACE - Duration::from_secs(1)).await;
        relay.expire(Instant::now());
        assert!(relay.rooms.contains_key(&code));
        tokio::time::advance(Duration::from_secs(1)).await;
        relay.expire(Instant::now());
        assert!(relay.rooms.is_empty());

        for _ in 0..MAX_EMPTY_ROOMS + 1 {
            relay.message(&cfg, &peer, &mut slot, create);
            relay.leave(&peer, slot.take().unwrap());
        }
        assert_eq!(relay.rooms.len(), MAX_EMPTY_ROOMS);
        assert_eq!(relay.slots, MAX_EMPTY_ROOMS);
        assert_eq!(relay.empty_rooms, MAX_EMPTY_ROOMS);
        let code = relay.rooms.keys().next().unwrap().clone();
        let join = json!({"type":"join","clientId":"host","room":code}).to_string();
        relay.message(&cfg, &peer, &mut slot, &join);
        assert_eq!(relay.empty_rooms, MAX_EMPTY_ROOMS - 1);
        tokio::time::advance(EMPTY_GRACE).await;
        relay.expire(Instant::now());
        assert_eq!(relay.empty_rooms, 0);
        assert_eq!(relay.slots, 1);
        assert!(relay.rooms.contains_key(&code));
    }
}
