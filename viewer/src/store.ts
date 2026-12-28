// Application state and the actions that change it. Components subscribe
// with useStore() and re-render when anything changes; the expensive part
// (the key list) is virtualised, so coarse updates stay cheap.

import { useEffect, useState } from "preact/hooks";
import { api, toViewerError } from "./api";
import { blobId, blobLabel, textBlob } from "./lib/detect";
import type { TimedMeta } from "./lib/format";
import { KeyIndex, type KeyEntry } from "./lib/namespace";
import { searchToPattern } from "./lib/pattern";
import type { Blob, Endpoint, Status, ViewerError } from "./lib/types";

export interface Tab {
  id: string;
  kind: "key" | "server";
  key?: Blob;
  title: string;
}

export interface Settings {
  /** Most keys kept in the list; scanning stops there. */
  scanCap: number;
  /** Elements per page in value views. */
  pageSize: number;
}

export const SCAN_CAP_MIN = 1_000;
export const SCAN_CAP_MAX = 500_000;
/** Keys loaded before the user is asked whether to continue. */
export const SCAN_BATCH = 10_000;

export interface ScanState {
  cursor: string;
  done: boolean;
  running: boolean;
  /** Keys the server has returned, before type filtering. */
  examined: number;
  error: ViewerError | null;
  /** DBSIZE, when known. */
  total: number | null;
  /** Milliseconds from starting the scan to the first keys shown. */
  firstRowsMs: number | null;
  /** The walk was started again because the server forgot its position. */
  restarted: boolean;
}

export interface AppState {
  connected: boolean;
  connectOpen: boolean;
  connectionName: string;
  endpoint: Endpoint | null;
  status: Status | null;
  link: "connected" | "reconnecting";
  linkMessage: string;
  editing: boolean;
  search: string;
  view: "grouped" | "flat";
  typeFilter: string;
  index: KeyIndex;
  scan: ScanState;
  collapsed: Set<string>;
  expanded: Set<string>;
  meta: Map<string, TimedMeta>;
  tabs: Tab[];
  activeTab: string | null;
  settings: Settings;
  toast: string;
  /** Changes once a second so countdowns re-render. */
  now: number;
}

function loadSettings(): Settings {
  const fallback: Settings = { scanCap: 200_000, pageSize: 100 };
  try {
    const raw = localStorage.getItem("diskdb-viewer.settings");
    if (!raw) return fallback;
    const s = JSON.parse(raw) as Partial<Settings>;
    return {
      scanCap: clamp(Number(s.scanCap) || fallback.scanCap, SCAN_CAP_MIN, SCAN_CAP_MAX),
      pageSize: clamp(Number(s.pageSize) || fallback.pageSize, 10, 1000),
    };
  } catch {
    return fallback;
  }
}

function clamp(n: number, lo: number, hi: number): number {
  return Math.min(hi, Math.max(lo, Math.round(n)));
}

const emptyScan = (): ScanState => ({
  cursor: "0",
  done: false,
  running: false,
  examined: 0,
  error: null,
  total: null,
  firstRowsMs: null,
  restarted: false,
});

let state: AppState = {
  connected: false,
  connectOpen: false,
  connectionName: "",
  endpoint: null,
  status: null,
  link: "connected",
  linkMessage: "",
  editing: false,
  search: "",
  view: "grouped",
  typeFilter: "",
  index: new KeyIndex(),
  scan: emptyScan(),
  collapsed: new Set(),
  expanded: new Set(),
  meta: new Map(),
  tabs: [],
  activeTab: null,
  settings: loadSettings(),
  toast: "",
  now: Date.now(),
};

const listeners = new Set<() => void>();

export function getState(): AppState {
  return state;
}

function set(patch: Partial<AppState>): void {
  state = { ...state, ...patch };
  for (const l of listeners) l();
}

export function useStore(): AppState {
  const [, force] = useState(0);
  useEffect(() => {
    const l = () => force((n) => n + 1);
    listeners.add(l);
    return () => {
      listeners.delete(l);
    };
  }, []);
  return state;
}

// ---- toast ----------------------------------------------------------------------

let toastTimer: number | undefined;

export function toast(message: string): void {
  window.clearTimeout(toastTimer);
  set({ toast: message });
  toastTimer = window.setTimeout(() => set({ toast: "" }), 4000);
}

// ---- connection -----------------------------------------------------------------

let pollTimer: number | undefined;
let tickTimer: number | undefined;

export async function connect(name: string, endpoint: Endpoint, password: string): Promise<void> {
  const status = await api.connect(endpoint, password === "" ? null : password);
  scanGeneration++;
  set({
    connected: true,
    connectOpen: false,
    connectionName: name || status.endpoint,
    endpoint,
    status,
    link: "connected",
    linkMessage: "",
    editing: status.editing,
    search: "",
    typeFilter: "",
    index: new KeyIndex(),
    scan: emptyScan(),
    collapsed: new Set(),
    expanded: new Set(),
    meta: new Map(),
    tabs: [],
    activeTab: null,
  });
  window.clearInterval(pollTimer);
  pollTimer = window.setInterval(() => void pollStatus(), 2000);
  window.clearInterval(tickTimer);
  tickTimer = window.setInterval(() => set({ now: Date.now() }), 1000);
  if (status.caps.scan) void startScan();
}

