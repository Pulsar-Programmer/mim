import { useEffect, useMemo, useState } from "react";
import { api, OptionsSource, plural } from "./api";
import { canon, compare, hasOwn, isJson, Item, itemsOf, jparse, leafText, mergeText, NBT, sameValue } from "./compare";
import { Modal } from "./Modal";
import { labelOf, show } from "./OptionsView";
import { stdScope } from "./Places";

/** One real file, and every place that uses it through a link. */
interface Side {
  keys: string[];
  label: string;
  users: string[];
  path: string;
  text: string;
}

/** Anything not known binary: mods use all sorts of config extensions (the backend checks the bytes). */
export const TEXT = /^(?!.*\.(jar|zip|gz|png|jpe?g|gif|webp|ogg|mp3|wav|mca|mcr|class|exe|dll|so|dylib|ttf|otf|db|sqlite|lock)$)/i;
export const letter = (k: number) => String.fromCharCode(65 + (k % 26));

const ENTRY_KEY = "/standard-entry";
const keyOf = (s: OptionsSource) => {
  switch (s.kind) {
    case "base": return "";
    case "standard": return stdScope(s.label);
    case "entry": return ENTRY_KEY;
    default: return s.label;
  }
};
/** The place key for a standard, as `into` / `from` expect. */
export const stdKey = (s: { name: string; builtin: boolean }) => (s.builtin ? "" : stdScope(s.name));
export const canDiff = (name: string) => TEXT.test(name);

/** Every copy of the file, and the ones that couldn't be read ("label: why"). */
async function loadSides(dest: string, standardEntry?: string): Promise<{ sides: Side[]; failed: string[] }> {
  const failed: string[] = [];
  const byFile = new Map<string, OptionsSource[]>();
  for (const s of await api.diffSources(dest, standardEntry))
    if (s.exists) byFile.set(s.target, [...(byFile.get(s.target) ?? []), s]);
  const sides = await Promise.all(
    [...byFile.values()].map(async (group) => {
      // a standard names a shared file better than an installation linked to it
      const owner = group.find((s) => s.kind !== "installation") ?? group[0];
      try {
        return {
          keys: group.map(keyOf),
          label: owner.kind === "base" ? "Shared" : owner.label,
          users: group.filter((s) => s !== owner && s.kind === "installation").map((s) => s.label),
          path: owner.path,
          text: await api.readConfig(owner.path),
        };
      } catch (e) {
        failed.push(`${owner.kind === "base" ? "Shared" : owner.label}: ${String(e).replace(/^Error: /, "")}`);
        return null; // too big or not text: nothing to compare
      }
    })
  );
  return { sides: sides.filter((s): s is Side => !!s), failed };
}

/** A resolved file waiting for the caller's own confirm step. Nothing is on disk yet. */
export interface ResolveDraft {
  path: string;
  otherPath: string;
  choice: Record<string, Choice>;
  whole: boolean;
  text: string;
  changes: number;
  /** which version of each list item (`key#n`) is kept; null: left out */
  items?: Record<string, Choice>;
  /** both files as they were read: a draft for files changed since is stale */
  seen: [string, string];
  /** NBT only: flattened paths to copy from otherPath / remove, and lists as
   * [side, index] items; the backend merges the real tags */
  take?: string[];
  skip?: string[];
  lists?: [string, [0 | 1, number][]][];
}

const asList = (v?: string) => {
  try {
    const x = v === undefined ? null : jparse(v);
    return Array.isArray(x) ? (x as unknown[]) : null;
  } catch {
    return null;
  }
};

/** A short name for a list item: its slot and name/ip/id if it has them. */
function itemLabel(v: unknown) {
  if (v && typeof v === "object" && !Array.isArray(v)) {
    const o = v as Record<string, unknown>;
    const name = ["name", "Name", "ip", "id", "title"].map((k) => o[k]).find((x) => typeof x === "string");
    const slot = "Slot" in o ? `slot ${leafText(o.Slot).replace(/b$/, "")}: ` : "";
    if (name) return slot + leafText(name);
  }
  return leafText(v);
}

/** Rows drawn per list before "show all": long lists stay quick. */
const ITEM_ROWS = 200;

