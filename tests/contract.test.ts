import { afterEach, expect, test } from "bun:test";
import { cleanup, start } from "./relay";

afterEach(cleanup);

// An overlong DNS label fails locally without relying on network access.
const flyApp = "x".repeat(64);

const version = (await Bun.file(`${import.meta.dir}/../Cargo.toml`).text()).match(/^version = "(.+)"$/m)![1];

type Relay = Awaited<ReturnType<typeof start>>;

async function create(relay: Relay, maxClients = 4, template?: string) {
  const host = await relay.connect();
  host.send({ type: "create", clientId: "host", maxClients, url: template });
  const created = await host.next();
  expect(created.room).toMatch(/^[1-9A-HJ-NP-Za-km-z]{6}$/);
  const room: string = created.room;
  const url = template?.replaceAll("{room}", room).replaceAll("{instance}", "relay-1");
  const extra = url ? { url } : {};
  expect(created).toEqual({ type: "created", room, instance: "relay-1", region: "fra", index: 0, ...extra });

  async function join(clientId: string, index: number, peers: number[]) {
    const client = await relay.connect(`/${room}?instance=relay-1`);
    client.send({ type: "join", room, clientId });
    await client.receive({ type: "joined", room, index, peers, ...extra });
    return client;
  }
  return { host, room, join };
}

test("host can reclaim slot zero during the grace period", async () => {
  const relay = await start();
  const { host, join } = await create(relay);
  const guest = await join("guest", 1, [0]);
  await host.receive({ type: "peer_joined", index: 1 });
  host.send({ type: "set_state", data: { round: 7 } });
  await guest.receive({ type: "state", data: { round: 7 } });
  host.ws.close();
  await guest.receive({ type: "peer_left", index: 0 });
  const back = await join("host", 0, [1]);
  await back.receive({ type: "state", data: { round: 7 } });
  await guest.receive({ type: "peer_joined", index: 0 });
  back.send({ type: "close_room" });
  await guest.closed(4001, "room closed");
  await back.closed(4001, "room closed");
});

test.skipIf(process.env.CONTRACT_SLOW !== "1")("hostless room expires after two minutes", async () => {
  const relay = await start();
  const { host, room, join } = await create(relay);
  const guest = await join("guest", 1, [0]);
  await host.receive({ type: "peer_joined", index: 1 });
  const left = Date.now();
  host.ws.close();
  await guest.receive({ type: "peer_left", index: 0 });
  await guest.closed(4001, "room closed");
  expect(Date.now() - left).toBeGreaterThanOrEqual(119_000);
  expect((await relay.get(`/room/${room}`)).status).toBe(404);
}, 130_000);

test("room lookup, controller URL, live counts and final disconnect", async () => {
  const relay = await start();
  const health = await relay.get("/health?instance=elsewhere");
  expect(health.status).toBe(200);
  expect(health.headers.get("access-control-allow-origin")).toBe("*");
  const { host, room, join } = await create(relay, 2, "https://play.example/{room}?i={instance}&r={room}");
  const guest = await join("guest", 1, [0]);
  await host.receive({ type: "peer_joined", index: 1 });
  const info = await relay.get(`/room/${room}`);
  expect(info.status).toBe(200);
  expect(info.headers.get("cache-control")).toBe("no-store");
  expect((await relay.get(`/room/${room}`, { "fly-replay-failed": "reason=timeout" })).status).toBe(200);
  expect(info.headers.get("x-instance-id")).toBe("relay-1");
  expect(info.headers.get("access-control-expose-headers")?.toLowerCase()).toBe("x-instance-id");
  expect(info.headers.get("access-control-allow-origin")).toBe("*");
  expect(await info.json()).toEqual({
    clients: 2, maxClients: 2, origin: "https://game.example",
    url: `https://play.example/${room}?i=relay-1&r=${room}`,
  });
  const summary = await relay.get("/");
  expect(await summary.text()).toBe("rooms: 1\nclients: 2\n");

  guest.ws.close();
  await host.receive({ type: "peer_left", index: 1 });
  const remaining = await relay.get(`/room/${room}`);
  expect(await remaining.json()).toMatchObject({ clients: 1 });
  host.ws.close();
  // Closing a socket and querying over HTTP are independent connections.
  let clients = 1;
  for (let i = 0; i < 50 && clients > 0; i++) {
    await Bun.sleep(10);
    ({ clients } = await (await relay.get(`/room/${room}`)).json());
  }
  expect(clients).toBe(0);
  const back = await join("host", 0, []);
  back.send({ type: "close_room" });
  await back.closed(4001, "room closed");
  const response = await relay.get(`/room/${room}`);
  expect(response.status).toBe(404);
  expect(response.headers.get("cache-control")).toBe("no-store");
  expect(response.headers.get("x-instance-id")).toBe("relay-1");
  expect(await response.json()).toEqual({ error: "Room not found" });
});

