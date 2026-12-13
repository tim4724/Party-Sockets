# Party-Sockets

Minimal WebSocket relay server for party games. Clients share rooms and exchange messages; the server just forwards them.

## How it works

- A client **creates** a room and gets a 6-char code plus a max client limit. Others **join** with the code.
- Each member gets a stable numeric `index` (slot id): `0` for the host, then `1`, `2`, and so on. Indices are never reassigned.
- Clients pick their own `clientId`. It stays server-side as the secret for their slot, so reconnecting with the same `clientId` resumes that slot.
- Messages are **broadcast** to every peer or **sent** to one peer by index.
- The host (slot `0`) can retain one **state** snapshot. The server replays it to any client on join or reconnect and pushes it live on every update. It lasts only as long as the room.
- Rooms are cleaned up when empty.

## Run

The [Rust relay](src/main.rs) runs in Kubernetes preview and Fly.io production.
Bun remains available for compatibility tests and local comparisons.
Both listen on port 3000 by default. See [the resource comparison](bench/README.md)
for measurements and the implications of Fly's shared CPU quota.

```sh
# Rust on Linux or macOS with a current stable toolchain
cargo build --locked --release
./target/release/party-sockets
```

```sh
# Bun
bun run server.ts
# or
PORT=8080 bun run server.ts
```

## Usage

A host creates a room; one or more guests join it.

### Host

```js
const ws = new WebSocket("wss://your-relay.example.com");
// Persist clientId in localStorage if you want reconnects to survive a reload.
const clientId = crypto.randomUUID();

ws.onopen = () => {
  ws.send(JSON.stringify({ type: "create", clientId, maxClients: 4 }));
};

ws.onerror = (event) => console.error("websocket error", event);

ws.onmessage = (event) => {
  const msg = JSON.parse(event.data);
  switch (msg.type) {
    case "created":     console.log("room code:", msg.room, "my index:", msg.index); break;
    case "peer_joined": console.log("peer joined:", msg.index); break;
    case "peer_left":   console.log("peer left:", msg.index); break;
    case "message":     console.log("from", msg.from, msg.data); break;
    case "state":       console.log("retained state:", msg.data); break;
    case "error":       console.error("server error:", msg.message); break;
  }
};

// As host you own the retained snapshot. Set it whenever shared state changes;
// reconnecting or late-joining guests get the latest copy automatically.
// ws.send(JSON.stringify({ type: "set_state", data: { round: 3, turn: 1 } }));
```

### Guest

```js
const ws = new WebSocket("wss://your-relay.example.com");
const clientId = crypto.randomUUID(); // presenting the same one re-identifies your slot

ws.onopen = () => {
  ws.send(JSON.stringify({ type: "join", clientId, room: "Mu5h6Z" }));
};

ws.onerror = (event) => console.error("websocket error", event);

ws.onmessage = (event) => {
  const msg = JSON.parse(event.data);
  // Guests also receive `peer_joined`, `peer_left`, `message`, and `error`.
  // See the host snippet above for the full event surface.
  if (msg.type === "joined") {
    // msg.index is your slot; msg.peers is everyone else's slots.
    // Broadcast to all peers. Add `to: <peerIndex>` to target a single peer.
    ws.send(JSON.stringify({ type: "send", data: { move: "left" } }));
  }
  if (msg.type === "state") {
    // The host's latest snapshot. Arrives right after `joined` on reconnect,
    // and again on every host update; apply it the same way both times.
    applyState(msg.data);
  }
};
```

### Reconnect

Joining with the same `clientId` replaces the old connection in the same slot; no special reconnect message needed. The server closes the previous WebSocket with code `4000` and reason `"replaced"`. Treat that as terminal in your reconnect loop, otherwise the new connection will be torn down by the next replacement.

