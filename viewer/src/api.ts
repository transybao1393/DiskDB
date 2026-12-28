// Typed wrappers around the Tauri commands. This is the only way the web
// view talks to a server: it never opens a socket itself.

import { invoke } from "@tauri-apps/api/core";
import type {
  Blob,
  Endpoint,
  HashPage,
  InfoSection,
  KeyMeta,
  ListPage,
  SavedConnection,
  ScanPage,
  SetPage,
  SlowLog,
  Status,
  StreamEntry,
  StreamPage,
  StringValue,
  ViewerError,
  ZsetPage,
} from "./lib/types";

type Invoke = (cmd: string, args?: Record<string, unknown>) => Promise<unknown>;

let backend: Invoke = invoke as Invoke;

/** Replaces the back end; used by the browser preview in development. */
export function setBackend(fn: Invoke): void {
  backend = fn;
}

export function inTauri(): boolean {
  return "__TAURI_INTERNALS__" in window;
}

export function toViewerError(e: unknown): ViewerError {
  if (e && typeof e === "object" && "kind" in e && "message" in e) {
    const v = e as { kind: unknown; message: unknown };
    if (typeof v.kind === "string" && typeof v.message === "string") return v as ViewerError;
  }
  return { kind: "unknown", message: typeof e === "string" ? e : e instanceof Error ? e.message : "Unexpected error." };
}

async function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  try {
    return (await backend(cmd, args)) as T;
  } catch (e) {
    throw toViewerError(e);
  }
}

/** A key or field name as the back end expects it back. */
function name(b: Blob): Blob {
  return b.text !== undefined ? { text: b.text, len: b.len, truncated: b.truncated } : { hex: b.hex, len: b.len, truncated: b.truncated };
}

export const api = {
  connectionsList: () => call<SavedConnection[]>("connections_list"),
  connectionsSave: (connection: SavedConnection) => call<SavedConnection>("connections_save", { connection }),
  connectionsDelete: (id: string) => call<void>("connections_delete", { id }),

  /** The path picked in the system's file chooser, or null when cancelled. */
  chooseCaFile: () => call<string | null>("choose_ca_file"),

  connect: (endpoint: Endpoint, password: string | null) => call<Status>("connect", { endpoint, password }),
  disconnect: () => call<void>("disconnect"),
  setEditing: (on: boolean) => call<boolean>("set_editing", { on }),
  status: () => call<Status>("status"),
  serverInfo: () => call<InfoSection[]>("server_info"),
  slowlog: (count: number) => call<SlowLog>("slowlog", { count }),

  totalKeys: () => call<number>("total_keys"),
  scanPage: (cursor: string, pattern: string | null, typeFilter: string | null, want: number) =>
    call<ScanPage>("scan_page", { cursor, pattern, typeFilter, want }),
  keyMeta: (keys: Blob[]) => call<KeyMeta[]>("key_meta", { keys: keys.map(name) }),

  readString: (key: Blob, maxBytes: number, force: boolean) =>
    call<StringValue>("read_string", { key: name(key), maxBytes, force }),
  readJson: (key: Blob, maxBytes: number) => call<StringValue>("read_json", { key: name(key), maxBytes }),
  readHash: (key: Blob, cursor: string, count: number) => call<HashPage>("read_hash", { key: name(key), cursor, count }),
  readHashField: (key: Blob, field: Blob) => call<Blob>("read_hash_field", { key: name(key), field: name(field) }),
  readList: (key: Blob, start: number, count: number) => call<ListPage>("read_list", { key: name(key), start, count }),
  readListItem: (key: Blob, index: number) => call<Blob>("read_list_item", { key: name(key), index }),
  readSet: (key: Blob, cursor: string, count: number) => call<SetPage>("read_set", { key: name(key), cursor, count }),
  readZset: (key: Blob, offset: number, count: number, descending: boolean) =>
    call<ZsetPage>("read_zset", { key: name(key), offset, count, descending }),
  readStream: (key: Blob, edge: string | null, count: number) =>
    call<StreamPage>("read_stream", { key: name(key), edge, count }),
  readStreamEntry: (key: Blob, id: string) => call<StreamEntry>("read_stream_entry", { key: name(key), id }),

  deleteKey: (key: Blob) => call<boolean>("delete_key", { key: name(key) }),
  setExpiry: (key: Blob, seconds: number) => call<void>("set_expiry", { key: name(key), seconds }),
  removeExpiry: (key: Blob) => call<boolean>("remove_expiry", { key: name(key) }),
  setString: (key: Blob, value: Blob) => call<void>("set_string", { key: name(key), value: name(value) }),
  hashSet: (key: Blob, field: Blob, value: Blob) =>
    call<boolean>("hash_set", { key: name(key), field: name(field), value: name(value) }),
  hashDel: (key: Blob, field: Blob) => call<boolean>("hash_del", { key: name(key), field: name(field) }),
};