test("a full room keeps the seat of a disconnected host", async () => {
  const relay = await start();
  const { host, room, join } = await create(relay, 2);
  const guest = await join("guest", 1, [0]);
  host.ws.close();
  await guest.receive({ type: "peer_left", index: 0 });
  const newcomer = await relay.connect();
  newcomer.send({ type: "join", clientId: "newcomer", room });
  await newcomer.error("Room is full");
  await join("host", 0, [1]);
  await guest.receive({ type: "peer_joined", index: 0 });
});

test("malformed requests return errors and leave the socket usable", async () => {
  const relay = await start();
  const client = await relay.connect();
  client.ws.send("{");
  await client.error("Invalid JSON");
  for (const raw of ["null", "[]", "false", "{}", '{"type":7}']) {
    client.ws.send(raw);
    await client.error("Expected an object with a string type");
  }
  client.send({ type: "unknown" });
  await client.error("Unknown message type");
  for (const type of ["send", "set_state", "close_room"]) {
    client.send({ type, data: "test" });
    await client.error("Not in a room");
  }
  for (const type of ["create", "join"]) {
    client.send({ type, clientId: "" });
    await client.error("clientId is required");
  }
  client.send({ type: "join", clientId: "a" });
  await client.error("room is required");
  client.send({ type: "join", clientId: "a", room: "ABCDEF" });
  await client.error("Room not found");
  for (const maxClients of [undefined, null, "2", 0, -1, 1.5, 2 ** 53]) {
    client.send({ type: "create", clientId: "a", maxClients });
    await client.error("maxClients must be a positive safe integer");
  }
  client.ws.send('{"type":"create","clientId":"a","maxClients":2.0}');
  await client.error("maxClients must be a positive safe integer");
  client.send({ type: "create", clientId: "a", maxClients: Number.MAX_SAFE_INTEGER });
  const created = await client.next();
  expect(created.type).toBe("created");
  const info = await relay.get(`/room/${created.room}`);
  expect(await info.json()).toEqual({
    clients: 1, maxClients: Number.MAX_SAFE_INTEGER, origin: "https://game.example",
  });
  for (const type of ["create", "join"]) {
    client.send({ type, clientId: "b", room: created.room, maxClients: 2 });
    await client.error("Already in a room");
  }
});

test("controller template validation and 512-byte UTF-8 limit", async () => {
  const relay = await start();
  const client = await relay.connect();
  const prefix = "https://example.com/";
  const limit = prefix + "é".repeat((512 - prefix.length) / 2);
  const cases = [
    [123, "url must be a string"],
    ["/relative", "url is not a valid URL"],
    ["https:/controller.example/play", "url is not a valid URL"],
    ["http://example.com", "url must be an https URL"],
    [prefix + "{unknown}", "Unknown url placeholder: {unknown}"],
    [prefix + "{room", "url has an unmatched placeholder brace"],
    [prefix + "a\tb", "url must not contain spaces or control characters"],
    [prefix + "a b", "url must not contain spaces or control characters"],
    [limit + "a", "url too large"],
  ] as const;
  for (const [url, error] of cases) {
    client.send({ type: "create", clientId: "host", maxClients: 2, url });
    await client.error(error);
  }
  client.send({ type: "create", clientId: "host", maxClients: 2, url: limit });
  expect(await client.next()).toMatchObject({ type: "created", url: limit });
});

