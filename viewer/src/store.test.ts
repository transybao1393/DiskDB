// The store against a scripted back end: what the status bar and the key
// list show when the connection drops and comes back, and when the server
// forgets the position of a key listing.

import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import type { Blob, Endpoint, Status } from "./lib/types";

type Store = typeof import("./store");
type Api = typeof import("./api");

let store: Store;
let api: Api;

const endpoint: Endpoint = { host: "127.0.0.1", port: 6380, socket: null, tls: false, ca_file: null };

function status(patch: Partial<Status> = {}, scan = false): Status {
  return {
    endpoint: "127.0.0.1:6380",
    server: "DiskDB",
    version: "3.0.0",
    ops_per_sec: 0,
    memory_bytes: 0,
    clients: 1,
    editing: false,
    reconnects: 0,
    caps: { scan, scan_type: scan, scan_type_json: scan, xrevrange: null },
    ...patch,
  };
}

const blob = (text: string): Blob => ({ text, len: text.length, truncated: false });

beforeAll(async () => {
  // The store runs in a web view; here the timers of Node stand in for it.
  vi.stubGlobal("window", globalThis);
  store = await import("./store");
  api = await import("./api");
});

beforeEach(() => {
  vi.useFakeTimers();
});

afterEach(async () => {
  await store.disconnect();
  vi.useRealTimers();
});

describe("a lost connection", () => {
  it("shows as reconnecting, and as connected again when the server is back", async () => {
    let down = false;
    let reconnects = 0;
    api.setBackend(async (cmd) => {
      if (cmd === "connect") return status();
      if (cmd === "status") {
        if (down) throw { kind: "disconnected", message: "Not connected. Reconnecting failed: connection refused" };
        return status({ reconnects });
      }
      return null;
    });

    await store.connect("local", endpoint, "");
    expect(store.getState().link).toBe("connected");

    // The server goes away: the next poll, two seconds later, fails.
    down = true;
    await vi.advanceTimersByTimeAsync(2000);
    let s = store.getState();
    expect(s.link).toBe("reconnecting");
    expect(s.linkMessage).toContain("Reconnecting failed");
    // Still the same session: tabs and the key list are kept.
    expect(s.connected).toBe(true);
    expect(s.status?.version).toBe("3.0.0");

    // It stays that way for as long as the server is away.
    await vi.advanceTimersByTimeAsync(6000);
    expect(store.getState().link).toBe("reconnecting");

    // The server is back: the Rust side reconnected on the next call.
    down = false;
    reconnects = 1;
    await vi.advanceTimersByTimeAsync(2000);
    s = store.getState();
    expect(s.link).toBe("connected");
    expect(s.linkMessage).toBe("");
    expect(s.status?.reconnects).toBe(1);
    expect(s.toast).toBe("Reconnected to the server.");
  });
});

describe("a scan position the server no longer knows", () => {
  const keys = Array.from({ length: 2500 }, (_, i) => `k:${String(i).padStart(4, "0")}`);

  /** A back end that pages `keys` 1000 at a time and fails as told. */
  function backend(stale: () => boolean, calls: string[]) {
    return async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "connect" || cmd === "status") return status({}, true);
      if (cmd === "total_keys") return keys.length;
      if (cmd === "key_meta") return [];
      if (cmd === "scan_page") {
        const cursor = String(args?.cursor);
        calls.push(cursor);
        if (cursor !== "0" && stale()) {
          throw { kind: "stale_cursor", message: "The server no longer knows the scan position (ERR invalid cursor)." };
        }
        const start = Number(cursor);
        const end = Math.min(start + 1000, keys.length);
        return { cursor: end === keys.length ? "0" : String(end), done: end === keys.length, keys: keys.slice(start, end).map(blob), examined: end - start };
      }
      return null;
    };
  }

  it("starts the listing again from 0, once, and says so", async () => {
    const calls: string[] = [];
    let failures = 1;
    api.setBackend(backend(() => failures-- > 0, calls));

    await store.connect("local", endpoint, "");
    await vi.advanceTimersByTimeAsync(100);

    const s = store.getState();
    // 0, then 1000 is refused; again 0, 1000, 2000.
    expect(calls).toEqual(["0", "1000", "0", "1000", "2000"]);
    expect(s.scan.done).toBe(true);
    expect(s.scan.error).toBeNull();
    expect(s.scan.restarted).toBe(true);
    // Every key once: the first walk's keys were dropped, not listed twice.
    expect(s.index.size).toBe(keys.length);
    expect(s.scan.examined).toBe(keys.length);
    expect(s.toast).toContain("again from the start");

    // A listing the user starts afterwards carries no such note.
    await store.startScan();
    await vi.advanceTimersByTimeAsync(100);
    expect(store.getState().scan.restarted).toBe(false);
    expect(store.getState().index.size).toBe(keys.length);
  });

  it("stops with the error when the server keeps refusing", async () => {
    const calls: string[] = [];
    api.setBackend(backend(() => true, calls));

    await store.connect("local", endpoint, "");
    await vi.advanceTimersByTimeAsync(100);

    const s = store.getState();
    // Two restarts, then it gives up instead of looping.
    expect(calls).toEqual(["0", "1000", "0", "1000", "0", "1000"]);
    expect(s.scan.running).toBe(false);
    expect(s.scan.error?.kind).toBe("stale_cursor");
    expect(s.index.size).toBe(1000);

    // "Retry" does not send the forgotten position again: it lists from 0.
    api.setBackend(backend(() => false, calls));
    calls.length = 0;
    await store.continueScan(false);
    await vi.advanceTimersByTimeAsync(100);
    expect(calls).toEqual(["0", "1000", "2000"]);
    expect(store.getState().scan.error).toBeNull();
    expect(store.getState().index.size).toBe(keys.length);
  });
});
