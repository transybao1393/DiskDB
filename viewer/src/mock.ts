// A simulated back end for running the UI in a plain browser during
// development (`pnpm dev` without Tauri). It is imported only in
// development builds and is not part of the application bundle.

import { globMatch } from "./lib/pattern";
import type { Blob, HashEntry, KeyMeta, SavedConnection, Status, StreamEntry } from "./lib/types";

type Value =
  | { type: "string"; value: string }
  | { type: "json"; value: string }
  | { type: "hash"; fields: Map<string, string> }
  | { type: "list"; items: string[] }
  | { type: "set"; members: string[] }
  | { type: "zset"; items: [string, number][] }
  | { type: "stream"; entries: [string, [string, string][]][] };

const db = new Map<string, Value>();
const expires = new Map<string, number>();
let editing = false;
let saved: SavedConnection[] = [
  { id: "c1", name: "local-dev", host: "127.0.0.1", port: 6380, socket: null, tls: false, ca_file: null },
];

function seed(): void {
  const stream = (n: number): [string, [string, string][]][] => {
    const out: [string, [string, string][]][] = [];
    for (let i = 0; i < n; i++) {
      out.push([
        `${1798380000000 + i * 337}-0`,
        [
          ["order", String(8000 + i)],
          ["total", (10 + ((i * 37) % 400)).toFixed(2)],
          ["status", i % 11 === 0 ? "refunded" : "paid"],
        ],
      ]);
    }
    return out;
  };
  db.set("events:orders", { type: "stream", entries: stream(2310) });
  db.set("events:signups", { type: "stream", entries: stream(112) });
  db.set("events:payments", { type: "stream", entries: stream(870) });
  expires.set("events:payments", Date.now() + 7 * 86400_000);
  db.set("events:deadletter", { type: "list", items: Array.from({ length: 14 }, (_, i) => `{"job":${i},"error":"timeout"}`) });
  for (let i = 1001; i < 1040; i++) {
    db.set(`user:${i}`, {
      type: "hash",
      fields: new Map([
        ["name", ["Ada", "Linh", "Grace", "Minh"][i % 4]!],
        ["email", `user${i}@example.com`],
        ["plan", i % 3 === 0 ? "pro" : "free"],
        ["bio", "x".repeat(i === 1001 ? 6000 : 20)],
      ]),
    });
  }
  db.set("user:events", { type: "stream", entries: stream(406) });
  db.set("leaderboard:weekly", { type: "zset", items: Array.from({ length: 1500 }, (_, i) => [`player:${i}`, i * 13.5] as [string, number]) });
  db.set("tags:popular", { type: "set", members: Array.from({ length: 320 }, (_, i) => `tag-${i}`) });
  db.set("queue:emails", { type: "list", items: Array.from({ length: 1234 }, (_, i) => `email job ${i}`) });
  db.set("config:flags", { type: "json", value: JSON.stringify({ dark_mode: true, beta: ["search", "tabs"], limits: { rps: 100 } }) });
  db.set("config:motd", { type: "string", value: "Xin chào! Welcome to DiskDB." });
  db.set("config:schema", { type: "string", value: JSON.stringify({ version: 3, tables: ["users", "orders"], nested: { a: [1, 2, 3] } }) });
  db.set("blob:control", { type: "string", value: "\u0000\u0001\u0002binary\u001b[0m" });
  db.set("counter", { type: "string", value: "42" });
  db.set("big:text", { type: "string", value: "lorem ipsum dolor sit amet ".repeat(20000) });
  for (let i = 0; i < 100_000; i++) {
    const k = `session:${String(i).padStart(6, "0")}`;
    db.set(k, { type: "string", value: `token-${i}` });
    if (i % 2 === 0) expires.set(k, Date.now() + 60_000 + i * 50);
  }
}

function fail(kind: string, message: string): never {
  throw { kind, message };
}

function bytes(b: Blob): string {
  if (b.text !== undefined) return b.text;
  const hex = b.hex ?? "";
  let s = "";
  for (let i = 0; i < hex.length; i += 2) s += String.fromCharCode(parseInt(hex.slice(i, i + 2), 16));
  return s;
}

function blob(s: string, limit = Infinity): Blob {
  // eslint-disable-next-line no-control-regex
  const binary = /[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f]/.test(s);
  const len = new TextEncoder().encode(s).length;
  if (binary) {
    let hex = "";
    for (const x of new TextEncoder().encode(s).slice(0, limit)) hex += x.toString(16).padStart(2, "0");
    return { hex, len, truncated: len > limit };
  }
  if (s.length <= limit) return { text: s, len, truncated: false };
  return { text: s.slice(0, limit), len, truncated: true };
}