Since the `clientId` stays on the original client, another connection can't *take over* your slot, but they can fill the cap spot it freed when you disconnected. Reconnect is best-effort: if the room re-filled while you were gone you'll get `Room is full`. Persist `clientId` locally if you want reconnect to survive a refresh.

Hosts reconnect like guests: send `join` with the original `clientId` and room code, not another `create`.

On a successful (re)join the server replays the host's latest retained snapshot as a `state` message right after `joined`, so a peer that dropped briefly catches up without the host re-sending anything. The snapshot only survives while the room does. If every member disconnects, the room (and its snapshot) is cleaned up.

```js
ws.onclose = (event) => {
  if (event.code === 4000) return; // replaced by a newer connection; don't reconnect
  if (event.code === 4001) return; // room closed; don't reconnect
  // ...your reconnect logic
};
```

### Room lifetime

A room ends in one of three ways, and in every case `GET /room/:code` starts returning **404** immediately, so stale join links stop resolving:

- **The host closes it.** The host sends `close_room`; every member (the host included) receives WebSocket close `4001` / `"room closed"`.
- **The host stays gone.** If the host's socket drops and no connection reclaims slot `0` within **2 minutes**, the room is torn down and remaining members get the same `4001` close. Within the window the room stays fully live, so a rebooting host device picks up right where it left off.
- **Everyone leaves.** A room with no connected members is deleted at once.

Treat `4001` as terminal: the room is gone, so surface "game over / room closed" to the player instead of reconnecting.

### Message flow

```mermaid
sequenceDiagram
    participant H as Host
    participant S as Server
    participant G as Guest

    Note over H,G: Create a room
    H->>S: { type: "create", clientId: "host-secret", maxClients: 4 }
    S->>H: { type: "created", room: "Mu5h6Z", instance: "00bb33ff", region: "fra", index: 0 }

    Note over H,G: Join a room
    G->>S: { type: "join", clientId: "guest-secret", room: "Mu5h6Z" }
    S->>G: { type: "joined", room: "Mu5h6Z", index: 1, peers: [0] }
    S->>H: { type: "peer_joined", index: 1 }

    Note over H,G: Broadcast message (sender excluded)
    H->>S: { type: "send", data: { move: "left" } }
    S->>G: { type: "message", from: 0, data: { move: "left" } }

    Note over H,G: Targeted message
    G->>S: { type: "send", to: 0, data: "hello" }
    S->>H: { type: "message", from: 1, data: "hello" }

    Note over H,G: Host sets retained state (host only, pushed live to peers)
    H->>S: { type: "set_state", data: { round: 3 } }
    S->>G: { type: "state", data: { round: 3 } }

    Note over H,G: Disconnect, then reconnect. Server replays the latest snapshot
    G--xS: connection closed
    S->>H: { type: "peer_left", index: 1 }
    G->>S: { type: "join", clientId: "guest-secret", room: "Mu5h6Z" }
    S->>G: { type: "joined", room: "Mu5h6Z", index: 1, peers: [0] }
    S->>G: { type: "state", data: { round: 3 } }

    Note over H,G: Host ends the session
    H->>S: { type: "close_room" }
    S--xG: close 4001 "room closed"
    S--xH: close 4001 "room closed"
```

## Protocol reference

Each WebSocket message must be a JSON object with a string `type`. The server returns an `error` for malformed messages and keeps the connection open.

### Client → Server

