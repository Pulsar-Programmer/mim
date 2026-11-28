/** Compares config files by their settings, not their text: order, comments and
 * formatting don't count as differences. */

type Format = "flat" | "json" | "nested";
interface Parsed {
  map: Map<string, string>;
  format: Format;
  root?: Record<string, unknown>;
}

export interface Comparison {
  /** same: only order/format differ · additive: one has everything the others do ·
   * combine: no clashes, but each has settings the others lack · conflict: values clash ·
   * unknown: can't be read as settings */
  kind: "same" | "additive" | "combine" | "conflict" | "unknown";
  maps: Map<string, string>[];
  /** every setting that isn't identical everywhere */
  keys: string[];
  /** the settings with two different values */
  conflicts: string[];
  /** the version holding everything, for additive */
  superset: number;
  /** whether a combined file can be written */
  mergeable: boolean;
}

/** Binary NBT files, read as JSON. */
export const NBT = /\.(dat|dat_old|nbt)$/i;

const NUM = /^-?(0|[1-9]\d*)(\.\d+)?$/;
/** 1 and 1.0 are the same setting; anything else must match exactly. Never
 * through floats: 64-bit seeds differ past what a JS number holds. */
export const sameValue = (a?: string, b?: string) =>
  a === b ||
  (a !== undefined && b !== undefined && NUM.test(a) && NUM.test(b) && a.replace(/\.0+$/, "") === b.replace(/\.0+$/, ""));

class JsonNumber {
  constructor(readonly text: string) {}
}

const isObj = (v: unknown): v is Record<string, unknown> =>
  !!v && typeof v === "object" && !Array.isArray(v) && !(v instanceof JsonNumber);

export const hasOwn = (o: object, key: string) => Object.prototype.hasOwnProperty.call(o, key);

const MARK = "\u0001";
const BOM = /^\uFEFF/;
const JSON_TOKENS = /"(?:[^"\\]|\\.)*"|-?(?:0|[1-9]\d*)(?:\.\d+)?(?:[eE][+-]?\d+)?/g;
const JSON_STRINGS = /"(?:[^"\\]|\\.)*"/g;
const isKey = (token: string, at: number, text: string) => /^\s*:/.test(text.slice(at + token.length));

/** Keep numbers as typed tokens with their original spelling and full precision. */
export function jparse(text: string): unknown {
  return JSON.parse(
    text.replace(BOM, "").replace(JSON_TOKENS, (token, at, source) => {
      if (token[0] !== '"') return JSON.stringify(MARK + token);
      if (isKey(token, at, source)) return token;
      const value = JSON.parse(token) as string;
      return value.startsWith(MARK) ? JSON.stringify(MARK + value) : token;
    }),
    (_, value) => {
      if (typeof value !== "string" || !value.startsWith(MARK)) return value;
      return value.startsWith(MARK + MARK) ? value.slice(1) : new JsonNumber(value.slice(1));
    }
  );
}

function serialize(value: unknown, indent: string | number | undefined, sorted: boolean): string {
  return JSON.stringify(value, (_, v) => {
    if (v instanceof JsonNumber) return MARK + v.text;
    if (typeof v === "string" && v.startsWith(MARK)) return MARK + v;
    if (sorted && isObj(v)) return Object.fromEntries(Object.entries(v).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)));
    return v;
  }, indent).replace(JSON_STRINGS, (token, at, source) => {
    if (!token.startsWith('"\\u0001') || isKey(token, at, source)) return token;
    const value = (JSON.parse(token) as string).slice(1);
    return value.startsWith(MARK) ? JSON.stringify(value) : value;
  });
}

/** JSON text of a jparse value, numbers as they were. */
export const jstr = (v: unknown, indent?: string | number) => serialize(v, indent, false);
export const canon = (v: unknown, indent?: number) => serialize(v, indent, true);
export const leafText = (v: unknown) => typeof v === "string" ? v : canon(v);

/** Dots separate settings, with literal dots and backslashes escaped. */
const jsonPath = (at: string, key: string): string => {
  const segment = key ? key.replace(/[.\\]/g, (c) => "\\" + c) : "\\0";
  return at ? `${at}.${segment}` : segment;
};

/** One item of a list setting: its version in each file that has it. */
export interface Item {
  id: string;
  a?: { value: unknown; at: number };
  b?: { value: unknown; at: number };
}

/** Fields that name an item: the inventory slot, a server's address, an id. */
const ID_FIELDS = ["Slot", "ip", "UUID", "id", "Name", "name"];

