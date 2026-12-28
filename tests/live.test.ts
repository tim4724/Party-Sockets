import { afterEach, describe, expect, test } from "bun:test";
import { cleanup, openClient } from "./relay";

afterEach(cleanup);

// Black-box tests against a deployed server. Run with:
//   LIVE_URL=https://ws.hexstacker.com bun test ./tests/live.test.ts
// Everything skips when LIVE_URL is unset.

const LIVE = (process.env.LIVE_URL ?? "").replace(/\/$/, "");
const WS_URL = LIVE.replace(/^http/, "ws");

const FLY_APP = process.env.FLY_APP_NAME ?? "party-sockets";
// Fly can reject malformed IDs before replay. Use a retired machine from the target app.
const STALE_INSTANCE = process.env.LIVE_STALE_INSTANCE ||
  (FLY_APP === "party-sockets" ? "0804549bd66568" : "");

interface Machine { id: string; region: string }

// Every non-destroyed machine. Fly wakes stopped and suspended targets when a
// request pins to them, and filtering to started machines raced deploy bounces.
// LIVE_MACHINES="id1:region1,id2:region2" overrides flyctl.
function listMachines(): Machine[] {
  if (process.env.LIVE_MACHINES) {
    return process.env.LIVE_MACHINES.split(",").map((s) => {
      const [id, region = ""] = s.trim().split(":");
      return { id, region };
    }).filter((m) => m.id);
  }
  const proc = Bun.spawnSync(["fly", "machines", "list", "--json", "--app", FLY_APP]);
  if (proc.exitCode !== 0) throw new Error("Cannot list Fly machines. Check fly auth or set LIVE_MACHINES.");
  const machines: unknown = JSON.parse(proc.stdout.toString());
  if (!Array.isArray(machines)) throw new Error("Invalid Fly machine list.");
  return machines.filter(m => {
    if (m?.state === "destroyed") return false;
    if (!m || [m.id, m.region, m.state].some(v => typeof v !== "string" || !v.trim())) {
      throw new Error("Invalid Fly machine entry. Expected id, region and state.");
    }
    return true;
  });
}

const machines = LIVE ? listMachines() : [];
if (LIVE && !machines.length) throw new Error("No machines found for the requested live test.");
const single = machines.length < 2;
const byRegion = new Map(machines.filter((m) => m.region).map((m) => [m.region, m]));

function connect(instance?: string, path = "/") {
  const qs = instance ? `?instance=${encodeURIComponent(instance)}` : "";
  return openClient(new WebSocket(`${WS_URL}${path}${qs}`));
}

async function create(instance?: string, maxClients = 2) {
  const host = await connect(instance);
  host.send({ type: "create", clientId: crypto.randomUUID(), maxClients });
  const created = await host.next();
  expect(created.type).toBe("created");
  return { host, room: created.room as string, instance: created.instance as string, region: created.region as string };
}

