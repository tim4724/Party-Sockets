# Party-Sockets

Minimal WebSocket relay server for party games. Clients share rooms and exchange messages; the server just forwards them.

The first half of this page is for game clients. To host a relay yourself, start at [Run](#run).

## How it works

- A client **creates** a room with a max client limit and gets a 6-char code. Others **join** with the code.
- Each member gets a stable numeric `index` (slot id): `0` for the host, then `1`, `2`, and so on. Indices are never reassigned.
- Clients pick their own `clientId`. It stays server-side as the secret for their slot, so reconnecting with the same `clientId` resumes that slot.
- Messages are **broadcast** to every peer or **sent** to one peer by index.
- The host (slot `0`) can retain one **state** snapshot. The server replays it to any client on join or reconnect and pushes it live on every update. It lasts only as long as the room.
- An empty room stays open for 30 seconds, so everyone can reconnect after a shared network drop.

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
const room = "Mu5h6Z";
const ws = new WebSocket(`wss://your-relay.example.com/${room}`); // the path finds the room's machine
const clientId = crypto.randomUUID(); // presenting the same one re-identifies your slot

ws.onopen = () => {
  ws.send(JSON.stringify({ type: "join", clientId, room }));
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

Since the `clientId` stays on the original client, another connection can't *take over* your slot, but they can fill the cap spot a guest freed by disconnecting. Guest reconnect is best-effort: if the room re-filled while you were gone you'll get `Room is full`. The host's spot stays reserved.

Hosts reconnect like guests: send `join` with the original `clientId` and room code, not another `create`.

```js
ws.onclose = (event) => {
  if (event.code === 4000) return; // replaced by a newer connection; don't reconnect
  if (event.code === 4001) return; // room closed; don't reconnect
  // ...your reconnect logic
};
```

If a pinned WebSocket fails to open, check `GET /room/:code` without `instance`. On 200, reconnect using the room code alone. On 404, stop. On 503 or a network error, back off before trying again.

### Room lifetime

Rooms, slot identities and snapshots live in memory on the machine that created the room. A restart of the relay process ends its games, even during a reconnect window.

While the relay is running, a room ends in one of three ways. Once closed, it disappears from the owner immediately and a successful search returns **404**.

- **The host closes it.** The host sends `close_room`; every member (the host included) receives WebSocket close `4001` / `"room closed"`.
- **The host stays gone.** If the host's socket drops while others stay connected and no connection reclaims slot `0` within **2 minutes**, the room is torn down and remaining members get the same `4001` close. Within the window the room stays fully live, so a rebooting host device picks up right where it left off.
- **Everyone leaves.** A room with no connected members is deleted after **30 seconds**, or at once if the relay already holds 1,024 empty rooms. If a guest returns first, the host gets another 2 minutes. Send `close_room` to end a game without the wait.

Treat `4001` as terminal: the room is gone, so surface "game over / room closed" to the player instead of reconnecting.

### Message flow

```mermaid
sequenceDiagram
    participant H as Host
    participant S as Server
    participant G as Guest

    Note over H,G: Create a room
    H->>S: { type: "create", clientId: "host-secret", maxClients: 4 }
    S->>H: { type: "created", room: "Mu5h6Z", instance: "00bb33ff", region: "nrt", index: 0 }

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
    S->>H: { type: "peer_joined", index: 1 }

    Note over H,G: Host ends the session
    H->>S: { type: "close_room" }
    S--xG: close 4001 "room closed"
    S--xH: close 4001 "room closed"
```

## Protocol reference

Each WebSocket message must be a JSON object with a string `type`. The server returns an `error` for malformed messages and keeps the connection open. Write `maxClients` and `to` as plain JSON integers such as `4`. The relay rejects `4.0` and `4e0`. It forwards and replays the original JSON bytes of the `data` value, including any whitespace inside arrays and objects.

### Client → Server

| type | fields | description |
|------|--------|-------------|
| `create` | `clientId`, `maxClients`, `url?` | Create a new room. The server assigns the 6-char code. `maxClients` must be a positive safe integer and includes the host. Keep `clientId` private to reclaim your slot. For the optional `url` template, see [Controller URL](#controller-url). |
| `join` | `clientId`, `room` | Join an existing room. Reusing your prior `clientId` reclaims your slot. |
| `send` | `data?`, `to?` | Send to all peers or a specific peer (`to` is a numeric index). |
| `set_state` | `data` | **Host only** (slot `0`). Retain a single state snapshot, replayed to clients on join/reconnect and pushed live to current peers. `data` is required; `null` is retained and replayed as `null` (a cleared-state signal), not removed. Capped at 16 KiB, counting the UTF-8 bytes of `data` as sent. |
| `close_room` | — | **Host only** (slot `0`). Delete the room and close every member's socket with code `4001` / `"room closed"`. No ack message; the sender's own `4001` close frame is the confirmation. |

### Server → Client

| type | fields | description |
|------|--------|-------------|
| `created` | `room`, `instance`, `region`, `index`, `url?` | Room created. `index` is your slot id (always `0` for the creator). `instance` identifies the holding machine for cross-instance routing; `region` is a label. `url` is the resolved [controller URL](#controller-url), if the host set one. |
| `joined` | `room`, `index`, `peers[]`, `url?` | Joined room. `index` is your slot id; `peers` lists the other present slot ids. `url` as in `created`. |
| `peer_joined` | `index` | A new peer joined the room |
| `peer_left` | `index` | A peer disconnected |
| `message` | `from`, `data?` | Relayed message from a peer (`from` is the sender's index). `data` is absent if the sender omitted it. |
| `state` | `data` | The host's retained snapshot, sent right after `joined` on (re)join, and on each host update. |
| `error` | `message` | Error description |

### Close codes

| code | reason | meaning | reconnect? |
|------|--------|---------|------------|
| `4000` | `replaced` | A newer connection joined with your `clientId` and took over the slot | No |
| `4001` | `room closed` | The host closed the room or stayed gone too long | No, the room is gone |
| `1009` | `message too large` | An incoming message exceeded 256 KiB | Yes, without resending that message |
| `1013` | `slow consumer`, `server busy` or `message timeout` | The connection stalled or the relay is under memory pressure | Yes, with the same `clientId` |

## Controller URL

A generic controller (say a native app where the player types the room code) needs to know *what to load* for a room. The host declares a `url` template on `create`, and the relay returns it resolved in `created`, every `joined`, and `GET /room/:code`, so a client holding only the code can find the page:

```js
ws.send(JSON.stringify({
  type: "create", clientId, maxClients: 4,
  url: "https://play.example.com/{room}#{instance}",
}));
// resolves to e.g. "https://play.example.com/Mu5h6Z#00bb33ff"
```

The relay fills in `{room}` and `{instance}` when creating the room. In this example the controller reads the machine ID from the URL fragment and adds `?instance=00bb33ff` to its WebSocket URL. A launcher can open the returned controller URL unchanged after validating its destination.

The template must start with `https://` followed by a host. It can contain up to 512 bytes, with balanced braces, no other placeholders, and no spaces or control characters. The relay checks the URL after substitution. Keep `{instance}` in the path, query or fragment because it is empty when the relay runs outside Fly without `INSTANCE_ID`.

## Limits

| limit | value | when exceeded |
|-------|-------|---------------|
| Incoming message, including the JSON envelope | 256 KiB | Close `1009` / `"message too large"` |
| Retained `set_state` data | 16 KiB | `State too large` error |
| Time to finish sending a message larger than 4 KiB | 10 seconds | Close `1013` |
| Distinct `clientId`s per room over its lifetime | 8,192 | `Room slot limit reached` error |
| Distinct `clientId`s across all rooms | 262,144 | `Server full` error |

Under memory pressure the relay answers `send` and `set_state` with a `Server busy` error, and it closes a connection that falls behind on reading with `1013`, or drops it if the close frame cannot be written. Known `clientId`s can always reconnect at the slot limits, subject to room capacity.

The relay pings a connection after 5 seconds without incoming data and drops it if no reply arrives within another 5. Browsers answer automatically.

The memory budgets behind these limits are in [`src/socket.rs`](src/socket.rs) and [`src/inbound.rs`](src/inbound.rs).

## HTTP API

The JSON endpoints (`/health` and `/room/:code`) include `Access-Control-Allow-Origin: *` and `Cache-Control: no-store`.

### `GET /health`

Liveness probe.

- **200**: `{ status: "ok" }`

### `GET /room/:code`

Look up a room. The 200 and 404 responses expose the handling machine's ID in the `X-Instance-Id` header, including to cross-origin browser clients. An empty room can still be joined during its 30-second grace period and reports `clients: 0`.

- **200**, room found: `{ clients: number, maxClients: number, origin: string, url?: string }`
- **404**, room not found: `{ error: "Room not found" }`
- **503** when routing fails or the relay is at its search limit. The room may still exist.

`origin` is the `Origin` header of the connection that created the room, or `unknown` if it sent none. `url` is the resolved [controller URL](#controller-url), if the host set one.

### `GET /metrics`

The server exposes these metrics in Prometheus text format.

- `party_sockets_clients` / `party_sockets_rooms` show live totals.
- `party_sockets_clients_by_origin` / `party_sockets_rooms_by_origin` show live counts for up to 100 origins ranked by connected clients.
- `party_sockets_connections_total` / `party_sockets_rooms_created_total` keep individual counters for the first 100 origins to open a WebSocket in each process. Even a short connection reserves its label until restart. This keeps historical counts stable as live traffic changes.
- `party_sockets_origins_tracked` reports how many origins have individual counters.
- `party_sockets_replay_failures_total` counts requests Fly returns after a failed replay, including redirects that drop a stale pin. It uses only the common labels.
- `party_sockets_discovery_failures_total` counts failed or rejected sibling searches once per request. A successful retry or a confirmed miss adds nothing.

Each per-origin metric groups remaining origins under `__other__`. The origins in this group can differ between gauges and counters.

All series are labeled with `instance`, `region`, `version`.

### `GET /` and any other path

**302** to `DASHBOARD_URL` if set; otherwise a plaintext `rooms` / `clients` snapshot for this machine.

## Run

The relay is a single Rust binary that listens on port 3000 by default. Local builds with rustup, CI and Docker all use the compiler pinned in [`rust-toolchain.toml`](rust-toolchain.toml).

```sh
cargo build --locked --release
./target/release/party-sockets
# or
PORT=8080 ./target/release/party-sockets
```

Or with Docker. The container runs as UID 1001.

```sh
docker build -t party-sockets .
docker run --rm -p 3000:3000 party-sockets
```

## Configuration

| variable | default | description |
|----------|---------|-------------|
| `PORT` | `3000` | TCP port to listen on |
| `INSTANCE_ID` | empty | Machine identifier echoed in the `created` message and `X-Instance-Id` response header |
| `REGION` | empty | Region label echoed in `created` and `/metrics` |
| `DASHBOARD_URL` | none | Where `GET /` redirects. Unset → plaintext `rooms` / `clients` snapshot |
| `IDLE_EXIT_SECONDS` | none | Exit cleanly after this long without a room. Set it only where something starts the relay again on demand |

## Dashboard

Import [`ops/grafana-dashboard.json`](ops/grafana-dashboard.json) into Grafana with a Prometheus datasource. The two routing panels show the average number of discovery and replay failures per minute by reporting region.

## Test

```sh
# Rust checks (the peer discovery tests need IPv6 loopback)
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked

# Black-box tests against the debug binary, run with Bun
cargo build --locked
bun test ./tests

# Live tests against a deployed instance
LIVE_URL=https://your-relay.example.com bun test ./tests/live.test.ts
```

[The black-box suite](tests/contract.test.ts) starts a fresh relay process for each test. Set `RELAY_BIN` to test another executable, and `CONTRACT_SLOW=1` to include the real two-minute host disconnect timeout.

The [live tests](tests/live.test.ts) use the authenticated `fly` CLI to list machines. A failed lookup, an empty list or a malformed machine entry fails the suite. Set `LIVE_MACHINES=id1:region1,id2:region2` to supply the list yourself.

Multi-machine tests skip on single-machine deployments. For a single relay outside Fly, set `LIVE_MACHINES=local FLY_APP_NAME=local` alongside `LIVE_URL`.

The stale-instance test uses a retired machine ID for the default Fly app, `party-sockets`. For another app, set `FLY_APP_NAME`. The stale-instance test then skips unless `LIVE_STALE_INSTANCE` names a retired machine of that app.

For a cold-start check, set `LIVE_MACHINES` to two already stopped machines in one region and run the live tests with `-t "first lookup"`. The test creates a room on one machine and immediately sends the first lookup through its sibling.

For load testing, see [`bench/`](bench/README.md).

## Deployment

[CI](.github/workflows/deploy.yml) runs the Rust checks and Bun contract tests before publishing an image.

- Pull requests to `main` run those checks once per revision, then build the Docker image locally and check `/health`. Branch pushes outside `main` do not start a separate run.
- Pushes to `main` publish a SHA-tagged image and deploy it to the [Kubernetes preview](k8s/ws-dev.yaml) at `wss://ws-dev.paperballoon.games`. CI skips pushes that only change `README.md` files or [the Grafana dashboard](ops/grafana-dashboard.json).
- Tags such as `3.0.1` publish a release image and deploy it to Fly, one Machine at a time. The `X.Y.Z` tag must match the package version in `Cargo.toml`. Keep `Cargo.lock` in sync for the locked build. The relay reports this version in `/metrics`.

On [Fly.io](https://fly.io) the platform-injected env vars unlock cross-instance and cross-region routing. None are required outside Fly.

| variable | role |
|----------|------|
| `FLY_APP_NAME` | Enables Fly replay routing, DNS-based peer discovery and a default `DASHBOARD_URL` (Fly's hosted Grafana for the app) |
| `FLY_MACHINE_ID` | Fallback for `INSTANCE_ID` |
| `FLY_REGION` | Fallback for `REGION` |

### Multi-instance routing

When deployed across multiple machines behind one anycast hostname, the upgrade URL can carry routing hints so connections land on the machine that holds the room:

```js
// Pin to a known instance + room (from a previous `created` response)
new WebSocket("wss://your-relay.fly.dev/Mu5h6Z?instance=00bb33ff");

// Manual code entry: the relay routes by the room code in the path
new WebSocket("wss://your-relay.fly.dev/Mu5h6Z");
```

Room codes carry their home region. When `FLY_APP_NAME` is set and the region appears in [`src/protocol.rs`](src/protocol.rs), the top 5 bits of the code encode the region index, so any machine can fly-replay a `/<code>` or `/room/<code>` request to the home region. There, machines probe each other over internal DNS to find the one holding the room. Otherwise the full 35-bit space is random and region routing is skipped.

Each machine admits 32 concurrent sibling searches. Local and pinned requests bypass this limit. A search ends as soon as a peer finds the room. When the first DNS response lists only the current machine in the region, the relay checks once more because a sibling may have just started. A second fresh list with no siblings permits a local miss. If both lists omit a live machine, a code lookup can still miss its room.

When a fresh list includes siblings, every listed sibling must return 404 to confirm a miss. The relay tries a second connection if the first times out after 250 ms. Two connection timeouts leave the search inconclusive, even when DNS briefly lists a stopped machine.

Fly DNS can stall on a single host while the private network still works. If it takes longer than 2.25 seconds, the search uses the siblings from the last successful query, the first of which runs at startup. The saved list can locate a room, but it may omit a machine that just started. A miss using that list returns 503 unless a fresh search confirms the result.

An inconclusive search gets one retry after 100–200 ms within the original three-second deadline. If the deadline expires, the retry fails or all search slots are busy, the relay returns 503 before a WebSocket upgrade or HTTP lookup can report a missing room.

Without `FLY_APP_NAME`, the server ignores routing hints and handles all requests locally, even when `INSTANCE_ID` and `REGION` are set. On Fly, a pin takes precedence over the room code. It may contain only ASCII letters, digits and hyphens, or the relay answers 400 instead of replaying.

Fly sets `fly-replay-src` on a replayed request. The receiving machine can still route it to a sibling. If the request landed outside the room's home region and Fly DNS lists no started machine there, the room cannot exist, so the relay treats it as missing instead of replaying again. When [a replay fails](https://docs.fly.io/networking/dynamic-request-routing#the-fly-replay-failed-header), Fly returns the request with `fly-replay-failed` and forbids another replay. A pinned HTTP request that lands on the wrong machine receives a 302 redirect with `instance` removed. Other failed replays receive 503, including WebSocket handshakes before the upgrade. Fly can reject malformed machine IDs before fallback.

A draining machine keeps its open rooms and replays new WebSockets that carry neither a room code nor a pin to another machine, so hosts can still create rooms during a deploy. Both [Fly](fly.toml) and the [Kubernetes preview](k8s/ws-dev.yaml) allow up to five minutes for games to finish before shutdown. Rooms do not migrate to the new process.