test("broadcast excludes sender and other rooms, targeted messages stay private", async () => {
  const relay = await start();
  const { host, join } = await create(relay);
  const other = await create(relay);
  const a = await join("a", 1, [0]);
  await host.receive({ type: "peer_joined", index: 1 });
  const b = await join("b", 2, [0, 1]);
  await host.receive({ type: "peer_joined", index: 2 });
  await a.receive({ type: "peer_joined", index: 2 });

  const data = { move: ["←", null, 2.5, true] };
  a.send({ type: "send", data });
  await host.receive({ type: "message", from: 1, data });
  await b.receive({ type: "message", from: 1, data });
  b.send({ type: "send", to: 1, data: false });
  await a.receive({ type: "message", from: 2, data: false });

  // Request a known response on each socket to expose any extra frames
  // without guessing how long a quiet socket should take.
  for (const client of [host, a, b, other.host]) {
    for (const to of [99, -1, "1", 1.5, null, 2 ** 32]) {
      client.send({ type: "send", to, data: null });
      await client.error("Target peer not found");
    }
  }
});

test("in-room envelope errors, ordered bursts and long text frames", async () => {
  const relay = await start();
  const { host, join } = await create(relay);
  const guest = await join("guest", 1, [0]);
  await host.receive({ type: "peer_joined", index: 1 });
  host.ws.send(new Uint8Array([0xff]));
  await host.error("Invalid JSON");
  host.ws.send(new TextEncoder().encode('{"type":"send","data":"hello"}'));
  await guest.receive({ type: "message", from: 0, data: "hello" });
  host.ws.send('["send",0,"wrong envelope"]');
  await host.error("Expected an object with a string type");
  host.ws.send('{"type":"send","data":{"broken":}}');
  await host.error("Invalid JSON");
  for (let n = 0; n < 128; n++) host.send({ type: "send", data: n });
  for (let n = 0; n < 128; n++) await guest.receive({ type: "message", from: 0, data: n });
  for (const data of ["é".repeat(90), "x".repeat(70_000), null]) {
    host.send({ type: "send", to: 1, data });
    await guest.receive({ type: "message", from: 0, data });
  }
  host.ws.send(String.raw`{"type":"send","to":1,"data":"line\n\"quoted\""}`);
  await guest.receive({ type: "message", from: 0, data: 'line\n"quoted"' });
  // The target must be written as a plain JSON integer.
  for (const to of ["1.0", "1e0", "-0"]) {
    host.ws.send(`{"type":"send","to":${to},"data":null}`);
    await host.error("Target peer not found");
  }
  host.send({ type: "send", to: 1 });
  await guest.receive({ type: "message", from: 0 });
});

test("escaped keys, duplicate fields and large signaling payloads survive relay parsing", async () => {
  const relay = await start();
  const { host, join } = await create(relay);
  const guest = await join("guest", 1, [0]);
  await host.receive({ type: "peer_joined", index: 1 });
  guest.ws.send(String.raw`{"ty\u0070e":"s\u0065nd","to":1,"to":0,"data":null,"data":{"ice":"a\nb"}}`);
  await host.receive({ type: "message", from: 1, data: { ice: "a\nb" } });
  const data = { __rtc: "offer", sdp: { type: "offer", sdp: "a=example\r\n".repeat(8192) } };
  guest.send({ type: "send", to: 0, data });
  await host.receive({ type: "message", from: 1, data });
  const dense = Array(40_000).fill(0);
  guest.send({ type: "set_state", data: dense });
  await guest.error("Only the host can set state");
  host.send({ type: "set_state", data: dense });
  await host.error("State too large");
  guest.ws.send('{"type":"send","to":0} {}');
  await guest.error("Invalid JSON");
});

