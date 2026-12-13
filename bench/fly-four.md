# Four-player latency on Fly

For a single warm room, both implementations took about 1 ms to deliver
an update on Fly's private network. Switching to Rust saved at most
0.02 ms at the median. At 30 Hz, Rust had lower p99 in three of four
paired trials for each single-room workload and two of four for each
ten-room workload. At 60 Hz the results were mixed. In
one 60 Hz broadcast trial Rust reached 3.50 ms p99. The clearest gain
was memory, about 88% less resident memory for Rust.

Each pair is **Bun / Rust**, using the median of four trial results.
Each server delivered 148,800 of 148,800 expected messages in order.

| Players and traffic | Median (ms) | p95 (ms) | p99 (ms) | CPU (%) | RSS (MiB) |
|---|---:|---:|---:|---:|---:|
| 4 players broadcasting, 30 Hz | 1.06 / 1.04 | 1.36 / 1.33 | 2.14 / 1.74 | 1.2 / 1.0 | 39.75 / 4.84 |
| 4 players broadcasting, 60 Hz | 1.00 / 0.98 | 1.32 / 1.30 | 2.32 / 2.23 | 2.1 / 1.6 | 39.76 / 4.84 |
| 4 controllers to host, 30 Hz | 1.03 / 1.03 | 1.34 / 1.41 | 2.60 / 2.07 | 1.1 / 1.0 | 39.62 / 4.84 |
| 4 controllers to host, 60 Hz | 0.95 / 0.95 | 1.22 / 1.24 | 1.87 / 2.00 | 1.6 / 1.4 | 39.70 / 4.84 |
| 10 rooms, host only, 30 Hz | 0.89 / 0.89 | 1.23 / 1.19 | 2.01 / 1.90 | 5.6 / 5.2 | 40.13 / 4.84 |
| 10 rooms, broadcast, 30 Hz | 0.98 / 0.97 | 1.29 / 1.26 | 1.90 / 1.94 | 7.7 / 7.1 | 39.95 / 4.84 |

## Interpreting the results for WebRTC games

When a controller sends input directly to a display over WebRTC, that
input bypasses Party-Sockets. Changing the relay runtime cannot shorten
that trip. The relay still handles connection setup, signaling, liveness
and other reliable messages.

- **Use the host-only rows to estimate WebSocket fallback.** Four
  controllers sending to slot 0 at 30 Hz produce 120 deliveries per second.
  Broadcasting the same inputs produces 480. The broadcast rows measure
  the cost of fanout. Neither workload models the actual mix of signaling,
  heartbeats, state updates and intermittent fallback in a WebRTC game.
- **Watch the busiest Machine.** Fly's [shared CPU baseline](https://docs.fly.io/machines/cpu-performance)
  is 6.25% per vCPU. Ten broadcasting rooms exceeded it in the relay
  process alone. Ten host-only rooms left limited room for the guest OS
  and networking. If credits fall and throttling coincides with spikes,
  distribute active games across more Machines or test a performance CPU.
- **Measure each path separately.** Track time to join, time to establish
  WebRTC, the share of controllers using fallback, and latency during
  fallback through the public endpoint. A relay heartbeat measures a
  different path from input sent over a working data channel.

## How we tested

We used the relay code at `727d64f` in a temporary private Fly app in
Frankfurt. Both the Rust release binary and the bundled TypeScript server
on Bun 1.4.5 ran on one shared vCPU with 256 MB, the size in `fly.toml`.
Only one server received load at a time. A second Machine with a performance
vCPU and 2,048 MB simulated all players over private IPv6. No public ports
were exposed.

Each case ran for five seconds after setup, four times per implementation.
Rust ran first in rounds one and four. Bun ran first in rounds two and three.
The last two rounds reversed the case order. Each case used fresh connections.
Server processes stayed up, so memory samples can include earlier workloads.

