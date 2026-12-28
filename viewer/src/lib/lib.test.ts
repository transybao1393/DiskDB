import { describe, expect, it } from "vitest";
import { globMatch, hasGlob, searchToPattern } from "./pattern";
import {
  expiryLabel,
  formatBytes,
  formatCount,
  formatDuration,
  formatMicros,
  humanKey,
  remainingMs,
  sizeLabel,
  typeLabel,
  type TimedMeta,
} from "./format";
import {
  blobId,
  blobLabel,
  blobToJson,
  hexDump,
  isBinary,
  parseHexInput,
  prettyJson,
  textBlob,
  toHex,
  viewModes,
} from "./detect";
import {
  AUTO_COLLAPSE,
  BINARY,
  GROUP_ROW_HEIGHT,
  KEY_ROW_HEIGHT,
  KeyIndex,
  NO_PREFIX,
  flatRows,
  groupedRows,
  namespaceOf,
  rowOffsets,
  visibleRange,
} from "./namespace";
import type { Blob } from "./types";

const t = (text: string): Blob => textBlob(text);
const h = (hex: string): Blob => ({ hex, len: hex.length / 2, truncated: false });

describe("search to pattern", () => {
  it("wraps plain text in stars", () => {
    expect(searchToPattern("foo")).toBe("*foo*");
    expect(searchToPattern("  user:10  ")).toBe("*user:10*");
    expect(searchToPattern("a b")).toBe("*a b*");
  });
  it("uses glob text as typed", () => {
    expect(searchToPattern("user:*")).toBe("user:*");
    expect(searchToPattern("h?llo")).toBe("h?llo");
    expect(searchToPattern("k[0-9]")).toBe("k[0-9]");
  });
  it("means everything when empty", () => {
    expect(searchToPattern("")).toBeNull();
    expect(searchToPattern("   ")).toBeNull();
    expect(searchToPattern("*")).toBeNull();
  });
  it("treats escaped glob characters as plain text", () => {
    expect(hasGlob("a\\*b")).toBe(false);
    expect(hasGlob("a*b")).toBe(true);
    expect(searchToPattern("a\\b")).toBe("*a\\\\b*");
  });
});

describe("glob matching", () => {
  it("follows the Redis rules", () => {
    expect(globMatch("*", "")).toBe(true);
    expect(globMatch("*foo*", "a:foo:b")).toBe(true);
    expect(globMatch("*foo*", "a:fo:b")).toBe(false);
    expect(globMatch("user:*", "user:1")).toBe(true);
    expect(globMatch("user:*", "xuser:1")).toBe(false);
    expect(globMatch("h?llo", "hello")).toBe(true);
    expect(globMatch("h?llo", "hllo")).toBe(false);
    expect(globMatch("h[ae]llo", "hallo")).toBe(true);
    expect(globMatch("h[ae]llo", "hillo")).toBe(false);
    expect(globMatch("h[^e]llo", "hallo")).toBe(true);
    expect(globMatch("h[^e]llo", "hello")).toBe(false);
    expect(globMatch("k[0-9]", "k7")).toBe(true);
    expect(globMatch("k[0-9]", "kx")).toBe(false);
    expect(globMatch("a\\*b", "a*b")).toBe(true);
    expect(globMatch("a\\*b", "axb")).toBe(false);
    expect(globMatch("a*b*c", "a--b--b--c")).toBe(true);
    expect(globMatch("a*b*c", "a--b--b--")).toBe(false);
    expect(globMatch("", "")).toBe(true);
    expect(globMatch("", "x")).toBe(false);
  });
  it("agrees with the pattern built from a search", () => {
    const p = searchToPattern("events")!;
    expect(globMatch(p, "events:orders")).toBe(true);
    expect(globMatch(p, "user:events")).toBe(true);
    expect(globMatch(p, "user:1001")).toBe(false);
  });
});