describe.skipIf(!LIVE)("live", () => {
  // Run before other tests wake machines. Set LIVE_MACHINES to a stopped
  // pair for a cold-start check. Never stop machines hosting real games.
  const owner = machines.find(m => m.region && machines.some(p => p.region === m.region && p.id !== m.id));
  test.skipIf(!owner)("first lookup through a same-region sibling reaches the owner", async () => {
    const sibling = machines.find(m => m.region === owner!.region && m.id !== owner!.id)!;
    const { room, instance } = await create(owner!.id);
    expect(instance).toBe(owner!.id);
    const res = await fetch(`${LIVE}/room/${room}`, {
      headers: { "fly-force-instance-id": sibling.id },
    });
    expect(res.status).toBe(200);
    expect(res.headers.get("x-instance-id")).toBe(instance);
  }, 30000);

  test("/health returns ok", async () => {
    const res = await fetch(`${LIVE}/health`);
    expect(res.status).toBe(200);
    expect(await res.json()).toEqual({ status: "ok" });
  });

  test("reconnecting a guest restores the slot and retained state", async () => {
    const { host, room, instance } = await create();
    const join = { type: "join", room, clientId: crypto.randomUUID() };
    const joined = { type: "joined", room, index: 1, peers: [0] };
    const guest = await connect(instance);
    guest.send(join);
    await guest.receive(joined);
    await host.receive({ type: "peer_joined", index: 1 });

    const state = { round: 3, marker: crypto.randomUUID() };
    host.send({ type: "set_state", data: state });
    await guest.receive({ type: "state", data: state });
    guest.send({ type: "send", data: "hi" });
    await host.receive({ type: "message", from: 1, data: "hi" });
    guest.ws.close();
    await host.receive({ type: "peer_left", index: 1 });

    const back = await connect(instance, `/${room}`);
    back.send(join);
    await back.receive(joined);
    await back.receive({ type: "state", data: state });
    await host.receive({ type: "peer_joined", index: 1 });
    back.send({ type: "send", to: 0, data: state.marker });
    await host.receive({ type: "message", from: 1, data: state.marker });
    host.send({ type: "close_room" });
    await back.closed(4001, "room closed");
  }, 15000);

  test.skipIf(!STALE_INSTANCE)("stale ?instance= redirects to an unpinned health check", async () => {
    const pinned = new URL(`${LIVE}/health`);
    pinned.searchParams.set("instance", STALE_INSTANCE);
    const fallback = await fetch(pinned, { redirect: "manual" });
    expect(fallback.status).toBe(302);
    const location = fallback.headers.get("location");
    expect(location).toBe("/health");

    const res = await fetch(new URL(location!, pinned), { redirect: "manual" });
    expect(res.status).toBe(200);
    expect(await res.json()).toEqual({ status: "ok" });
  }, 15000); // Allow for the 5s Fly replay timeout and a cold start.

  // Cross-region WS handshakes (fra to nrt etc.) can run well past the default
  // 5s test timeout from a local machine.
  test.skipIf(single)("?instance= pins WS to each machine", async () => {
    for (const { id } of machines) {
      const { host, instance } = await create(id, 1);
      expect(instance).toBe(id);
      host.send({ type: "close_room" });
    }
  }, 30000);

  test.skipIf(single)("?instance= routes away from the LB default", async () => {
    const probe = await create(undefined, 1);
    probe.host.send({ type: "close_room" });
    const other = machines.find((m) => m.id !== probe.instance)!;
    expect((await create(other.id, 1)).instance).toBe(other.id);
  });

  test.skipIf(single)("path-based routing finds a room across machines", async () => {
    const { room, instance } = await create(machines[0].id);
    expect(instance).toBe(machines[0].id);

    // No ?instance=. Either the LB lands us on the host directly, or the path
    // probe and fly-replay route us there. Either way the join should succeed.
    const guest = await connect(undefined, `/${room}`);
    guest.send({ type: "join", clientId: crypto.randomUUID(), room });
    await guest.receive({ type: "joined", room, index: 1, peers: [0] });
  });

  // fly-force-instance-id is a fly-proxy header that pins the request to a
  // specific machine without putting `?instance=` in the URL, letting the
  // room-code routing fire (it skips when ?instance= is set). We mint a code
  // in region A, then GET /room/<code> on a machine in region B. Without
  // cross-region replay, B would 404 because the room isn't there; with it,
  // B emits `fly-replay region=A`, fly-proxy delivers to A, and the room is
  // found.
  test.skipIf(byRegion.size < 2)("cross-region replay: /room/<code> bounces to the home region", async () => {
    const [home, other] = [...byRegion.values()];
    const { room, region } = await create(home.id);
    expect(region).toBe(home.region);

    const res = await fetch(`${LIVE}/room/${room}`, {
      headers: { "fly-force-instance-id": other.id },
    });
    expect(res.status).toBe(200);
    // Equality with home.id proves the request was answered in region A.
    // Otherwise the test could pass for the wrong reason (Fly silently
    // dropping the header).
    expect(res.headers.get("x-instance-id")).toBe(home.id);
    expect((await res.json()).clients).toBe(1);
  }, 30000);

  // Fly delivers a replay for a region without machines to another region.
  test.skipIf(single || byRegion.has("ewr"))("a code from a region without machines is a missing room", async () => {
    const res = await fetch(`${LIVE}/room/AG7kr5`); // ewr
    expect(res.status).toBe(404);
    expect(await res.json()).toEqual({ error: "Room not found" });
  }, 30000);

  test.skipIf(single)("/room/<code> works without ?instance=", async () => {
    // Mint a room on a specific machine, then GET /room/<code> from the
    // anycast endpoint. The receiving machine should decode the region and
    // either serve locally or fly-replay to the home region.
    const { room } = await create(machines[0].id);
    const res = await fetch(`${LIVE}/room/${room}`);
    expect(res.status).toBe(200);
    expect((await res.json()).clients).toBe(1);
  });
});
