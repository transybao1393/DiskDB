// Types shared with the Rust back end (see src-tauri/src/session.rs).

/** A byte string: text when displayable, hexadecimal otherwise. */
export interface Blob {
  text?: string;
  hex?: string;
  /** Length in bytes of the whole value. */
  len: number;
  /** True when only the start of the value is included. */
  truncated: boolean;
}

export type KeyType = "string" | "hash" | "list" | "set" | "zset" | "stream" | "json" | "none" | string;

export interface KeyMeta {
  type: KeyType;
  /** Milliseconds to live; -1 no expiry; -2 missing. */
  ttl_ms: number;
  size: number | null;
}

export interface Caps {
  scan: boolean;
  scan_type: boolean;
  /** `SCAN ... TYPE json` selects JSON documents (DiskDB). */
  scan_type_json: boolean;
  xrevrange: boolean | null;
}

export interface Status {
  endpoint: string;
  server: string;
  version: string;
  ops_per_sec: number | null;
  memory_bytes: number | null;
  clients: number | null;
  editing: boolean;
  reconnects: number;
  caps: Caps;
}

export interface Endpoint {
  host: string;
  port: number;
  socket: string | null;
  tls: boolean;
  ca_file: string | null;
}

export interface SavedConnection extends Endpoint {
  id: string;
  name: string;
}

export interface ScanPage {
  cursor: string;
  done: boolean;
  keys: Blob[];
  examined: number;
}

export interface StringValue {
  value: Blob;
}

export interface HashEntry {
  field: Blob;
  value: Blob;
}

export interface HashPage {
  len: number;
  cursor: string;
  done: boolean;
  entries: HashEntry[];
}

export interface ListPage {
  len: number;
  start: number;
  items: Blob[];
}

export interface SetPage {
  len: number;
  cursor: string;
  done: boolean;
  members: Blob[];
}

export interface ZsetItem {
  rank: number;
  member: Blob;
  score: string;
}

export interface ZsetPage {
  len: number;
  items: ZsetItem[];
}

export interface StreamEntry {
  id: string;
  fields: HashEntry[];
}

export interface StreamPage {
  len: number;
  entries: StreamEntry[];
  newest_first: boolean;
  done: boolean;
}

export interface InfoSection {
  name: string;
  entries: [string, string][];
}

export interface SlowEntry {
  id: number;
  time: number;
  micros: number;
  command: string;
}

export interface SlowLog {
  len: number;
  entries: SlowEntry[];
}

export type ErrorKind =
  | "refused"
  | "not_found"
  | "timeout"
  | "tls"
  | "auth_required"
  | "auth_failed"
  | "disconnected"
  | "protocol"
  | "read_only"
  | "unsupported"
  | "wrong_type"
  | "missing"
  | "stale_cursor"
  | "too_large"
  | "invalid"
  | "not_connected"
  | "server"
  | "io"
  | "unknown";

export interface ViewerError {
  kind: ErrorKind;
  message: string;
}