test("incoming messages are limited to 256 KiB including the envelope", async () => {
  const relay = await start();
  const { host, join } = await create(relay);
  const guest = await join("guest", 1, [0]);
  await host.receive({ type: "peer_joined", index: 1 });
  const empty = { type: "send", to: 0, data: "" };
  const data = "s".repeat(256 * 1024 - JSON.stringify(empty).length);
  guest.send({ ...empty, data });
  await host.receive({ type: "message", from: 1, data });
  guest.send({ ...empty, data: data + "s" });
  await guest.closed(1009, "message too large");
  await host.receive({ type: "peer_left", index: 1 });
});

test("replacing a live connection at capacity keeps the slot and suppresses peer churn", async () => {
  const relay = await start();
  const { host, room, join } = await create(relay, 2, "https://example.org/{room}");
  const old = await join("a", 1, [0]);
  await host.receive({ type: "peer_joined", index: 1 });
  host.send({ type: "set_state", data: { round: 2 } });
  await old.receive({ type: "state", data: { round: 2 } });
  const replacement = await join("a", 1, [0]);
  await old.closed(4000, "replaced");
  await replacement.receive({ type: "state", data: { round: 2 } });
  replacement.send({ type: "send", to: 0, data: "back" });
  await host.receive({ type: "message", from: 1, data: "back" });
  host.send({ type: "send", to: 1, data: "ack" });
  await replacement.receive({ type: "message", from: 0, data: "ack" });
  const info = await relay.get(`/room/${room}`);
  expect(await info.json()).toMatchObject({ clients: 2 });
});

test("concurrent joins for the last slot admit exactly one guest", async () => {
  const relay = await start();
  const { host, room } = await create(relay, 2);
  const clients = await Promise.all(Array.from({ length: 8 }, () => relay.connect()));
  clients.forEach((client, i) => client.send({ type: "join", room, clientId: String(i) }));
  const replies = await Promise.all(clients.map(client => client.next()));
  const winners = replies.filter(reply => reply.type === "joined");
  expect(winners).toEqual([{ type: "joined", room, index: 1, peers: [0] }]);
  for (const reply of replies) {
    if (reply.type !== "joined") expect(reply).toEqual({ type: "error", message: "Room is full" });
  }
  await host.receive({ type: "peer_joined", index: 1 });
  clients[replies.indexOf(winners[0])].ws.close();
  await host.receive({ type: "peer_left", index: 1 });
});

test("capacity counts live clients and disconnected slots keep their identities", async () => {
  const relay = await start();
  const { host, room, join } = await create(relay, 2);
  const first = await join("first", 1, [0]);
  await host.receive({ type: "peer_joined", index: 1 });
  first.ws.close();
  await host.receive({ type: "peer_left", index: 1 });
  host.send({ type: "send", to: 1, data: "gone" });
  await host.error("Target peer not found");
  const second = await join("second", 2, [0]);
  await host.receive({ type: "peer_joined", index: 2 });
  const back = await relay.connect();
  back.send({ type: "join", room, clientId: "first" });
  await back.error("Room is full");
  second.ws.close();
  await host.receive({ type: "peer_left", index: 2 });
  back.send({ type: "join", room, clientId: "first" });
  await back.receive({ type: "joined", room, index: 1, peers: [0] });
  await host.receive({ type: "peer_joined", index: 1 });
});

test("only the host can update or close a room, null replaces and replays the snapshot", async () => {
  const relay = await start();
  const { host, room, join } = await create(relay);
  const guest = await join("a", 1, [0]);
  await host.receive({ type: "peer_joined", index: 1 });
  guest.send({ type: "set_state", data: "invalid" });
  await guest.error("Only the host can set state");
  guest.send({ type: "close_room" });
  await guest.error("Only the host can close the room");
  for (const data of [{ round: 1 }, null]) {
    host.send({ type: "set_state", data });
    await guest.receive({ type: "state", data });
  }
  const late = await join("b", 2, [0, 1]);
  await late.receive({ type: "state", data: null });
  await host.receive({ type: "peer_joined", index: 2 });
  await guest.receive({ type: "peer_joined", index: 2 });
  host.send({ type: "close_room" });
  for (const client of [host, guest, late]) await client.closed(4001, "room closed");
  expect((await relay.get(`/room/${room}`)).status).toBe(404);
  const stale = await relay.connect();
  stale.send({ type: "join", clientId: "a", room });
  await stale.error("Room not found");
});

