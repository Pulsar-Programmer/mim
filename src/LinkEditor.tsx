import { ReactElement, useEffect, useMemo, useState } from "react";
import { api, entriesFor, Installation, LinkState, plural, Standard, StandardEntry } from "./api";
import { Modal } from "./Modal";
import { Avatar, StandardAvatar } from "./Places";
import { canDiff, ResolveDialog, ResolveDraft, stdKey } from "./Resolve";

export const DIR = (
  <svg viewBox="0 0 16 16" width="13" height="13" aria-hidden>
    <path
      d="M1.5 4.5a1 1 0 0 1 1-1h3.6l1.4 1.5h6a1 1 0 0 1 1 1v6.5a1 1 0 0 1-1 1h-11a1 1 0 0 1-1-1z"
      fill="currentColor"
    />
  </svg>
);
export const CARET = (
  <svg viewBox="0 0 10 10" width="10" height="10" aria-hidden><path d="M3.5 1.5 7 5 3.5 8.5" fill="none" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" strokeLinejoin="round" /></svg>
);
export const FILE = (
  <svg viewBox="0 0 16 16" width="13" height="13" aria-hidden>
    <path d="M4 1.5h5l3.5 3.5v8.5a1 1 0 0 1-1 1h-7.5a1 1 0 0 1-1-1v-11a1 1 0 0 1 1-1z" fill="currentColor" />
  </svg>
);

/** Items listed by path ("config/fabric/x.toml") fold into folders. */
export interface TreeNode {
  name: string;
  path: string;
  entry?: StandardEntry;
  kids: TreeNode[];
}

export function buildTree(entries: StandardEntry[]): TreeNode[] {
  const root: TreeNode = { name: "", path: "", kids: [] };
  for (const e of entries) {
    const parts = e.name.split("/");
    let at = root;
    parts.slice(0, -1).forEach((p, i) => {
      const path = parts.slice(0, i + 1).join("/");
      let f = at.kids.find((k) => !k.entry && k.path === path);
      if (!f) at.kids.push((f = { name: p, path, kids: [] }));
      at = f;
    });
    at.kids.push({ name: parts[parts.length - 1], path: e.rel_path, entry: e, kids: [] });
  }
  return root.kids;
}

export const leaves = (n: TreeNode): string[] => (n.entry ? [n.entry.rel_path] : n.kids.flatMap(leaves));
/** `r` is somewhere inside `a` */
const under = (r: string, a: string) => r.startsWith(`${a}/`);

/**
 * Pick what of a standard is linked into one installation. Each item links as
 * itself, folders too; open a folder to link only some of what's in it.
 * Nothing changes until Confirm; anything that deletes or unlinks is spelled out first.
 */