| type | fields | description |
|------|--------|-------------|
| `create` | `clientId`, `maxClients`, `url?` | Create a new room. The server assigns the 6-char code. `maxClients` must be a positive safe integer and includes the host. Keep `clientId` private to reclaim your slot. For the optional `url` template, see [Controller URL](#controller-url). |
| `join` | `clientId`, `room` | Join an existing room. Reusing your prior `clientId` reclaims your slot. |
| `send` | `data`, `to?` | Send to all peers or a specific peer (`to` is a numeric index). |
| `set_state` | `data` | **Host only** (slot `0`). Retain a single state snapshot, replayed to clients on join/reconnect and pushed live to current peers. `data` is required; `null` is retained and replayed as `null` (a cleared-state signal), not removed. Capped at 16 KiB (UTF-8 bytes of the serialized payload). |
| `close_room` | — | **Host only** (slot `0`). Delete the room and close every member's socket with code `4001` / `"room closed"`. No ack message; the sender's own `4001` close frame is the confirmation. |

### Server → Client

| type | fields | description |
|------|--------|-------------|
| `created` | `room`, `instance`, `region`, `index`, `url?` | Room created. `index` is your slot id (always `0` for the creator). `instance` identifies the holding machine for cross-instance routing; `region` is a label. `url` appears only if the host passed a template on `create`, filled in for this room. |
| `joined` | `room`, `index`, `peers[]`, `url?` | Joined room. `index` is your slot id; `peers` lists the other present slot ids. `url` is the resolved controller URL, present only if the host set a template. |
| `peer_joined` | `index` | A new peer joined the room |
| `peer_left` | `index` | A peer disconnected |
| `message` | `from`, `data` | Relayed message from a peer (`from` is the sender's index) |
| `state` | `data` | The host's retained snapshot, sent right after `joined` on (re)join, and on each host update. |
| `error` | `message` | Error description |

## Controller URL

A generic controller (say a native app where the player types the room code) needs to know *what to load* for a room. The host declares a `url` template on `create`, and the relay returns it resolved in `created`, every `joined`, and `GET /room/:code`, so a client holding only the code can find the page:

```js
ws.send(JSON.stringify({
  type: "create", clientId, maxClients: 4,
  url: "https://play.example.com/{room}?instance={instance}",
}));
// resolves to e.g. "https://play.example.com/Mu5h6Z?instance=00bb33ff"
```

`{room}` fills in the code and `{instance}` the holding machine (for pinned reconnects); the host cannot supply these itself, since neither exists until create. The template must be an absolute `https:` URL, at most 512 bytes, free of spaces and control characters, with balanced braces and no other placeholders. Keep `{instance}` in the path or query, not the host, since it is empty on non-Fly single-instance deployments.

## Docker

```sh
docker build -t party-sockets .
docker run -p 3000:3000 -e PORT=3000 party-sockets

# Rust image, running as UID 1001
docker build -f Dockerfile.rust -t party-sockets-rust .
docker run --rm --cpus=1 --memory=256m -p 3000:3000 party-sockets-rust
```

### Rust resource limits

The relay runs one Tokio event loop and shares encoded WebSocket frames across
recipients. Each socket starts with a 512-byte read buffer. Rust limits
each incoming frame and reassembled message to **256 KiB**, including the
JSON envelope. Oversized messages trigger close code `1009`. When migrating
from Bun or earlier Rust builds with a 16 MiB limit, check the size of
custom signaling messages. The snapshot limit is 16 KiB after serialization.

Each connection has a 4 KiB allowance for unfinished input. Beyond that,
a 16 MiB shared budget tracks incoming wire bytes until the message is
complete. A message has ten seconds to finish once it starts using that
budget. Pings and pongs do not extend the deadline. Exceeding the budget
or the deadline triggers close code `1013` when a close frame can be sent. These
budgets exclude allocator overhead, read-ahead and unused buffer capacity.

The 32 MiB outbound budget counts a shared payload once and includes an
allowance for each queued reference. The server reserves 1 MiB for control
messages. When a send or state update would exceed the remaining budget,
the sender receives `Server busy`. Once a socket blocks, adding more than
256 queued frames or 256 KiB can close it with code `1013`. Five seconds
without write progress drops the connection, possibly without a close
frame. Once a close is requested, the relay allows at most five seconds
to finish writing, even if writes keep making progress. A heartbeat delayed
by backpressure gets five seconds for a reply after the ping is sent.
Clients can retry a `1013` close with the same `clientId`.

Rust remembers SHA-256 digests of client IDs. A room can remember 8,192
distinct slots and the server can remember 262,144 across all rooms. New
identities get `Room slot limit reached` or `Server full` at these limits.
Existing identities can still reconnect subject to room capacity. Closing a
room releases its history. Kernel buffers and in-flight reads also use memory.

Outgoing messages wake the writer immediately. Frames already queued for a
socket can share a network write. The relay has no configurable waiting period.

## Configuration

| variable | default | description |
|----------|---------|-------------|
| `PORT` | `3000` | TCP port to listen on |
| `INSTANCE_ID` | empty | Machine identifier echoed in the `created` message and `X-Instance-Id` response header |
| `REGION` | empty | Region label echoed in `created` and `/metrics` |
| `DASHBOARD_URL` | none | Where `GET /` redirects. Unset → plaintext `rooms` / `clients` snapshot |

## HTTP API

All HTTP endpoints include `Access-Control-Allow-Origin: *`.

### `GET /health`

Liveness probe.

- **200**: `{ status: "ok" }`

### `GET /room/:code`

Check whether a room exists on this server. The handling machine's ID is returned in the `X-Instance-Id` response header.

- **200**, room found: `{ clients: number, maxClients: number, origin: string, url?: string }`
- **404**, room not found: `{ error: "Room not found" }`

`url` is present only when the host declared a controller-URL template on `create`; it comes back with `{room}`/`{instance}` filled in for this room. See [Controller URL](#controller-url).

### `GET /metrics`

The server exposes these metrics in Prometheus text format.

- `party_sockets_clients` / `party_sockets_rooms` show live totals.
- `party_sockets_clients_by_origin` / `party_sockets_rooms_by_origin` show live counts for up to 100 origins ranked by connected clients.
- `party_sockets_connections_total` / `party_sockets_rooms_created_total` keep individual counters for the first 100 origins to open a WebSocket in each process. Even a short connection reserves its label until restart. This keeps historical counts stable as live traffic changes.
- `party_sockets_origins_tracked` reports how many origins have individual counters.
- `process_resident_memory_bytes`, `process_heap_used_bytes` and `process_uptime_seconds` report process health.

Each per-origin metric groups remaining origins under `__other__`. The origins in this group can differ between gauges and counters.

All series are labeled with `instance`, `region`, `version`.

### `GET /` and any other path

**302** to `DASHBOARD_URL` if set; otherwise a plaintext `rooms` / `clients` snapshot for this machine.

## Dashboard

Starter Grafana dashboard at [`ops/grafana-dashboard.json`](ops/grafana-dashboard.json). Import into Grafana with a Prometheus datasource.

## Test

```sh
# In-process tests and fast compatibility tests on local ports
bun run test

# Rust unit tests and the local DNS/IPv6 peer probe
cargo test --locked

# Live tests against a deployed instance
LIVE_URL=https://your-relay.example.com bun run test:live
```

### Verify another server implementation

[The compatibility suite](tests/contract.test.ts) uses Bun as the test runner and
interacts with the server through HTTP, WebSockets and process signals. These
commands run the same checks against the reference server and a compiled candidate.

```sh
bun run test:contract
cargo build --locked --release
RELAY_BIN=./target/release/party-sockets bun run test:contract

# Include the real two-minute host disconnect timeout
CONTRACT_SLOW=1 RELAY_BIN=./target/release/party-sockets bun run test:contract
```

Set `RELAY_BIN` to an executable path. The runner starts a fresh process without
arguments for each test, supplies `PORT`, `INSTANCE_ID` and `REGION`, waits for
`/health`, and stops the process afterward. The Fly routing test also sets
`FLY_APP_NAME` and `DASHBOARD_URL`. The shutdown test sends `SIGTERM` directly
to the executable.

CI runs the fast cases against both servers. They check the wire protocol, room
lifecycle, concurrent joins, retained state, controller URLs, HTTP responses,
metrics, Fly replay headers and graceful shutdown. Use the live tests separately
to verify routing between deployed machines.

## Kubernetes preview

After both test jobs pass on `main`, CI publishes `Dockerfile.rust` as
`ghcr.io/tim4724/party-sockets:rust-sha-<short SHA>` for Linux amd64 and arm64.
The self-hosted runner rolls out `party-sockets-dev` at
`wss://ws-dev.paperballoon.games`. Check the deployed image and
[`/health`](https://ws-dev.paperballoon.games/health) after rollout.

Preview images have separate SHA tags so releasing the same commit leaves
the preview image intact.

## Fly deployment

Starting with `2.4.0`, numeric release tags build `Dockerfile.rust` and deploy
the versioned GHCR image to Fly one Machine at a time. Keep `Cargo.toml`,
`Cargo.lock` and `package.json` in sync with the tag for metrics. The
`latest` image also switches to Rust. Check the [Rust message limits](#rust-resource-limits)
before upgrading.
The last Bun release is `ghcr.io/tim4724/party-sockets:2.3.3`. To roll back
the runtime, deploy that exact image with `flyctl deploy --image`.

On [Fly.io](https://fly.io) the platform-injected env vars unlock cross-instance and cross-region routing. None are required outside Fly.

| variable | role |
|----------|------|
| `FLY_APP_NAME` | Enables Fly replay routing, DNS-based peer discovery and the default `DASHBOARD_URL` |
| `FLY_MACHINE_ID` | Fallback for `INSTANCE_ID` |
| `FLY_REGION` | Fallback for `REGION` |

### Multi-instance routing

When deployed across multiple machines behind one anycast hostname, the upgrade URL can carry routing hints so connections land on the machine that holds the room:

```js
// Pin to a known instance + room (from a previous `created` response)
new WebSocket("wss://your-relay.fly.dev/Mu5h6Z?instance=00bb33ff");

// Manual code entry: server reads /<code> from the path. Room codes encode
// their home region in the top 5 bits, so the receiving machine fly-replays
// directly to that region. Within the home region, peers probe each other
// over internal DNS to find the machine actually holding the room.
new WebSocket("wss://your-relay.fly.dev/Mu5h6Z");
```

Each peer probe includes the target's `?instance=` pin so a miss returns a local 404 without further probes. Without `FLY_APP_NAME`, the server ignores routing hints and handles all requests locally, even when `INSTANCE_ID` and `REGION` are set.

Rust gives DNS and sibling probes a single three-second deadline and looks
up only private IPv6 addresses. Known owner pins bypass discovery. A Rust
replay destination must contain only ASCII letters, digits and hyphens.

When a pin points to a retired machine and Fly falls back to the relay, HTTP requests receive a 302 redirect with `instance` removed. WebSocket upgrades proceed locally, so a client can receive "Room not found" on join. Fly can reject malformed machine IDs before fallback.

### Room code region encoding

When `FLY_APP_NAME` is set and the region appears in `regions.ts`, the top 5 bits of the room code encode the region index so any peer can route a `/<code>` or `/room/<code>` request directly to the home region. Otherwise the full 35-bit space is random and region routing is skipped.

Keep retired entries in both `regions.ts` and `src/protocol.rs`. Their
positions are part of the room-code format across rolling deployments.

### Dashboard default

When `FLY_APP_NAME` is set, `DASHBOARD_URL` defaults to Fly's hosted Grafana for the app.

### Live tests

`bun run test:live` pulls machine IDs from `flyctl` automatically (requires `fly` CLI and auth). Pass `LIVE_INSTANCES=id1,id2` to override. Multi-machine tests self-skip on single-machine deployments.

The stale-instance test uses a retired machine ID for the default Fly app, `party-sockets`. Set `LIVE_STALE_INSTANCE` to override it. For another app, set `FLY_APP_NAME` and supply a retired ID from that app or the stale-instance test will skip.