test("16 KiB includes serialized UTF-8 quotes and failed updates preserve retained state", async () => {
  const relay = await start();
  const { host, join } = await create(relay);
  const data = "é".repeat(8191);
  host.send({ type: "set_state", data });
  host.send({ type: "set_state", data: data + "a" });
  await host.error("State too large");
  host.send({ type: "set_state" });
  await host.error("State data is required");
  const guest = await join("guest", 1, [0]);
  await guest.receive({ type: "state", data });
});

test("send and set_state preserve the original JSON bytes, including on replay", async () => {
  const relay = await start();
  const { host, join } = await create(relay);
  const guest = await join("guest", 1, [0]);
  await host.receive({ type: "peer_joined", index: 1 });
  const deep = "[".repeat(200) + "0" + "]".repeat(200);
  for (const raw of [
    '{"b":1, "a":2.0, "c":1e2, "b":3}',
    "[" + "1e20,".repeat(800) + "0]",
    '"\\ud800"',
    deep,
  ]) {
    host.ws.send(`{"type":"send","data":${raw}}`);
    expect(await guest.nextText()).toBe(`{"type":"message","from":0,"data":${raw}}`);
    host.ws.send(`{"type":"set_state","data":${raw}}`);
    expect(await guest.nextText()).toBe(`{"type":"state","data":${raw}}`);
  }
  // 20 KiB as sent, although JSON.stringify would shorten each 1.0 to 1.
  host.ws.send('{"type":"set_state","data":[' + "1.0,".repeat(5000) + "0]}");
  await host.error("State too large");
  const late = await join("late", 2, [0, 1]);
  expect(await late.nextText()).toBe(`{"type":"state","data":${deep}}`);
});

test("Prometheus live gauges fall on close while per-origin counters persist", async () => {
  const relay = await start();
  const { host, join } = await create(relay);
  const guest = await join("guest", 1, [0]);
  await host.receive({ type: "peer_joined", index: 1 });

  async function checkMetrics(active: boolean) {
    const response = await relay.get("/metrics");
    expect(response.status).toBe(200);
    expect(response.headers.get("content-type")).toContain("text/plain");
    const lines = (await response.text()).split("\n");
    function sample(name: string, value: number, byOrigin = false) {
      const line = lines.find(s => s.startsWith(`party_sockets_${name}{`) &&
        (!byOrigin || s.includes('origin="https://game.example"')));
      expect(line).toContain('instance="relay-1"');
      expect(line).toContain('region="FRA"');
      expect(line).toContain(`version="${version}"`);
      expect(Number(line!.split("} ")[1])).toBe(value);
    }
    sample("clients", active ? 2 : 0);
    sample("rooms", active ? 1 : 0);
    sample("clients_by_origin", active ? 2 : 0, true);
    sample("rooms_by_origin", active ? 1 : 0, true);
    sample("connections_total", 2, true);
    sample("rooms_created_total", 1, true);
  }
  await checkMetrics(true);
  host.send({ type: "close_room" });
  await host.closed(4001, "room closed");
  await guest.closed(4001, "room closed");
  await checkMetrics(false);
});

test("Fly keeps every historical region index stable", async () => {
  // Fixed room codes with the low 30 bits zero.
  const relay = await start({ FLY_APP_NAME: flyApp });
  // The next test checks fra (index 6) on a locally created room.
  for (const [code, region] of [
    ["111111", "ams"], ["2dtD35", "arn"], ["4GmR59", "bom"], ["5ued7D", "cdg"],
    ["7YXq9H", "dfw"], ["9BR3BM", "ewr"], ["CTBTFV", "gru"],
    ["E64fHZ", "iad"], ["FiwsKd", "jnb"], ["HMq5Mh", "lax"], ["JziHPm", "lhr"],
    ["LdbVRq", "nrt"], ["NGUhTu", "ord"], ["PuMuVy", "sin"], ["RYF7Y3", "sjc"],
    ["TB8Ka7", "syd"], ["Up1XcB", "yyz"],
  ]) {
    const response = await relay.get("/room/" + code);
    expect(response.headers.get("fly-replay")).toBe(`region=${region};timeout=5s;fallback=force_self`);
  }
});

