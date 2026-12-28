// The connect form, used as the first screen and as a dialog for switching.

import { useEffect, useState } from "preact/hooks";
import { api, toViewerError } from "../api";
import type { Endpoint, SavedConnection, ViewerError } from "../lib/types";
import { connect, disconnect, useStore } from "../store";

interface Form {
  id: string;
  name: string;
  mode: "tcp" | "unix";
  host: string;
  port: string;
  socket: string;
  tls: boolean;
  caFile: string;
  password: string;
  save: boolean;
}

const blank: Form = {
  id: "",
  name: "",
  mode: "tcp",
  host: "127.0.0.1",
  port: "6380",
  socket: "",
  tls: false,
  caFile: "",
  password: "",
  save: true,
};

function fromSaved(c: SavedConnection): Form {
  return {
    id: c.id,
    name: c.name,
    mode: c.socket ? "unix" : "tcp",
    host: c.host || "127.0.0.1",
    port: String(c.port || 6380),
    socket: c.socket ?? "",
    tls: c.tls,
    caFile: c.ca_file ?? "",
    password: "",
    save: true,
  };
}

function toEndpoint(f: Form): Endpoint {
  if (f.mode === "unix") return { host: "", port: 0, socket: f.socket.trim(), tls: false, ca_file: null };
  return {
    host: f.host.trim(),
    port: Number(f.port) || 0,
    socket: null,
    tls: f.tls,
    ca_file: f.tls && f.caFile.trim() !== "" ? f.caFile.trim() : null,
  };
}

const HINTS: Partial<Record<ViewerError["kind"], string>> = {
  refused: "Check the address and that the server is running.",
  not_found: "Check the host name.",
  timeout: "The server did not answer in time. Check the address, a firewall, or whether the server expects TLS.",
  tls: "Check the TLS setting and the CA file.",
  auth_required: "Enter the server's password.",
  auth_failed: "Check the password.",
};