describe("formatters", () => {
  it("formats counts and bytes", () => {
    expect(formatCount(52310)).toBe("52,310");
    expect(formatBytes(0)).toBe("0 B");
    expect(formatBytes(1023)).toBe("1023 B");
    expect(formatBytes(1024)).toBe("1 KB");
    expect(formatBytes(1536)).toBe("1.5 KB");
    expect(formatBytes(182 * 1024 * 1024)).toBe("182 MB");
    expect(formatBytes(5 * 1024 ** 3 + 1)).toBe("5 GB");
    expect(formatBytes(-1)).toBe("?");
  });
  it("labels sizes by type", () => {
    expect(sizeLabel("string", 5)).toBe("5 B");
    expect(sizeLabel("hash", 1)).toBe("1 field");
    expect(sizeLabel("hash", 12)).toBe("12 fields");
    expect(sizeLabel("list", 14)).toBe("14 items");
    expect(sizeLabel("set", 1)).toBe("1 member");
    expect(sizeLabel("zset", 2000)).toBe("2,000 members");
    expect(sizeLabel("stream", 52310)).toBe("52,310 entries");
    expect(sizeLabel("json", null)).toBe("JSON document");
    expect(sizeLabel("none", null)).toBe("missing");
    expect(sizeLabel("hash", null)).toBe("size unknown");
    expect(typeLabel("zset")).toBe("ZSET");
    expect(typeLabel("weird")).toBe("WEIRD");
  });
  it("formats durations with two units", () => {
    expect(formatDuration(500)).toBe("1s");
    expect(formatDuration(12_000)).toBe("12s");
    expect(formatDuration(250_000)).toBe("4m 10s");
    expect(formatDuration(120_000)).toBe("2m");
    expect(formatDuration(7_500_000)).toBe("2h 5m");
    expect(formatDuration(7 * 86_400_000 + 3 * 3_600_000 + 5)).toBe("7d 3h");
    expect(formatDuration(86_400_000)).toBe("1d");
    expect(formatDuration(-5)).toBe("0s");
  });
  it("formats microseconds and INFO keys", () => {
    expect(formatMicros(850)).toBe("850 µs");
    expect(formatMicros(1520)).toBe("1.52 ms");
    expect(formatMicros(50_898)).toBe("50.9 ms");
    expect(formatMicros(1_520_000)).toBe("1.52 s");
    expect(humanKey("used_memory_rss")).toBe("Used memory rss");
  });
});

describe("TTL countdown", () => {
  const meta = (ttl_ms: number, type = "string"): TimedMeta => ({ type, ttl_ms, size: 1, at: 1_000_000 });
  it("counts down from the time the meta was read", () => {
    const m = meta(60_000);
    expect(remainingMs(m, 1_000_000)).toBe(60_000);
    expect(remainingMs(m, 1_045_000)).toBe(15_000);
    expect(expiryLabel(m, 1_000_000)).toBe("expires in 1m");
    expect(expiryLabel(m, 1_045_000)).toBe("expires in 15s");
    expect(expiryLabel(m, 1_059_500)).toBe("expires in 1s");
    expect(expiryLabel(m, 1_060_000)).toBe("expired");
    expect(expiryLabel(m, 1_999_000)).toBe("expired");
  });
  it("handles keys without expiry and missing keys", () => {
    expect(remainingMs(meta(-1), 5)).toBeNull();
    expect(expiryLabel(meta(-1), 5)).toBe("no expiry");
    expect(expiryLabel(meta(-2, "none"), 5)).toBe("missing");
  });
});