export async function disconnect(): Promise<void> {
  window.clearInterval(pollTimer);
  window.clearInterval(tickTimer);
  scanGeneration++;
  try {
    await api.disconnect();
  } catch {
    // Nothing to do: the session is dropped either way.
  }
  set({ connected: false, connectOpen: false, status: null, tabs: [], activeTab: null, index: new KeyIndex(), scan: emptyScan() });
}

export function openConnectDialog(open: boolean): void {
  set({ connectOpen: open });
}

let polling = false;

async function pollStatus(): Promise<void> {
  if (polling || !state.connected) return;
  polling = true;
  try {
    const before = state.status?.reconnects ?? 0;
    const status = await api.status();
    if (!state.connected) return;
    const was = state.link;
    set({ status, link: "connected", linkMessage: "", editing: status.editing });
    if (was === "reconnecting" || status.reconnects > before) {
      toast("Reconnected to the server.");
      if (state.scan.error && !state.scan.done) void continueScan(false);
    }
  } catch (e) {
    const err = toViewerError(e);
    if (state.connected) set({ link: "reconnecting", linkMessage: err.message });
  } finally {
    polling = false;
  }
}

export async function setEditing(on: boolean): Promise<void> {
  const editing = await api.setEditing(on);
  set({ editing });
  toast(editing ? "Editing is on. Changes are written to the server." : "Read-only again.");
}

// ---- settings -------------------------------------------------------------------

export function updateSettings(patch: Partial<Settings>): void {
  const settings: Settings = {
    scanCap: clamp(patch.scanCap ?? state.settings.scanCap, SCAN_CAP_MIN, SCAN_CAP_MAX),
    pageSize: clamp(patch.pageSize ?? state.settings.pageSize, 10, 1000),
  };
  try {
    localStorage.setItem("diskdb-viewer.settings", JSON.stringify(settings));
  } catch {
    // Storage may be unavailable; the setting then lasts for the session.
  }
  set({ settings });
}

// ---- scanning -------------------------------------------------------------------

let scanGeneration = 0;
let scanTarget = SCAN_BATCH;
/** Restarts caused by a rejected cursor since the user last started a scan. */
let staleRestarts = 0;

export function setSearch(search: string): void {
  set({ search });
  scheduleScan();
}

export function setTypeFilter(typeFilter: string): void {
  set({ typeFilter });
  void startScan();
}

export function setView(view: "grouped" | "flat"): void {
  set({ view });
}

let searchTimer: number | undefined;

function scheduleScan(): void {
  window.clearTimeout(searchTimer);
  searchTimer = window.setTimeout(() => void startScan(), 220);
}

/** Starts a new walk for the current search and type filter. */
export async function startScan(afterStaleCursor = false): Promise<void> {
  if (!afterStaleCursor) staleRestarts = 0;
  window.clearTimeout(searchTimer);
  if (!state.status?.caps.scan) return;
  const gen = ++scanGeneration;
  scanTarget = Math.min(SCAN_BATCH, state.settings.scanCap);
  pendingMeta.clear();
  set({
    index: new KeyIndex(),
    meta: new Map(),
    scan: { ...emptyScan(), running: true, total: state.scan.total, restarted: afterStaleCursor },
  });
  void api
    .totalKeys()
    .then((total) => {
      if (gen === scanGeneration) set({ scan: { ...state.scan, total } });
    })
    .catch(() => undefined);
  await runScan(gen, performance.now());
}

/** Loads the next batch, or everything up to the cap. */
export async function continueScan(all: boolean): Promise<void> {
  if (state.scan.running || state.scan.done) return;
  // A position the server has forgotten cannot be continued from.
  if (state.scan.error?.kind === "stale_cursor") return startScan();
  scanTarget = all ? state.settings.scanCap : Math.min(state.index.size + SCAN_BATCH, state.settings.scanCap);
  set({ scan: { ...state.scan, running: true, error: null } });
  await runScan(scanGeneration, null);
}

export function stopScan(): void {
  scanTarget = 0;
}

