// The server page: INFO sections as cards and the slow log as a table.

import { useEffect, useState } from "preact/hooks";
import { api, toViewerError } from "../api";
import { formatBytes, formatCount, formatMicros, formatTime, humanKey } from "../lib/format";
import type { InfoSection, SlowLog, ViewerError } from "../lib/types";
import { SCAN_CAP_MAX, SCAN_CAP_MIN, updateSettings, useStore } from "../store";
import { ErrorNote, Spinner } from "./common";

interface CommandStat {
  command: string;
  calls: number;
  usecPerCall: string;
  failed: string;
}

function commandStats(section: InfoSection): CommandStat[] {
  return section.entries
    .filter(([k]) => k.startsWith("cmdstat_"))
    .map(([k, v]) => {
      const parts = new Map(v.split(",").map((p) => p.split("=") as [string, string]));
      return {
        command: k.slice("cmdstat_".length).toUpperCase(),
        calls: Number(parts.get("calls") ?? 0),
        usecPerCall: parts.get("usec_per_call") ?? "",
        failed: parts.get("failed_calls") ?? "",
      };
    })
    .sort((a, b) => b.calls - a.calls);
}

function infoValue(key: string, value: string): string {
  if (/^-?\d+$/.test(value)) {
    const n = Number(value);
    if (/_bytes$|^used_memory(_rss)?$/.test(key)) return `${formatBytes(n)} (${formatCount(n)})`;
    if (/_time$/.test(key) && n > 1_000_000_000) return formatTime(n);
    if (!/port|process_id|_id$/.test(key)) return formatCount(n);
  }
  return value === "" ? "—" : value;
}

export function ServerPage() {
  const s = useStore();
  const [info, setInfo] = useState<InfoSection[] | null>(null);
  const [slow, setSlow] = useState<SlowLog | null>(null);
  const [error, setError] = useState<ViewerError | null>(null);
  const [loading, setLoading] = useState(false);
  const [loadedAt, setLoadedAt] = useState<Date | null>(null);

  const load = () => {
    setLoading(true);
    setError(null);
    Promise.all([api.serverInfo(), api.slowlog(128)])
      .then(([i, l]) => {
        setInfo(i);
        setSlow(l);
        setLoadedAt(new Date());
      })
      .catch((e) => setError(toViewerError(e)))
      .finally(() => setLoading(false));
  };
  useEffect(load, []);

  return (
    <div class="keyview server">
      <header class="key-head">
        <h1 class="page-title">Server</h1>
        <span class="key-meta">
          {s.status ? `${s.status.server} ${s.status.version} at ${s.status.endpoint}` : ""}
          {loadedAt ? ` · read at ${loadedAt.toLocaleTimeString()}` : ""}
        </span>
        <button class="btn btn-primary" disabled={loading} onClick={load}>
          {loading ? "Refreshing…" : "Refresh"}
        </button>
      </header>
      <ErrorNote error={error} />
      {!info && loading && <Spinner label="Reading INFO…" />}
      {info && (
        <div class="cards">
          {info.map((section) => {
            const stats = commandStats(section);
            const plain = section.entries.filter(([k]) => !k.startsWith("cmdstat_"));
            return (
              <section class={`card${stats.length > 0 ? " card-wide" : ""}`} aria-label={section.name}>
                <h2 class="card-title">{section.name}</h2>
                {plain.length > 0 && (
                  <dl class="kv">
                    {plain.map(([k, v]) => (
                      <div class="kv-row">
                        <dt title={k}>{humanKey(k)}</dt>
                        <dd>{infoValue(k, v)}</dd>
                      </div>
                    ))}
                  </dl>
                )}
                {stats.length > 0 && (
                  <table class="grid grid-compact">
                    <thead>
                      <tr>
                        <th scope="col">Command</th>
                        <th scope="col" class="num">
                          Calls
                        </th>
                        <th scope="col" class="num">
                          Microseconds per call
                        </th>
                        <th scope="col" class="num">
                          Failed
                        </th>
                      </tr>
                    </thead>
                    <tbody>
                      {stats.map((c) => (
                        <tr>
                          <td class="mono">{c.command}</td>
                          <td class="mono num">{formatCount(c.calls)}</td>
                          <td class="mono num">{c.usecPerCall}</td>
                          <td class="mono num">{c.failed}</td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                )}
                {plain.length === 0 && stats.length === 0 && <p class="muted">Nothing reported.</p>}
              </section>
            );
          })}
        </div>
      )}

      {slow && (
        <section class="card card-full" aria-label="Slow log">
          <h2 class="card-title">
            Slow log <span class="muted">· {formatCount(slow.len)} {slow.len === 1 ? "entry" : "entries"}, newest first</span>
          </h2>
          {slow.entries.length === 0 ? (
            <p class="muted">No slow commands recorded.</p>
          ) : (
            <table class="grid grid-compact">
              <thead>
                <tr>
                  <th scope="col" class="num">
                    #
                  </th>
                  <th scope="col">Started</th>
                  <th scope="col" class="num">
                    Took
                  </th>
                  <th scope="col">Command</th>
                </tr>
              </thead>
              <tbody>
                {slow.entries.map((e) => (
                  <tr>
                    <td class="mono num">{e.id}</td>
                    <td class="mono nowrap">{formatTime(e.time)}</td>
                    <td class="mono num nowrap">{formatMicros(e.micros)}</td>
                    <td class="mono cell-value">{e.command}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          )}
        </section>
      )}

      <section class="card card-full" aria-label="Viewer settings">
        <h2 class="card-title">Viewer settings</h2>
        <div class="field-row">
          <label class="field">
            <span>Most keys to load into the list</span>
            <input
              type="number"
              min={SCAN_CAP_MIN}
              max={SCAN_CAP_MAX}
              step={1000}
              value={s.settings.scanCap}
              onChange={(e) => updateSettings({ scanCap: Number((e.target as HTMLInputElement).value) })}
            />
          </label>
          <label class="field">
            <span>Elements per page in value views</span>
            <input
              type="number"
              min={10}
              max={1000}
              step={10}
              value={s.settings.pageSize}
              onChange={(e) => updateSettings({ pageSize: Number((e.target as HTMLInputElement).value) })}
            />
          </label>
        </div>
        <p class="muted">
          Scanning stops at the first limit ({formatCount(SCAN_CAP_MIN)} to {formatCount(SCAN_CAP_MAX)}); narrow the search to reach other
          keys. Settings are kept on this computer.
        </p>
      </section>
    </div>
  );
}