function live(key: string): Value | undefined {
  const at = expires.get(key);
  if (at !== undefined && at <= Date.now()) {
    db.delete(key);
    expires.delete(key);
  }
  return db.get(key);
}

function need<T extends Value["type"]>(key: Blob, type: T): Extract<Value, { type: T }> | undefined {
  const v = live(bytes(key));
  if (v && v.type !== type) fail("wrong_type", "WRONGTYPE Operation against a key holding the wrong kind of value");
  return v as Extract<Value, { type: T }> | undefined;
}

function requireEditing(cmd: string): void {
  if (!editing) fail("read_only", `${cmd} changes data and the viewer is read-only. Turn on editing to allow it.`);
}

const status = (): Status => ({
  endpoint: "127.0.0.1:6380",
  server: "DiskDB",
  version: "3.0.0",
  ops_per_sec: 1900 + Math.round(Math.random() * 80),
  memory_bytes: 182 * 1024 * 1024,
  clients: 3,
  editing,
  reconnects: 0,
  caps: { scan: true, scan_type: false, scan_type_json: false, xrevrange: true },
});

let keyList: string[] = [];

type Args = Record<string, any>;

const handlers: Record<string, (a: Args) => unknown> = {
  connections_list: () => saved,
  choose_ca_file: () => "/etc/ssl/certs/example-ca.pem",
  connections_save: ({ connection }) => {
    const c = { ...connection, id: connection.id || "c" + Date.now(), name: connection.name || `${connection.host}:${connection.port}` };
    delete c.password;
    saved = [...saved.filter((s) => s.id !== c.id), c];
    return c;
  },
  connections_delete: ({ id }) => {
    saved = saved.filter((s) => s.id !== id);
  },
  connect: ({ endpoint, password }) => {
    if (endpoint.port === 1) fail("refused", `Connection refused at ${endpoint.host}:1. Is the server running and listening there?`);
    if (password === "wrong") fail("auth_failed", "The password was not accepted.");
    if (db.size === 0) seed();
    editing = false;
    keyList = [...db.keys()];
    return status();
  },
  disconnect: () => undefined,
  set_editing: ({ on }) => (editing = on),
  status,
  server_info: () => [
    { name: "Server", entries: [["server", "diskdb"], ["version", "3.0.0"], ["os", "macos aarch64"], ["uptime_in_seconds", "86411"], ["storage_format", "2"], ["tcp_port", "6380"], ["tls", "0"]] },
    { name: "Clients", entries: [["connected_clients", "3"], ["maxclients", "1000"], ["rejected_connections", "0"]] },
    { name: "Memory", entries: [["used_memory_rss", String(182 * 1024 * 1024)], ["used_memory_rss_human", "182.00M"]] },
    { name: "Stats", entries: [["total_commands_processed", "1284411"], ["instantaneous_ops_per_sec", "1940"], ["latency_p50_usec", "8"], ["latency_p99_usec", "64"], ["slowlog_len", "2"]] },
    { name: "Commandstats", entries: [["cmdstat_get", "calls=904411,usec=7235288,usec_per_call=8.00,rejected_calls=0,failed_calls=0"], ["cmdstat_set", "calls=380000,usec=4560000,usec_per_call=12.00,rejected_calls=0,failed_calls=3"]] },
    { name: "Storage", entries: [["engine", "rocksdb"], ["rocksdb_estimated_keys", "100312"], ["rocksdb_live_data_bytes", "48211201"]] },
  ],
  slowlog: () => ({
    len: 2,
    entries: [
      { id: 2, time: Math.floor(Date.now() / 1000) - 60, micros: 50898, command: "SADD huge member-0 member-1 ... (299994 more arguments)" },
      { id: 1, time: Math.floor(Date.now() / 1000) - 4000, micros: 12100, command: "DBSIZE" },
    ],
  }),
  total_keys: () => db.size,
  scan_page: ({ cursor, pattern, typeFilter, want }) => {
    let i = Number(cursor);
    const keys: Blob[] = [];
    let examined = 0;
    while (i < keyList.length && keys.length < want) {
      const k = keyList[i++]!;
      examined++;
      const v = live(k);
      if (!v) continue;
      if (pattern && !globMatch(pattern, k)) continue;
      if (typeFilter && v.type !== typeFilter) continue;
      keys.push(blob(k));
    }
    const done = i >= keyList.length;
    return { cursor: done ? "0" : String(i), done, keys, examined };
  },
  key_meta: ({ keys }): KeyMeta[] =>
    (keys as Blob[]).map((kb) => {
      const k = bytes(kb);
      const v = live(k);
      if (!v) return { type: "none", ttl_ms: -2, size: null };
      const at = expires.get(k);
      const ttl_ms = at === undefined ? -1 : at - Date.now();
      const size =
        v.type === "string" ? new TextEncoder().encode(v.value).length
        : v.type === "hash" ? v.fields.size
        : v.type === "list" ? v.items.length
        : v.type === "set" ? v.members.length
        : v.type === "zset" ? v.items.length
        : v.type === "stream" ? v.entries.length
        : null;
      return { type: v.type, ttl_ms, size };
    }),
  read_string: ({ key, maxBytes }) => {
    const v = need(key, "string");
    if (!v) fail("missing", "The key no longer exists.");
    return { value: blob(v.value, maxBytes) };
  },
  read_json: ({ key, maxBytes }) => {
    const v = need(key, "json");
    if (!v) fail("missing", "The key no longer exists.");
    return { value: blob(v.value, maxBytes) };
  },
  read_hash: ({ key, cursor, count }) => {
    const v = need(key, "hash");
    const all = v ? [...v.fields.entries()] : [];
    const start = Number(cursor);
    const slice = all.slice(start, start + count);
    const end = start + slice.length;
    const entries: HashEntry[] = slice.map(([f, val]) => ({ field: blob(f), value: blob(val, 4096) }));
    return { len: all.length, cursor: end >= all.length ? "0" : String(end), done: end >= all.length, entries };
  },
  read_hash_field: ({ key, field }) => blob(need(key, "hash")?.fields.get(bytes(field)) ?? fail("missing", "The field no longer exists.")),
  read_list: ({ key, start, count }) => {
    const v = need(key, "list");
    const items = v ? v.items.slice(start, start + count) : [];
    return { len: v?.items.length ?? 0, start, items: items.map((s) => blob(s, 4096)) };
  },
  read_list_item: ({ key, index }) => blob(need(key, "list")?.items[index] ?? fail("missing", "The item no longer exists.")),
  read_set: ({ key, cursor, count }) => {
    const v = need(key, "set");
    const all = v?.members ?? [];
    const start = Number(cursor);
    const end = Math.min(all.length, start + count);
    return { len: all.length, cursor: end >= all.length ? "0" : String(end), done: end >= all.length, members: all.slice(start, end).map((m) => blob(m)) };
  },
  read_zset: ({ key, offset, count, descending }) => {
    const v = need(key, "zset");
    const all = v?.items ?? [];
    const ranked = all.map(([m, s], rank) => ({ rank, member: blob(m), score: String(s) }));
    if (descending) ranked.reverse();
    return { len: all.length, items: ranked.slice(offset, offset + count) };
  },
  read_stream: ({ key, edge, count }) => {
    const v = need(key, "stream");
    const all = [...(v?.entries ?? [])].reverse();
    const start = edge ? all.findIndex(([id]) => id === edge) + 1 : 0;
    const slice = all.slice(start, start + count);
    const entries: StreamEntry[] = slice.map(([id, fields]) => ({ id, fields: fields.map(([f, val]) => ({ field: blob(f), value: blob(val, 4096) })) }));
    return { len: all.length, entries, newest_first: true, done: slice.length < count };
  },
  read_stream_entry: ({ key, id }) => {
    const e = need(key, "stream")?.entries.find(([i]) => i === id) ?? fail("missing", "The entry no longer exists.");
    return { id, fields: e[1].map(([f, val]) => ({ field: blob(f), value: blob(val) })) };
  },
  delete_key: ({ key }) => {
    requireEditing("DEL");
    expires.delete(bytes(key));
    return db.delete(bytes(key));
  },
  set_expiry: ({ key, seconds }) => {
    requireEditing("EXPIRE");
    expires.set(bytes(key), Date.now() + seconds * 1000);
  },
  remove_expiry: ({ key }) => {
    requireEditing("PERSIST");
    return expires.delete(bytes(key));
  },
  set_string: ({ key, value }) => {
    requireEditing("SET");
    db.set(bytes(key), { type: "string", value: bytes(value) });
  },
  hash_set: ({ key, field, value }) => {
    requireEditing("HSET");
    const v = need(key, "hash") ?? { type: "hash" as const, fields: new Map<string, string>() };
    db.set(bytes(key), v);
    const isNew = !v.fields.has(bytes(field));
    v.fields.set(bytes(field), bytes(value));
    return isNew;
  },
  hash_del: ({ key, field }) => {
    requireEditing("HDEL");
    return need(key, "hash")?.fields.delete(bytes(field)) ?? false;
  },
};

export async function mockBackend(cmd: string, args?: Record<string, unknown>): Promise<unknown> {
  await new Promise((r) => setTimeout(r, cmd === "scan_page" ? 15 : 5));
  const h = handlers[cmd];
  if (!h) fail("unknown", `mock: no command ${cmd}`);
  return h(args ?? {});
}