export function LinkEditor({
  std,
  inst,
  notify,
  onClose,
  onDone,
}: {
  std: Standard;
  inst: Installation;
  notify: (m: string) => void;
  onClose: () => void;
  onDone: () => void;
}) {
  const entries = useMemo(() => entriesFor(std, inst.game_version), [std, inst]);
  const rels = entries.map((e) => e.rel_path);
  const tree = useMemo(() => buildTree(entries), [entries]);
  // what's inside each opened folder entry, loaded when first opened
  const [kids, setKids] = useState<Record<string, StandardEntry[]>>({});
  const [opened, setOpened] = useState<Set<string>>(new Set());
  const [states, setStates] = useState<Record<string, LinkState> | null>(null);
  // linked when the editor opened, including single items inside folders
  const [linkedNow, setLinkedNow] = useState<Set<string>>(new Set());
  // names of those inside items, for the ones whose folder isn't opened
  const [partNames, setPartNames] = useState<Record<string, string>>({});
  const [want, setWant] = useState<Set<string>>(new Set());
  // what a ticked row does; unset means link for folders, copy for files
  const [modes, setModes] = useState<Record<string, "link" | "copy">>({});
  const [closed, setClosed] = useState<Set<string>>(new Set());
  const [review, setReview] = useState(false);
  const [keep, setKeep] = useState(true);
  const [busy, setBusy] = useState(false);
  const [diffing, setDiffing] = useState<string | null>(null);
  // resolved files by rel_path: written only by Apply, dropped when unticked or on leaving
  const [drafts, setDrafts] = useState<Record<string, ResolveDraft>>({});

  const entryOf = useMemo(
    () => new Map([...entries, ...Object.values(kids).flat()].map((e) => [e.rel_path, e])),
    [entries, kids]
  );
  const nameOf = (r: string) => entryOf.get(r)?.name ?? partNames[r] ?? r;
  const isDir = (r: string) => entryOf.get(r)?.is_dir ?? false;
  const st = (r: string) => states?.[r]?.state;
  // inside a ticked folder: that folder's link carries it
  const covered = (r: string) => [...want].some((a) => under(r, a));

  useEffect(() => {
    let current = true;
    api
      .linkStates(std.name, inst.name, rels)
      .then((list) => {
        if (!current) return;
        setStates(Object.fromEntries(rels.map((r, k) => [r, list[k]])));
        const linked = new Set<string>();
        const names: Record<string, string> = {};
        entries.forEach((e, k) => {
          if (list[k].state === "linked") linked.add(e.rel_path);
          for (const p of list[k].parts) {
            linked.add(`${e.rel_path}/${p}`);
            names[`${e.rel_path}/${p}`] = `${e.name}/${p}`;
          }
        });
        setLinkedNow(linked);
        setPartNames(names);
        // first link: everything ticked, except what would cost the installation its own copy
        setWant(new Set(linked.size ? linked : rels.filter((_, k) => list[k].state !== "own")));
      })
      .catch((e) => {
        if (!current) return;
        notify(String(e));
        onClose();
      });
    return () => { current = false; };
    // only on open
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  async function openFolder(r: string) {
    const next = new Set(opened);
    next.has(r) ? next.delete(r) : next.add(r);
    setOpened(next);
    if (kids[r]) return;
    const e = entryOf.get(r)!;
    try {
      const list = await api.entryChildren(std.name, r);
      const ks = list.map(([n, dir]) => ({ ...e, name: `${e.name}/${n}`, rel_path: `${r}/${n}`, is_dir: dir }));
      const ss = await api.linkStates(std.name, inst.name, ks.map((k) => k.rel_path));
      setStates((s) => ({ ...s, ...Object.fromEntries(ks.map((k, i) => [k.rel_path, ss[i]])) }));
      setKids((m) => ({ ...m, [r]: ks }));
    } catch (err) {
      notify(String(err));
    }
  }

  // an old version-folder entry isn't the file at the standard's top level
  const diffable = (r: string) => !isDir(r) && canDiff(nameOf(r)) && entryOf.get(r)?.scope === "global";
  const canResolve = (r: string) => want.has(r) && !covered(r) && (st(r) === "own" || st(r) === "other") && diffable(r);
  const draftList = Object.entries(drafts);

  useEffect(() => {
    setDrafts((d) => {
      const kept = Object.entries(d).filter(([r]) => canResolve(r));
      return kept.length === Object.keys(d).length ? d : Object.fromEntries(kept);
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [want, states]);
  const modeOf = (r: string) => modes[r] ?? (linkedNow.has(r) || isDir(r) ? "link" : "copy");
  const picked = [...want].filter((r) => !covered(r));
  const toLink = picked.filter((r) => modeOf(r) === "link" && !linkedNow.has(r));
  const toCopy = picked.filter((r) => modeOf(r) === "copy");
  const toUnlink = [...linkedNow].filter((r) => !want.has(r) && !covered(r));
  // Shared folders the installation has its own of get merged in; the rest are replaced
  const merge = std.builtin
    ? toLink.filter(
        (r) => (st(r) === "own" || st(r) === "partial") && isDir(r) && !nameOf(r).includes("/") && nameOf(r) !== "config"
      )
    : [];
  const trash = [...toLink, ...toCopy].filter((r) => (st(r) === "own" || st(r) === "partial") && !merge.includes(r));
  const swap = [...toLink, ...toCopy].filter((r) => st(r) === "other");
  const changed = toLink.length + toCopy.length + toUnlink.length > 0;
  const risky = trash.length > 0 || (toUnlink.length > 0 && !keep);

  function flip(rs: string[], on: boolean) {
    const next = new Set(want);
    for (const r of rs) on ? next.add(r) : next.delete(r);
    setWant(next);
  }

  const label = (r: string) => nameOf(r) + (isDir(r) ? "/" : "");
  const list = (rs: string[]) => (
    <span className="le-list">
      {rs.map((r) => (
        <code key={r}>{label(r)}</code>
      ))}
    </span>
  );

  function confirm() {
    if (!changed || busy) return;
    if (trash.length || toUnlink.length || draftList.length) setReview(true);
    else apply();
  }

  async function apply() {
    if (busy) return;
    setBusy(true);
    let mutated = false;
    try {
      // first, so links and copies below carry the resolved version
      if (draftList.length) {
        await api.writeMerged(...draftList.map(([, d]) => d));
        setDrafts({});
        mutated = true;
      }
      let renamed: string[] = [];
      if (merge.length) {
        renamed = await api.mergeShared(inst.name, merge.map(nameOf));
        mutated = true;
      }
      // before linking, so a folder link can give way to links inside it
      if (toUnlink.length) {
        await api.unlinkStandard(std.name, inst.name, keep, toUnlink);
        mutated = true;
      }
      const directLinks = toLink.filter((r) => !merge.includes(r));
      if (directLinks.length) {
        await api.linkStandard(std.name, inst.name, directLinks, true);
        mutated = true;
      }
      if (toCopy.length) {
        await api.copyStandard(std.name, inst.name, toCopy);
        mutated = true;
      }
      notify(
        [
          draftList.length && `Resolved ${plural(draftList.length, "file")}`,
          toLink.length && `Linked ${plural(toLink.length, "item")} from "${std.name}" into ${inst.name}`,
          toCopy.length && `copied ${plural(toCopy.length, "item")}`,
          toUnlink.length && `unlinked ${toUnlink.length}${keep ? ", kept copies" : ""}`,
          trash.length > 0 && `${trash.length} moved to Trash`,
          merge.length && `${inst.name}'s own merged into Shared`,
          renamed.length && `kept both of ${renamed.join(", ")}`,
        ]
          .filter(Boolean)
          .join(" · ")
          .replace(/^u/, "U")
      );
      onDone();
      onClose();
    } catch (e) {
      notify(String(e));
      if (mutated) {
        onDone();
        onClose();
      } else {
        setBusy(false);
      }
    }
  }

  // what a row will be after Confirm, in a word or two
  function pill(r: string): [string, string] {
    const s = states?.[r];
    const on = want.has(r);
    if (!s) return ["idle", "…"];
    if (covered(r)) return s.state === "linked" ? ["linked", "Via folder"] : ["add", "Via folder"];
    if (s.state === "linked" || linkedNow.has(r)) {
      if (!on) return ["drop", "Will unlink"];
      if (modeOf(r) === "copy") return ["add", "Becomes its own copy"];
      return linkedNow.has(r) ? ["linked", "Linked"] : ["add", "Will link"];
    }
    if (on) {
      const verb = modeOf(r) === "link" ? "link" : "copy";
      return s.state === "own" || s.state === "partial"
        ? merge.includes(r)
          ? ["add", "Merges its own in"]
          : ["trash", "Replaces its own"]
        : s.state === "other"
          ? ["add", s.from ? `Will ${verb} · was ${s.from}` : `Will ${verb} · replaces a link`]
          : ["add", `Will ${verb}`];
    }
    if (s.state === "partial" || [...want].some((x) => under(x, r))) return ["linked", "Partly linked"];
    return s.state === "own"
      ? ["idle", "Its own copy"]
      : s.state === "other"
        ? ["idle", s.from ? `From ${s.from}` : "Linked elsewhere"]
        : ["idle", "Not linked"];
  }

  const row = (n: TreeNode, depth: number): ReactElement => {
    const pad = { paddingLeft: 12 + depth * 20 };
    if (!n.entry) {
      // a folder only holding listed items (Shared's "config/x.json"); it isn't an item itself
      const ls = leaves(n);
      const k = ls.filter((r) => want.has(r)).length;
      const open = !closed.has(n.path);
      return (
        <div key={n.path} className="le-group">
          <div className="le-row folder" style={pad}>
            <button
              className={`le-caret ${open ? "open" : ""}`}
              aria-label={open ? "Collapse" : "Expand"}
              onClick={() => {
                const next = new Set(closed);
                open ? next.add(n.path) : next.delete(n.path);
                setClosed(next);
              }}
            >
              {CARET}
            </button>
            <label className="le-main">
              <input
                type="checkbox"
                checked={k === ls.length}
                ref={(el) => {
                  if (el) el.indeterminate = k > 0 && k < ls.length;
                }}
                onChange={() => flip(ls, k < ls.length)}
              />
              <span className="le-ico dir">{DIR}</span>
              <span className="le-name">{n.name}/</span>
            </label>
          </div>
          {open && n.kids.map((c) => row(c, depth + 1))}
        </div>
      );
    }
    const e = n.entry;
    const r = e.rel_path;
    const [kind, text] = pill(r);
    const isOpen = opened.has(r);
    const checked = want.has(r) || covered(r);
    return (
      <div key={r} className="le-group">
        <label className={`le-row ${kind}`} style={pad}>
          {e.is_dir ? (
            <button
              className={`le-caret ${isOpen ? "open" : ""}`}
              aria-label={isOpen ? `Close ${n.name}/` : `Open ${n.name}/ to pick what's in it`}
              title={isOpen ? undefined : "Open to link only some of what's in it"}
              onClick={(ev) => {
                ev.preventDefault();
                openFolder(r);
              }}
            >
              {CARET}
            </button>
          ) : (
            <span className="le-caret-gap" />
          )}
          <input
            type="checkbox"
            checked={checked}
            disabled={covered(r)}
            title={covered(r) ? "Its folder is linked. Untick the folder to pick inside it." : undefined}
            ref={(el) => {
              if (el) el.indeterminate = !checked && [...want].some((x) => under(x, r));
            }}
            onChange={() => flip([r], !want.has(r))}
          />
          <span className={`le-ico ${e.is_dir ? "dir" : ""}`}>{e.is_dir ? DIR : FILE}</span>
          <span className="le-name">
            {n.name}
            {e.is_dir ? "/" : ""}
          </span>
          {/* version-only items: see entriesFor */}
          {want.has(r) && !covered(r) && (
            <span className="le-mode" role="radiogroup" aria-label={`How ${n.name} is shared`}>
              {(["link", "copy"] as const).map((m) => (
                <button
                  key={m}
                  role="radio"
                  aria-checked={modeOf(r) === m}
                  className={modeOf(r) === m ? "on" : ""}
                  title={m === "link" ? "One shared item: changes show up everywhere" : "This installation gets its own copy"}
                  onClick={(ev) => {
                    ev.preventDefault();
                    setModes({ ...modes, [r]: m });
                  }}
                >
                  {m === "link" ? "Link" : "Copy"}
                </button>
              ))}
            </span>
          )}
          {canResolve(r) && (
            <button
              className={`btn small ${drafts[r] ? "primary" : ""}`}
              aria-label={`Resolve ${n.name}`}
              onClick={(ev) => {
                ev.preventDefault();
                setDiffing(r);
              }}
            >
              {drafts[r] ? `Resolved · ${drafts[r].changes}` : "Resolve"}
            </button>
          )}
          <span className={`le-pill ${kind}`}>{text}</span>
        </label>
        {isOpen &&
          (kids[r] ? (
            kids[r].length ? (
              kids[r].map((k) => row({ name: k.name.split("/").pop()!, path: k.rel_path, entry: k, kids: [] }, depth + 1))
            ) : (
              <p className="le-empty" style={{ paddingLeft: pad.paddingLeft + 20 }}>
                Empty
              </p>
            )
          ) : (
            <div className="le-row skeleton" />
          ))}
      </div>
    );
  };

  const others = std.entries.length - entries.length;
  const rootsLinked = rels.filter((r) => st(r) === "linked").length;
  const rootsPartly = rels.filter((r) => st(r) === "partial").length;

  return (
    <>
    <Modal
      className="share-dialog le-dialog"
      label={`Link ${std.name} to ${inst.name}`}
      locked={busy}
      onClose={onClose}
      onEscape={review ? () => setReview(false) : undefined} // Esc steps back first
      onKeyDown={(e) => {
        if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) review ? apply() : confirm();
      }}
    >
      <div className="share-body">
        <header className="share-head">
          <span className="le-pair">
            <StandardAvatar s={std} />
            <span className="le-arrow">→</span>
            <Avatar inst={inst} />
          </span>
          <div>
            <h2>{review ? "Review changes" : `Link ${std.name} → ${inst.name}`}</h2>
            <p className="hint">
              {review ? (
                `What happens to ${inst.name} when you apply. Esc to go back.`
              ) : (
                <>
                  <b>Link</b> shares one item, so changes show up everywhere. <b>Copy</b> gives{" "}
                  {inst.name} its own. Open a folder to pick only part of it.
                </>
              )}
            </p>
          </div>
        </header>

        {!review ? (
          <>
            <div className="share-label">
              <span>
                {states
                  ? `${rootsLinked} of ${rels.length} linked now${rootsPartly ? ` · ${rootsPartly} partly` : ""}`
                  : "Checking…"}
              </span>
              {rels.length > 1 && states && (
                <span className="le-quick">
                  <button className="linklike" onClick={() => setWant(new Set(rels))}>
                    all
                  </button>
                  <button className="linklike" onClick={() => setWant(new Set())}>
                    none
                  </button>
                  <button className="linklike" disabled={!changed} onClick={() => setWant(new Set(linkedNow))}>
                    reset
                  </button>
                </span>
              )}
            </div>
            <div className="share-files le-files">
              {rels.length === 0 ? (
                <p className="le-empty">
                  {std.name} has nothing yet —{" "}
                  <button className="linklike" onClick={() => api.revealPath(std.path, false).catch((e) => notify(String(e)))}>
                    open it
                  </button>{" "}
                  and drop files in.
                </p>
              ) : states ? (
                tree.map((n) => row(n, 0))
              ) : (
                rels.map((r) => <div key={r} className="le-row skeleton" />)
              )}
            </div>
            {others > 0 && (
              <p className="hint le-others">
                + {plural(others, "item")} only for other versions
              </p>
            )}
          </>
        ) : (
          <div className="le-review">
            {draftList.length > 0 && (
              <section className="le-sec add">
                <h3>Save {plural(draftList.length, "resolved file")} to {std.name}</h3>
                <span className="le-list">
                  {draftList.map(([r, d]) => (
                    <code key={r}>
                      {label(r)} · {d.whole ? "replaced" : plural(d.changes, "change")}
                    </code>
                  ))}
                </span>
                <p>Not saved yet. Untick a file or leave this menu to throw its changes away.</p>
              </section>
            )}
            {toLink.length > 0 && (
              <section className="le-sec add">
                <h3>Link {plural(toLink.length, "item")}</h3>
                {list(toLink)}
              </section>
            )}
            {toCopy.length > 0 && (
              <section className="le-sec add">
                <h3>Copy {plural(toCopy.length, "item")}</h3>
                {list(toCopy)}
                <p>{inst.name} gets its own, separate from {std.name}.</p>
              </section>
            )}
            {trash.length > 0 && (
              <section className="le-sec trash">
                <h3>Move {trash.length === 1 ? "1 item" : `${trash.length} items`} to the Trash</h3>
                {list(trash)}
                {trash.some(canResolve) && (
                  <span className="le-quick rs-import">
                    {trash.filter(canResolve).map((r) => (
                      <button key={r} className={`btn small ${drafts[r] ? "primary" : ""}`} onClick={() => setDiffing(r)}>
                        {drafts[r] ? "Resolved" : "Resolve"} {nameOf(r)}
                      </button>
                    ))}
                  </span>
                )}
                <p>
                  {inst.name} has its own {trash.length === 1 ? "copy" : "copies"}. To link{" "}
                  {std.name}'s, MIM moves {trash.length === 1 ? "it" : "them"} to the Trash — you
                  can put {trash.length === 1 ? "it" : "them"} back from there.
                </p>
              </section>
            )}
            {merge.length > 0 && (
              <section className="le-sec add">
                <h3>Merge {plural(merge.length, "folder")} into Shared</h3>
                {list(merge)}
                <p>
                  {inst.name}'s own move into the Shared {merge.length === 1 ? "one" : "ones"} and get
                  linked back. Where both have the same name, both are kept.
                </p>
              </section>
            )}
            {swap.length > 0 && (
              <section className="le-sec">
                <h3>Switch {plural(swap.length, "link")}</h3>
                {list(swap)}
                <p>Linked from somewhere else now; they'll come from {std.name}. Nothing is deleted.</p>
              </section>
            )}
            {toUnlink.length > 0 && (
              <section className={`le-sec drop ${keep ? "" : "trash"}`}>
                <h3>Unlink {plural(toUnlink.length, "item")}</h3>
                {list(toUnlink)}
                <div className="le-seg" role="radiogroup">
                  <button role="radio" aria-checked={keep} className={keep ? "on" : ""} onClick={() => setKeep(true)}>
                    Keep a copy in {inst.name}
                  </button>
                  <button role="radio" aria-checked={!keep} className={keep ? "" : "on"} onClick={() => setKeep(false)}>
                    Remove from {inst.name}
                  </button>
                </div>
                <p>Nothing in {std.name} is deleted either way.</p>
              </section>
            )}
          </div>
        )}

        <footer className="share-foot le-foot">
          {!review && changed && (
            <span className="le-sum">
              {toLink.length + toCopy.length > 0 && <b className="add">+{toLink.length + toCopy.length}</b>}
              {toUnlink.length > 0 && <b className="drop">−{toUnlink.length}</b>}
              {trash.length > 0 && <b className="trash">{trash.length} to Trash</b>}
            </span>
          )}
          {review ? (
            <>
              <button className="btn" onClick={() => setReview(false)} disabled={busy}>
                Back
              </button>
              <button className={`btn ${risky ? "danger solid" : "primary"}`} onClick={apply} disabled={busy}>
                {busy ? "Working…" : trash.length ? "Move to Trash & link" : "Apply"}
              </button>
            </>
          ) : (
            <>
              <button className="btn" onClick={onClose} disabled={busy}>
                Cancel
              </button>
              <button className="btn primary" onClick={confirm} disabled={!changed || busy}>
                {busy ? "Working…" : changed ? "Confirm" : "No changes"}
              </button>
            </>
          )}
        </footer>
      </div>
    </Modal>
    {/* beside the Modal: its Cmd+Enter must not reach this one's */}
    {diffing && (
      <ResolveDialog
        dest={nameOf(diffing)}
        into={stdKey(std)}
        from={inst.name}
        onClose={() => setDiffing(null)}
        draft={drafts[diffing]}
        onStage={(d) => {
          const { [diffing]: _, ...rest } = drafts;
          setDrafts(d ? { ...rest, [diffing]: d } : rest);
        }}
      />
    )}
    </>
  );
}
