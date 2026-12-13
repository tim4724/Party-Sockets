# Party-Sockets on one shared CPU

See the [four-player Fly measurements](fly-four.md) for Rust versus Bun,
the [fallback comparison](fly-four.md#rust-websocket-fallback)
for the revised Rust relay and the [earlier Fly tests](fly.md) for larger rooms.

Run from the repository root with Docker and cgroup v2.

```sh
sh bench/compare.sh
MODE=four sh bench/compare.sh
MODE=four-baseline sh bench/compare.sh
MODE=baseline sh bench/compare.sh
MODE=churn sh bench/compare.sh
MODE=controllers sh bench/compare.sh
```

The driver builds both images locally. Each server runs alone with 256 MiB,
swap disabled and an isolated loopback interface. The load generator runs in
a separate container outside the server's quota. It checks room identity,
recipients, per-sender sequence numbers and total deliveries. It exits on a broken
connection, missing delivery or unexpected protocol message.

[Fly's CPU quota documentation](https://docs.fly.io/machines/cpu-performance)
gives one shared vCPU 5 ms every 80 ms, with a credit balance for bursting.
The default run allows a whole CPU. Both baseline modes enforce 5 ms per
80 ms throughout. These model the two extremes. Neither simulates credit
accumulation, host contention, proxy routing or player networks. Set
`SECONDS_PER_CASE` to a positive integer to change the default five seconds
per workload.

## Four-player workloads

`four` and `four-baseline` stagger four senders across each tick. First,
four players broadcast to the other three at 30 and 60 Hz. Next, four
controllers send only to a separate host at 30 and 60 Hz. Finally, ten
rooms with four controllers and a host each run at 30 Hz. The driver
compares sending only to the host with broadcasting to all four peers.
The host sends no game traffic in these five-connection rooms.

## Eight-player workloads

All eight players send a small JSON controller update
per tick. Targeted messages go to the next player. Broadcasts go to seven
recipients. Rooms are staggered within each tick. The small test uses 48
connections, close to the configured soft limit of 50. The large test uses
the configured hard limit of 2,000.

The controllers mode tests 48 players at 30 Hz twice. The grouped workload
sends the eight updates for each room together. The spread workload spaces
the players' updates across the tick. A final run uses 192 players sending
targeted messages at 30 Hz.

## Kubernetes preview latency check

The preview writes queued frames without an intentional delay. It checks for
incoming controller messages even when outgoing data is blocked, provided a
partially written frame does not need to finish first.

In two short local Linux ARM64 comparisons, writing immediately lowered
p99 latency for grouped and staggered broadcasts. Targeted results were
mixed. Use the controllers workload to check the current build under load.

## Measurement details

CPU is server process time from Linux `/proc/1/stat` divided by elapsed time,
as a percentage of one CPU. RSS is the server process resident set at the end
of the workload. The script also prints the container's separate memory
high-water mark, which includes socket buffers and the final sampling process.
Latency runs from just before the client sends to receipt and JSON parsing
by each recipient. Histogram resolution is 0.01 ms, capped at one second.
Driver scheduling and Docker Desktop can both affect tail latency.

## Original local measurements

Linux ARM64 containers on Docker Desktop, Bun 1.4.5 and optimized Rust, with
Fly labels enabled. The table shows medians of [four runs](results.csv) of
each workload. Server order alternated. Run 4 included the final guard against
pending reads from replaced sockets. Each pair is **Bun / Rust**. The baseline
uses 6.25% of a CPU. Finite measurement windows
and Linux accounting granularity can put sampled CPU just above the quota.

| CPU quota | Clients | Updates per player | RSS (MiB) | CPU (%) | p50 (ms) | p99 (ms) |
|---|---:|---|---:|---:|---:|---:|
| Burst | 48 | Broadcast 30/s | 39.63 / 3.86 | 6.40 / 4.90 | 0.35 / 0.34 | 2.52 / 2.13 |
| Burst | 2,000 | Targeted 30/s | 46.19 / 9.27 | 45.29 / 44.50 | 0.47 / 0.46 | 4.06 / 4.75 |
| Burst | 2,000 | Broadcast 10/s | 44.67 / 9.34 | 26.00 / 25.49 | 0.35 / 0.35 | 3.04 / 2.86 |
| Burst | 2,000 | Broadcast 30/s | 46.43 / 9.50 | 37.27 / 43.17 | 0.69 / 1.00 | 5.10 / 15.73 |
| Baseline | 48 | Broadcast 10/s | 36.07 / 3.84 | 2.60 / 2.41 | 0.48 / 0.42 | 84.59 / 4.12 |
| Baseline | 48 | Broadcast 30/s | 39.36 / 3.86 | 5.80 / 5.39 | 0.48 / 0.33 | 85.92 / 44.35 |
| Baseline | 2,000 | Targeted 1/s | 42.16 / 9.26 | 6.35 / 6.19 | 25.87 / 4.16 | 192.00 / 179.38 |

Both servers delivered every expected message. At 2,000 clients broadcasting
30 times per second they delivered about 420,000 messages/s each. This is the
offered rate, so it establishes a tested workload without measuring maximum
throughput. Rust used 79% less RSS in this case. Bun had lower median CPU time
and p99. Tail latency varied widely across trials. At this load, p99 ranged
from 2.93 to 106.60 ms for Rust and 2.17 to 18.99 ms for Bun.

Two separate churn runs each held 247 eight-player rooms with 16 KiB snapshots
and replaced one guest per room ten times. Both servers replayed all 2,470
snapshots, closed every replaced connection with 4000, closed the rooms with
4001 and returned to zero active clients and rooms. RSS after replacements
was 65.32–65.55 MiB for Bun and 19.80–19.86 MiB for Rust.

## Deployment recommendation

Keep the existing 256 MiB allocation and the soft limit of 50 while testing
the Rust image in staging. The hard limit of 2,000 is a connection ceiling.
Sustained game traffic can consume the shared CPU budget far earlier. Even at
48 clients, p99 rose once bursts were disabled. Benchmark real game update
rates, payloads and regional traffic before changing the limits. Monitor
Fly's burst balance, CPU throttling, machine memory and client p99 together.
For consistently busy rooms, spread games across more machines or evaluate
a performance CPU. Extra memory alone will not resolve throttling.