async function runScan(gen: number, startedAt: number | null): Promise<void> {
  const pattern = searchToPattern(state.search);
  const type = state.typeFilter || null;
  try {
    while (gen === scanGeneration && !state.scan.done && state.index.size < scanTarget) {
      const want = state.index.size === 0 ? 1000 : 5000;
      const page = await api.scanPage(state.scan.cursor, pattern, type, want);
      if (gen !== scanGeneration) return;
      state.index.add(page.keys);
      const firstRowsMs =
        state.scan.firstRowsMs === null && startedAt !== null && state.index.size > 0
          ? Math.round(performance.now() - startedAt)
          : state.scan.firstRowsMs;
      set({
        scan: {
          ...state.scan,
          cursor: page.cursor,
          done: page.done,
          examined: state.scan.examined + page.examined,
          firstRowsMs,
        },
      });
    }
    if (gen === scanGeneration) set({ scan: { ...state.scan, running: false } });
  } catch (e) {
    if (gen !== scanGeneration) return;
    const error = toViewerError(e);
    if (error.kind === "stale_cursor" && staleRestarts < 2) {
      // The server forgot the scan position: start the walk again.
      staleRestarts++;
      toast("The server no longer knows the scan position (it restarted, or forgot it); listing the keys again from the start.");
      void startScan(true);
      return;
    }
    set({ scan: { ...state.scan, running: false, error } });
  }
}

export function toggleGroup(name: string, currentlyCollapsed: boolean): void {
  const collapsed = new Set(state.collapsed);
  const expanded = new Set(state.expanded);
  if (currentlyCollapsed) {
    collapsed.delete(name);
    expanded.add(name);
  } else {
    collapsed.add(name);
    expanded.delete(name);
  }
  set({ collapsed, expanded });
}

// ---- key meta, fetched lazily for visible rows -------------------------------------

const pendingMeta = new Map<string, Blob>();
let metaTimer: number | undefined;
let metaBusy = false;

export function requestMeta(entries: KeyEntry[]): void {
  let added = false;
  for (const e of entries) {
    if (!state.meta.has(e.id) && !pendingMeta.has(e.id)) {
      pendingMeta.set(e.id, e.key);
      added = true;
    }
  }
  if (added && metaTimer === undefined) metaTimer = window.setTimeout(() => void flushMeta(), 40);
}

async function flushMeta(): Promise<void> {
  metaTimer = undefined;
  if (metaBusy) {
    metaTimer = window.setTimeout(() => void flushMeta(), 40);
    return;
  }
  // The most recently requested rows are the ones on screen now.
  const batch = [...pendingMeta.entries()].slice(-200);
  if (batch.length === 0) return;
  for (const [id] of batch) pendingMeta.delete(id);
  // Rows scrolled past long ago are dropped; they are asked for again when
  // they come back into view.
  if (pendingMeta.size > 400) pendingMeta.clear();
  metaBusy = true;
  const gen = scanGeneration;
  try {
    const metas = await api.keyMeta(batch.map(([, key]) => key));
    if (gen !== scanGeneration) return;
    const at = Date.now();
    const meta = new Map(state.meta);
    batch.forEach(([id], i) => {
      const m = metas[i];
      if (m) meta.set(id, { ...m, at });
    });
    set({ meta });
  } catch {
    // Left without meta; the rows show a placeholder and are retried when
    // they are next rendered.
  } finally {
    metaBusy = false;
    if (pendingMeta.size > 0 && metaTimer === undefined) metaTimer = window.setTimeout(() => void flushMeta(), 40);
  }
}

/** Records fresh meta read by a key view, so the list row agrees with it. */
export function rememberMeta(key: Blob, meta: TimedMeta): void {
  const next = new Map(state.meta);
  next.set(blobId(key), meta);
  set({ meta: next });
}

// ---- tabs -----------------------------------------------------------------------

export function openKey(key: Blob): void {
  const id = "k:" + blobId(key);
  if (!state.tabs.some((t) => t.id === id)) {
    set({ tabs: [...state.tabs, { id, kind: "key", key, title: blobLabel(key) }], activeTab: id });
  } else {
    set({ activeTab: id });
  }
}

export function openKeyByName(name: string): void {
  if (name !== "") openKey(textBlob(name));
}

export function openServer(): void {
  if (!state.tabs.some((t) => t.id === "server")) {
    set({ tabs: [...state.tabs, { id: "server", kind: "server", title: "Server" }], activeTab: "server" });
  } else {
    set({ activeTab: "server" });
  }
}

export function activateTab(id: string): void {
  set({ activeTab: id });
}

export function closeTab(id: string): void {
  const i = state.tabs.findIndex((t) => t.id === id);
  if (i < 0) return;
  const tabs = state.tabs.filter((t) => t.id !== id);
  let activeTab = state.activeTab;
  if (activeTab === id) activeTab = (tabs[i] ?? tabs[i - 1])?.id ?? null;
  set({ tabs, activeTab });
}

export function closeActiveTab(): void {
  if (state.activeTab) closeTab(state.activeTab);
}

/** After a key was deleted: drop it from the list and close its tab. */
export function forgetKey(key: Blob): void {
  const id = blobId(key);
  state.index.remove(id);
  const meta = new Map(state.meta);
  meta.delete(id);
  set({ meta });
  closeTab("k:" + id);
}