/** The first field every item has, with no two items sharing a value. */
function idField(lists: unknown[][]) {
  return ID_FIELDS.find((f) =>
    lists.every((l) => {
      const vals = l.map((x) => (isObj(x) && f in x ? canon(x[f]) : undefined));
      return vals.every((v) => v !== undefined) && new Set(vals).size === vals.length;
    })
  );
}

/**
 * Two lists item by item: the first's in order, then what only the second has.
 * Items match whatever their position or field order (each at most once); an
 * item edited in one file still matches by its slot/ip/id. Null when the lists
 * can't be split up (position matters: coordinates, hotbar rows, unnamed NBT
 * items) or only their order differs.
 */
export function itemsOf(key: string, a: unknown[], b: unknown[], dest: string): Item[] | null {
  const nbt = NBT.test(dest);
  const all = [...a, ...b];
  const objects = all.every(isObj);
  if (/(^|\/)hotbar\.nbt$/i.test(dest) || !(objects || (!nbt && all.every((x) => typeof x === "string")))) return null;
  const field = objects ? idField([a, b]) : undefined;
  if (nbt && !field) return null;
  const out: Item[] = a.map((value, at) => ({ id: "", a: { value, at } }));
  const exact = new Map<string, number[]>();
  a.forEach((v, i) => exact.set(canon(v), [...(exact.get(canon(v)) ?? []), i]));
  const byId = new Map(field ? a.map((v, i) => [canon((v as Record<string, unknown>)[field]), i]) : []);
  const rest: [unknown, number][] = [];
  b.forEach((value, at) => {
    const i = exact.get(canon(value))?.find((j) => !out[j].b);
    if (i !== undefined) out[i].b = { value, at };
    else rest.push([value, at]);
  });
  for (const [value, at] of rest) {
    const i = field ? byId.get(canon((value as Record<string, unknown>)[field])) : undefined;
    if (i !== undefined && !out[i].b) out[i].b = { value, at };
    else out.push({ id: "", b: { value, at } });
  }
  if (out.every((it) => it.a && it.b && canon(it.a.value) === canon(it.b.value))) return null;
  return out.map((it, n) => ({ ...it, id: `${key}#${n}` }));
}

/** Null means invalid JSON. False means a valid non-object root. */
function parseJson(text: string): Parsed | null | false {
  try {
    const root = jparse(text);
    return isObj(root) ? { map: new Map(), format: "json", root } : false;
  } catch {
    return null;
  }
}

function jsonMaps(roots: Record<string, unknown>[]): Map<string, string>[] {
  const maps = roots.map(() => new Map<string, string>());
  function walk(objs: (Record<string, unknown> | undefined)[], at: string) {
    for (const key of new Set(objs.flatMap((o) => o ? Object.keys(o) : []))) {
      const path = jsonPath(at, key);
      const values = objs.map((o) => o && hasOwn(o, key) ? o[key] : undefined);
      const present = values.filter((v) => v !== undefined);
      if (present.every(isObj) && present.some((v) => Object.keys(v).length)) {
        walk(values as (Record<string, unknown> | undefined)[], path);
      } else {
        values.forEach((v, i) => {
          if (v !== undefined) maps[i].set(path, canon(v));
        });
      }
    }
  }
  walk(roots, "");
  return maps;
}

/** Drops a trailing comment, leaving anything inside quotes alone. */
function stripComment(line: string, mark: string) {
  let quote = "";
  for (let i = 0; i < line.length; i++) {
    const c = line[i];
    if (quote) {
      if (c === "\\") i++;
      else if (c === quote) quote = "";
    } else if (c === '"' || c === "'") quote = c;
    else if (line.startsWith(mark, i)) return line.slice(0, i);
  }
  return line;
}