describe("binary and JSON detection", () => {
  it("pretty-prints objects and arrays only", () => {
    expect(prettyJson('{"a":1,"b":[1,2]}')).toBe('{\n  "a": 1,\n  "b": [\n    1,\n    2\n  ]\n}');
    expect(prettyJson(" [1, 2] ")).toBe("[\n  1,\n  2\n]");
    expect(prettyJson("42")).toBeNull();
    expect(prettyJson('"text"')).toBeNull();
    expect(prettyJson("{not json}")).toBeNull();
    expect(prettyJson("")).toBeNull();
    expect(prettyJson("plain text")).toBeNull();
  });
  it("offers view modes by content", () => {
    expect(viewModes(t('{"a":1}'))).toEqual(["json", "text", "hex"]);
    expect(viewModes(t("hello"))).toEqual(["text", "hex"]);
    expect(viewModes(h("00ff"))).toEqual(["hex"]);
    // A truncated value cannot be parsed as JSON.
    expect(viewModes({ text: '{"a":1}', len: 100, truncated: true })).toEqual(["text", "hex"]);
    expect(isBinary(h("00"))).toBe(true);
    expect(isBinary(t("x"))).toBe(false);
  });
  it("dumps hex with offsets and ASCII", () => {
    const rows = hexDump("48656c6c6f00ff" + "41".repeat(12));
    expect(rows).toHaveLength(2);
    expect(rows[0]).toEqual({
      offset: "00000000",
      hex: "48 65 6c 6c 6f 00 ff 41 41 41 41 41 41 41 41 41",
      ascii: "Hello..AAAAAAAAA",
    });
    expect(rows[1]).toEqual({ offset: "00000010", hex: "41 41 41", ascii: "AAA" });
    expect(hexDump("")).toEqual([]);
  });
  it("converts text to hex as UTF-8", () => {
    expect(toHex(t("é"))).toBe("c3a9");
    expect(toHex(h("0a"))).toBe("0a");
    expect(textBlob("é").len).toBe(2);
  });
  it("identifies and labels blobs", () => {
    expect(blobId(t("a"))).toBe("t:a");
    expect(blobId(h("61"))).toBe("h:61");
    expect(blobId(t("61"))).not.toBe(blobId(h("61")));
    expect(blobLabel(h("00ff"))).toBe("0x00ff");
    expect(blobLabel(t("user:1"))).toBe("user:1");
  });
  it("parses hex input", () => {
    expect(parseHexInput("de ad BE ef")).toBe("deadbeef");
    expect(parseHexInput("0x00ff")).toBe("00ff");
    expect(parseHexInput("")).toBe("");
    expect(parseHexInput("abc")).toBeNull();
    expect(parseHexInput("zz")).toBeNull();
  });
  it("represents blobs in JSON", () => {
    expect(blobToJson(t("x"))).toBe("x");
    expect(blobToJson(h("00"))).toEqual({ $hex: "00" });
    expect(blobToJson({ text: "ab", len: 10, truncated: true })).toEqual({ $truncated: true, $bytes: 10, $start: "ab" });
  });
});

