# Fly.io CPU comparison

We ran these tests in Frankfurt on a temporary private network. The relay
Machine used the production size, one shared vCPU and 256 MB. A separate
performance-1x Machine with 2,048 MB generated synthetic traffic. The Machines
communicated over private IPv6. No player traffic, public proxy or TLS was
involved. The relay processes shared the same VM and only one received load
at a time.

## Results

The optimized Rust build used about 3–8% less process CPU than the original
Rust build across these workloads. The table gives medians. CPU percentages
are fractions of one vCPU. The small number of samples makes these estimates
directional. Every run delivered all expected messages in order.

| Clients and traffic | Trials per build | Bun CPU | Original Rust CPU | Optimized Rust CPU | Optimized Rust p99 |
|---|---:|---:|---:|---:|---:|
| 48, grouped broadcasts at 30 Hz | 2 | 4.94% | 4.69% | 4.57% | 3.14 ms |
| 48, spread broadcasts at 30 Hz | 3 | 9.00% | 9.00% | 8.50% | 3.21 ms |
| 192, targeted at 30 Hz | 2 | 16.69% | 17.00% | 15.94% | 2.91 ms |
| 2,000, targeted at 1 Hz | 1 | 6.25% | 6.25% | 5.75% | 2.69 ms |

With 2,000 clients, RSS measured 53.21 MiB for Bun, 10.11 MiB for
original Rust and 10.07 MiB for optimized Rust. At 48 clients, switching
from grouped to spread broadcasts nearly doubled CPU for both runtimes.
For controller games, sending inputs to the host and broadcasting a single
state update once per game tick can reduce the number of network writes.

The temporary app and both Machines were removed after the measurements.
The production deployment and its limits were unchanged.

## Method

The [individual trials](fly.csv) report server process CPU, RSS and client
delivery latency. Each workload lasted eight seconds after room setup.
The driver checked delivery counts, room isolation and sequence numbers.
Server CPU includes kernel time charged to that process. The driver sampled
the server's Linux process ticks before and after the traffic over a private
measurement endpoint. RSS is the process reading at the end of the run.
Processes stayed up between runs, so memory can reflect an earlier workload.
The samples exclude the test harness and other processes on the VM.

All rooms had eight players. Grouped broadcasts send all eight updates
together. Spread broadcasts distribute them over the tick. Both use 30
updates per player per second. Targeted traffic sends to the next player.
The 192-client case uses 30 updates per player per second. The 2,000-client
case uses one. The local [controllers workload](README.md) reproduces the
first three traffic patterns.

The Rust optimization builds a single WebSocket frame directly from the
borrowed JSON and a prefix cached for the sender's slot. It avoids formatting
a new JSON envelope string per send and starts a write timeout only when the
socket blocks. The original implementation is labeled `rust-original`.
The first optimized build is labeled `rust-optimized`. Bun ran the bundled
TypeScript server on Bun 1.4.5. The experimental `all-writes-1ms` process
delayed all writes and was discarded because it delayed control traffic too.
A separate local experiment delayed only broadcasts by 3 ms. Under staggered
traffic, median delivery latency rose from 0.22–0.23 ms to 3.45–3.85 ms.
We removed that option to prioritize latency.

## Limits

[Fly's shared CPU](https://docs.fly.io/machines/cpu-performance) has a 6.25%
baseline and can draw on burst credits. Process CPU below 6.25% leaves
limited headroom for the guest OS, networking and other activity. These
short tests do not establish sustainable player capacity. The 2,000-client
workload measures many lightly active connections. A busy room can cost much
more, especially when updates arrive separately.

A separate routing check created a synthetic room, asked a Rust process on
the second Machine to locate it, and verified the owner-specific Fly replay
header. The lookup used real internal DNS and an IPv6 peer probe. After the
host closed the room, the other Machine returned 404. This covers regional
discovery. Public proxy replay and cross-region delivery remain untested.
