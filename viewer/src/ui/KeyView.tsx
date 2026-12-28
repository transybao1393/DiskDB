// The value view of one key: heading, type-specific paged view, actions.

import type { ComponentChildren } from "preact";
import { useEffect, useRef, useState } from "preact/hooks";
import { api, toViewerError } from "../api";
import { blobId, blobLabel, blobToJson, hexDump, parseHexInput, prettyJson, textBlob, toHex, viewModes, type ViewMode } from "../lib/detect";
import { expiryLabel, formatBytes, formatCount, remainingMs, sizeLabel, type TimedMeta } from "../lib/format";
import type { Blob, HashEntry, StreamEntry, ViewerError, ZsetItem } from "../lib/types";
import { closeTab, forgetKey, rememberMeta, toast, useStore } from "../store";
import { BlobText, Chip, ErrorNote, Modal, Spinner, copyText } from "./common";

const FIRST_CHUNK = 64 * 1024;
const MAX_CHUNK = 4 * 1024 * 1024;

interface ViewProps {
  k: Blob;
  meta: TimedMeta;
  editing: boolean;
  pageSize: number;
  /** Buttons every type shares (refresh, expiry, delete). */
  common: ComponentChildren;
  /** Called after an edit so the heading is read again. */
  onChanged: () => void;
}

async function copyJson(k: Blob, meta: TimedMeta, value: unknown, complete: boolean): Promise<void> {
  const doc = {
    key: blobToJson(k),
    type: meta.type,
    ttl_ms: meta.ttl_ms < 0 ? null : Math.max(0, remainingMs(meta, Date.now()) ?? 0),
    complete,
    value,
  };
  const ok = await copyText(JSON.stringify(doc, null, 2));
  toast(ok ? (complete ? "Copied as JSON." : "Copied what is loaded so far as JSON.") : "Copying failed.");
}