export function ConnectForm({ onCancel }: { onCancel?: () => void }) {
  const s = useStore();
  const [saved, setSaved] = useState<SavedConnection[]>([]);
  const [form, setForm] = useState<Form>(blank);
  const [error, setError] = useState<ViewerError | null>(null);
  const [busy, setBusy] = useState(false);

  const reload = () =>
    api
      .connectionsList()
      .then((list) => {
        setSaved(list);
        return list;
      })
      .catch((e) => {
        setError(toViewerError(e));
        return [] as SavedConnection[];
      });

  useEffect(() => {
    void reload().then((list) => {
      if (list[0]) setForm(fromSaved(list[0]));
    });
  }, []);

  const update = (patch: Partial<Form>) => setForm({ ...form, ...patch });

  const chooseCaFile = async () => {
    try {
      const path = await api.chooseCaFile();
      // Cancelled: the field keeps what it had.
      if (path !== null) setForm((f) => ({ ...f, caFile: path }));
    } catch (e) {
      setError(toViewerError(e));
    }
  };

  const submit = async (e: Event) => {
    e.preventDefault();
    setBusy(true);
    setError(null);
    const endpoint = toEndpoint(form);
    try {
      let name = form.name.trim();
      await connect(name, endpoint, form.password);
      if (form.save) {
        try {
          const stored = await api.connectionsSave({ id: form.id, name, ...endpoint });
          name = stored.name;
        } catch (err) {
          setError(toViewerError(err));
        }
      }
    } catch (err) {
      setError(toViewerError(err));
      setBusy(false);
    }
  };

  const hint = error ? HINTS[error.kind] : undefined;

  return (
    <div class="connect">
      <nav class="connect-saved" aria-label="Saved connections">
        <h2 class="connect-heading">Saved connections</h2>
        {saved.length === 0 && <p class="muted">None yet. Fill in the form and connect; the connection is saved without its password.</p>}
        <ul class="saved-list">
          {saved.map((c) => (
            <li>
              <button class={`saved${form.id === c.id ? " saved-on" : ""}`} aria-pressed={form.id === c.id} onClick={() => { setError(null); setForm(fromSaved(c)); }}>
                <span class="saved-name">{c.name}</span>
                <span class="saved-addr">{c.socket ? `unix:${c.socket}` : `${c.host}:${c.port}${c.tls ? " · TLS" : ""}`}</span>
              </button>
              <button
                class="icon-btn"
                aria-label={`Forget ${c.name}`}
                title="Forget this connection"
                onClick={() =>
                  void api
                    .connectionsDelete(c.id)
                    .then(reload)
                    .then(() => {
                      if (form.id === c.id) setForm(blank);
                    })
                    .catch((e) => setError(toViewerError(e)))
                }
              >
                ×
              </button>
            </li>
          ))}
        </ul>
        <button class="btn" onClick={() => { setError(null); setForm(blank); }}>
          New connection
        </button>
      </nav>

      <form class="connect-form" onSubmit={(e) => void submit(e)}>
        <h2 class="connect-heading">{form.id ? "Connect" : "New connection"}</h2>
        <label class="field">
          <span>Name</span>
          <input type="text" value={form.name} placeholder="for example local-dev" maxLength={80} onInput={(e) => update({ name: (e.target as HTMLInputElement).value })} />
        </label>

        <fieldset class="radio-row">
          <legend>Connect through</legend>
          <label class="check">
            <input type="radio" name="mode" checked={form.mode === "tcp"} onChange={() => update({ mode: "tcp" })} />
            <span>Host and port</span>
          </label>
          <label class="check">
            <input type="radio" name="mode" checked={form.mode === "unix"} onChange={() => update({ mode: "unix" })} />
            <span>Unix socket</span>
          </label>
        </fieldset>

        {form.mode === "tcp" ? (
          <>
            <div class="field-row">
              <label class="field grow">
                <span>Host</span>
                <input type="text" class="mono" value={form.host} required spellcheck={false} autocapitalize="off" onInput={(e) => update({ host: (e.target as HTMLInputElement).value })} />
              </label>
              <label class="field port">
                <span>Port</span>
                <input type="number" class="mono" min="1" max="65535" value={form.port} required onInput={(e) => update({ port: (e.target as HTMLInputElement).value })} />
              </label>
            </div>
            <label class="check">
              <input type="checkbox" checked={form.tls} onChange={(e) => update({ tls: (e.target as HTMLInputElement).checked })} />
              <span>Use TLS</span>
            </label>
            {form.tls && (
              <label class="field">
                <span>CA or server certificate file (PEM), optional</span>
                <div class="field-row">
                  <input type="text" class="mono grow" value={form.caFile} placeholder="/path/to/cert.pem" spellcheck={false} autocapitalize="off" onInput={(e) => update({ caFile: (e.target as HTMLInputElement).value })} />
                  <button type="button" class="btn" onClick={() => void chooseCaFile()}>
                    Choose…
                  </button>
                </div>
                <small class="muted">Leave empty to trust public certificate authorities. For a self-signed server, give its certificate.</small>
              </label>
            )}
          </>
        ) : (
          <label class="field">
            <span>Socket path</span>
            <input type="text" class="mono" value={form.socket} required placeholder="/run/diskdb/diskdb.sock" spellcheck={false} autocapitalize="off" onInput={(e) => update({ socket: (e.target as HTMLInputElement).value })} />
          </label>
        )}

        <label class="field">
          <span>Password</span>
          <input type="password" value={form.password} autocomplete="off" placeholder="leave empty if the server has none" onInput={(e) => update({ password: (e.target as HTMLInputElement).value })} />
          <small class="muted">Asked every time. It is kept in memory while connected and never written to disk.</small>
        </label>

        <label class="check">
          <input type="checkbox" checked={form.save} onChange={(e) => update({ save: (e.target as HTMLInputElement).checked })} />
          <span>Remember this connection (without the password)</span>
        </label>

        {error && (
          <div class="note note-error" role="alert">
            <span>
              {error.message}
              {hint ? ` ${hint}` : ""}
            </span>
          </div>
        )}

        <div class="modal-actions">
          {s.connected && (
            <button type="button" class="btn" onClick={() => void disconnect()}>
              Disconnect
            </button>
          )}
          {onCancel && (
            <button type="button" class="btn" onClick={onCancel}>
              Cancel
            </button>
          )}
          <button type="submit" class="btn btn-primary" disabled={busy}>
            {busy ? "Connecting…" : "Connect"}
          </button>
        </div>
      </form>
    </div>
  );
}
