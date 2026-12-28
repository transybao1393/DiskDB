// The application shell: sidebar, tabs, value area and status bar.

import { useEffect, useRef, useState } from "preact/hooks";
import { toViewerError } from "../api";
import { formatBytes, formatCount } from "../lib/format";
import {
  activateTab,
  closeActiveTab,
  closeTab,
  openConnectDialog,
  openServer,
  setEditing,
  toast,
  useStore,
} from "../store";
import { ConnectForm } from "./Connect";
import { KeyView } from "./KeyView";
import { ServerPage } from "./ServerPage";
import { Sidebar } from "./Sidebar";
import { Modal } from "./common";

const isMac = navigator.platform.toLowerCase().includes("mac");

export function App() {
  const s = useStore();
  const searchRef = useRef<HTMLInputElement | null>(null);
  const [confirmEdit, setConfirmEdit] = useState(false);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      const mod = isMac ? e.metaKey : e.ctrlKey;
      if (!mod || e.altKey || e.shiftKey) return;
      const key = e.key.toLowerCase();
      if (key === "k") {
        e.preventDefault();
        searchRef.current?.focus();
        searchRef.current?.select();
      } else if (key === "w") {
        // On macOS the menu item "Close Tab" owns Cmd+W and sends the
        // event below instead.
        e.preventDefault();
        closeActiveTab();
      }
    };
    const onCloseTab = () => closeActiveTab();
    window.addEventListener("keydown", onKey);
    window.addEventListener("viewer:close-tab", onCloseTab);
    return () => {
      window.removeEventListener("keydown", onKey);
      window.removeEventListener("viewer:close-tab", onCloseTab);
    };
  }, []);

  // Keep the active tab in view when there are more tabs than fit.
  useEffect(() => {
    const i = s.tabs.findIndex((t) => t.id === s.activeTab);
    if (i >= 0) document.getElementById("tab-" + i)?.parentElement?.scrollIntoView({ block: "nearest", inline: "nearest" });
  }, [s.activeTab, s.tabs.length]);

  if (!s.connected) {
    return (
      <main class="connect-screen">
        <div class="connect-card">
          <div class="connect-brand">
            <span class="brand">DiskDB Viewer</span>
            <span class="muted">Browse the data in a DiskDB server. Read-only unless you turn editing on.</span>
          </div>
          <ConnectForm />
        </div>
      </main>
    );
  }

  const st = s.status;
  const tabIndex = s.tabs.findIndex((t) => t.id === s.activeTab);

  return (
    <div class="app">
      <Sidebar searchRef={searchRef} />
      <div class="main">
        <div class="tabs" role="tablist" aria-label="Open keys">
          {s.tabs.map((t) => {
            const on = t.id === s.activeTab;
            return (
              <div
                key={t.id}
                class={`tab${on ? " tab-on" : ""}`}
                onAuxClick={(e) => {
                  if (e.button === 1) {
                    e.preventDefault();
                    closeTab(t.id);
                  }
                }}
              >
                <button
                  class="tab-label"
                  role="tab"
                  id={"tab-" + s.tabs.indexOf(t)}
                  aria-selected={on}
                  tabIndex={on ? 0 : -1}
                  title={t.title}
                  onClick={() => activateTab(t.id)}
                  onKeyDown={(e) => {
                    const i = s.tabs.indexOf(t);
                    const next = e.key === "ArrowRight" ? s.tabs[i + 1] : e.key === "ArrowLeft" ? s.tabs[i - 1] : undefined;
                    if (next) {
                      activateTab(next.id);
                      document.getElementById("tab-" + s.tabs.indexOf(next))?.focus();
                    }
                  }}
                >
                  {t.title}
                </button>
                <button class="tab-close" aria-label={`Close ${t.title}`} title={`Close (${isMac ? "⌘W" : "Ctrl+W"})`} onClick={() => closeTab(t.id)}>
                  ×
                </button>
              </div>
            );
          })}
        </div>

        <div class="content">
          {s.tabs.length === 0 && (
            <div class="welcome">
              <h1 class="page-title">No key open</h1>
              <p>
                Pick a key on the left, or press <kbd class="kbd">{isMac ? "⌘ K" : "Ctrl K"}</kbd> and type to search. Plain text finds keys
                that contain it; <code>*</code> and <code>?</code> make a pattern, for example <code>user:*</code>.
              </p>
              <p class="muted">Arrow keys move through the list, Enter opens a key, {isMac ? "⌘W" : "Ctrl+W"} closes its tab.</p>
            </div>
          )}
          {s.tabs.map((t, i) => (
            <div key={t.id} class="tabpanel" role="tabpanel" aria-labelledby={"tab-" + i} hidden={i !== tabIndex}>
              {t.kind === "server" ? <ServerPage /> : t.key ? <KeyView k={t.key} tabId={t.id} /> : null}
            </div>
          ))}
        </div>

        <footer class="statusbar">
          <div class="status-left">
            <button class="status-btn" onClick={openServer} title="Open the server page">
              {st ? `${st.server} ${st.version}` : "Server"}
            </button>
            <span class={`link-state link-${s.link}`} role="status" title={s.linkMessage}>
              <span class="dot" aria-hidden="true" />
              {s.link === "connected" ? "Connected" : "Connection lost, reconnecting…"}
            </span>
            {st?.ops_per_sec != null && <span>{formatCount(st.ops_per_sec)} ops/s</span>}
            {st?.memory_bytes != null && <span title="Resident memory of the server process">{formatBytes(st.memory_bytes)}</span>}
            {st?.clients != null && (
              <span>
                {formatCount(st.clients)} {st.clients === 1 ? "client" : "clients"}
              </span>
            )}
          </div>
          <div class="status-right">
            <span class={s.editing ? "mode mode-edit" : "mode"}>{s.editing ? "Editing enabled" : "Read-only"}</span>
            <label class="switch" title="When off, the back end refuses every command that changes data">
              <input
                type="checkbox"
                role="switch"
                checked={s.editing}
                onChange={(e) => {
                  const on = (e.target as HTMLInputElement).checked;
                  if (on) {
                    // Stay off until confirmed.
                    (e.target as HTMLInputElement).checked = false;
                    setConfirmEdit(true);
                  } else {
                    void setEditing(false).catch((err) => toast(toViewerError(err).message));
                  }
                }}
              />
              <span class="switch-track" aria-hidden="true" />
              <span class="switch-text">Allow editing</span>
            </label>
          </div>
        </footer>
      </div>

      {s.connectOpen && (
        <Modal title="Connections" onClose={() => openConnectDialog(false)} wide>
          <ConnectForm onCancel={() => openConnectDialog(false)} />
        </Modal>
      )}

      {confirmEdit && (
        <Modal title="Allow editing?" onClose={() => setConfirmEdit(false)}>
          <p>
            With editing on, the viewer can delete keys, set or remove expiry, change string values and add, change or remove hash fields on{" "}
            <strong>{s.connectionName}</strong>. Changes take effect on the server at once and cannot be undone.
          </p>
          <div class="modal-actions">
            <button class="btn" onClick={() => setConfirmEdit(false)} autofocus>
              Stay read-only
            </button>
            <button
              class="btn btn-danger-solid"
              onClick={() => {
                setConfirmEdit(false);
                void setEditing(true).catch((err) => toast(toViewerError(err).message));
              }}
            >
              Allow editing
            </button>
          </div>
        </Modal>
      )}

      <div class="toast-region" aria-live="polite">
        {s.toast && <div class="toast">{s.toast}</div>}
      </div>
    </div>
  );
}
