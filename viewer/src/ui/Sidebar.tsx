// The left panel: search box and namespace tree in one.

import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "preact/hooks";
import { expiryLabel, formatCount, plural, sizeLabel } from "../lib/format";
import {
  KEY_ROW_HEIGHT,
  flatRows,
  groupedRows,
  rowOffsets,
  visibleRange,
  type KeyEntry,
  type Row,
} from "../lib/namespace";
import {
  continueScan,
  openConnectDialog,
  openKey,
  openKeyByName,
  requestMeta,
  setSearch,
  setTypeFilter,
  setView,
  startScan,
  stopScan,
  toggleGroup,
  useStore,
} from "../store";
import { Chip, SearchIcon, Spinner } from "./common";

const TYPES: [string, string][] = [
  ["", "All types"],
  ["string", "Strings only"],
  ["hash", "Hashes only"],
  ["list", "Lists only"],
  ["set", "Sets only"],
  ["zset", "Sorted sets only"],
  ["stream", "Streams only"],
  ["json", "JSON only"],
];

const isMac = navigator.platform.toLowerCase().includes("mac");

function rowId(row: Row): string {
  return row.kind === "group" ? "g:" + row.name : row.entry.id;
}

export function Sidebar({ searchRef }: { searchRef: { current: HTMLInputElement | null } }) {
  const s = useStore();
  const scrollRef = useRef<HTMLDivElement>(null);
  const [scrollTop, setScrollTop] = useState(0);
  const [viewport, setViewport] = useState(400);
  const [active, setActive] = useState<string | null>(null);
  const canScan = s.status?.caps.scan ?? false;

  // The rows depend on the keys loaded so far; `s.scan` changes whenever a
  // page arrives, which is what invalidates this.
  const rows = useMemo(
    () => (s.view === "grouped" ? groupedRows(s.index, s) : flatRows(s.index)),
    [s.index, s.scan, s.view, s.collapsed, s.expanded],
  );
  const offsets = useMemo(() => rowOffsets(rows), [rows]);
  const total = offsets[rows.length] ?? 0;
  const range = visibleRange(offsets, scrollTop, viewport);

  useLayoutEffect(() => {
    const el = scrollRef.current;
    if (!el) return;
    const measure = () => setViewport(el.clientHeight);
    measure();
    const ro = new ResizeObserver(measure);
    ro.observe(el);
    return () => ro.disconnect();
  }, [canScan]);

  // Type and expiry are fetched only for the rows on screen.
  const visibleKeys: KeyEntry[] = [];
  for (let i = range.start; i < range.end; i++) {
    const r = rows[i];
    if (r?.kind === "key") visibleKeys.push(r.entry);
  }
  const visibleSignature = visibleKeys.length > 0 ? visibleKeys[0]!.id + "|" + visibleKeys.length + "|" + visibleKeys[visibleKeys.length - 1]!.id : "";
  useEffect(() => {
    if (visibleKeys.length > 0) requestMeta(visibleKeys);
  }, [visibleSignature, s.meta]);

  const activeTabKey = s.activeTab?.startsWith("k:") ? s.activeTab.slice(2) : null;

  function scrollToRow(i: number) {
    const el = scrollRef.current;
    if (!el) return;
    const top = offsets[i] ?? 0;
    const bottom = offsets[i + 1] ?? top + KEY_ROW_HEIGHT;
    if (top < el.scrollTop) el.scrollTop = top;
    else if (bottom > el.scrollTop + el.clientHeight) el.scrollTop = bottom - el.clientHeight;
  }

  function activate(row: Row) {
    if (row.kind === "group") toggleGroup(row.name, row.collapsed);
    else openKey(row.entry.key);
  }

  function onKeyDown(e: KeyboardEvent) {
    if (e.metaKey || e.ctrlKey || e.altKey) return;
    const inSearch = e.target === searchRef.current;
    const current = active === null ? -1 : rows.findIndex((r) => rowId(r) === active);
    const page = Math.max(1, Math.floor(viewport / KEY_ROW_HEIGHT) - 1);
    let next = current;
    switch (e.key) {
      case "ArrowDown":
        next = Math.min(rows.length - 1, current + 1);
        break;
      case "ArrowUp":
        next = Math.max(0, current - 1);
        break;
      case "PageDown":
        next = Math.min(rows.length - 1, current + page);
        break;
      case "PageUp":
        next = Math.max(0, current - page);
        break;
      case "Home":
        if (inSearch) return;
        next = 0;
        break;
      case "End":
        if (inSearch) return;
        next = rows.length - 1;
        break;
      case "ArrowRight":
      case "ArrowLeft": {
        if (inSearch) return;
        const row = rows[current];
        if (row?.kind === "group" && row.collapsed === (e.key === "ArrowRight")) toggleGroup(row.name, row.collapsed);
        e.preventDefault();
        return;
      }
      case "Enter": {
        const row = rows[current];
        if (row) activate(row);
        else if (inSearch) openKeyByName(s.search.trim());
        e.preventDefault();
        return;
      }
      case "Escape":
        if (inSearch && s.search !== "") {
          setSearch("");
          e.preventDefault();
        }
        return;
      default:
        return;
    }
    e.preventDefault();
    const row = rows[next];
    if (row) {
      setActive(rowId(row));
      scrollToRow(next);
    }
  }

  const namespaces = s.index.groups.size;
  const matches = s.index.size;
  const searching = s.search.trim() !== "" || s.typeFilter !== "";
  const capped = !s.scan.done && matches >= s.settings.scanCap;

  return (
    <aside class="sidebar" aria-label="Keys" onKeyDown={onKeyDown}>
      <div class="sidebar-head">
        <div class="brand-row">
          <span class="brand">DiskDB Viewer</span>
          <button class="conn-switch" onClick={() => openConnectDialog(true)} title="Switch connection">
            <span class="conn-name">{s.connectionName}</span> <span aria-hidden="true">▾</span>
          </button>
        </div>
        <label class="search">
          <span class="search-icon">
            <SearchIcon />
          </span>
          <input
            ref={searchRef}
            type="text"
            class="search-input"
            value={s.search}
            placeholder={canScan ? "Search keys" : "Open a key by exact name"}
            aria-label={canScan ? "Search keys" : "Open a key by exact name"}
            aria-controls="key-tree"
            spellcheck={false}
            autocomplete="off"
            autocapitalize="off"
            onInput={(e) => {
              setActive(null);
              // Without SCAN the box only holds a key name to open; the
              // store ignores the scan it would otherwise start.
              setSearch((e.target as HTMLInputElement).value);
            }}
          />
          <kbd class="kbd">{isMac ? "⌘ K" : "Ctrl K"}</kbd>
        </label>
        <div class="pills" role="group" aria-label="List options">
          <button class={`pill${s.view === "grouped" ? " pill-on" : ""}`} aria-pressed={s.view === "grouped"} onClick={() => setView("grouped")}>
            Grouped
          </button>
          <button class={`pill${s.view === "flat" ? " pill-on" : ""}`} aria-pressed={s.view === "flat"} onClick={() => setView("flat")}>
            Flat list
          </button>
          <select
            class={`pill pill-select${s.typeFilter ? " pill-on" : ""}`}
            aria-label="Filter by type"
            value={s.typeFilter}
            disabled={!canScan}
            onChange={(e) => setTypeFilter((e.target as HTMLSelectElement).value)}
          >
            {TYPES.map(([v, label]) => (
              <option value={v}>{label}</option>
            ))}
          </select>
        </div>
      </div>

      {!canScan ? (
        <div class="tree-empty">
          <p class="empty-title">This server version cannot list keys</p>
          <p>
            It has no <code>SCAN</code> command, so the namespace tree cannot be built. Upgrade DiskDB to browse keys. Until then,
            type a key's exact name above and press Enter to open it.
          </p>
        </div>
      ) : (
        <div
          id="key-tree"
          class="tree"
          ref={scrollRef}
          role="tree"
          aria-label="Keys by namespace"
          tabIndex={0}
          aria-activedescendant={active ? "row-" + cssId(active) : undefined}
          onScroll={(e) => setScrollTop((e.target as HTMLDivElement).scrollTop)}
        >
          {rows.length === 0 ? (
            <div class="tree-empty">
              {s.scan.running ? (
                <Spinner label="Scanning keys…" />
              ) : s.scan.error ? (
                <p>{s.scan.error.message}</p>
              ) : searching ? (
                <p>No key matches. Plain text finds keys that contain it; use * and ? for patterns, for example user:*.</p>
              ) : (
                <p>The database has no keys.</p>
              )}
            </div>
          ) : (
            <div class="tree-inner" style={{ height: total + "px" }}>
              {rows.slice(range.start, range.end).map((row, k) => {
                const i = range.start + k;
                const id = rowId(row);
                const top = offsets[i] ?? 0;
                const isActive = id === active;
                if (row.kind === "group") {
                  return (
                    <div
                      key={id}
                      id={"row-" + cssId(id)}
                      class={`row row-group${isActive ? " row-active" : ""}`}
                      style={{ transform: `translateY(${top}px)` }}
                      role="treeitem"
                      aria-level={1}
                      aria-expanded={!row.collapsed}
                      aria-selected={false}
                      onClick={() => {
                        setActive(id);
                        toggleGroup(row.name, row.collapsed);
                      }}
                    >
                      <span class="caret" aria-hidden="true">
                        {row.collapsed ? "▸" : "▾"}
                      </span>
                      <span class="group-name">{row.name}</span>
                      <span class="group-count">{plural(row.count, "key", "keys")}</span>
                    </div>
                  );
                }
                const meta = s.meta.get(row.entry.id);
                const selected = row.entry.id === activeTabKey;
                return (
                  <div
                    key={id}
                    id={"row-" + cssId(id)}
                    class={`row row-key${row.indented ? " row-indent" : ""}${selected ? " row-selected" : ""}${isActive ? " row-active" : ""}`}
                    style={{ transform: `translateY(${top}px)` }}
                    role="treeitem"
                    aria-level={row.indented ? 2 : 1}
                    aria-selected={selected}
                    onClick={() => {
                      setActive(id);
                      openKey(row.entry.key);
                    }}
                  >
                    <Chip type={meta ? meta.type : null} />
                    <span class="key-lines">
                      <span class="key-name">{row.entry.label}</span>
                      <span class="key-sub">{meta ? `${sizeLabel(meta.type, meta.size)} · ${expiryLabel(meta, s.now)}` : "…"}</span>
                    </span>
                  </div>
                );
              })}
            </div>
          )}
        </div>
      )}

      {canScan && (
        <div class="sidebar-foot">
          <div aria-live="polite">
            {plural(matches, searching ? "match" : "key", searching ? "matches" : "keys")} in {plural(namespaces, "namespace", "namespaces")}
          </div>
          {s.scan.restarted && !s.scan.error && (
            <div class="warn-text" role="status">
              Listed again from the start: the server no longer knew the scan position.
            </div>
          )}
          <div class="scan-line">
            {s.scan.error ? (
              <>
                <span class="warn-text">Scan stopped: {s.scan.error.message}</span>
                <button class="link" onClick={() => void continueScan(false)}>
                  Retry
                </button>
              </>
            ) : s.scan.done ? (
              <>
                <span>
                  {searching ? "Searched every key" : "All keys loaded"}
                  {s.scan.total !== null ? ` (${formatCount(s.scan.total)} in the database)` : ""}
                </span>
                <button class="link" onClick={() => void startScan()}>
                  Rescan
                </button>
              </>
            ) : (
              <>
                <span>
                  Scanned {formatCount(s.scan.examined)}
                  {s.scan.total !== null ? ` of ~${formatCount(s.scan.total)}` : ""} keys{s.scan.running ? "…" : ""}
                </span>
                {s.scan.running ? (
                  <button class="link" onClick={stopScan}>
                    Pause
                  </button>
                ) : capped ? (
                  <span class="warn-text" title="Raise the limit in Settings, or narrow the search">
                    limit of {formatCount(s.settings.scanCap)} reached
                  </span>
                ) : (
                  <>
                    <button class="link" onClick={() => void continueScan(false)}>
                      Continue
                    </button>
                    <button class="link" onClick={() => void continueScan(true)} title={`Up to the limit of ${formatCount(s.settings.scanCap)} keys`}>
                      Scan all
                    </button>
                  </>
                )}
              </>
            )}
          </div>
        </div>
      )}
    </aside>
  );
}

function cssId(id: string): string {
  // Element ids must not contain spaces; the exact text does not matter as
  // long as it is unique.
  let h = 0;
  for (let i = 0; i < id.length; i++) h = (h * 31 + id.charCodeAt(i)) | 0;
  return (h >>> 0).toString(36) + "-" + id.length;
}
