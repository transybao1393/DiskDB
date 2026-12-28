// Deciding how to show a value: text, pretty JSON or a hex dump.

import type { Blob } from "./types";

/**
 * The value pretty-printed when it is a JSON object or array, otherwise
 * null. Bare numbers and strings are left as plain text.
 */
export function prettyJson(text: string): string | null {
  const t = text.trim();
  if (t.length < 2) return null;
  const first = t[0];
  const last = t[t.length - 1];
  if (!((first === "{" && last === "}") || (first === "[" && last === "]"))) return null;
  try {
    return JSON.stringify(JSON.parse(t), null, 2);
  } catch {
    return null;
  }
}

export type ViewMode = "text" | "json" | "hex";

/** The view modes a value offers, best first. */
export function viewModes(value: Blob): ViewMode[] {
  if (value.text === undefined) return ["hex"];
  if (!value.truncated && prettyJson(value.text) !== null) return ["json", "text", "hex"];
  return ["text", "hex"];
}

export function isBinary(b: Blob): boolean {
  return b.text === undefined;
}

const encoder = new TextEncoder();

/** The bytes of a blob as lower-case hex. */
export function toHex(b: Blob): string {
  if (b.hex !== undefined) return b.hex;
  const bytes = encoder.encode(b.text ?? "");
  let out = "";
  for (const x of bytes) out += x.toString(16).padStart(2, "0");
  return out;
}

export interface HexRow {
  offset: string;
  hex: string;
  ascii: string;
}

/** Classic hex dump rows: offset, 16 bytes in hex, printable ASCII. */
export function hexDump(hex: string, perRow = 16): HexRow[] {
  const rows: HexRow[] = [];
  const total = Math.floor(hex.length / 2);
  for (let i = 0; i < total; i += perRow) {
    const parts: string[] = [];
    let ascii = "";
    for (let j = i; j < Math.min(i + perRow, total); j++) {
      const byte = hex.slice(j * 2, j * 2 + 2);
      parts.push(byte);
      const code = parseInt(byte, 16);
      ascii += code >= 32 && code < 127 ? String.fromCharCode(code) : ".";
    }
    rows.push({ offset: i.toString(16).padStart(8, "0"), hex: parts.join(" "), ascii });
  }
  return rows;
}

/** A short one-line form of a blob for table cells and tab titles. */
export function blobLabel(b: Blob): string {
  if (b.text !== undefined) return b.text;
  return "0x" + (b.hex ?? "");
}

/** A stable string that identifies a key or field exactly. */
export function blobId(b: Blob): string {
  return b.text !== undefined ? "t:" + b.text : "h:" + (b.hex ?? "");
}

export function textBlob(text: string): Blob {
  return { text, len: encoder.encode(text).length, truncated: false };
}

/** Parses what the user typed as hex ("de ad be ef" or "deadbeef"). */
export function parseHexInput(input: string): string | null {
  const s = input.replace(/\s+/g, "").replace(/^0x/i, "").toLowerCase();
  if (s.length % 2 !== 0 || !/^[0-9a-f]*$/.test(s)) return null;
  return s;
}

/** A blob in a form that JSON can hold, for "Copy as JSON". */
export function blobToJson(b: Blob): unknown {
  const v: unknown = b.text !== undefined ? b.text : { $hex: b.hex ?? "" };
  if (!b.truncated) return v;
  return { $truncated: true, $bytes: b.len, $start: v };
}
