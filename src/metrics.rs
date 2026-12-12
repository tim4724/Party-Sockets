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

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn heap_bytes() -> usize {
    // SAFETY: mallinfo2 has no arguments and returns a snapshot by value.
    let stats = unsafe { libc::mallinfo2() };
    stats.uordblks + stats.hblkhd
}
#[cfg(target_os = "macos")]
fn heap_bytes() -> usize {
    let mut stats = std::mem::MaybeUninit::uninit();
    // SAFETY: a null zone queries all zones and initializes the output struct.
    unsafe {
        libc::malloc_zone_statistics(std::ptr::null_mut(), stats.as_mut_ptr());
        stats.assume_init().size_in_use
    }
}
#[cfg(not(any(target_os = "macos", all(target_os = "linux", target_env = "gnu"))))]
fn heap_bytes() -> f64 {
    f64::NAN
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
    metric!(
        "process_resident_memory_bytes",
        "gauge",
        "Resident memory size",
        memory_stats::memory_stats().map_or(0, |m| m.physical_mem)
    );
    metric!(
        "process_heap_used_bytes",
        "gauge",
        "Allocated heap bytes",
        heap_bytes()
    );
    metric!(
        "process_uptime_seconds",
        "counter",
        "Process uptime",
        relay.started.elapsed().as_secs_f64()
    );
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