const KEY = /^("[^"]*"|'[^']*'|[^=:]+?)\s*[:=]\s*(.*)$/;
const unquote = (s: string) => s.replace(/^(["'])(.*)\1$/, "$2");
const ignorable = (line: string, dest: string) =>
  !line || (/\.properties$/i.test(dest) ? /^[#!]/.test(line) : /^([#;!]|\/\/)/.test(line));

/** Pretty-printed json5, toml, .properties, options.txt… one setting per line. */
function parseLines(text: string, dest: string): Parsed | null {
  const mark = /\.(json5?|jsonc|hjson)$/i.test(dest) ? "//" : /\.toml$/i.test(dest) ? "#" : "";
  const map = new Map<string, string>();
  const stack: string[] = [];
  let section = "";
  let nested = false;
  let block = false;
  let list: { key: string; depth: number; parts: string[] } | null = null;
  const put = (k: string, v: string) => {
    const p = [section, ...stack, k].filter(Boolean).join(".");
    if (map.has(p)) return false;
    map.set(p, v);
    return true;
  };
  for (const raw of text.split(/\r?\n/)) {
    let l = raw.trim();
    if (block) {
      if (!l.includes("*/")) continue;
      l = l.slice(l.indexOf("*/") + 2).trim();
      block = false;
    }
    if (mark === "//" && l.startsWith("/*")) {
      if (!l.includes("*/")) block = true;
      continue;
    }
    if (mark) l = stripComment(l, mark).trim();
    if (ignorable(l, dest)) continue;
    if (mark === "//") l = l.replace(/,$/, "").trim();
    if (list) {
      if (/^[\]}]/.test(l)) list.depth--;
      if (/[[{]$/.test(l)) list.depth++;
      list.parts.push(l);
      if (list.depth === 0) {
        if (!put(list.key, list.parts.join(" "))) return null;
        list = null;
      }
      continue;
    }
    if (l === "{" && !stack.length && !map.size) {
      stack.push("");
      continue;
    }
    if (/^[}\]]$/.test(l)) {
      if (!stack.length) return null;
      stack.pop();
      continue;
    }
    if (!stack.length && /^\[\[?[^\]]+\]\]?$/.test(l)) {
      section = l.replace(/[[\]]/g, "").trim();
      nested = true;
      continue;
    }
    const m = KEY.exec(l);
    if (!m) return null;
    const rawKey = m[1].trim();
    if (/\.properties$/i.test(dest) && /[\\\s]/.test(rawKey)) return null;
    const key = mark ? unquote(rawKey) : rawKey;
    if (m[2] === "{") {
      stack.push(key);
      nested = true;
    } else if (m[2] === "[") {
      list = { key, depth: 1, parts: ["["] };
      nested = true;
    } else if (!put(key, m[2])) return null;
  }
  if (list || stack.length || !map.size) return null;
  return { map, format: nested || mark === "//" ? "nested" : "flat" };
}

const parse = (text: string, dest: string) => {
  if (/\.ya?ml$/i.test(dest)) return null;

  text = text.replace(BOM, "");
  const json = /\.json$/i.test(dest) || text.trimStart().startsWith("{") ? parseJson(text) : null;
  return json === false ? null : (json ?? parseLines(text, dest));
};
/** Whether a file is compared as JSON (so its lists can be written back item by item). */
export const isJson = (text: string, dest: string) => parse(text, dest)?.format === "json";

/** options.txt's data version isn't a preference: the highest always wins. */
const isVersionKey = (k: string, dest: string) => k === "version" && dest === "options.txt";

export function compare(texts: (string | null)[], dest: string): Comparison {
  const unknown: Comparison = { kind: "unknown", maps: [], keys: [], conflicts: [], superset: -1, mergeable: false };
  const parsed = texts.map((t) => (t == null ? null : parse(t, dest)));
  if (parsed.some((p) => !p)) return unknown;
  const ps = parsed as Parsed[];
  if (!ps.length || ps.some((p) => p.format !== ps[0].format)) return unknown;
  if (ps[0].format === "flat" && texts.some((text) => /(^|\n)[ \t]+[^ \t\r\n#;!]|\\\r?\n/.test(text!))) return unknown;
  const maps = ps[0].format === "json" ? jsonMaps(ps.map((p) => p.root!)) : ps.map((p) => p.map);
  const all = [...new Set(maps.flatMap((m) => [...m.keys()]))].filter((k) => !isVersionKey(k, dest));
  const distinct = (k: string) => {
    const vals: string[] = [];
    for (const m of maps) {
      const v = m.get(k);
      if (v !== undefined && !vals.some((x) => sameValue(x, v))) vals.push(v);
    }
    return vals.length;
  };
  const keys = all.filter((k) => distinct(k) > 1 || maps.some((m) => !m.has(k)));
  const conflicts = keys.filter((k) => distinct(k) > 1);
  const superset = conflicts.length ? -1 : maps.findIndex((m) => all.every((k) => m.has(k)));
  const format = ps[0].format;
  // binary NBT (.dat, .nbt) is shown as JSON but can only be replaced whole
  const mergeable = !NBT.test(dest) && (format === "json" || (format === "flat" && /\.(properties|txt)$/i.test(dest)));
  const kind = !keys.length ? "same" : conflicts.length ? "conflict" : superset >= 0 ? "additive" : "combine";
  return { kind, maps, keys, conflicts, superset, mergeable };
}

/** Which version supplies setting `k`: a pick, else `base`, else the first that has it. */
function chooser(maps: Map<string, string>[], base: number, picks: Record<string, number>, dest: string) {
  return (k: string) => {
    if (isVersionKey(k, dest)) {
      let best = base;
      maps.forEach((m, i) => {
        if (+(m.get(k) ?? -1) > +(maps[best].get(k) ?? -1)) best = i;
      });
      return best;
    }
    const p = hasOwn(picks, k) ? picks[k] : undefined;
    if (p !== undefined && maps[p]?.has(k)) return p;
    return maps[base].has(k) ? base : maps.findIndex((m) => m.has(k));
  };
}

/** One file with every version's settings except `skip`, in `base`'s layout. Null if it can't be written. */
export function mergeText(
  texts: string[],
  cmp: Comparison,
  dest: string,
  base: number,
  picks: Record<string, number> = {},
  skip: ReadonlySet<string> = new Set(),
  /** json only: lists to write as given */
  lists: ReadonlyMap<string, unknown[]> = new Map()
): string | null {
  if (!cmp.mergeable) return null;
  const choose = chooser(cmp.maps, base, picks, dest);
  // the saved file's BOM, line endings and final newline stay as they were
  const bom = BOM.test(texts[base]) ? "\uFEFF" : "";
  const eol = texts[base].includes("\r\n") ? "\r\n" : "\n";
  texts = texts.map((t) => t.replace(BOM, ""));
  if (parse(texts[base], dest)?.format === "json") {
    const roots = texts.map((t) => jparse(t) as Record<string, unknown>);
    const join = (objs: (Record<string, unknown> | undefined)[], at: string) => {
      const out: Record<string, unknown> = Object.create(null);
      const names = [...new Set([objs[base], ...objs].flatMap((o) => (o ? Object.keys(o) : [])))];
      for (const n of names) {
        const p = jsonPath(at, n);
        const vals = objs.map((o) => o && hasOwn(o, n) ? o[n] : undefined);
        const present = vals.filter((v) => v !== undefined);
        // {} on one side and settings on the other: still one object, merged inside
        if (present.every(isObj) && present.some((v) => Object.keys(v).length)) {
          const inner = join(vals.map((v) => v as Record<string, unknown> | undefined), p);
          // empty only if all of it was skipped; an object the saved file had stays
          if (Object.keys(inner).length || (vals[base] !== undefined && !skip.has(p))) out[n] = inner;
        } else if (lists.has(p)) {
          out[n] = lists.get(p);
        } else if (!skip.has(p)) {
          const c = choose(p);
          out[n] = c >= 0 && vals[c] !== undefined ? vals[c] : vals[base] !== undefined ? vals[base] : present[0];
        }
      }
      return out;
    };
    const indent = /^([ \t]+)\S/m.exec(texts[base])?.[1] ?? "  ";
    return bom + (jstr(join(roots, ""), indent) + "\n").replace(/\n/g, eol);
  }
  // flat: keep base's lines, swap the picked ones, add what it lacks
  const rawOf = (t: string) => {
    const m = new Map<string, string>();
    for (const line of t.split(/\r?\n/)) {
      const l = line.trim();
      if (ignorable(l, dest)) continue;
      const x = KEY.exec(l);
      if (x) m.set(x[1].trim(), line);
    }
    return m;
  };
  const raws = texts.map(rawOf);
  const seen = new Set<string>();
  const out = texts[base].split(/\r?\n/).flatMap((line) => {
    const l = line.trim();
    const x = ignorable(l, dest) ? null : KEY.exec(l);
    if (!x) return [line];
    const k = x[1].trim();
    seen.add(k);
    return skip.has(k) ? [] : [raws[choose(k)]?.get(k) ?? line];
  });
  while (out.length && !out[out.length - 1].trim()) out.pop();
  for (const k of new Set(cmp.maps.flatMap((m) => [...m.keys()])))
    if (!seen.has(k) && !skip.has(k)) out.push(raws[choose(k)].get(k)!);
  return bom + out.join(eol) + eol;
}
