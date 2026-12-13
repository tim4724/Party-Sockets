# Load testing

Needs Docker and cgroup v2. The default mode is `burst`.

```sh
sh bench/run.sh
MODE=four sh bench/run.sh
MODE=four-baseline sh bench/run.sh
MODE=baseline sh bench/run.sh
MODE=churn sh bench/run.sh
MODE=controllers sh bench/run.sh
```

The script builds the image locally and runs the relay alone with 256 MiB,
swap disabled and an isolated loopback interface. [The load generator](load.js)
runs in a separate container outside the relay's quota. It checks room
identity, recipients, per-sender sequence numbers and total deliveries. It
exits on a broken connection, missing delivery or unexpected protocol message.

[Fly's CPU quota documentation](https://docs.fly.io/machines/cpu-performance)
gives one shared vCPU 5 ms every 80 ms, with a credit balance for bursting.
The default run allows a whole CPU. Both baseline modes enforce 5 ms per
80 ms throughout. These model the two extremes. Neither simulates credit
accumulation, host contention, proxy routing or player networks. Set
`SECONDS_PER_CASE` to a positive integer to change the default five seconds
per workload.

## Workloads

`four` and `four-baseline` stagger four senders across each tick. First,
four players broadcast to the other three at 30 and 60 Hz. Next, four
controllers send only to a separate host at 30 and 60 Hz. Finally, ten
rooms with four controllers and a host each run at 30 Hz, once sending
only to the host and once broadcasting to all four peers.

The other modes use eight-player rooms where every player sends a small
JSON update per tick. Targeted messages go to the next player and
broadcasts go to seven recipients. The small cases use 48 connections,
close to the soft limit in `fly.toml`. The large cases use the hard limit
of 2,000.

`controllers` runs 48 players at 30 Hz twice, once sending each room's
eight updates together and once spacing them across the tick, then 192
players sending targeted messages. `churn` fills 247 rooms with 16 KiB
snapshots and replaces one guest per room ten times.

## Measurement details

CPU is relay process time from Linux `/proc/1/stat` divided by elapsed time,
as a percentage of one CPU. RSS is the relay's resident set at the end of
the workload. The script also prints the container's separate memory
high-water mark, which includes socket buffers and the final sampling process.
Latency runs from just before the client sends to receipt and JSON parsing
by each recipient. Histogram resolution is 0.01 ms, capped at one second.
Driver scheduling and Docker Desktop can both affect tail latency.

## Sizing

Sustained game traffic consumes the shared CPU budget long before the
connection limits in `fly.toml` are reached. Benchmark real update rates
and payloads before changing those limits, and watch Fly's burst balance
and CPU throttling alongside memory. Extra memory alone does not resolve
throttling.

The measurements behind the move from Bun to Rust, on Fly and locally, are
in `bench/` at the `2.4.0` tag.
