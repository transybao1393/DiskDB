// Turning what is typed in the search box into a SCAN MATCH pattern.

/** True when the text has a glob character that is not escaped. */
export function hasGlob(text: string): boolean {
  for (let i = 0; i < text.length; i++) {
    const c = text[i];
    if (c === "\\") {
      i++;
      continue;
    }
    if (c === "*" || c === "?" || c === "[") return true;
  }
  return false;
}

/**
 * The MATCH pattern for a search, or null for "everything".
 * Plain text `foo` becomes `*foo*`; text with glob characters is used as
 * typed.
 */
export function searchToPattern(input: string): string | null {
  const text = input.trim();
  if (text === "" || text === "*") return null;
  if (hasGlob(text)) return text;
  return "*" + text.replace(/\\/g, "\\\\") + "*";
}

/**
 * Glob matching with the rules of Redis patterns: `*`, `?`, `[abc]`,
 * `[^abc]`, `[a-z]` and `\` to escape. Used to filter keys that are
 * already loaded while the server-side scan catches up.
 */
export function globMatch(pattern: string, text: string): boolean {
  let p = 0;
  let t = 0;
  let starP = -1;
  let starT = 0;
  while (t < text.length) {
    const step = matchOne(pattern, p, text[t]!);
    if (p < pattern.length && pattern[p] === "*") {
      starP = p++;
      starT = t;
    } else if (step > 0) {
      p += step;
      t++;
    } else if (starP >= 0) {
      p = starP + 1;
      t = ++starT;
    } else {
      return false;
    }
  }
  while (p < pattern.length && pattern[p] === "*") p++;
  return p === pattern.length;
}

/** Pattern characters consumed when `ch` matches at `p`, or 0. */
function matchOne(pattern: string, p: number, ch: string): number {
  if (p >= pattern.length) return 0;
  const c = pattern[p]!;
  if (c === "*") return 0;
  if (c === "?") return 1;
  if (c === "\\") {
    if (p + 1 >= pattern.length) return ch === "\\" ? 1 : 0;
    return pattern[p + 1] === ch ? 2 : 0;
  }
  if (c === "[") {
    let i = p + 1;
    let negate = false;
    if (pattern[i] === "^") {
      negate = true;
      i++;
    }
    let found = false;
    let closed = false;
    while (i < pattern.length) {
      let lo = pattern[i]!;
      if (lo === "]") {
        closed = true;
        i++;
        break;
      }
      if (lo === "\\" && i + 1 < pattern.length) {
        lo = pattern[++i]!;
      }
      if (pattern[i + 1] === "-" && i + 2 < pattern.length && pattern[i + 2] !== "]") {
        let hi = pattern[i + 2]!;
        let a = lo;
        if (a > hi) [a, hi] = [hi, a];
        if (ch >= a && ch <= hi) found = true;
        i += 3;
      } else {
        if (lo === ch) found = true;
        i++;
      }
    }
    if (!closed) return c === ch ? 1 : 0;
    return found !== negate ? i - p : 0;
  }
  return c === ch ? 1 : 0;
}