The [individual trials](fly-four.csv) include delivery counts, p50, p95,
p99, server process CPU and resident memory. The driver timed each small
JSON message from just before serialization until the recipient parsed it,
using a single clock. It verified room identity, recipients, sender
sequence numbers and total deliveries. Four senders per room staggered
their updates across each tick. For rooms with a fifth connection, the
host only received messages. The test excluded host simulation, rendering
and replies.

Process CPU came from Linux process ticks. One tick in five seconds is
about 0.2 percentage points of one CPU. The measurement excludes other
processes and some networking overhead. Private delivery includes both
network legs and the driver. It excludes public Fly Proxy, TLS, device
networks and waits before sending. The runs are too short to establish
capacity after burst credits run out.

Run the same traffic patterns locally with `MODE=four sh bench/compare.sh`
or `MODE=four-baseline sh bench/compare.sh`. The [local driver](README.md)
uses Docker loopback, reuses rooms within a scenario and samples the
server process directly. Only the Fly runs used the separate Machine
and a private measurement endpoint.

The remote driver's overall timeout interrupted the first attempt at
round four. We discarded that partial round and repeated it in full.
We deleted the temporary app and both Machines after testing.

## Rust WebSocket fallback

We compared the Rust binary from the table above (`previous`, commit
`727d64f`) with the revised Rust relay (`rust`), including bounded
incoming messages and the heartbeat changes. The revised build predates
the ten-second deadline for incomplete messages. Its Linux amd64 binary
had SHA-256 `30b83d2115fea74531d03dfc9cbef5149f5070b9285ef406e43fb22ee84a132d`.
The [paired trials](fly-fallback.csv)
used a fresh pair of private Frankfurt Machines of the same sizes as the
original comparison. Only the two Rust binaries received traffic in this
experiment. Each row gives the median of four five-second trials per
build. All four controllers sent to a separate host, with fresh rooms per
trial. The revised build ran first in trials one and four.

Each pair is **previous Rust / revised Rust**. Each build delivered all
31,200 expected messages in order.

| Host-only traffic | Median (ms) | p95 (ms) | p99 (ms) | CPU (%) | RSS (MiB) |
|---|---:|---:|---:|---:|---:|
| 1 room, 30 Hz | 1.28 / 1.29 | 1.82 / 1.78 | 3.13 / 2.61 | 1.6 / 1.6 | 4.74 / 4.66 |
| 1 room, 60 Hz | 1.22 / 1.21 | 1.79 / 1.81 | 2.83 / 3.08 | 2.4 / 2.4 | 4.74 / 4.66 |
| 10 rooms, 30 Hz | 1.07 / 1.06 | 1.52 / 1.58 | 2.48 / 2.83 | 4.8 / 4.8 | 4.75 / 4.68 |

Median CPU matched at this sampling resolution. Single-room p99 improved
in all four 30 Hz pairs and increased in three of four 60 Hz pairs.
At ten rooms it increased in all four pairs. These short trials show no
consistent latency gain. They exclude public proxy and client networks.
The temporary Fly app and both Machines were removed.

### Local CPU throttling

The [Docker trials](local-fallback.csv) used 256 MiB and a strict 5 ms
CPU budget per 80 ms, without burst credits. They compared the same two
source revisions as the private Fly fallback tests. With four controllers
at 60 Hz, p99 varied widely. In the `host` series, four six-second runs
per build gave a median p99 of 36.49 ms for the previous build and 96.08 ms
for the revised build. With the server pinned to one logical CPU for two
five-second runs per build (`pinned`), the order reversed. Linux recorded
throttling on both builds.

An independent run of all six workloads (`review`, four five-second trials
per build) also showed mixed results. For ten rooms broadcasting at 30 Hz,
the revised build's p99 was higher in every pair, with a median of 323.87 ms
versus 108.69 ms. In ten host-only rooms, median p99 fell from 99.60 ms to
52.68 ms. These short tests leave tail latency under sustained throttling
unresolved.

A separate local run with 32 hosts and 128 controllers delivered 640 large
synthetic signaling messages. The revised relay's peak process RSS was
25.28 MiB. The input payload in this test was synthetic text, with no
browser negotiation or media traffic.
