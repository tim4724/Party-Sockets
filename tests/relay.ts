import { expect } from "bun:test";
import { createServer } from "node:net";

const host = "127.0.0.1";
const sockets = new Set<WebSocket>();
let child: Bun.Subprocess | undefined;

// Each test file registers this itself: hooks are scoped to the file, but
// this module is evaluated once per run.
export async function cleanup() {
  for (const ws of sockets) {
    // Do not leave empty rooms behind on a deployed relay.
    if (ws.readyState === WebSocket.OPEN) ws.send('{"type":"close_room"}');
    ws.close();
  }
  sockets.clear();
  if (child) {
    if (child.exitCode === null && child.signalCode === null) child.kill("SIGKILL");
    await child.exited;
    child = undefined;
  }
}

// Let the OS choose a port. The relay only needs to support PORT, with
// no special startup log format or control endpoint.
async function freePort(): Promise<number> {
  const listener = createServer();
  return new Promise((resolve, reject) => {
    listener.once("error", reject);
    listener.listen(0, host, () => {
      const address = listener.address();
      listener.close();
      if (!address || typeof address === "string") return reject(new Error("No TCP port"));
      resolve(address.port);
    });
  });
}

export async function start(extraEnv: Record<string, string> = {}) {
  const port = await freePort();
  const base = `${host}:${port}`;
  const binary = process.env.RELAY_BIN || `${import.meta.dir}/../target/debug/party-sockets`;
  const proc = Bun.spawn([binary], {
    env: {
      PATH: process.env.PATH, PORT: String(port), INSTANCE_ID: "relay-1", REGION: "fra",
      ...extraEnv,
    },
    stdout: "ignore",
    stderr: "inherit",
  });
  child = proc;

  function get(path: string, headers?: Record<string, string>) {
    return fetch(`http://${base}${path}`, { headers, redirect: "manual", signal: AbortSignal.timeout(1500) });
  }
  function connect(path = "/") {
    return openClient(new WebSocket(`ws://${base}${path}`, { headers: { Origin: "https://game.example" } }));
  }

  const deadline = Date.now() + 3000;
  while (Date.now() < deadline) {
    if (proc.exitCode !== null || proc.signalCode !== null) {
      throw new Error(`Relay exited before startup: ${proc.signalCode ?? proc.exitCode}`);
    }
    const health = await get("/health").catch(() => null);
    if (health) {
      expect(health.status).toBe(200);
      expect(await health.json()).toEqual({ status: "ok" });
      return { get, connect, proc };
    }
    await Bun.sleep(20);
  }
  throw new Error(`Relay did not answer /health on ${base}`);
}

// Buffer from the moment we connect. Checking the very next event catches
// stray broadcasts and preserves ordering even if joined + state arrive together.
export async function openClient(ws: WebSocket) {
  sockets.add(ws);
  type Frame = { data: unknown } | { code: number; reason: string };
  const events = new ReadableStream<Frame>({
    start(controller) {
      ws.onmessage = ({ data }) => controller.enqueue({ data });
      ws.onclose = ({ code, reason }) => {
        controller.enqueue({ code, reason });
        controller.close();
      };
    },
  }).getReader();
  await new Promise<void>((resolve, reject) => {
    ws.onopen = () => resolve();
    ws.onerror = () => reject(new Error(`Failed to connect to ${ws.url}`));
  });

  async function nextText() {
    const { value } = await events.read();
    if (!value) throw new Error("Socket already closed");
    if ("code" in value) {
      throw new Error(`Unexpected close ${value.code}: ${value.reason}`);
    }
    if (typeof value.data !== "string") throw new Error("Expected a text frame");
    return value.data;
  }
  async function next() {
    return JSON.parse(await nextText());
  }
  function send(message: object) {
    ws.send(JSON.stringify(message));
  }
  async function receive(expected: object) {
    expect(await next()).toEqual(expected);
  }
  async function error(message: string) {
    await receive({ type: "error", message });
  }
  async function closed(code: number, reason: string) {
    const { value } = await events.read();
    expect(value).toEqual({ code, reason });
  }
  return { ws, nextText, next, send, receive, error, closed };
}
