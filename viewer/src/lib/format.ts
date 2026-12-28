// Formatting of sizes, counts and times for display.

import type { KeyMeta, KeyType } from "./types";

const nf = new Intl.NumberFormat("en-US");

export function formatCount(n: number): string {
  return nf.format(n);
}

export function plural(n: number, one: string, many: string): string {
  return `${formatCount(n)} ${n === 1 ? one : many}`;
}

/** 1536 -> "1.5 KB". Binary units, at most one decimal. */
export function formatBytes(n: number): string {
  if (!Number.isFinite(n) || n < 0) return "?";
  if (n < 1024) return `${n} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let v = n;
  let u = -1;
  do {
    v /= 1024;
    u++;
  } while (v >= 1024 && u < units.length - 1);
  return `${nf.format(Math.round(v * 10) / 10)} ${units[u]}`;
}

export const TYPE_LABEL: Record<string, string> = {
  string: "STRING",
  hash: "HASH",
  list: "LIST",
  set: "SET",
  zset: "ZSET",
  stream: "STREAM",
  json: "JSON",
};

export function typeLabel(t: KeyType): string {
  return TYPE_LABEL[t] ?? t.toUpperCase().slice(0, 8);
}

/** "52,310 entries", "1.2 KB", "JSON document". */
export function sizeLabel(type: KeyType, size: number | null): string {
  if (type === "none") return "missing";
  if (type === "json") return "JSON document";
  if (size === null) return "size unknown";
  switch (type) {
    case "string":
      return formatBytes(size);
    case "hash":
      return plural(size, "field", "fields");
    case "list":
      return plural(size, "item", "items");
    case "set":
    case "zset":
      return plural(size, "member", "members");
    case "stream":
      return plural(size, "entry", "entries");
    default:
      return formatCount(size);
  }
}

/** The two largest units of a duration: "7d 3h", "2h 5m", "4m 10s", "12s". */
export function formatDuration(ms: number): string {
  let s = Math.max(0, Math.ceil(ms / 1000));
  const d = Math.floor(s / 86400);
  s -= d * 86400;
  const h = Math.floor(s / 3600);
  s -= h * 3600;
  const m = Math.floor(s / 60);
  s -= m * 60;
  if (d > 0) return h > 0 ? `${d}d ${h}h` : `${d}d`;
  if (h > 0) return m > 0 ? `${h}h ${m}m` : `${h}h`;
  if (m > 0) return s > 0 ? `${m}m ${s}s` : `${m}m`;
  return `${s}s`;
}

/** A key's meta plus the local time it was read, for live countdowns. */
export interface TimedMeta extends KeyMeta {
  /** `Date.now()` when the meta was received. */
  at: number;
}

/** Milliseconds left at `now`; null when the key has no expiry. */
export function remainingMs(meta: TimedMeta, now: number): number | null {
  if (meta.ttl_ms < 0) return null;
  return meta.ttl_ms - (now - meta.at);
}

export function expiryLabel(meta: TimedMeta, now: number): string {
  if (meta.type === "none" || meta.ttl_ms === -2) return "missing";
  const left = remainingMs(meta, now);
  if (left === null) return "no expiry";
  if (left <= 0) return "expired";
  return `expires in ${formatDuration(left)}`;
}

/** Microseconds as "850 µs", "12.4 ms" or "1.52 s". */
export function formatMicros(us: number): string {
  if (us < 1000) return `${us} µs`;
  if (us < 1_000_000) return `${(us / 1000).toFixed(us < 10_000 ? 2 : 1)} ms`;
  return `${(us / 1_000_000).toFixed(2)} s`;
}

/** Unix seconds as local "YYYY-MM-DD HH:MM:SS". */
export function formatTime(unixSeconds: number): string {
  const d = new Date(unixSeconds * 1000);
  const p = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}`;
}

/** "used_memory_rss" -> "Used memory rss". */
export function humanKey(key: string): string {
  const s = key.replace(/_/g, " ");
  return s.charAt(0).toUpperCase() + s.slice(1);
}