test("inconclusive discovery returns 503 before lookup or WebSocket join", async () => {
  const relay = await start({ FLY_APP_NAME: flyApp });
  const code = "ApJFDR"; // fra, region index 6, body 0
  const lookup = await relay.get(`/room/${code}`);
  expect(lookup.status).toBe(503);
  expect(lookup.headers.get("access-control-allow-origin")).toBe("*");
  expect(await lookup.json()).toEqual({ error: "Routing temporarily unavailable" });
  const join = await relay.get(`/${code}`, { connection: "Upgrade", upgrade: "websocket" });
  expect(join.status).toBe(503);
  expect((await relay.get(`/room/${code}?instance=relay-1`)).status).toBe(404);
  // A bounced replay keeps trying the home region (iad) unless DNS rules it out.
  const bounced = await relay.get("/room/E64fHZ", { "fly-replay-src": "instance=other;region=lhr" });
  expect(bounced.headers.get("fly-replay")).toBe("region=iad;timeout=5s;fallback=force_self");
  const { room } = await create(relay, 2, "https://play.example/{room}?pbp=web#{instance}");
  const info = await relay.get(`/room/${room}`);
  expect((await info.json()).url).toBe(`https://play.example/${room}?pbp=web#relay-1`);
  const metrics = await (await relay.get("/metrics")).text();
  expect(metrics).toMatch(/^party_sockets_discovery_failures_total\{[^}]+\} 2$/m);
});

test("Fly routes room codes and pins without replay loops", async () => {
  const relay = await start({ FLY_APP_NAME: flyApp, DASHBOARD_URL: "https://dashboard.example/" });
  const { room } = await create(relay);
  // Fixed protocol vectors independent of the relay's region table.
  const alphabet = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
  const packed = [...room].reduce((n, c) => n * 58 + alphabet.indexOf(c), 0);
  expect(Math.floor(packed / 2 ** 30)).toBe(6); // fra
  const remote = "E64fHZ"; // iad, region index 8, body 0
  for (const path of [`/${remote}`, `/room/${remote}`, "/%4564fHZ", "/room/%4564fHZ"]) {
    const replay = await relay.get(path);
    expect(replay.status).toBe(409);
    expect(replay.headers.get("fly-replay")).toBe("region=iad;timeout=5s;fallback=force_self");
  }
  const pin = await relay.get(`/${remote}?instance=other`);
  expect(pin.status).toBe(409);
  expect(pin.headers.get("fly-replay")).toBe("instance=other;timeout=5s;fallback=force_self");
  const source = { "fly-replay-src": "instance=other;region=lhr" };
  expect((await relay.get(`/room/${room}`, source)).status).toBe(200);
  const fallback = { "fly-replay-failed": "instance=other;reason=no_candidate;elapsed_ms=42" };
  const clean = await relay.get("/health?instance=other&keep=yes", fallback);
  expect(clean.status).toBe(302);
  expect(clean.headers.get("location")).toBe("/health?keep=yes");
  expect(clean.headers.get("cache-control")).toBe("no-store");
  expect(clean.headers.get("access-control-allow-origin")).toBe("*");
  const failed = { "fly-replay-failed": "region=iad;reason=timeout;elapsed_ms=5000" };
  const upgrade = { connection: "Upgrade", upgrade: "websocket" };
  for (const [path, headers] of [
    [`/room/${remote}`, failed],
    [`/room/${room}`, { ...source, ...fallback }],
    [`/${remote}`, { ...upgrade, ...failed }],
    [`/${room}?instance=other`, { ...upgrade, ...fallback }],
  ] as const) {
    const unavailable = await relay.get(path, headers);
    expect(unavailable.status).toBe(503);
    expect(unavailable.headers.has("fly-replay")).toBe(false);
    expect(unavailable.headers.get("access-control-allow-origin")).toBe("*");
    expect(await unavailable.json()).toEqual({ error: "Routing temporarily unavailable" });
  }
  const metrics = await (await relay.get("/metrics")).text();
  expect(metrics).toMatch(/^party_sockets_replay_failures_total\{[^}]+\} 5$/m);
  expect(metrics).not.toContain("elapsed_ms");
  expect(metrics).not.toContain(room);
  const dashboard = await relay.get("/");
  expect(dashboard.status).toBe(302);
  expect(dashboard.headers.get("location")).toBe("https://dashboard.example/");
});

