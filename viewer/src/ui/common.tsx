// Small shared pieces: type chips, value text, modal dialogs, clipboard.

import type { ComponentChildren } from "preact";
import { useEffect, useRef } from "preact/hooks";
import { typeLabel } from "../lib/format";
import type { Blob, KeyType, ViewerError } from "../lib/types";

const KNOWN = new Set(["string", "hash", "list", "set", "zset", "stream", "json"]);

export function Chip({ type, wide }: { type: KeyType | null; wide?: boolean }) {
  if (type === null) return <span class={`chip chip-pending${wide ? " chip-wide" : ""}`} aria-hidden="true" />;
  const known = KNOWN.has(type);
  return <span class={`chip chip-${known ? type : "other"}${wide ? " chip-wide" : ""}`}>{typeLabel(type)}</span>;
}

/**
 * A value as text. Binary data is shown as hex with a marker. Everything
 * goes into text nodes; nothing from the server is ever parsed as HTML.
 */
export function BlobText({ value }: { value: Blob }) {
  if (value.text !== undefined) {
    if (value.text === "") return <span class="muted">(empty)</span>;
    return <span class="blob">{value.text}</span>;
  }
  return (
    <span class="blob">
      <span class="bin-tag">hex</span>
      {value.hex}
    </span>
  );
}

export function ErrorNote({ error, children }: { error: ViewerError | null; children?: ComponentChildren }) {
  if (!error) return null;
  return (
    <div class="note note-error" role="alert">
      <span>{error.message}</span>
      {children}
    </div>
  );
}

/** A modal dialog built on the native element, which traps focus and closes on Escape. */
export function Modal({
  title,
  onClose,
  children,
  wide,
}: {
  title: string;
  onClose: () => void;
  children: ComponentChildren;
  wide?: boolean;
}) {
  const ref = useRef<HTMLDialogElement>(null);
  useEffect(() => {
    const d = ref.current;
    if (d && !d.open) d.showModal();
    return () => {
      if (d?.open) d.close();
    };
  }, []);
  return (
    <dialog
      ref={ref}
      class={`modal${wide ? " modal-wide" : ""}`}
      aria-label={title}
      onCancel={(e) => {
        e.preventDefault();
        onClose();
      }}
      onClick={(e) => {
        if (e.target === ref.current) onClose();
      }}
    >
      <div class="modal-body">
        <h2 class="modal-title">{title}</h2>
        {children}
      </div>
    </dialog>
  );
}

export async function copyText(text: string): Promise<boolean> {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    // Fall back to the selection-based way for web views without the
    // asynchronous clipboard.
    const area = document.createElement("textarea");
    area.value = text;
    area.setAttribute("readonly", "");
    area.style.position = "fixed";
    area.style.opacity = "0";
    document.body.appendChild(area);
    area.select();
    let ok = false;
    try {
      ok = document.execCommand("copy");
    } catch {
      ok = false;
    }
    area.remove();
    return ok;
  }
}

export function SearchIcon() {
  return (
    <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true">
      <circle cx="11" cy="11" r="7" />
      <path d="M20 20l-4-4" />
    </svg>
  );
}

export function Spinner({ label }: { label: string }) {
  return (
    <span class="spinner-wrap" role="status">
      <span class="spinner" aria-hidden="true" />
      <span>{label}</span>
    </span>
  );
}