export function KeyView({ k, tabId }: { k: Blob; tabId: string }) {
  const s = useStore();
  const [meta, setMeta] = useState<TimedMeta | null>(null);
  const [error, setError] = useState<ViewerError | null>(null);
  const [revision, setRevision] = useState(0);
  const [dialog, setDialog] = useState<"delete" | "expiry" | null>(null);

  useEffect(() => {
    let live = true;
    setError(null);
    api
      .keyMeta([k])
      .then((m) => {
        if (!live || !m[0]) return;
        const timed = { ...m[0], at: Date.now() };
        setMeta(timed);
        rememberMeta(k, timed);
      })
      .catch((e) => live && setError(toViewerError(e)));
    return () => {
      live = false;
    };
  }, [revision]);

  const refresh = () => setRevision((n) => n + 1);
  const name = blobLabel(k);

  const common = (
    <>
      <button class="btn" onClick={refresh}>
        Refresh
      </button>
      {s.editing && meta && meta.type !== "none" && (
        <>
          <button class="btn" onClick={() => setDialog("expiry")}>
            Set expiry…
          </button>
          {meta.ttl_ms >= 0 && (
            <button
              class="btn"
              onClick={() =>
                void api
                  .removeExpiry(k)
                  .then(() => {
                    toast("Expiry removed.");
                    refresh();
                  })
                  .catch((e) => toast(toViewerError(e).message))
              }
            >
              Remove expiry
            </button>
          )}
          <button class="btn btn-danger" onClick={() => setDialog("delete")}>
            Delete key…
          </button>
        </>
      )}
    </>
  );

  let body: ComponentChildren;
  if (error) {
    body = (
      <ErrorNote error={error}>
        <button class="btn" onClick={refresh}>
          Try again
        </button>
      </ErrorNote>
    );
  } else if (!meta) {
    body = <Spinner label="Loading…" />;
  } else if (meta.type === "none") {
    body = (
      <div class="note">
        <span>This key does not exist. It may have expired or been deleted.</span>
        <button class="btn" onClick={refresh}>
          Check again
        </button>
        <button class="btn" onClick={() => closeTab(tabId)}>
          Close tab
        </button>
      </div>
    );
  } else {
    const props: ViewProps = { k, meta, editing: s.editing, pageSize: s.settings.pageSize, common, onChanged: refresh };
    const key = `${revision}:${meta.type}:${s.settings.pageSize}`;
    switch (meta.type) {
      case "string":
        body = <StringView key={key} {...props} json={false} />;
        break;
      case "json":
        body = <StringView key={key} {...props} json={true} />;
        break;
      case "hash":
        body = <HashView key={key} {...props} />;
        break;
      case "list":
        body = <ListView key={key} {...props} />;
        break;
      case "set":
        body = <SetView key={key} {...props} />;
        break;
      case "zset":
        body = <ZsetView key={key} {...props} />;
        break;
      case "stream":
        body = <StreamView key={key} {...props} />;
        break;
      default:
        body = (
          <>
            <div class="note">The viewer has no view for the type "{meta.type}".</div>
            <div class="actions">{common}</div>
          </>
        );
    }
  }

  return (
    <div class="keyview">
      <header class="key-head">
        <h1 class="key-title" title={name}>
          {k.text !== undefined ? k.text : <BlobText value={k} />}
        </h1>
        {meta && meta.type !== "none" && <Chip type={meta.type} wide />}
        {meta && meta.type !== "none" && (
          <span class="key-meta">
            {sizeLabel(meta.type, meta.size)} · {expiryLabel(meta, s.now)}
          </span>
        )}
      </header>
      {body}
      {dialog === "delete" && (
        <ConfirmDialog
          title="Delete key"
          confirm="Delete key"
          onClose={() => setDialog(null)}
          action={async () => {
            await api.deleteKey(k);
            toast(`Deleted ${name}.`);
            forgetKey(k);
          }}
        >
          <p>
            Delete <strong class="mono break">{name}</strong> and everything in it? This cannot be undone.
          </p>
        </ConfirmDialog>
      )}
      {dialog === "expiry" && (
        <ExpiryDialog
          k={k}
          onClose={() => setDialog(null)}
          onDone={() => {
            setDialog(null);
            refresh();
          }}
        />
      )}
    </div>
  );
}

// ---- dialogs ------------------------------------------------------------------------