test("a stale pin redirect drops every instance hint and preserves repeated query values", async () => {
  const relay = await start({ FLY_APP_NAME: flyApp });
  const fallback = { "fly-replay-failed": "reason=no_candidate" };
  const retry = await relay.get("/room/ABCDEF?instance=old&a=1&instance=older&a=2", fallback);
  expect(retry.status).toBe(302);
  expect(retry.headers.get("location")).toBe("/room/ABCDEF?a=1&a=2");
});

test("SIGTERM rejects new games, supports active rooms and exits cleanly when empty", async () => {
  const relay = await start();
  const { host, join } = await create(relay);
  relay.proc.kill("SIGTERM");
  // Signal delivery races the first request. Close any room created before
  // the relay received SIGTERM so it cannot keep the process alive.
  for (let attempt = 0; ; attempt++) {
    const probe = await relay.connect();
    probe.send({ type: "create", clientId: "probe", maxClients: 1 });
    const reply = await probe.next();
    if (reply.type !== "created" || attempt >= 10) {
      expect(reply).toEqual({ type: "error", message: "Server draining" });
      break;
    }
    probe.send({ type: "close_room" });
    await probe.closed(4001, "room closed");
    await Bun.sleep(10);
  }
  const guest = await join("guest", 1, [0]);
  await host.receive({ type: "peer_joined", index: 1 });
  guest.send({ type: "send", data: "still here" });
  await host.receive({ type: "message", from: 1, data: "still here" });
  host.send({ type: "close_room" });
  await guest.closed(4001, "room closed");
  await host.closed(4001, "room closed");
  expect(await relay.proc.exited).toBe(0);
});

test("an idle relay exits cleanly, but never while a room is open", async () => {
  const relay = await start({ IDLE_EXIT_SECONDS: "1" });
  const { host } = await create(relay);
  await Bun.sleep(2000);
  expect(relay.proc.exitCode).toBeNull();
  const closedAt = Date.now();
  host.send({ type: "close_room" });
  await host.closed(4001, "room closed");
  expect(await relay.proc.exited).toBe(0);
  expect(Date.now() - closedAt).toBeGreaterThanOrEqual(1000);
}, 10_000);

test("a draining Fly machine hands new hosts to another machine", async () => {
  const relay = await start({ FLY_APP_NAME: flyApp });
  const { host, room } = await create(relay);
  const upgrade = { connection: "Upgrade", upgrade: "websocket" };
  relay.proc.kill("SIGINT");
  // Signal delivery races the first request.
  const deadline = Date.now() + 3000;
  let replay;
  do replay = await relay.get("/", upgrade).catch(() => null);
  while (replay?.status !== 409 && Date.now() < deadline);
  expect(replay?.status).toBe(409);
  expect(replay?.headers.get("fly-replay")).toBe("elsewhere=true;timeout=5s;fallback=force_self");
  const failed = { ...upgrade, "fly-replay-failed": "reason=no_candidate;elapsed_ms=42" };
  expect((await relay.get("/", failed)).status).toBe(503);
  // Either a room code or a pin alone still reaches a room that is open here.
  for (const [i, path] of [`/${room}`, "/?instance=relay-1"].entries()) {
    const guest = await relay.connect(path);
    guest.send({ type: "join", clientId: `guest-${i}`, room });
    expect(await guest.next()).toMatchObject({ type: "joined", room, index: i + 1 });
  }
  host.send({ type: "close_room" });
  expect(await relay.proc.exited).toBe(0);
});
