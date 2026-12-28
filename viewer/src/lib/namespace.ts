// Grouping keys by namespace and flattening the groups into the rows of
// the virtual list.

import type { Blob } from "./types";
import { blobId, blobLabel } from "./detect";

export const NO_PREFIX = "(no prefix)";
export const BINARY = "(binary keys)";

/** Groups with more keys than this start collapsed. */
export const AUTO_COLLAPSE = 500;

/** The prefix up to and including the first ":"; NO_PREFIX without one. */
export function namespaceOf(key: Blob): string {
  if (key.text === undefined) return BINARY;
  const i = key.text.indexOf(":");
  // A key that starts with ":" or has no ":" has no namespace.
  return i > 0 ? key.text.slice(0, i + 1) : NO_PREFIX;
}

export interface KeyEntry {
  id: string;
  key: Blob;
  label: string;
}

export interface Group {
  name: string;
  keys: KeyEntry[];
  /** How many keys at the front of `keys` are already in name order. */
  sortedLen: number;
}

/**
 * Puts a list in name order when its first `sortedLen` entries already are:
 * the new tail is sorted and merged in, which costs far less than sorting
 * everything again each time a page of the scan arrives.
 */
export function sortTail(list: KeyEntry[], sortedLen: number): void {
  if (sortedLen >= list.length) return;
  if (sortedLen === 0) {
    list.sort(byLabel);
    return;
  }
  const tail = list.slice(sortedLen).sort(byLabel);
  // Merge from the back so the sorted front can stay where it is.
  let i = sortedLen - 1;
  let j = tail.length - 1;
  let out = list.length - 1;
  while (j >= 0) {
    if (i >= 0 && byLabel(list[i]!, tail[j]!) > 0) list[out--] = list[i--]!;
    else list[out--] = tail[j--]!;
  }
}

/** Keys seen so far, grouped, without duplicates. */
export class KeyIndex {
  readonly groups = new Map<string, Group>();
  private readonly ids = new Set<string>();
  /** Keys in the order they arrived, for the flat list. */
  readonly flat: KeyEntry[] = [];
  private flatSortedLen = 0;

  get size(): number {
    return this.ids.size;
  }

  has(id: string): boolean {
    return this.ids.has(id);
  }

  /** Adds keys; returns how many were new. SCAN may repeat a key. */
  add(keys: Blob[]): number {
    let added = 0;
    for (const key of keys) {
      const id = blobId(key);
      if (this.ids.has(id)) continue;
      this.ids.add(id);
      const entry: KeyEntry = { id, key, label: blobLabel(key) };
      const ns = namespaceOf(key);
      let g = this.groups.get(ns);
      if (!g) {
        g = { name: ns, keys: [], sortedLen: 0 };
        this.groups.set(ns, g);
      }
      g.keys.push(entry);
      this.flat.push(entry);
      added++;
    }
    return added;
  }

  remove(id: string): void {
    if (!this.ids.delete(id)) return;
    // Returns the position the entry was at, or -1.
    const drop = (list: KeyEntry[]): number => {
      const i = list.findIndex((e) => e.id === id);
      if (i >= 0) list.splice(i, 1);
      return i;
    };
    const at = drop(this.flat);
    if (at >= 0 && at < this.flatSortedLen) this.flatSortedLen--;
    for (const [name, g] of this.groups) {
      const i = drop(g.keys);
      if (i >= 0) {
        if (i < g.sortedLen) g.sortedLen--;
        if (g.keys.length === 0) this.groups.delete(name);
        break;
      }
    }
  }

  /**
   * Groups in name order, the special groups last. Their keys are not
   * sorted here: sorting a hundred thousand names each time a page of the
   * scan arrives is what makes a large scan slow, so `keysOf` sorts a group
   * only when its keys are about to be shown.
   */
  sortedGroups(): Group[] {
    return [...this.groups.values()].sort(
      (a, b) => groupRank(a.name) - groupRank(b.name) || (a.name < b.name ? -1 : a.name > b.name ? 1 : 0),
    );
  }

  /** The keys of a group in name order. */
  keysOf(g: Group): KeyEntry[] {
    sortTail(g.keys, g.sortedLen);
    g.sortedLen = g.keys.length;
    return g.keys;
  }

  sortedFlat(): KeyEntry[] {
    sortTail(this.flat, this.flatSortedLen);
    this.flatSortedLen = this.flat.length;
    return this.flat;
  }
}

function byLabel(a: KeyEntry, b: KeyEntry): number {
  return a.label < b.label ? -1 : a.label > b.label ? 1 : 0;
}

function groupRank(name: string): number {
  return name === NO_PREFIX ? 1 : name === BINARY ? 2 : 0;
}

export type Row =
  | { kind: "group"; name: string; count: number; collapsed: boolean }
  | { kind: "key"; entry: KeyEntry; indented: boolean };

export interface TreeState {
  /** Groups the user closed. */
  collapsed: ReadonlySet<string>;
  /** Large groups the user opened. */
  expanded: ReadonlySet<string>;
}

export function isCollapsed(g: { name: string; keys: { length: number } }, s: TreeState): boolean {
  if (s.collapsed.has(g.name)) return true;
  return g.keys.length > AUTO_COLLAPSE && !s.expanded.has(g.name);
}

/** The rows of the grouped view. */
export function groupedRows(index: KeyIndex, state: TreeState): Row[] {
  const rows: Row[] = [];
  for (const g of index.sortedGroups()) {
    const collapsed = isCollapsed(g, state);
    rows.push({ kind: "group", name: g.name, count: g.keys.length, collapsed });
    if (!collapsed) {
      for (const entry of index.keysOf(g)) rows.push({ kind: "key", entry, indented: true });
    }
  }
  return rows;
}

/** The rows of the flat view. */
export function flatRows(index: KeyIndex): Row[] {
  return index.sortedFlat().map((entry) => ({ kind: "key", entry, indented: false }));
}

// ---- virtual list geometry ----------------------------------------------------

export const GROUP_ROW_HEIGHT = 34;
export const KEY_ROW_HEIGHT = 48;

/** offsets[i] is the top of row i; the last element is the total height. */
export function rowOffsets(rows: Row[]): Float64Array {
  const offsets = new Float64Array(rows.length + 1);
  let y = 0;
  for (let i = 0; i < rows.length; i++) {
    offsets[i] = y;
    y += rows[i]!.kind === "group" ? GROUP_ROW_HEIGHT : KEY_ROW_HEIGHT;
  }
  offsets[rows.length] = y;
  return offsets;
}

/** The half-open range of rows to render for a scroll position. */
export function visibleRange(
  offsets: Float64Array,
  scrollTop: number,
  viewport: number,
  overscan = 6,
): { start: number; end: number } {
  const n = offsets.length - 1;
  if (n <= 0) return { start: 0, end: 0 };
  // Last row whose top is at or above scrollTop.
  let lo = 0;
  let hi = n - 1;
  while (lo < hi) {
    const mid = (lo + hi + 1) >> 1;
    if (offsets[mid]! <= scrollTop) lo = mid;
    else hi = mid - 1;
  }
  let end = lo;
  const bottom = scrollTop + viewport;
  while (end < n && offsets[end]! < bottom) end++;
  return { start: Math.max(0, lo - overscan), end: Math.min(n, end + overscan) };
}