function ConfirmDialog({
  title,
  confirm,
  children,
  action,
  onClose,
}: {
  title: string;
  confirm: string;
  children: ComponentChildren;
  action: () => Promise<void>;
  onClose: () => void;
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<ViewerError | null>(null);
  return (
    <Modal title={title} onClose={onClose}>
      {children}
      <ErrorNote error={error} />
      <div class="modal-actions">
        <button class="btn" onClick={onClose} autofocus>
          Cancel
        </button>
        <button
          class="btn btn-danger-solid"
          disabled={busy}
          onClick={() => {
            setBusy(true);
            action()
              .then(onClose)
              .catch((e) => {
                setError(toViewerError(e));
                setBusy(false);
              });
          }}
        >
          {confirm}
        </button>
      </div>
    </Modal>
  );
}

const UNITS: [string, number][] = [
  ["seconds", 1],
  ["minutes", 60],
  ["hours", 3600],
  ["days", 86400],
];

function ExpiryDialog({ k, onClose, onDone }: { k: Blob; onClose: () => void; onDone: () => void }) {
  const [amount, setAmount] = useState("1");
  const [unit, setUnit] = useState(3600);
  const [error, setError] = useState<ViewerError | null>(null);
  const seconds = Math.round(Number(amount) * unit);
  const valid = Number.isFinite(seconds) && seconds >= 1;
  return (
    <Modal title="Set expiry" onClose={onClose}>
      <form
        onSubmit={(e) => {
          e.preventDefault();
          if (!valid) return;
          api
            .setExpiry(k, seconds)
            .then(() => {
              toast("Expiry set.");
              onDone();
            })
            .catch((err) => setError(toViewerError(err)));
        }}
      >
        <p>
          <span class="mono break">{blobLabel(k)}</span> will be deleted by the server after this time.
        </p>
        <div class="field-row">
          <label class="field grow">
            <span>Expires in</span>
            <input type="number" min="1" step="1" value={amount} onInput={(e) => setAmount((e.target as HTMLInputElement).value)} autofocus />
          </label>
          <label class="field">
            <span>Unit</span>
            <select value={unit} onChange={(e) => setUnit(Number((e.target as HTMLSelectElement).value))}>
              {UNITS.map(([label, n]) => (
                <option value={n}>{label}</option>
              ))}
            </select>
          </label>
        </div>
        <ErrorNote error={error} />
        <div class="modal-actions">
          <button type="button" class="btn" onClick={onClose}>
            Cancel
          </button>
          <button type="submit" class="btn btn-primary" disabled={!valid}>
            Set expiry
          </button>
        </div>
      </form>
    </Modal>
  );
}

/** Edits one value as text, or as hex when it is binary. */
function ValueDialog({
  title,
  fieldName,
  initial,
  onClose,
  save,
}: {
  title: string;
  /** `undefined`: no field (a string value). `null`: ask for a new field name. */
  fieldName?: Blob | null;
  initial: Blob | null;
  onClose: () => void;
  save: (field: Blob | null, value: Blob) => Promise<void>;
}) {
  const binary = initial !== null && initial.text === undefined;
  const [asHex, setAsHex] = useState(binary);
  const [text, setText] = useState(initial === null ? "" : binary ? (initial.hex ?? "") : (initial.text ?? ""));
  const [field, setField] = useState("");
  const [error, setError] = useState<ViewerError | null>(null);
  const [busy, setBusy] = useState(false);
  const hex = asHex ? parseHexInput(text) : null;
  const valueOk = !asHex || hex !== null;
  const fieldOk = fieldName !== null || field !== "";
  return (
    <Modal title={title} onClose={onClose} wide>
      <form
        onSubmit={(e) => {
          e.preventDefault();
          if (!valueOk || !fieldOk) return;
          const value: Blob = asHex ? { hex: hex ?? "", len: (hex ?? "").length / 2, truncated: false } : textBlob(text);
          setBusy(true);
          save(fieldName === null ? textBlob(field) : (fieldName ?? null), value)
            .then(onClose)
            .catch((err) => {
              setError(toViewerError(err));
              setBusy(false);
            });
        }}
      >
        {fieldName === null && (
          <label class="field">
            <span>Field</span>
            <input type="text" class="mono" value={field} onInput={(e) => setField((e.target as HTMLInputElement).value)} spellcheck={false} autofocus />
          </label>
        )}
        {fieldName && (
          <p>
            Field <span class="mono break">{blobLabel(fieldName)}</span>
          </p>
        )}
        <label class="field">
          <span>{asHex ? "Value (hexadecimal bytes)" : "Value"}</span>
          <textarea class="mono edit-area" value={text} onInput={(e) => setText((e.target as HTMLTextAreaElement).value)} spellcheck={false} rows={12} />
        </label>
        <label class="check">
          <input
            type="checkbox"
            checked={asHex}
            onChange={(e) => {
              const on = (e.target as HTMLInputElement).checked;
              if (on) setText(toHex(textBlob(text)));
              else {
                const h = parseHexInput(text);
                if (h === null) return;
                try {
                  const bytes = new Uint8Array((h.match(/../g) ?? []).map((b) => parseInt(b, 16)));
                  setText(new TextDecoder("utf-8", { fatal: true }).decode(bytes));
                } catch {
                  setError({ kind: "invalid", message: "These bytes are not valid UTF-8 text; keep editing them as hex." });
                  return;
                }
              }
              setError(null);
              setAsHex(on);
            }}
          />
          <span>Edit as hexadecimal bytes</span>
        </label>
        {asHex && hex === null && <div class="note note-error">Enter an even number of hexadecimal digits.</div>}
        <ErrorNote error={error} />
        <div class="modal-actions">
          <button type="button" class="btn" onClick={onClose}>
            Cancel
          </button>
          <button type="submit" class="btn btn-primary" disabled={busy || !valueOk || !fieldOk}>
            Save
          </button>
        </div>
      </form>
    </Modal>
  );
}

// ---- paging helper ------------------------------------------------------------------

interface PageResult<T, C> {
  items: T[];
  /** Cursor for the next page; null when there is none. */
  next: C | null;
  len: number;
}

interface Paged<T> {
  items: T[];
  len: number;
  loading: boolean;
  error: ViewerError | null;
  done: boolean;
  loadMore: () => void;
  reload: () => void;
  setItems: (items: T[]) => void;
}

function usePaged<T, C>(fetchPage: (cursor: C | null) => Promise<PageResult<T, C>>, deps: unknown[]): Paged<T> {
  const [items, setItems] = useState<T[]>([]);
  const [len, setLen] = useState(0);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<ViewerError | null>(null);
  const [next, setNext] = useState<C | null>(null);
  const [done, setDone] = useState(false);
  const generation = useRef(0);

  const load = (cursor: C | null, existing: T[]) => {
    const gen = ++generation.current;
    setLoading(true);
    setError(null);
    fetchPage(cursor)
      .then((page) => {
        if (gen !== generation.current) return;
        setItems([...existing, ...page.items]);
        setLen(page.len);
        setNext(page.next);
        setDone(page.next === null);
        setLoading(false);
      })
      .catch((e) => {
        if (gen !== generation.current) return;
        setError(toViewerError(e));
        setLoading(false);
      });
  };

  useEffect(() => {
    setItems([]);
    setDone(false);
    load(null, []);
  }, deps);

  return {
    items,
    len,
    loading,
    error,
    done,
    loadMore: () => {
      if (!loading && !done) load(next, items);
    },
    reload: () => load(null, []),
    setItems,
  };
}

function PageFooter<T>({ p, more, noun, children }: { p: Paged<T>; more: string; noun: string; children: ComponentChildren }) {
  return (
    <>
      <ErrorNote error={p.error}>
        <button class="btn" onClick={p.items.length === 0 ? p.reload : p.loadMore}>
          Try again
        </button>
      </ErrorNote>
      <div class="actions">
        {!p.done && (
          <button class="btn btn-primary" disabled={p.loading} onClick={p.loadMore}>
            {p.loading ? "Loading…" : more}
          </button>
        )}
        {children}
        <span class="actions-info" aria-live="polite">
          {p.loading && p.items.length === 0
            ? "Loading…"
            : `Showing ${formatCount(p.items.length)} of ${formatCount(Math.max(p.len, p.items.length))} ${noun}`}
        </span>
      </div>
    </>
  );
}

/** A cell that can fetch the rest of a truncated value. */
function Cell({ value, full }: { value: Blob; full?: () => Promise<Blob> }) {
  const [shown, setShown] = useState(value);
  const [busy, setBusy] = useState(false);
  useEffect(() => setShown(value), [value]);
  return (
    <div class="cell-clip" tabIndex={shown.len > 600 ? 0 : undefined}>
      <BlobText value={shown} />
      {shown.truncated && (
        <span class="more">
          {" "}
          … {formatBytes(shown.len)} in all.{" "}
          {full && (
            <button
              class="link"
              disabled={busy}
              onClick={() => {
                setBusy(true);
                full()
                  .then(setShown)
                  .catch((e) => toast(toViewerError(e).message))
                  .finally(() => setBusy(false));
              }}
            >
              Show more
            </button>
          )}
        </span>
      )}
    </div>
  );
}

// ---- string and JSON ----------------------------------------------------------------

function StringView({ k, meta, editing, common, onChanged, json }: ViewProps & { json: boolean }) {
  const [value, setValue] = useState<Blob | null>(null);
  const [error, setError] = useState<ViewerError | null>(null);
  const [loading, setLoading] = useState(true);
  const [limit, setLimit] = useState(FIRST_CHUNK);
  const [mode, setMode] = useState<ViewMode | null>(null);
  const [edit, setEdit] = useState<Blob | null>(null);

  const load = (max: number, force: boolean) => {
    setLoading(true);
    setError(null);
    setLimit(max);
    (json ? api.readJson(k, max) : api.readString(k, max, force))
      .then((v) => setValue(v.value))
      .catch((e) => setError(toViewerError(e)))
      .finally(() => setLoading(false));
  };
  useEffect(() => load(FIRST_CHUNK, false), []);

  const modes = value ? viewModes(value) : [];
  const current = mode && modes.includes(mode) ? mode : (modes[0] ?? "text");
  const pretty = value?.text !== undefined && current === "json" ? prettyJson(value.text) : null;

  const startEdit = () => {
    if (!value) return;
    if (!value.truncated) {
      setEdit(value);
      return;
    }
    // The whole value is needed before it can be edited.
    api
      .readString(k, MAX_CHUNK, false)
      .then((v) => {
        if (v.value.truncated) toast("This value is too large to edit in the viewer.");
        else setEdit(v.value);
      })
      .catch((e) => toast(toViewerError(e).message));
  };

  return (
    <>
      {error?.kind === "too_large" ? (
        <div class="note">
          <span>{error.message}</span>
          <button class="btn" onClick={() => load(FIRST_CHUNK, true)}>
            Fetch anyway
          </button>
        </div>
      ) : (
        <ErrorNote error={error}>
          <button class="btn" onClick={() => load(limit, false)}>
            Try again
          </button>
        </ErrorNote>
      )}
      {value && (
        <div class="panel">
          <div class="panel-bar">
            <div class="segmented" role="group" aria-label="Show value as">
              {modes.map((m) => (
                <button class={`seg${m === current ? " seg-on" : ""}`} aria-pressed={m === current} onClick={() => setMode(m)}>
                  {m === "json" ? "Pretty JSON" : m === "text" ? "Text" : "Hex"}
                </button>
              ))}
            </div>
            <span class="muted">
              {formatBytes(value.len)}
              {value.text === undefined ? " · binary" : ""}
            </span>
          </div>
          {current === "hex" ? (
            <HexDump hex={toHex(value)} />
          ) : value.text === "" ? (
            <div class="value-pre muted">(empty string)</div>
          ) : (
            <pre class="value-pre" tabIndex={0}>
              {pretty ?? value.text}
            </pre>
          )}
          {value.truncated && (
            <div class="panel-foot">
              Showing the first {formatBytes(Math.min(limit, value.len))} of {formatBytes(value.len)}.{" "}
              {limit < MAX_CHUNK ? (
                <button class="link" disabled={loading} onClick={() => load(Math.min(limit * 8, MAX_CHUNK), true)}>
                  Show more
                </button>
              ) : (
                <span>The viewer shows at most {formatBytes(MAX_CHUNK)} of one value.</span>
              )}
            </div>
          )}
        </div>
      )}
      {loading && !value && <Spinner label="Loading…" />}
      {json && value && <div class="hint">A JSON document cannot be read in parts or measured beforehand; the server sends all of it.</div>}
      <div class="actions">
        {value && (
          <button
            class="btn btn-primary"
            onClick={() => {
              let v: unknown = blobToJson(value);
              if (!value.truncated && value.text !== undefined && prettyJson(value.text) !== null) v = JSON.parse(value.text);
              void copyJson(k, meta, v, !value.truncated);
            }}
          >
            Copy as JSON
          </button>
        )}
        {editing && !json && value && (
          <button class="btn" onClick={startEdit}>
            Edit value…
          </button>
        )}
        {common}
      </div>
      {edit && (
        <ValueDialog
          title="Edit string"
          initial={edit}
          onClose={() => setEdit(null)}
          save={async (_f, v) => {
            await api.setString(k, v);
            toast("Value saved. The key keeps its expiry.");
            onChanged();
          }}
        />
      )}
    </>
  );
}

function HexDump({ hex }: { hex: string }) {
  const rows = hexDump(hex);
  if (rows.length === 0) return <div class="value-pre muted">(empty)</div>;
  return (
    <pre class="value-pre hexdump" tabIndex={0}>
      {rows.map((r) => `${r.offset}  ${r.hex.padEnd(47)}  ${r.ascii}`).join("\n")}
    </pre>
  );
}

// ---- hash ---------------------------------------------------------------------------

function HashView({ k, meta, editing, pageSize, common, onChanged }: ViewProps) {
  const p = usePaged<HashEntry, string>(async (cursor) => {
    const page = await api.readHash(k, cursor ?? "0", pageSize);
    return { items: page.entries, next: page.done ? null : page.cursor, len: page.len };
  }, []);
  const [edit, setEdit] = useState<{ field: Blob | null; value: Blob | null } | null>(null);
  const [remove, setRemove] = useState<Blob | null>(null);

  const startEdit = (e: HashEntry) => {
    if (!e.value.truncated) {
      setEdit({ field: e.field, value: e.value });
      return;
    }
    api
      .readHashField(k, e.field)
      .then((v) => {
        if (v.truncated) toast("This value is too large to edit in the viewer.");
        else setEdit({ field: e.field, value: v });
      })
      .catch((err) => toast(toViewerError(err).message));
  };

  return (
    <>
      {p.items.length > 0 && (
        <div class="panel">
          <table class="grid">
            <thead>
              <tr>
                <th scope="col" class="col-field">
                  Field
                </th>
                <th scope="col">Value</th>
                {editing && (
                  <th scope="col" class="col-actions">
                    <span class="sr-only">Actions</span>
                  </th>
                )}
              </tr>
            </thead>
            <tbody>
              {p.items.map((e) => (
                <tr key={blobId(e.field)}>
                  <td class="mono cell-key">
                    <BlobText value={e.field} />
                  </td>
                  <td class="mono cell-value">
                    <Cell value={e.value} full={() => api.readHashField(k, e.field)} />
                  </td>
                  {editing && (
                    <td class="cell-actions">
                      <button class="link" onClick={() => startEdit(e)}>
                        Edit
                      </button>
                      <button class="link link-danger" onClick={() => setRemove(e.field)}>
                        Remove
                      </button>
                    </td>
                  )}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
      {!p.loading && p.items.length === 0 && !p.error && <div class="note">This hash has no fields.</div>}
      <PageFooter p={p} more="Load more" noun="fields">
        <button
          class={p.done ? "btn btn-primary" : "btn"}
          onClick={() =>
            void copyJson(
              k,
              meta,
              p.items.map((e) => ({ field: blobToJson(e.field), value: blobToJson(e.value) })),
              p.done && p.items.every((e) => !e.value.truncated),
            )
          }
        >
          Copy as JSON
        </button>
        {editing && (
          <button class="btn" onClick={() => setEdit({ field: null, value: null })}>
            Add field…
          </button>
        )}
        {common}
      </PageFooter>
      {edit && (
        <ValueDialog
          title={edit.field ? "Edit field" : "Add field"}
          fieldName={edit.field}
          initial={edit.value}
          onClose={() => setEdit(null)}
          save={async (field, value) => {
            if (!field) return;
            const isNew = await api.hashSet(k, field, value);
            toast(isNew ? "Field added." : "Field saved.");
            onChanged();
          }}
        />
      )}
      {remove && (
        <ConfirmDialog
          title="Remove field"
          confirm="Remove field"
          onClose={() => setRemove(null)}
          action={async () => {
            await api.hashDel(k, remove);
            toast("Field removed.");
            onChanged();
          }}
        >
          <p>
            Remove the field <strong class="mono break">{blobLabel(remove)}</strong> from <span class="mono break">{blobLabel(k)}</span>?
          </p>
        </ConfirmDialog>
      )}
    </>
  );
}

// ---- list ---------------------------------------------------------------------------

function ListView({ k, meta, pageSize, common }: ViewProps) {
  const [fromTail, setFromTail] = useState(false);
  const [offset, setOffset] = useState(0);
  const p = usePaged<{ index: number; value: Blob }, number>(
    async (cursor) => {
      let start = cursor ?? 0;
      if (cursor === null && fromTail) {
        // Ask for the length first: the last page starts at len - pageSize.
        const probe = await api.readList(k, 0, 1);
        start = Math.max(0, probe.len - pageSize);
      }
      const page = await api.readList(k, start, pageSize);
      if (cursor === null) setOffset(page.start);
      const end = page.start + page.items.length;
      return {
        items: page.items.map((value, i) => ({ index: page.start + i, value })),
        next: end < page.len && page.items.length > 0 ? end : null,
        len: page.len,
      };
    },
    [fromTail],
  );
  return (
    <>
      {p.items.length > 0 && (
        <div class="panel">
          <table class="grid">
            <thead>
              <tr>
                <th scope="col" class="col-num">
                  Index
                </th>
                <th scope="col">Value</th>
              </tr>
            </thead>
            <tbody>
              {p.items.map((it) => (
                <tr key={it.index}>
                  <td class="mono cell-num">{formatCount(it.index)}</td>
                  <td class="mono cell-value">
                    <Cell value={it.value} full={() => api.readListItem(k, it.index)} />
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
      {!p.loading && p.items.length === 0 && !p.error && <div class="note">This list is empty.</div>}
      {fromTail && offset > 0 && <div class="hint">Showing the tail of the list, from index {formatCount(offset)}.</div>}
      <PageFooter p={p} more="Load more" noun="items">
        <button class="btn" onClick={() => setFromTail(!fromTail)}>
          {fromTail ? "Back to head" : "Jump to tail"}
        </button>
        <button
          class={p.done ? "btn btn-primary" : "btn"}
          onClick={() =>
            void copyJson(
              k,
              meta,
              { start: p.items[0]?.index ?? 0, items: p.items.map((it) => blobToJson(it.value)) },
              p.items.length === p.len && p.items.every((it) => !it.value.truncated),
            )
          }
        >
          Copy as JSON
        </button>
        {common}
      </PageFooter>
    </>
  );
}

// ---- set ----------------------------------------------------------------------------

function SetView({ k, meta, pageSize, common }: ViewProps) {
  const p = usePaged<Blob, string>(async (cursor) => {
    const page = await api.readSet(k, cursor ?? "0", pageSize);
    return { items: page.members, next: page.done ? null : page.cursor, len: page.len };
  }, []);
  return (
    <>
      {p.items.length > 0 && (
        <div class="panel">
          <table class="grid">
            <thead>
              <tr>
                <th scope="col">Member</th>
              </tr>
            </thead>
            <tbody>
              {p.items.map((m) => (
                <tr key={blobId(m)}>
                  <td class="mono cell-value">
                    <Cell value={m} />
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
      {!p.loading && p.items.length === 0 && !p.error && <div class="note">This set is empty.</div>}
      <PageFooter p={p} more="Load more" noun="members">
        <button class={p.done ? "btn btn-primary" : "btn"} onClick={() => void copyJson(k, meta, p.items.map(blobToJson), p.done)}>
          Copy as JSON
        </button>
        {common}
      </PageFooter>
    </>
  );
}

// ---- sorted set ---------------------------------------------------------------------

function ZsetView({ k, meta, pageSize, common }: ViewProps) {
  const [descending, setDescending] = useState(false);
  const p = usePaged<ZsetItem, number>(
    async (cursor) => {
      const offset = cursor ?? 0;
      const page = await api.readZset(k, offset, pageSize, descending);
      const end = offset + page.items.length;
      return { items: page.items, next: end < page.len && page.items.length > 0 ? end : null, len: page.len };
    },
    [descending],
  );
  return (
    <>
      <div class="segmented" role="group" aria-label="Order">
        <button class={`seg${!descending ? " seg-on" : ""}`} aria-pressed={!descending} onClick={() => setDescending(false)}>
          Lowest score first
        </button>
        <button class={`seg${descending ? " seg-on" : ""}`} aria-pressed={descending} onClick={() => setDescending(true)}>
          Highest score first
        </button>
      </div>
      {p.items.length > 0 && (
        <div class="panel">
          <table class="grid">
            <thead>
              <tr>
                <th scope="col" class="col-num">
                  Rank
                </th>
                <th scope="col">Member</th>
                <th scope="col" class="col-score">
                  Score
                </th>
              </tr>
            </thead>
            <tbody>
              {p.items.map((it) => (
                <tr key={it.rank}>
                  <td class="mono cell-num">{formatCount(it.rank)}</td>
                  <td class="mono cell-value">
                    <Cell value={it.member} />
                  </td>
                  <td class="mono cell-score">{it.score}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
      {!p.loading && p.items.length === 0 && !p.error && <div class="note">This sorted set is empty.</div>}
      <PageFooter p={p} more="Load more" noun="members">
        <button
          class={p.done ? "btn btn-primary" : "btn"}
          onClick={() =>
            void copyJson(
              k,
              meta,
              p.items.map((it) => ({ rank: it.rank, member: blobToJson(it.member), score: it.score })),
              p.done,
            )
          }
        >
          Copy as JSON
        </button>
        {common}
      </PageFooter>
    </>
  );
}

// ---- stream -------------------------------------------------------------------------

function StreamView({ k, meta, pageSize, common }: ViewProps) {
  const [newestFirst, setNewestFirst] = useState(true);
  const p = usePaged<StreamEntry, string>(async (cursor) => {
    const page = await api.readStream(k, cursor, pageSize);
    setNewestFirst(page.newest_first);
    const last = page.entries[page.entries.length - 1];
    return { items: page.entries, next: page.done || !last ? null : last.id, len: page.len };
  }, []);
  const expand = (id: string) => {
    api
      .readStreamEntry(k, id)
      .then((full) => p.setItems(p.items.map((e) => (e.id === id ? full : e))))
      .catch((e) => toast(toViewerError(e).message));
  };
  return (
    <>
      {!newestFirst && (
        <div class="hint">This server has no XREVRANGE command, so entries are shown oldest first.</div>
      )}
      {p.items.length > 0 && (
        <div class="panel stream" role="list" aria-label="Stream entries">
          {p.items.map((e) => {
            const cut = e.fields.some((f) => f.field.truncated || f.value.truncated);
            return (
              <div class="stream-row" role="listitem" key={e.id}>
                <span class="stream-id">{e.id}</span>
                <span class="stream-fields">
                  {e.fields.map((f, i) => (
                    <>
                      {i > 0 && <span class="sep"> · </span>}
                      <span class="pair">
                        <BlobText value={f.field} />
                        <span class="eq">=</span>
                        <BlobText value={f.value} />
                        {(f.field.truncated || f.value.truncated) && "…"}
                      </span>
                    </>
                  ))}
                  {e.fields.length === 0 && <span class="muted">(no fields)</span>}
                  {cut && (
                    <>
                      {" "}
                      <button class="link" onClick={() => expand(e.id)}>
                        Show more
                      </button>
                    </>
                  )}
                </span>
              </div>
            );
          })}
        </div>
      )}
      {!p.loading && p.items.length === 0 && !p.error && <div class="note">This stream has no entries.</div>}
      <PageFooter p={p} more={newestFirst ? "Older entries" : "Newer entries"} noun="entries">
        <button
          class={p.done ? "btn btn-primary" : "btn"}
          onClick={() =>
            void copyJson(
              k,
              meta,
              p.items.map((e) => ({ id: e.id, fields: e.fields.map((f) => [blobToJson(f.field), blobToJson(f.value)]) })),
              p.done && p.items.every((e) => e.fields.every((f) => !f.value.truncated && !f.field.truncated)),
            )
          }
        >
          Copy as JSON
        </button>
        {common}
      </PageFooter>
    </>
  );
}