/** Which file's value a setting takes; null: not set, so it's removed. */
type Choice = 0 | 1 | null;

/**
 * A file's differences in one list: click the value to keep on each row.
 * Never writes: it hands back a draft for the caller's last step to save.
 */
export function ResolveDialog({
  dest,
  into,
  from,
  standardEntry,
  onClose,
  draft,
  onStage,
}: {
  dest: string;
  /** place keys: "" for Shared, a standard's scope, or an installation's name */
  into?: string;
  from?: string;
  standardEntry?: string;
  onClose: () => void;
  /** the earlier draft to reopen */
  draft?: ResolveDraft;
  /** keeps the result as a draft; null clears it */
  onStage: (d: ResolveDraft | null) => void;
}) {
  const [sides, setSides] = useState<Side[] | null>(null);
  const [pair, setPair] = useState<[number, number]>([0, 1]);
  const [choice, setChoice] = useState<Record<string, Choice>>(draft?.choice ?? {});
  const [whole, setWhole] = useState(draft?.whole ?? false);
  const [itemChoice, setItemChoice] = useState<Record<string, Choice>>(draft?.items ?? {});
  const [showAll, setShowAll] = useState(false);
  const [error, setError] = useState("");
  const [failed, setFailed] = useState<string[]>([]);
  const [stale, setStale] = useState(false);
  const [longLists, setLongLists] = useState<Set<string>>(new Set());

  useEffect(() => {
    loadSides(dest, standardEntry)
      .then(({ sides: list, failed }) => {
        setFailed(failed);
        const target = standardEntry ? ENTRY_KEY : into;
        const found = list.findIndex((s) => target !== undefined && s.keys.includes(target));
        // a draft must never land in a different file than the one it's for
        if (found < 0) return setSides([]);
        const a = Math.max(0, found);
        const named = list.findIndex(
          (s, i) => i !== a && (draft ? s.path === draft.otherPath : from !== undefined && s.keys.includes(from))
        );
        const differing = list.findIndex((s, i) => i !== a && s.text !== list[a]?.text);
        const b = named >= 0 ? named : differing >= 0 ? differing : a === 0 ? 1 : 0;
        // a draft's picks only mean something for the files it was made from
        if (draft?.seen && (list[a]?.text !== draft.seen[0] || list[b]?.text !== draft.seen[1])) {
          setStale(true);
          setChoice({});
          setItemChoice({});
          setWhole(false);
        }
        setSides(list);
        setPair([a, b]);
      })
      .catch((e) => setError(String(e)));
    // only on open
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const a = sides?.[pair[0]];
  const b = sides?.[pair[1]];
  const nbt = NBT.test(dest);
  const cmp = useMemo(() => {
    if (!a || !b) return null;
    const c = compare([a.text, b.text], dest);
    // NBT shows as JSON; picks are applied to the real tags on save, so it can be mixed here
    return nbt && c.kind !== "unknown" && isJson(a.text, dest) && isJson(b.text, dest)
      ? { ...c, mergeable: true } : c;
  }, [a, b, dest, nbt]);
  const keys = cmp?.keys ?? [];
  const isOptions = dest === "options.txt";
  const allKeys = useMemo(
    () =>
      cmp
        ? [...new Set(cmp.maps.flatMap((m) => [...m.keys()]))].filter((k) => !(isOptions && k === "version"))
        : [],
    [cmp, isOptions]
  );
  // differing lists open up item by item, where a list can be written back (json, NBT)
  const lists = useMemo(() => {
    const out = new Map<string, Item[]>();
    if (!cmp?.mergeable || !a || !(nbt || isJson(a.text, dest))) return out;
    for (const k of cmp.keys) {
      const [x, y] = [asList(cmp.maps[0].get(k)), asList(cmp.maps[1].get(k))];
      const items = x && y ? itemsOf(k, x, y, dest) : null;
      if (items) out.set(k, items);
    }
    return out;
  }, [cmp, a, nbt, dest]);
  /** an item's kept version: the saved file's if it has one, else the other's */
  const pickOf = (it: Item): Choice => {
    const c = it.id in itemChoice ? itemChoice[it.id] : it.a ? 0 : 1;
    return c === null ? null : (c === 0 ? it.a : it.b) ? c : it.a ? 0 : 1;
  };
  const sameItem = (it: Item) => !!it.a && !!it.b && canon(it.a.value) === canon(it.b.value);
  const itemChanged = (it: Item) => {
    const c = pickOf(it);
    return it.a ? c === null || (c === 1 && !sameItem(it)) : c !== null;
  };
  const kept = (k: string) =>
    lists.get(k)!.flatMap((it) => {
      const c = pickOf(it);
      const v = c === 0 ? it.a : c === 1 ? it.b : undefined;
      return v ? [{ side: c as 0 | 1, ...v }] : [];
    });
  const listChanges = [...lists.values()].reduce((n, items) => n + items.filter(itemChanged).length, 0);
  const rows = showAll ? allKeys : keys;
  // what's already in the saved file stays; settings only the other has come along
  const chosen = (k: string): Choice => {
    const c = hasOwn(choice, k) ? choice[k] : cmp!.maps[0].has(k) ? 0 : 1;
    return c !== null && cmp!.maps[c].has(k) ? c : null;
  };
  const changed = (k: string) => {
    const c = chosen(k);
    const mine = cmp!.maps[0].get(k);
    return c === null ? mine !== undefined : c === 1 && !sameValue(mine, cmp!.maps[1].get(k));
  };
  const changes = cmp?.mergeable ? allKeys.filter((k) => !lists.has(k) && changed(k)).length + listChanges : whole ? 1 : 0;
  const value = (k: string, v?: string) => (isOptions ? show(k, v) : (v ?? "not set"));

  function choosePair(next: [number, number]) {
    setPair(next);
    setChoice({});
    setItemChoice({});
    setStale(false);
    setWhole(false);
    setError("");
  }

  function save() {
    if (!a || !b || !cmp) return;
    if (!changes) {
      if (draft) {
        onStage(null);
        onClose();
      }
      return;
    }
    setError("");
    try {
      const plain = allKeys.filter((k) => !lists.has(k));
      const picks = Object.fromEntries(plain.filter((k) => changed(k) && chosen(k) === 1).map((k) => [k, 1]));
      const skip = new Set(plain.filter((k) => chosen(k) === null));
      const listed = new Map([...lists.keys()].map((k) => [k, kept(k).map((it) => it.value)]));
      const text = whole ? b.text : mergeText([a.text, b.text], cmp, dest, 0, picks, skip, listed);
      if (text == null) throw new Error("This file can't be merged");
      const tags =
        nbt && !whole
          ? {
              take: Object.keys(picks),
              skip: [...skip],
              lists: [...lists.keys()].map((k) => [k, kept(k).map((it) => [it.side, it.at])] as [string, [0 | 1, number][]]),
            }
          : {};
      const seen: [string, string] = [a.text, b.text];
      onStage({ path: a.path, otherPath: b.path, choice, whole, text, changes, items: itemChoice, seen, ...tags });
      onClose();
    } catch (e) {
      setError(String(e));
    }
  }

  const column = (at: 0 | 1) => (
    <div className="rs-col">
      <select
        aria-label={at === 0 ? "File to save to" : "File to compare with"}
        value={pair[at]}
        disabled={at === 0}
        onChange={(e) => choosePair(at === 0 ? [+e.target.value, pair[1]] : [pair[0], +e.target.value])}
      >
        {sides!.map((s, i) => (
          <option key={s.path} value={i} disabled={i === pair[at === 0 ? 1 : 0]}>
            {s.label}
            {s.users.length ? ` (+${s.users.length} linked)` : ""}
          </option>
        ))}
      </select>
      {cmp?.mergeable && (rows.length > 1 || lists.size > 0) && (
        <button
          className="linklike"
          onClick={() => {
            setChoice({ ...choice, ...Object.fromEntries(rows.map((k) => [k, at])) });
            const items = [...lists.values()].flat();
            setItemChoice({ ...itemChoice, ...Object.fromEntries(items.map((it) => [it.id, (at ? it.b : it.a) ? at : null])) });
          }}
        >
          use all
        </button>
      )}
    </div>
  );

  return (
    <Modal
      className="share-dialog rs-dialog"
      label={`Resolve ${dest}`}
      onClose={onClose}
      onKeyDown={(e) => {
        if (e.key !== "Enter" || !(e.metaKey || e.ctrlKey)) return;
        e.stopPropagation(); // the screen behind has its own Cmd+Enter
        save();
      }}
    >
      <div className="share-body">
        <header className="rs-head">
          <h2>{dest}</h2>
          {cmp && (
            <span className="rs-head-side">
              {cmp.kind !== "same" && cmp.kind !== "unknown" && (
                <span className="le-count">{plural(keys.length, "difference")}</span>
              )}
              <button className="btn small" aria-pressed={showAll} onClick={() => setShowAll(!showAll)}>
                {showAll ? "Only differences" : cmp.kind === "unknown" ? "Show full files" : `Show all ${allKeys.length}`}
              </button>
            </span>
          )}
        </header>

        {!sides ? (
          error ? <p className="sf-error" role="alert">{error}</p> : <div className="le-row skeleton" />
        ) : sides.length < 2 || !a || !b || !cmp ? (
          <p className="le-empty">
            {failed.length
              ? `Only one copy could be read, so there's nothing to compare.`
              : "Only one copy of this file exists, so there's nothing to compare."}
          </p>
        ) : (
          <>
            <div className="rs-grid rs-columns">
              <span className="rs-saves">"Not saved yet"</span>
              {column(0)}
              {column(1)}
              <span />
            </div>
            <div className="rs-list">
              {cmp.kind === "same" && !showAll ? (
                <p className="le-empty">These two match.</p>
              ) : cmp.kind === "unknown" && showAll ? (
                <div className="rs-files">
                  <pre className="lw-pre">{a.text}</pre>
                  <pre className="lw-pre">{b.text}</pre>
                </div>
              ) : cmp.kind === "unknown" ? (
                <div className="rs-lines">
                  <LineDiff versions={[{ hash: "a" }, { hash: "b" }]} keeper={0} texts={[a.text, b.text]} />
                </div>
              ) : (
                rows.map((k) => {
                  const items = lists.get(k);
                  if (items) {
                    const shown = longLists.has(k) ? items : items.slice(0, ITEM_ROWS);
                    return (
                      <div key={k} className="rs-list-group">
                        <div className="rs-grid rs-row">
                          <span className="rs-key" title={k}>{k}</span>
                          <span className="rs-value unset">{plural(items.filter((it) => it.a).length, "item")}</span>
                          <span className="rs-value unset">{plural(items.filter((it) => it.b).length, "item")}</span>
                          <span />
                        </div>
                        {shown.map((it) => {
                          const c = pickOf(it);
                          const same = sameItem(it);
                          const pick = (at: Choice) => setItemChoice({ ...itemChoice, [it.id]: at });
                          return (
                            <div key={it.id} className={`rs-grid rs-row rs-item ${same ? "same" : ""}`}>
                              <span className="rs-key" title={canon((it.a ?? it.b)!.value, 2)}>
                                {itemLabel((it.a ?? it.b)!.value)}
                              </span>
                              {([0, 1] as const).map((at) => {
                                const v = at ? it.b : it.a;
                                const label = !v ? "not in this file" : same ? "same" : it.a && it.b ? "this version" : "has it";
                                return (
                                  <button
                                    key={at}
                                    className={`rs-value ${v ? "" : "unset"}`}
                                    aria-pressed={v ? c !== null && (same || c === at) : c === null}
                                    aria-label={`${itemLabel((it.a ?? it.b)!.value)}: ${v ? `use ${at ? b.label : a.label}'s` : "leave out"}`}
                                    title={v ? canon(v.value, 2) : "Leave it out"}
                                    onClick={() => pick(v ? at : null)}
                                  >
                                    {label}
                                  </button>
                                );
                              })}
                              {it.a && it.b ? (
                                <button
                                  className="rs-value rs-unset unset"
                                  aria-pressed={c === null}
                                  aria-label={`${itemLabel(it.a.value)}: leave out`}
                                  title="Leave it out"
                                  onClick={() => pick(null)}
                                >
                                  Drop
                                </button>
                              ) : (
                                <span />
                              )}
                            </div>
                          );
                        })}
                        {shown.length < items.length && (
                          <button className="linklike rs-more" onClick={() => setLongLists(new Set([...longLists, k]))}>
                            Show all {items.length} items
                          </button>
                        )}
                      </div>
                    );
                  }
                  const c = chosen(k);
                  const both = cmp.maps[0].has(k) && cmp.maps[1].has(k);
                  return (
                  <div key={k} className={`rs-grid rs-row ${keys.includes(k) ? "" : "same"}`}>
                    <span className="rs-key" title={k}>
                      {isOptions ? labelOf(k) : k}
                    </span>
                    {([0, 1] as const).map((at) => {
                      const v = cmp.maps[at].get(k);
                      const on = v === undefined ? c === null : c !== null && sameValue(v, cmp.maps[c].get(k));
                      return (
                        <button
                          key={at}
                          className={`rs-value ${v === undefined ? "unset" : ""}`}
                          aria-pressed={cmp.mergeable ? on : undefined}
                          aria-label={`${k}: use ${at ? b.label : a.label}'s ${value(k, v)}`}
                          title={v}
                          disabled={!cmp.mergeable}
                          onClick={() => setChoice({ ...choice, [k]: at })}
                        >
                          {value(k, v)}
                        </button>
                      );
                    })}
                    {both && cmp.mergeable ? (
                      <button
                        className="rs-value rs-unset unset"
                        aria-pressed={c === null}
                        aria-label={`${k}: not set`}
                        title="Remove this setting"
                        onClick={() => setChoice({ ...choice, [k]: null })}
                      >
                        Not set
                      </button>
                    ) : (
                      <span />
                    )}
                  </div>
                  );
                })
              )}
            </div>
            {!cmp.mergeable && cmp.kind !== "same" && (
              <label className="rs-whole">
                <input type="checkbox" checked={whole} onChange={(e) => setWhole(e.target.checked)} />
                This format can't be mixed. Replace {a.label}'s file with {b.label}'s
              </label>
            )}
            {stale && (
              <p className="hint rs-note" role="status">
                These files changed since you resolved them, so your earlier picks were cleared.
              </p>
            )}
            {a.users.length > 0 && changes > 0 && (
              <p className="hint rs-note">Also changes it for {a.users.join(", ")}.</p>
            )}
            {error && <p className="sf-error" role="alert">{error}</p>}
          </>
        )}

        {failed.length > 0 && (
          <p className="hint rs-note">Couldn't read {failed.join(" · ")}</p>
        )}

        <footer className="share-foot le-foot">
          <button className="btn" onClick={onClose}>
            Close
          </button>
          {a && b && cmp && (cmp.kind !== "same" || showAll || !!draft) && (
            <button className="btn primary" onClick={save} disabled={!changes && !draft}>
              {changes ? `Use ${plural(changes, "change")}` : draft ? "Clear changes" : "No changes"}
            </button>
          )}
        </footer>
      </div>
    </Modal>
  );
}

/** For nested files (json…): each other version's lines against the kept one. */
export function LineDiff({ versions, keeper, texts }: { versions: { hash: string }[]; keeper: number; texts: string[] }) {
  const lines = (t: string) => t.split(/\r?\n/).map((x) => x.trimEnd()).filter((x) => x.trim());
  const base = new Set(lines(texts[keeper] ?? ""));
  return (
    <div className="lw-lines">
      {versions.map((v, k) => {
        if (k === keeper) return null;
        const mine = lines(texts[k] ?? "");
        const set = new Set(mine);
        const plus = mine.filter((x) => !base.has(x));
        const minus = [...base].filter((x) => !set.has(x));
        return plus.length + minus.length === 0 ? (
          <p key={v.hash} className="le-empty">{letter(k)}: same lines, different order.</p>
        ) : (
          <pre key={v.hash} className="lw-pre">
            {minus.slice(0, 80).map((x, n) => (
              <div key={`m${n}`} className="keep">{`${letter(keeper)}  ${x}`}</div>
            ))}
            {plus.slice(0, 80).map((x, n) => (
              <div key={`p${n}`} className="lose">{`${letter(k)}  ${x}`}</div>
            ))}
          </pre>
        );
      })}
    </div>
  );
}