describe("namespace grouping", () => {
  it("takes the prefix up to the first colon", () => {
    expect(namespaceOf(t("events:orders"))).toBe("events:");
    expect(namespaceOf(t("user:1001:profile"))).toBe("user:");
    expect(namespaceOf(t("plain"))).toBe(NO_PREFIX);
    expect(namespaceOf(t(":odd"))).toBe(NO_PREFIX);
    expect(namespaceOf(t(""))).toBe(NO_PREFIX);
    expect(namespaceOf(h("00ff"))).toBe(BINARY);
  });
  it("keeps name order when keys arrive in pages and some are removed", () => {
    const index = new KeyIndex();
    const names: string[] = [];
    let seed = 7;
    const next = () => (seed = (seed * 1103515245 + 12345) % 2147483648);
    for (let page = 0; page < 6; page++) {
      const keys = [];
      for (let i = 0; i < 50; i++) {
        const name = "k:" + next().toString(36);
        names.push(name);
        keys.push(textBlob(name));
      }
      index.add(keys);
      // Reading the order between pages is what the list does while a scan runs.
      index.sortedFlat();
      index.keysOf(index.sortedGroups()[0]!);
      if (page === 2) index.remove(blobId(textBlob(names[10]!)));
    }
    index.remove(blobId(textBlob(names[290]!)));
    const expected = [...new Set(names)].filter((n) => n !== names[10] && n !== names[290]).sort();
    expect(index.sortedFlat().map((k) => k.label)).toEqual(expected);
    expect(index.keysOf(index.sortedGroups()[0]!).map((k) => k.label)).toEqual(expected);
  });

  it("groups, sorts and removes duplicates", () => {
    const index = new KeyIndex();
    expect(index.add([t("user:2"), t("events:b"), t("plain"), t("user:1"), h("ff")])).toBe(5);
    expect(index.add([t("user:1"), t("events:a")])).toBe(1);
    expect(index.size).toBe(6);
    const groups = index.sortedGroups();
    expect(groups.map((g) => g.name)).toEqual(["events:", "user:", NO_PREFIX, BINARY]);
    expect(index.keysOf(groups[0]!).map((k) => k.label)).toEqual(["events:a", "events:b"]);
    expect(index.keysOf(groups[1]!).map((k) => k.label)).toEqual(["user:1", "user:2"]);
    expect(index.sortedFlat().map((k) => k.label)).toEqual(["0xff", "events:a", "events:b", "plain", "user:1", "user:2"]);
  });
  it("builds rows with collapsed groups", () => {
    const index = new KeyIndex();
    index.add([t("a:1"), t("a:2"), t("b:1")]);
    const open = groupedRows(index, { collapsed: new Set(), expanded: new Set() });
    expect(open.map((r) => (r.kind === "group" ? `G ${r.name} ${r.count}` : r.entry.label))).toEqual([
      "G a: 2",
      "a:1",
      "a:2",
      "G b: 1",
      "b:1",
    ]);
    const closed = groupedRows(index, { collapsed: new Set(["a:"]), expanded: new Set() });
    expect(closed).toHaveLength(3);
    expect(closed[0]).toMatchObject({ kind: "group", name: "a:", count: 2, collapsed: true });
    expect(flatRows(index)).toHaveLength(3);
  });
  it("starts large groups collapsed until the user opens them", () => {
    const index = new KeyIndex();
    const many: Blob[] = [];
    for (let i = 0; i <= AUTO_COLLAPSE; i++) many.push(t(`big:${i}`));
    index.add(many);
    index.add([t("small:1")]);
    const rows = groupedRows(index, { collapsed: new Set(), expanded: new Set() });
    expect(rows).toHaveLength(3);
    expect(rows[0]).toMatchObject({ kind: "group", name: "big:", collapsed: true, count: AUTO_COLLAPSE + 1 });
    const opened = groupedRows(index, { collapsed: new Set(), expanded: new Set(["big:"]) });
    expect(opened).toHaveLength(AUTO_COLLAPSE + 1 + 3);
  });
  it("removes keys and empty groups", () => {
    const index = new KeyIndex();
    index.add([t("a:1"), t("b:1")]);
    index.remove(blobId(t("a:1")));
    expect(index.size).toBe(1);
    expect(index.sortedGroups().map((g) => g.name)).toEqual(["b:"]);
    expect(index.sortedFlat()).toHaveLength(1);
    index.remove("t:nope");
    expect(index.size).toBe(1);
  });
  it("handles 100,000 keys quickly", () => {
    const index = new KeyIndex();
    const keys: Blob[] = [];
    for (let i = 0; i < 100_000; i++) keys.push(t(`session:${(i * 7919) % 100_000}`));
    const started = performance.now();
    index.add(keys);
    const rows = groupedRows(index, { collapsed: new Set(), expanded: new Set(["session:"]) });
    const offsets = rowOffsets(rows);
    const range = visibleRange(offsets, 2_000_000, 600);
    const took = performance.now() - started;
    expect(rows).toHaveLength(100_001);
    expect(range.end - range.start).toBeLessThan(40);
    expect(took).toBeLessThan(2000);
  });
});

describe("virtual list geometry", () => {
  const index = new KeyIndex();
  index.add([t("a:1"), t("a:2"), t("b:1")]);
  const rows = groupedRows(index, { collapsed: new Set(), expanded: new Set() });
  const offsets = rowOffsets(rows);
  it("places rows by kind", () => {
    const G = GROUP_ROW_HEIGHT;
    const K = KEY_ROW_HEIGHT;
    expect([...offsets]).toEqual([0, G, G + K, G + 2 * K, 2 * G + 2 * K, 2 * G + 3 * K]);
  });
  it("finds the visible range", () => {
    expect(visibleRange(offsets, 0, 60, 0)).toEqual({ start: 0, end: 2 });
    expect(visibleRange(offsets, GROUP_ROW_HEIGHT + 10, 20, 0)).toEqual({ start: 1, end: 2 });
    expect(visibleRange(offsets, 0, 10_000, 0)).toEqual({ start: 0, end: 5 });
    expect(visibleRange(offsets, 99_999, 100, 0)).toEqual({ start: 4, end: 5 });
    expect(visibleRange(offsets, 0, 60, 6)).toEqual({ start: 0, end: 5 });
    expect(visibleRange(new Float64Array([0]), 0, 100)).toEqual({ start: 0, end: 0 });
  });
});
