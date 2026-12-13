// Run through compare.sh. Each player sends one small JSON control per tick.
// Stagger rooms across ticks and include scheduling delays in achieved rate.
import { readFileSync } from "node:fs";
const seconds = Number(process.env.SECONDS_PER_CASE);
if (!Number.isSafeInteger(seconds) || seconds < 1) throw new Error("SECONDS_PER_CASE must be a positive integer");
const rooms = [];
const log = record => console.log(JSON.stringify({ quota: process.env.MODE, server: process.env.IMPL, ...record }));
const now = () => performance.now();
const round = n => Number(n.toFixed(2));
const fail = msg => { console.error(msg); process.exit(1); };
setTimeout(() => fail("Benchmark stalled"), (seconds * 6 + 90) * 1000).unref();

function sample() {
  const stat = readFileSync("/proc/1/stat", "utf8").split(" ");
  const status = readFileSync("/proc/1/status", "utf8");
  const mib = key => round(Number(status.match(new RegExp(key + ":\\s+(\\d+)"))[1]) / 1024);
  return { rss: mib("VmRSS"), peak: mib("VmHWM"), ticks: Number(stat[13]) + Number(stat[14]) };
}

let received = 0;
let sent = 0;
const latency = new Uint32Array(100001);
function connect(group, index, replay = false) {
  return new Promise(resolve => {
    const ws = new WebSocket("ws://127.0.0.1:3000/");
    ws.onerror = () => fail("socket error");
    ws.onclose = e => fail("unexpected close " + e.code);
    ws.onopen = () => ws.send(JSON.stringify(index === 0 ?
      { type: "create", clientId: "0", maxClients: group.next.length } :
      { type: "join", room: group.code, clientId: String(index) }));
    ws.onmessage = event => {
      const msg = JSON.parse(event.data);
      if (msg.type === "message") {
        const [origin, sequence, timestamp] = msg.data;
        if (origin !== group.id || !group.expects(index, msg.from) ||
            sequence !== group.next[index][msg.from]++) fail("unexpected delivery");
        const bucket = Math.min(100000, Math.floor((now() - timestamp) * 100));
        latency[bucket]++;
        received++;
      } else if (msg.type === "created" || msg.type === "joined") {
        if (msg.index !== index) fail("incorrect slot");
        group.code = msg.room;
        group.sockets[index] = ws;
        if (!replay) resolve();
      } else if (msg.type === "state") {
        if (group.sockets[index] !== ws || msg.data !== group.snapshot) fail("incorrect snapshot replay");
        group.states++;
        if (replay) resolve();
      } else if (msg.type !== "peer_joined") fail(JSON.stringify(msg));
    };
  });
}
async function populate(count, roomSize = 8) {
  const start = now();
  while (rooms.length < count) {
    const batch = [];
    for (let i = 0; i < 10 && rooms.length < count; i++) {
      const group = {
        sockets: [], id: rooms.length,
        next: Array.from({ length: roomSize }, () => new Uint32Array(roomSize)),
      };
      rooms.push(group);
      batch.push((async () => {
        for (let index = 0; index < roomSize; index++) await connect(group, index);
      })());
    }
    await Promise.all(batch);
  }
  const setupMs = round(now() - start);
  await Bun.sleep(300);
  log({ clients: count * roomSize, setupMs, ...sample() });
}

async function closeRooms() {
  await Promise.all(rooms.map(room => {
    const ended = room.sockets.map(ws => new Promise(resolve => {
      ws.onclose = e => e.code === 4001 ? resolve() : fail("missing room close");
    }));
    room.sockets[0].send('{"type":"close_room"}');
    return Promise.all(ended);
  }));
  rooms.length = 0;
}

// Keep 20 connections free for overlapping replacement handshakes.
async function churn() {
  await populate(247);
  const started = now();
  for (const room of rooms) {
    room.states = 0;
    room.snapshot = String(room.id).padEnd(16382, "x");
    room.sockets[0].send(JSON.stringify({ type: "set_state", data: room.snapshot }));
  }
  while (rooms.some(r => r.states < 7)) await Bun.sleep(5);
  log({ mode: "snapshots", rooms: rooms.length, ...sample() });
  for (let round = 0; round < 10; round++) {
    for (let i = 0; i < rooms.length; i += 20) {
      await Promise.all(rooms.slice(i, i + 20).map(async room => {
        const index = round % 7 + 1;
        const old = room.sockets[index];
        const closed = new Promise(resolve => {
          old.onclose = e => e.code === 4000 ? resolve() : fail("missing replacement close");
        });
        await Promise.all([closed, connect(room, index, true)]);
        if (room.states !== round + 8) fail("unexpected state count");
      }));
    }
  }
  log({ mode: "reconnect", replacements: rooms.length * 10, elapsedMs: round(now() - started), ...sample() });
  await closeRooms();
  const metrics = await (await fetch("http://127.0.0.1:3000/metrics")).text();
  for (const name of ["clients","rooms"]) {
    if (!new RegExp("^party_sockets_" + name + "[{].*[}] 0$", "m").test(metrics)) fail("incomplete cleanup");
  }
  log({ mode: "cleanup", ...sample() });
}

