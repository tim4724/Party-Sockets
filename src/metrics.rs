use crate::{Config, relay::Relay};
use std::{collections::HashMap, fmt::Write};

const MAX_ORIGINS: usize = 100;
const OTHER: &str = "__other__";

#[derive(Default)]
pub struct Counts {
    pub connections: usize,
    pub rooms: usize,
}

#[derive(Default)]
pub struct Counters {
    pub replay_failures: u64,
    pub discovery_failures: u64,
    tracked: HashMap<String, Counts>,
    overflow: Counts,
}

impl Counters {
    pub fn origin(&mut self, origin: &str) -> &mut Counts {
        if origin == OTHER
            || (self.tracked.len() >= MAX_ORIGINS && !self.tracked.contains_key(origin))
        {
            return &mut self.overflow;
        }
        self.tracked.entry(origin.into()).or_default()
    }
}

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

pub fn render(cfg: &Config, relay: &Relay) -> String {
    let mut out = String::new();
    let mut clients = 0;
    let mut live: HashMap<&str, Counts> = HashMap::new();
    for room in relay.rooms.values() {
        let c = live.entry(&room.origin).or_default();
        c.connections += room.active.len();
        clients += room.active.len();
        c.rooms += 1;
    }
    let counters = &relay.counters;
    for key in counters.tracked.keys() {
        live.entry(key).or_default();
    }
    let mut other = live.remove(OTHER).unwrap_or_default();
    let mut ranked: Vec<_> = live.into_iter().collect();
    ranked.sort_unstable_by_key(|(name, c)| (std::cmp::Reverse(c.connections), *name));
    for (_, v) in ranked.drain(MAX_ORIGINS.min(ranked.len())..) {
        other.connections += v.connections;
        other.rooms += v.rooms;
    }
    if other.rooms > 0 {
        ranked.push((OTHER, other));
    }
    let mut cumulative: Vec<_> = counters
        .tracked
        .iter()
        .map(|(k, v)| (k.as_str(), v))
        .collect();
    if counters.overflow.connections > 0 {
        cumulative.push((OTHER, &counters.overflow));
    }

    let instance = if cfg.instance.is_empty() {
        "local"
    } else {
        &cfg.instance
    };
    let region = if cfg.region.is_empty() {
        "local".into()
    } else {
        cfg.region.to_uppercase()
    };
    let labels = format!(
        r#"instance="{}",region="{}",version="{}""#,
        escape(instance),
        escape(&region),
        env!("CARGO_PKG_VERSION")
    );
    macro_rules! metric {
        ($name:literal,$kind:literal,$help:literal,$value:expr) => {
            writeln!(
                out,
                concat!(
                    "# HELP ",
                    $name,
                    " ",
                    $help,
                    "\n# TYPE ",
                    $name,
                    " ",
                    $kind,
                    "\n",
                    $name,
                    "{{{}}} {}"
                ),
                labels, $value
            )
            .unwrap();
        };
    }
    metric!(
        "party_sockets_clients",
        "gauge",
        "Live WebSocket clients",
        clients
    );
    metric!(
        "party_sockets_rooms",
        "gauge",
        "Live rooms",
        relay.rooms.len()
    );
    metric!(
        "party_sockets_discovery_failures_total",
        "counter",
        "Room searches rejected or unresolved after peer discovery",
        counters.discovery_failures
    );
    metric!(
        "party_sockets_replay_failures_total",
        "counter",
        "Requests returned by Fly after a failed replay",
        counters.replay_failures
    );
    metric!(
        "party_sockets_origins_tracked",
        "gauge",
        "Origins with individual counters since boot",
        counters.tracked.len()
    );
    for (name, kind, rooms) in [
        ("party_sockets_clients_by_origin", "gauge", false),
        ("party_sockets_rooms_by_origin", "gauge", true),
        ("party_sockets_connections_total", "counter", false),
        ("party_sockets_rooms_created_total", "counter", true),
    ] {
        writeln!(
            out,
            "# HELP {name} {} by origin\n# TYPE {name} {kind}",
            if rooms { "Rooms" } else { "Connections" }
        )
        .unwrap();
        let mut sample = |origin: &str, c: &Counts| {
            writeln!(
                out,
                r#"{name}{{{labels},origin="{}"}} {}"#,
                escape(origin),
                if rooms { c.rooms } else { c.connections }
            )
            .unwrap();
        };
        if kind == "gauge" {
            for (origin, c) in &ranked {
                sample(origin, c);
            }
        } else {
            for (origin, c) in &cumulative {
                sample(origin, c);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overflow_counters_are_stable_when_activity_changes() {
        let mut counters = Counters::default();
        for i in 0..MAX_ORIGINS {
            counters.origin(&i.to_string()).connections += 1;
        }
        counters.origin("later").connections += 1;
        counters.origin("0").rooms += 1;
        counters.origin("later").rooms += 1;
        counters.origin(OTHER).connections += 1;
        assert_eq!(counters.tracked.len(), MAX_ORIGINS);
        assert_eq!(counters.tracked["0"].rooms, 1);
        assert_eq!(counters.overflow.rooms, 1);
        assert_eq!(counters.overflow.connections, 2);
        assert!(!counters.tracked.contains_key("later"));
    }
}