function percentile(p) {
  let total = 0;
  for (let i = 0; i < latency.length; i++) {
    total += latency[i];
    if (total >= received * p) return i / 100;
  }
}
async function load(hz, mode, duration, pattern = "grouped") {
  sent = received = 0;
  latency.fill(0);
  const roomSize = rooms[0].sockets.length;
  // With a separate display, only the four controllers send inputs.
  const first = mode === "host" || mode === "controller-broadcast" ? 1 : 0;
  const broadcast = mode === "broadcast" || mode === "controller-broadcast";
  const target = i => mode === "host" ? 0 : (i + 1) % roomSize;
  const expects = (to, from) => from >= first && (broadcast ? to !== from : to === target(from));
  for (const group of rooms) {
    group.expects = expects;
    for (const counters of group.next) counters.fill(0);
  }
  const before = sample();
  const start = now();
  for (let sequence = 0; sequence < duration * hz; sequence++) {
    for (const group of rooms) {
      const delay = start + (sequence + group.id / rooms.length) * 1000 / hz - now();
      if (delay >= 1) await Bun.sleep(Math.floor(delay));
      for (let i = first; i < roomSize; i++) {
        if (pattern === "spread") {
          const phase = (i - first) / (roomSize - first);
          const wait = start + (sequence + (group.id + phase) / rooms.length) * 1000 / hz - now();
          if (wait >= 1) await Bun.sleep(Math.floor(wait));
        }
        group.sockets[i].send(JSON.stringify({
          type: "send", to: broadcast ? undefined : target(i),
          data: [group.id, sequence, now(), "move", 0.125, -0.75],
        }));
        sent++;
      }
    }
  }
  const expected = sent * (broadcast ? roomSize - 1 : 1);
  while (received < expected && now() - start < duration * 1000 + 10000) await Bun.sleep(1);
  if (received !== expected) fail(`delivered ${received}/${expected}`);
  const elapsed = now() - start;
  const after = sample();
  log({ clients: rooms.length * roomSize, mode, hz, pattern, received,
    inputsPerSec: Math.round(sent * 1000 / elapsed), deliveriesPerSec: Math.round(received * 1000 / elapsed),
    cpuPercent: round((after.ticks - before.ticks) * 1000 / elapsed),
    p50ms: percentile(0.5), p95ms: percentile(0.95), p99ms: percentile(0.99), rssMiB: after.rss, peakMiB: after.peak });
}
for (let retry = 0; ; retry++) {
  const health = await fetch("http://127.0.0.1:3000/health").catch(() => null);
  if (health?.ok) break;
  if (retry >= 200) fail("server unavailable");
  await Bun.sleep(50);
}
log({ clients: 0, ...sample() });
if (process.env.MODE === "churn") {
  await churn();
  process.exit(0);
}
if (process.env.MODE === "four" || process.env.MODE === "four-baseline") {
  await populate(1, 4);
  await load(30, "broadcast", seconds, "spread");
  await load(60, "broadcast", seconds, "spread");
  await closeRooms();
  await populate(1, 5);
  await load(30, "host", seconds, "spread");
  await load(60, "host", seconds, "spread");
  await populate(10, 5);
  await load(30, "host", seconds, "spread");
  await load(30, "controller-broadcast", seconds, "spread");
  await closeRooms();
  process.exit(0);
}
await populate(6);
if (process.env.MODE === "controllers") {
  await load(30, "broadcast", seconds);
  await load(30, "broadcast", seconds, "spread");
  await populate(24);
  await load(30, "targeted", seconds);
} else if (process.env.MODE === "baseline") {
  await load(10, "broadcast", seconds);
  await load(30, "broadcast", seconds);
  await populate(250);
  await load(1, "targeted", seconds);
} else {
  await load(30, "broadcast", seconds);
  await populate(250);
  await load(30, "targeted", seconds);
  await load(10, "broadcast", seconds);
  await load(30, "broadcast", seconds);
}
process.exit(0);
