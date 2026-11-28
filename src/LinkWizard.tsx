import { useEffect, useMemo, useRef, useState } from "react";
import { ask } from "@tauri-apps/plugin-dialog";
import { api, beginFileOperation, hasFileOperation, formatBytes, InstCopy, Installation, Linkable, plural, Standard, timeAgo } from "./api";
import { compare, Comparison, mergeText, sameValue } from "./compare";
import { useCached } from "./hooks";
import { CARET, DIR, FILE } from "./LinkEditor";
import { Avatar } from "./Places";
import { LineDiff, letter, TEXT } from "./Resolve";
import { brief } from "./settings";

const FOLDER_LABEL: Record<string, string> = {
  saves: "Saves",
  resourcepacks: "Resource packs",
  screenshots: "Screenshots",
};
const ago = (secs: number) => (secs > 0 && secs < 8e12 ? timeAgo(new Date(secs * 1000).toISOString()) : "—");
const isConfig = (l: Linkable) => l.dest.startsWith("config/");
const under = (dest: string, folder: string) => dest.startsWith(`${folder}/`);

/** The list as the real folders: config/ and its subfolders hold their files. */
interface TreeRow {
  name: string;
  path: string;
  kids: TreeRow[];
  l?: Linkable;
}

function linkTree(items: Linkable[]): TreeRow[] {
  const root: TreeRow = { name: "", path: "", kids: [] };
  for (const l of items) {
    const parts = l.dest.split("/");
    let at = root;
    parts.slice(0, -1).forEach((name, i) => {
      const path = parts.slice(0, i + 1).join("/");
      let dir = at.kids.find((k) => !k.l && k.path === path);
      if (!dir) at.kids.push((dir = { name, path, kids: [] }));
      at = dir;
    });
    at.kids.push({ name: parts[parts.length - 1], path: l.dest, kids: [], l });
  }
  const isFile = (n: TreeRow) => !!n.l && !n.l.is_dir;
  const sorted = (rows: TreeRow[]): TreeRow[] =>
    rows
      .map((n) => ({ ...n, kids: sorted(n.kids) }))
      .sort((a, b) => Number(isFile(a)) - Number(isFile(b)) || a.name.localeCompare(b.name, undefined, { sensitivity: "base" }));
  return sorted(root.kids);
}

const itemsIn = (n: TreeRow): Linkable[] => (n.l ? [n.l] : n.kids.flatMap(itemsIn));

/** One distinct content of a file, and everyone who has it. Newest first. */
interface Version {
  hash: string;
  copies: InstCopy[];
  modified: number;
  size: number;
}

function versionsOf(l: Linkable): Version[] {
  const by = new Map<string, Version>();
  for (const c of l.copies) {
    const v = by.get(c.hash) ?? { hash: c.hash, copies: [], modified: 0, size: c.size_bytes };
    v.copies.push(c);
    v.modified = Math.max(v.modified, c.modified);
    by.set(c.hash, v);
  }
  return [...by.values()].sort((a, b) => b.modified - a.modified);
}

/** The copy to read or copy from: one inside the Minecraft folder when there is one. */
const source = (v: Version) => v.copies.find((c) => c.link !== "elsewhere") ?? v.copies[0];

/** What's in the list next to a file that has several versions. */
function verdict(c: Comparison | undefined): [string, string] {
  if (!c) return ["", "…"];
  if (c.kind === "same") return ["synced", "same settings"];
  if (c.kind === "additive" || (c.kind === "combine" && c.mergeable)) return ["single", "auto-merge"];
  if (c.kind === "conflict" && c.mergeable) return ["differ", plural(c.conflicts.length, "clash", "clashes")];
  return ["differ", "pick one"];
}

/** Only these need a person: real clashes, or files that can't be combined. */
const needsYou = (c: Comparison | undefined) =>
  !!c && (c.kind === "unknown" || c.kind === "conflict" || (c.kind === "combine" && !c.mergeable));

/**
 * Link Existing: pick installations you already have, see how their
 * settings, configs and folders differ, choose which copy wins, link.
 */
export function LinkWizard({
  installations,
  notify,
  onDone,
  onStandards,
}: {
  installations: Installation[];
  notify: (m: string) => void;
  onDone: () => void;
  onStandards: () => void;
}) {
  const [standards = [], loadStandards] = useCached<Standard[]>("standards", api.listStandards, notify);
  const [step, setStep] = useState<"pick" | "compare" | "done">("pick");
  const [picked, setPicked] = useState<Set<string>>(new Set());
  const [query, setQuery] = useState("");
  const [only, setOnly] = useState<"all" | "unlinked">("all");

  const [scan, setScan] = useState<Linkable[] | null>(null);
  const scanId = useRef(0);
  const [on, setOn] = useState<Set<string>>(new Set());
  // each file's own choices; the buttons above the list just set these for every file
  const [from, setFrom] = useState<Record<string, string>>({}); // dest -> hash clashes come from (default: newest)
  const [unmerged, setUnmerged] = useState<Set<string>>(new Set()); // files kept whole instead of merged
  const [decided, setDecided] = useState(false); // a Prefer button settled every clash
  const [drops, setDrops] = useState<Record<string, string[]>>({}); // dest -> settings left out of the merge
  const [wholeDirs, setWholeDirs] = useState<Set<string>>(new Set()); // config folders that are one link
  const [toggledDirs, setToggledDirs] = useState<Set<string>>(new Set()); // top folders start open, others closed
  const [picks, setPicks] = useState<Record<string, Record<string, number>>>({}); // dest -> setting -> version
  const [how, setHow] = useState<Record<string, "link" | "clone">>({});
  const [focus, setFocus] = useState<string | null>(null);
  const [find, setFind] = useState("");
  const [attention, setAttention] = useState(false);
  const [texts, setTexts] = useState<Record<string, string | null>>({}); // hash -> text (null: unreadable)

  const [stdName, setStdName] = useState("");
  const nameInput = useRef<HTMLInputElement>(null);
  const [armed, setArmed] = useState(false);
  const [busy, setBusy] = useState<string | null>(null);
  const [result, setResult] = useState<string[]>([]);

  const linkedTo = (i: Installation) =>
    i.linked.length > 0 || standards.some((s) => !s.builtin && s.installations.includes(i.name));
  const shown = installations.filter(
    (i) =>
      (only === "all" || !linkedTo(i)) &&
      `${i.name} ${i.game_version ?? ""} ${i.loader ?? ""}`.toLowerCase().includes(query.toLowerCase())
  );
  const allShown = shown.length > 0 && shown.every((i) => picked.has(i.name));
  const pickedList = installations.filter((i) => picked.has(i.name));
  const instOf = (n: string) => installations.find((i) => i.name === n);
  const customStds = standards.filter((s) => !s.builtin);

  // ---- compare ----------------------------------------------------------

  const synced = (l: Linkable) =>
    l.copies.length === picked.size &&
    (l.is_dir
      ? l.copies.every((c) => c.link === "Shared")
      : new Set(l.copies.map((c) => c.link)).size === 1 && l.copies[0].link !== null && l.copies[0].link !== "elsewhere");

  const comparisons = useMemo(() => {
    const out = new Map<string, Comparison>();
    for (const l of scan ?? []) {
      if (l.is_dir) continue;
      const vs = versionsOf(l);
      if (vs.length < 2) continue;
      if (!TEXT.test(l.dest)) out.set(l.dest, compare(vs.map(() => null), l.dest));
      else if (vs.every((v) => v.hash in texts)) out.set(l.dest, compare(vs.map((v) => texts[v.hash]), l.dest));
    }
    return out;
  }, [scan, texts]);
  const reading = (scan ?? []).some((l) => !l.is_dir && versionsOf(l).length > 1 && !comparisons.has(l.dest));

  /** The version a file's clashes come from; versions are newest first. */
  const baseOf = (l: Linkable, vs = versionsOf(l)) => Math.max(0, vs.findIndex((v) => v.hash === from[l.dest]));
  const wantsMerge = (l: Linkable) => !unmerged.has(l.dest);

  /** The version a file comes from, unless it's being merged. */
  const keeper = (l: Linkable): Version => {
    const vs = versionsOf(l);
    const c = comparisons.get(l.dest);
    return wantsMerge(l) && c?.kind === "additive" ? vs[c.superset] : vs[baseOf(l, vs)];
  };

  /** Merging writes a new file; identical or one-has-it-all files never need to. */
  const merging = (l: Linkable) => {
    const c = comparisons.get(l.dest);
    if (!c?.mergeable || !wantsMerge(l)) return false;
    return c.kind === "combine" || c.kind === "conflict" || (c.kind === "additive" && !!drops[l.dest]?.length);
  };
  const mergedText = (l: Linkable) => {
    const vs = versionsOf(l);
    return mergeText(
      vs.map((v) => texts[v.hash] ?? ""),
      comparisons.get(l.dest)!,
      l.dest,
      baseOf(l, vs),
      picks[l.dest],
      new Set(drops[l.dest])
    );
  };
  // servers.dat is rewritten by the game, so it's safer as each installation's own
  const inWhole = (l: Linkable) => [...wholeDirs].some((f) => under(l.dest, f));
  const howOf = (l: Linkable) =>
    inWhole(l) ? "link" : (how[l.dest] ?? (l.dest === "servers.dat" ? "clone" : "link"));

  async function startCompare() {
    const id = ++scanId.current; // a later Compare wins over a slow earlier one
    setStep("compare");
    setScan(null);
    setFind("");
    setAttention(false);
    setToggledDirs(new Set());
    setArmed(false);
    setWholeDirs(new Set());
    // choices point at versions by position: a new scan's versions differ
    setFrom({});
    setUnmerged(new Set());
    setDecided(false);
    setDrops({});
    setPicks({});
    setHow({});
    try {
      const list = await api.scanLinkables([...picked]);
      if (id !== scanId.current) return;
      setScan(list);
      // tick what more than one has (folders anyone has), skip what's already in sync
      setOn(
        new Set(
          list
            .filter((l) => !synced(l) && l.copies.length > (l.is_dir ? 0 : 1))
            .map((l) => l.dest)
        )
      );
      setFocus(list.find((l) => !l.is_dir && versionsOf(l).length > 1)?.dest ?? list[0]?.dest ?? null);
      await readDiffering(list, id);
    } catch (e) {
      if (id !== scanId.current) return;
      notify(String(e));
      setStep("pick");
    }
  }

  /** Reads every differing file up front, so the list can say which need attention. */
  async function readDiffering(list: Linkable[], id: number) {
    const wanted = new Map<string, string>();
    for (const l of list) {
      const vs = l.is_dir || !TEXT.test(l.dest) ? [] : versionsOf(l);
      if (vs.length > 1) for (const v of vs) if (!(v.hash in texts)) wanted.set(v.hash, source(v).path);
    }
    const read = await Promise.all(
      [...wanted].map(([hash, path]) =>
        api.readConfig(path).then((t) => [hash, t] as const, () => [hash, null] as const)
      )
    );
    if (id === scanId.current) setTexts((m) => ({ ...m, ...Object.fromEntries(read) }));
  }

  // /** After a file was resolved on disk: fresh versions, every choice kept. */
  // async function rescan() {
  //   const id = ++scanId.current;
  //   try {
  //     const list = await api.scanLinkables([...picked]);
  //     if (id !== scanId.current) return;
  //     setScan(list);
  //     setArmed(false);
  //     await readDiffering(list, id);
  //   } catch (e) {
  //     if (id === scanId.current) notify(String(e));
  //   }
  // }

  const differs = (l: Linkable) => !l.is_dir && versionsOf(l).length > 1;
  const needing = (scan ?? []).filter((l) => {
    const c = comparisons.get(l.dest);
    const settled = decided || !!from[l.dest] || unmerged.has(l.dest) || (merging(l) && c!.conflicts.every((k) => picks[l.dest]?.[k] !== undefined));
    return on.has(l.dest) && needsYou(c) && !settled;
  });
  const visible = (scan ?? []).filter(
    (l) =>
      l.dest.toLowerCase().includes(find.toLowerCase()) &&
      (!attention || needsYou(comparisons.get(l.dest)))
  );
  const focused = scan?.find((l) => l.dest === focus) ?? null;

  // a file not read up front (it was linked since, say) is read when opened, for the comparison
  useEffect(() => {
    if (!focused || focused.is_dir || !TEXT.test(focused.dest)) return;
    for (const v of versionsOf(focused)) {
      if (v.hash in texts) continue;
      api
        .readConfig(source(v).path)
        .then((t) => setTexts((m) => ({ ...m, [v.hash]: t })))
        .catch(() => setTexts((m) => ({ ...m, [v.hash]: null })));
    }
    // texts is a cache; re-reading on its change would loop
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [focused]);

  /** Folder links holding any of these files go back to a link per file. */
  const dropWhole = (dests: string[]) =>
    setWholeDirs((s) => new Set([...s].filter((f) => !dests.some((d) => under(d, f)))));

  function setTicked(dests: string[], tick: boolean) {
    const next = new Set(on);
    for (const d of dests) tick ? next.add(d) : next.delete(d);
    setOn(next);
    setArmed(false);
    // one symlink can't leave a file out
    if (!tick) dropWhole(dests);
  }

  // ---- one-time actions: they set the rows below, and the rows stay editable

  function mergeAll(v: boolean) {
    const several = (scan ?? []).filter(differs).map((l) => l.dest);
    setUnmerged(new Set(v ? [] : several));
    setArmed(false);
    notify(v ? "Merging every file" : "Keeping every file whole");
  }

  function preferAll(inst: string | null) {
    const next = { ...from };
    for (const l of (scan ?? []).filter(differs)) {
      const vs = versionsOf(l);
      const v = inst ? vs.find((x) => x.copies.some((c) => c.installation === inst)) : vs[0];
      if (v) next[l.dest] = v.hash;
    }
    setFrom(next);
    setPicks({});
    setDecided(true);
    setArmed(false);
    notify(`Every clash now uses ${inst ?? "the newer value"}`);
  }

  function setHowFor(items: Linkable[], m: "link" | "clone") {
    if (m === "clone") dropWhole(items.map((l) => l.dest));
    setHow({ ...how, ...Object.fromEntries(items.map((l) => [l.dest, m])) });
    setArmed(false);
  }

  /** Link or copy a whole group: ticks it too, except what's already in sync. */
  function setGroup(items: Linkable[], m: "link" | "clone") {
    setTicked(items.filter((l) => !synced(l)).map((l) => l.dest), true);
    setHowFor(items, m);
  }

  /** One folder: a single symlink, a link per file, or everyone's own copy. */
  function setFolder(n: TreeRow, m: "whole" | "each" | "copy") {
    const items = itemsIn(scanTree(n.path) ?? n);
    const related = (f: string) => f === n.path || under(f, n.path) || under(n.path, f);
    setTicked(items.map((l) => l.dest), true);
    setHowFor(items, m === "copy" ? "clone" : "link");
    setWholeDirs((s) => {
      const next = new Set([...s].filter((f) => !related(f)));
      if (m === "whole") next.add(n.path);
      return next;
    });
  }

  /** A folder with everything in it, even what the search is hiding. */
  function scanTree(path: string) {
    let rows = linkTree(scan ?? []);
    for (let i = 1, parts = path.split("/"); i <= parts.length; i++) {
      const at = rows.find((r) => r.path === parts.slice(0, i).join("/"));
      if (!at) return null;
      if (i === parts.length) return at;
      rows = at.kids;
    }
    return null;
  }

  const tree = linkTree(visible);
  const isOpen = (n: TreeRow, depth: number) => !!find || attention || (depth === 0) !== toggledDirs.has(n.path);
  const shownItems = (rows: TreeRow[], depth: number): Linkable[] =>
    rows.flatMap((n) => (n.l ? [n.l] : isOpen(n, depth) ? shownItems(n.kids, depth + 1) : []));

  function listKeys(e: React.KeyboardEvent) {
    if (e.target !== e.currentTarget) return; // a checkbox or action has the keyboard
    const rows = shownItems(tree, 0);
    const k = rows.findIndex((l) => l.dest === focus);
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      const n = rows[Math.min(rows.length - 1, Math.max(0, k + (e.key === "ArrowDown" ? 1 : -1)))];
      if (n) {
        setFocus(n.dest);
        document.getElementById(`lw-${n.dest}`)?.scrollIntoView({ block: "nearest" });
      }
    } else if (e.key === " " && focus) {
      e.preventDefault();
      setTicked([focus], !on.has(focus));
    }
  }

  // ---- apply ------------------------------------------------------------

  const ticked = (scan ?? []).filter((l) => on.has(l.dest));
  const files = ticked.filter((l) => !l.is_dir);
  const folders = ticked.filter((l) => l.is_dir);
  const existing = customStds.find((s) => s.name.toLowerCase() === stdName.trim().toLowerCase());
  const nameOk = /^[^./][^/]*$/.test(stdName.trim()) && stdName.trim().toLowerCase() !== "shared";
  const everyConfig = (scan ?? []).filter(isConfig);
  const copyAllConfig =
    everyConfig.length > 0 && everyConfig.every((l) => on.has(l.dest) && howOf(l) === "clone");
  // a linked config/ has to be swapped out before its files can become real copies
  const relinkFirst = (inst: string) =>
    copyAllConfig && everyConfig.some((l) => l.copies.some((c) => c.installation === inst && c.link));
  // own copies that lose to the keeper: replaced, so they go to the Trash
  const replaced = files.flatMap((l) => {
    const k = merging(l) ? null : keeper(l);
    // a whole-folder link replaces every real file in config/, even matching ones
    const gone = (c: InstCopy) =>
      c.link === null && ((inWhole(l) || (relinkFirst(c.installation) && isConfig(l))) || c.hash !== k?.hash);
    return l.copies.filter(gone).map((c) => `${c.installation} · ${l.dest}`);
  });
  // a folder linked from some standard can't merge into Shared; it's left alone
  const mergeable = (l: Linkable, inst: string) =>
    !l.copies.some((c) => c.installation === inst && c.link && c.link !== "Shared");
  const nameBlank = !stdName.trim();
  // a blank name keeps Link clickable, so the click can say what's missing
  const canLink = ticked.length > 0 && (files.length === 0 || nameOk || nameBlank) && !busy && !reading;

  async function apply() {
    if (!canLink || !scan || hasFileOperation()) return;
    if (files.length && nameBlank) {
      notify("Name this standard before linking");
      nameInput.current?.focus();
      return;
    }
    if (replaced.length && !armed && !existing) {
      setArmed(true); // second click confirms
      return;
    }
    const name = existing?.name ?? stdName.trim();
    const copiedDirs = folders.filter((l) => howOf(l) === "clone");
    const total =
      (files.length ? 1 + files.length + pickedList.length : 0) +
      (folders.length ? pickedList.length : 0) +
      (copiedDirs.length ? pickedList.length : 0);
    let done = 0;
    let at = "";
    const tick = (what: string) => setBusy((at = `${what} · ${++done}/${total}`));
    const renamed: string[] = [];
    const end = beginFileOperation();
    try {
      setBusy((at = "Checking reviewed files"));
      const names = pickedList.map((i) => i.name);
      const dests = files.map((l) => l.dest);
      const targetRevision = dests.length ? await api.linkTargetRevision(name, dests) : null;
      if (existing && files.length) {
        const current = (await api.listStandards()).find((s) => s.name === name);
        if (!current) throw new Error(`Standard "${name}" changed. Reopen Compare before linking.`);
        const affected = [...new Set([...current.installations, ...Object.keys(current.linked)])].sort();
        const details = affected.length ? `These installations may receive the new settings: ${affected.join(", ")}.\n\n` : "";
        const trashNote = replaced.length ? ` ${plural(replaced.length, "selected copy", "selected copies")} will go to Trash.` : "";
        const approved = await ask(`Update the selected files in "${name}"?${trashNote}\n\n${details}${dests.join("\n")}`, {
          title: "Update existing standard",
          kind: "warning",
          okLabel: "Update and link",
          cancelLabel: "Cancel",
        });
        if (!approved) return;
      }
      const fresh = await api.scanLinkables(names);
      const indexed = new Map(fresh.map((entry) => [entry.dest, entry]));
      const sameScan = (a: Linkable, b: Linkable | undefined) => {
        if (!b || a.is_dir !== b.is_dir || JSON.stringify(a.shared) !== JSON.stringify(b.shared)) return false;
        const sort = (copies: InstCopy[]) => [...copies].sort((a, b) => a.installation.localeCompare(b.installation));
        return JSON.stringify(sort(a.copies)) === JSON.stringify(sort(b.copies));
      };
      const whole = [...wholeDirs, ...(copyAllConfig ? ["config"] : [])];
      const reviewed = scan.filter((l) => on.has(l.dest) || whole.some((folder) => under(l.dest, folder)));
      const reviewedPaths = new Set(reviewed.map((l) => l.dest));
      if (reviewed.some((l) => !sameScan(l, indexed.get(l.dest))) ||
          fresh.some((l) => whole.some((folder) => under(l.dest, folder)) && !reviewedPaths.has(l.dest)) ||
          (targetRevision !== null && await api.linkTargetRevision(name, dests) !== targetRevision)) {
        throw new Error("Files or links changed since review. Go back and compare again.");
      }
      if (files.length) {
        tick("Setting up");
        if (!existing) await api.createStandard(name);
        for (const l of files) {
          tick(`Keeping ${l.dest}`);
          const merged = merging(l) ? mergedText(l) : null;
          if (merged != null) await api.adoptText(name, l.dest, merged);
          else await api.adoptFile(name, source(keeper(l)).path, l.dest);
        }
        const oneByOne = files.filter((l) => !inWhole(l));
        const rels = (m: "link" | "clone") => oneByOne.filter((l) => howOf(l) === m).map((l) => `${name}/${l.dest}`);
        const allConfigRels = files.filter(isConfig).map((l) => `${name}/${l.dest}`);
        const relsIn = (f: string) => files.filter((l) => under(l.dest, f)).map((l) => `${name}/${l.dest}`);
        for (const i of pickedList) {
          tick(`Applying to ${i.name}`);
          if (relinkFirst(i.name)) await api.linkFolder(name, i.name, "config", allConfigRels, true);
          if (rels("link").length) await api.linkStandard(name, i.name, rels("link"), true);
          if (rels("clone").length) await api.copyStandard(name, i.name, rels("clone"));
          // after per-file links and copies, which free a config/ that's linked from elsewhere
          for (const f of wholeDirs) if (relsIn(f).length) await api.linkFolder(name, i.name, f, relsIn(f), true);
        }
      }
      for (const i of folders.length ? pickedList : []) {
        tick(`Merging ${i.name}`);
        const dirs = folders.filter((l) => mergeable(l, i.name)).map((l) => l.dest);
        if (dirs.length) renamed.push(...(await api.mergeShared(i.name, dirs)));
      }
      // after every merge, so each installation's copy has everything
      for (const i of copiedDirs.length ? pickedList : []) {
        tick(`Copying to ${i.name}`);
        const dirs = copiedDirs.filter((l) => mergeable(l, i.name)).map((l) => `Shared/${l.dest}`);
        if (dirs.length) await api.copyStandard("Shared", i.name, dirs);
      }
      setResult(
        [
          files.some(inWhole) &&
            `${[...wholeDirs].filter((f) => files.some((l) => under(l.dest, f))).map((f) => `${f}/`).join(", ")} linked as one folder through "${name}"`,
          files.some((l) => howOf(l) === "link" && !inWhole(l)) &&
            `${plural(files.filter((l) => howOf(l) === "link" && !inWhole(l)).length, "file")} linked through "${name}"`,
          files.some((l) => howOf(l) === "clone") &&
            `${plural(files.filter((l) => howOf(l) === "clone").length, "file")} copied, each installation keeps its own`,
          files.some(merging) && `${plural(files.filter(merging).length, "file")} merged`,
          folders.length > copiedDirs.length &&
            `${folders.filter((l) => howOf(l) === "link").map((l) => FOLDER_LABEL[l.dest]).join(", ")} merged into Shared`,
          copiedDirs.length > 0 && `${copiedDirs.map((l) => FOLDER_LABEL[l.dest]).join(", ")} copied to each installation`,
          replaced.length && `${plural(replaced.length, "older copy", "older copies")} in the Trash`,
          renamed.length && `${plural(renamed.length, "name clash", "name clashes")} — kept both`,
        ].filter((x): x is string => !!x)
      );
      setStep("done");
    } catch (e) {
      notify(`Stopped at ${at}: ${e}`);
    } finally {
      end();
      setBusy(null);
      setArmed(false);
      loadStandards();
      onDone();
    }
  }

  function restart() {
    setPicked(new Set());
    setScan(null);
    setPicks({});
    setHow({});
    setTexts({});
    setDrops({});
    setFrom({});
    setUnmerged(new Set());
    setDecided(false);
    setWholeDirs(new Set());
    setStep("pick");
  }

  // ---- render -----------------------------------------------------------

  return (
    <div
      className="lw"
      onKeyDown={(e) => {
        if (e.key !== "Enter" || !(e.metaKey || e.ctrlKey)) return;
        if (step === "pick" && picked.size >= 2) startCompare();
        else if (step === "compare") apply();
      }}
    >
      <header className="page-head lw-head">
        <div>
          <h1>Link Existing</h1>
          <p className="sub">
            {step === "pick"
              ? "Pick the installations that should share settings, configs and folders."
              : step === "compare"
                ? "Settings that match are handled for you. Only real clashes need a decision."
                : brief("Done — they stay in sync from now on.")}
          </p>
        </div>
      </header>

      <ol className="lw-steps">
        {(["Pick installations", "Compare & link"] as const).map((label, k) => {
          const at = step === "pick" ? 0 : step === "compare" ? 1 : 2;
          return (
            <li key={label} className={k === at ? "on" : k < at ? "past" : ""}>
              <button disabled={k !== 0 || at !== 1 || !!busy} onClick={() => setStep("pick")}>
                <span className="lw-num">{k < at ? "✓" : k + 1}</span>
                {label}
              </button>
            </li>
          );
        })}
      </ol>

      {step === "pick" && (
        <>
          <div className="lw-toolbar">
            <input
              className="search"
              placeholder="Filter by name, version or loader…"
              value={query}
              autoFocus
              onChange={(e) => setQuery(e.target.value)}
            />
            <div className="segmented small">
              <button className={only === "all" ? "active" : ""} onClick={() => setOnly("all")}>
                All
              </button>
              <button className={only === "unlinked" ? "active" : ""} onClick={() => setOnly("unlinked")}>
                Not linked
              </button>
            </div>
            <button
              className="linklike"
              onClick={() => {
                const next = new Set(picked);
                shown.forEach((i) => (allShown ? next.delete(i.name) : next.add(i.name)));
                setPicked(next);
              }}
            >
              {allShown ? "clear" : "select all"}
            </button>
          </div>

          <div className="lw-tiles">
            {shown.map((i) => {
              const sel = picked.has(i.name);
              return (
                <button
                  key={i.name}
                  className={`lw-tile ${sel ? "on" : ""}`}
                  aria-pressed={sel}
                  onClick={() => {
                    const next = new Set(picked);
                    sel ? next.delete(i.name) : next.add(i.name);
                    setPicked(next);
                  }}
                >
                  <Avatar inst={i} />
                  <span className="lw-tile-text">
                    <span className="lw-tile-name">{i.name}</span>
                    <span className="place-sub">
                      {[i.game_version, i.loader].filter(Boolean).join(" · ")}
                      {linkedTo(i) && <span className="lw-linked"> · linked</span>}
                    </span>
                  </span>
                  <span className="lw-check">{sel && "✓"}</span>
                </button>
              );
            })}
            {shown.length === 0 && <p className="empty">Nothing matches.</p>}
          </div>
        </>
      )}

      {step === "compare" && !scan && (
        <div className="lw-loading">
          <span className="lw-spinner" /> Comparing {plural(picked.size, "installation")}…
        </div>
      )}

      {step === "compare" && scan && (
        <div className="lw-split">
          <div className="lw-list-col">
            <div className="lw-list-head">
              {scan.length > 10 && (
                <input className="search" placeholder="Find…" value={find} onChange={(e) => setFind(e.target.value)} />
              )}
              <div className="segmented small">
                <button className={attention ? "" : "active"} onClick={() => setAttention(false)}>
                  All
                </button>
                <button className={attention ? "active" : ""} onClick={() => setAttention(true)}>
                  Needs you{needing.length > 0 && ` · ${needing.length}`}
                </button>
              </div>
            </div>
            <div className="lw-list" tabIndex={0} onKeyDown={listKeys} title="↑↓ to move · space to tick">
              {visible.length > 0 && (
                <div className="lw-group">
                  <label className="lw-group-tick">
                    <input
                      type="checkbox"
                      checked={visible.every((l) => on.has(l.dest))}
                      ref={(el) => {
                        if (el) {
                          const n = visible.filter((l) => on.has(l.dest)).length;
                          el.indeterminate = n > 0 && n < visible.length;
                        }
                      }}
                      onChange={() =>
                        setTicked(visible.map((l) => l.dest), !visible.every((l) => on.has(l.dest)))
                      }
                    />
                    Folders
                  </label>
                  <span className="lw-group-acts">
                    <button className="linklike" title="Link everything" onClick={() => setGroup(scan, "link")}>
                      link all
                    </button>
                    <button className="linklike" title="Give each installation its own copy of everything" onClick={() => setGroup(scan, "clone")}>
                      copy all
                    </button>
                  </span>
                  <span className="lw-count">{visible.length}</span>
                </div>
              )}
              {(function rows(nodes: TreeRow[], depth: number): React.ReactNode {
                return nodes.map((n) => {
                  if (n.l) {
                    const l = n.l;
                    return (
                      <Row
                        key={l.dest}
                        l={l}
                        name={n.name}
                        depth={depth}
                        on={on.has(l.dest)}
                        focus={focus === l.dest}
                        synced={synced(l)}
                        copied={howOf(l) === "clone"}
                        versions={l.is_dir ? 0 : versionsOf(l).length}
                        status={verdict(comparisons.get(l.dest))}
                        onFocus={() => setFocus(l.dest)}
                        onTick={() => setTicked([l.dest], !on.has(l.dest))}
                        onHow={l.is_dir ? (m) => setGroup([l], m) : undefined}
                      />
                    );
                  }
                  const items = itemsIn(n);
                  const ticked = items.filter((l) => on.has(l.dest)).length;
                  const open = isOpen(n, depth);
                  const whole = wholeDirs.has(n.path);
                  const parentWhole = [...wholeDirs].some((f) => under(n.path, f));
                  const copies = items.every((l) => howOf(l) === "clone");
                  const toggle = () => {
                    const next = new Set(toggledDirs);
                    next.has(n.path) ? next.delete(n.path) : next.add(n.path);
                    setToggledDirs(next);
                  };
                  return (
                    <div key={n.path}>
                      <div
                        className={`lw-item lw-dir ${ticked ? "" : "off"}`}
                        style={{ paddingLeft: 8 + depth * 16 }}
                        onClick={toggle}
                      >
                        <button
                          className={`le-caret ${open ? "open" : ""}`}
                          aria-label={`${open ? "Collapse" : "Expand"} ${n.name}/`}
                          aria-expanded={open}
                          onClick={(e) => {
                            e.stopPropagation();
                            toggle();
                          }}
                        >
                          {CARET}
                        </button>
                        <input
                          type="checkbox"
                          aria-label={`Include ${n.name}/`}
                          checked={ticked === items.length}
                          ref={(el) => {
                            if (el) el.indeterminate = ticked > 0 && ticked < items.length;
                          }}
                          onClick={(e) => e.stopPropagation()}
                          onChange={() => setTicked(items.map((l) => l.dest), ticked < items.length)}
                        />
                        <span className="le-ico dir">{DIR}</span>
                        <span className="lw-item-name">{n.name}/</span>
                        {whole || parentWhole ? (
                          <span className="lw-tag">one link</span>
                        ) : (
                          copies && <span className="lw-tag">copy</span>
                        )}
                        <span className="lw-badge single">
                          {ticked === items.length ? items.length : `${ticked}/${items.length}`}
                        </span>
                        <span className="lw-row-acts" onClick={(e) => e.stopPropagation()}>
                          <button className="linklike" title="One symlink for this whole folder. New files are shared too, and it replaces each installation's folder." onClick={() => setFolder(n, "whole")}>
                            link folder
                          </button>
                          <button className="linklike" title="A symlink per file, so installations keep their other files" onClick={() => setFolder(n, "each")}>
                            link each
                          </button>
                          <button className="linklike" title="Each installation gets its own copy" onClick={() => setFolder(n, "copy")}>
                            copy
                          </button>
                        </span>
                      </div>
                      {open && rows(n.kids, depth + 1)}
                    </div>
                  );
                });
              })(tree, 0)}
              {visible.length === 0 && <p className="le-empty">{attention ? "Nothing needs you — the rest merges cleanly." : "Nothing here."}</p>}
            </div>
          </div>

          <div className="lw-detail">
            {pickedList.length > 1 && scan.some(differs) && (
              <div className="lw-policy" role="group" aria-label="Set every file">
                <button className="lw-set" title="Set every file to combine all installations' settings" onClick={() => mergeAll(true)}>
                  Merge all
                </button>
                <button className="lw-set" title="Set every file to one installation's version, unmerged" onClick={() => mergeAll(false)}>
                  Unmerge all
                </button>
                <span className="lw-set-label">Prefer</span>
                <button className="lw-set" title="Set every clash to the most recently saved file" onClick={() => preferAll(null)}>
                  Newer
                </button>
                {pickedList.map((i) => (
                  <button key={i.name} className="lw-set" title={`Set every clash to ${i.name}'s value`} onClick={() => preferAll(i.name)}>
                    {i.name}
                  </button>
                ))}
              </div>
            )}
            {!focused ? (
              <p className="le-empty">Pick something on the left.</p>
            ) : focused.is_dir ? (
              <FolderDetail l={focused} picked={pickedList} how={howOf(focused)} onHow={(m) => setHowFor([focused], m)} />
            ) : (
              <FileDetail
                key={focused.dest}
                l={focused}
                versions={versionsOf(focused)}
                keeper={keeper(focused)}
                merging={merging(focused)}
                comparison={comparisons.get(focused.dest)}
                picks={picks[focused.dest] ?? {}}
                how={howOf(focused)}
                picked={pickedList}
                texts={texts}
                instOf={instOf}
                wantsMerge={wantsMerge(focused)}
                dropped={drops[focused.dest] ?? []}
                onAll={(k) => {
                  setFrom({ ...from, [focused.dest]: versionsOf(focused)[k].hash });
                  const { [focused.dest]: _, ...rest } = picks;
                  setPicks(rest);
                  setTicked([focused.dest], true);
                }}
                onToggleMerge={() => {
                  const next = new Set(unmerged);
                  next.has(focused.dest) ? next.delete(focused.dest) : next.add(focused.dest);
                  setUnmerged(next);
                  setTicked([focused.dest], true);
                }}
                onPick={(key, version) => {
                  setPicks({ ...picks, [focused.dest]: { ...picks[focused.dest], [key]: version } });
                  if (unmerged.has(focused.dest)) {
                    const next = new Set(unmerged);
                    next.delete(focused.dest);
                    setUnmerged(next);
                  }
                  setTicked([focused.dest], true);
                }}
                onDrop={(keys, include) => {
                  const now = new Set(drops[focused.dest]);
                  for (const k of keys) include ? now.delete(k) : now.add(k);
                  setDrops({ ...drops, [focused.dest]: [...now] });
                  setTicked([focused.dest], true);
                }}
                onHow={(m) => setHowFor([focused], m)}
              />
            )}
          </div>
        </div>
      )}

      {/* No Resolve here: choices stay staged until Link is confirmed. */}

      {step === "done" && (
        <section className="lw-done">
          <div className="lw-done-mark">✓</div>
          <h2>Linked {plural(pickedList.length, "installation")}</h2>
          <ul>
            {result.map((r) => (
              <li key={r}>{r}</li>
            ))}
          </ul>
          <div className="row-inline lw-done-actions">
            <button className="btn primary" onClick={onStandards}>
              See it in Standards →
            </button>
            <button className="btn" onClick={restart}>
              Link more
            </button>
          </div>
        </section>
      )}

      {step !== "done" && (
        <footer className="lw-foot">
          {step === "pick" ? (
            <span className="lw-foot-sum">{picked.size < 2 ? "Pick at least two" : `${picked.size} picked`}</span>
          ) : (
            <>
              <span className="lw-foot-sum" title={replaced.join("\n")}>
                {busy ??
                  [
                    reading && "Reading files…",
                    plural(ticked.length, "item"),
                    needing.length > 0 && `${needing.length} using the default choice`,
                    replaced.length && `${plural(replaced.length, "copy", "copies")} to Trash`,
                  ]
                    .filter(Boolean)
                    .join(" · ")}
              </span>
              {files.length > 0 && (
                <label className="lw-via" title={existing ? "Updates files used by this standard" : "A new standard: a folder linked into each installation"}>
                  Save to
                  <input
                    ref={nameInput}
                    className={`search ${nameOk || nameBlank ? "" : "bad"}`}
                    list="lw-stds"
                    placeholder="Name this standard"
                    value={stdName}
                    onChange={(e) => {
                      setStdName(e.target.value);
                      setArmed(false);
                    }}
                  />
                  <datalist id="lw-stds">
                    {customStds.map((s) => (
                      <option key={s.name} value={s.name} />
                    ))}
                  </datalist>
                </label>
              )}
              <button className="btn" disabled={!!busy} onClick={() => setStep("pick")}>
                Back
              </button>
            </>
          )}
          {step === "pick" ? (
            <button className="btn primary" disabled={picked.size < 2} onClick={startCompare}>
              Compare →
            </button>
          ) : (
            <button
              className={`btn ${armed ? "danger solid" : "primary"}`}
              disabled={!canLink || !scan}
              onClick={apply}
            >
              {busy ? "Linking…" : armed ? `Trash ${replaced.length} & link` : "Link"}
            </button>
          )}
        </footer>
      )}
    </div>
  );
}

function Row({
  l,
  name,
  depth,
  on,
  focus,
  synced,
  copied,
  versions,
  status,
  onFocus,
  onTick,
  onHow,
}: {
  l: Linkable;
  name: string;
  depth: number;
  on: boolean;
  focus: boolean;
  synced: boolean;
  copied: boolean;
  versions: number;
  status: [string, string];
  onFocus: () => void;
  onTick: () => void;
  /** folders can be linked or copied right from the list */
  onHow?: (m: "link" | "clone") => void;
}) {
  // a badge only when it tells you something
  const badge = synced
    ? ["synced", "in sync"]
    : l.is_dir
      ? ["", String(l.copies.reduce((n, c) => n + (c.link ? 0 : c.names.length), 0) || "")]
      : versions > 1
        ? status
        : l.copies.length === 1
          ? ["single", `only ${l.copies[0].installation}`]
          : ["", ""];
  return (
    <div
      id={`lw-${l.dest}`}
      className={`lw-item ${focus ? "focus" : ""} ${on ? "" : "off"}`}
      style={{ paddingLeft: 8 + depth * 16 }}
      onClick={onFocus}
    >
      <span className="le-caret-gap" />
      <input type="checkbox" aria-label={`Include ${name}`} checked={on} onClick={(e) => e.stopPropagation()} onChange={onTick} />
      <span className={`le-ico ${l.is_dir ? "dir" : ""}`}>{l.is_dir ? DIR : FILE}</span>
      <span className="lw-item-name" title={l.dest}>
        {name}
        {l.is_dir ? "/" : ""}
      </span>
      {on && copied && <span className="lw-tag">copy</span>}
      {badge[1] && <span className={`lw-badge ${badge[0]}`}>{badge[1]}</span>}
      {onHow && (
        <span className="lw-row-acts" onClick={(e) => e.stopPropagation()}>
          <button className="linklike" title="One shared folder" onClick={() => onHow("link")}>
            link
          </button>
          <button className="linklike" title="Each installation gets its own full copy" onClick={() => onHow("clone")}>
            copy
          </button>
        </span>
      )}
    </div>
  );
}

function FolderDetail({
  l,
  picked,
  how,
  onHow,
}: {
  l: Linkable;
  picked: Installation[];
  how: "link" | "clone";
  onHow: (m: "link" | "clone") => void;
}) {
  const own = l.copies.filter((c) => !c.link);
  const seen = new Map<string, number>();
  for (const n of [...l.shared, ...own.flatMap((c) => c.names)]) seen.set(n, (seen.get(n) ?? 0) + 1);
  const clashes = [...seen.values()].filter((x) => x > 1).length;
  return (
    <div className="lw-detail-body">
      <h2 className="lw-detail-title">{FOLDER_LABEL[l.dest]}</h2>
      <p className="hint">
        {how === "link"
          ? "Everything merges into the one Shared folder, so nothing is picked or lost."
          : "Everything is gathered in Shared, then each installation gets its own full copy."}
      </p>
      <HowPicker how={how} onHow={onHow} noun="folder" />
      <div className="lw-versions">
        {picked.map((i) => {
          const c = l.copies.find((x) => x.installation === i.name);
          return (
            <div key={i.name} className="lw-version">
              <div className="lw-version-head">
                <Avatar inst={i} small /> {i.name}
                <span className="lw-meta">
                  {!c
                    ? "none yet"
                    : c.link === "Shared"
                      ? "linked ✓"
                      : c.link
                        ? `linked from ${c.link} — skipped`
                        : plural(c.names.length, "item")}
                </span>
              </div>
              {c && !c.link && c.names.length > 0 && (
                <div className="lw-names">
                  {c.names.slice(0, 10).map((n) => (
                    <span key={n} className={`chip ${l.shared.includes(n) ? "differs" : ""}`}>
                      {n}
                    </span>
                  ))}
                  {c.names.length > 10 && <span className="chip">+{c.names.length - 10}</span>}
                </div>
              )}
            </div>
          );
        })}
      </div>
      <p className="lw-outcome">
        Shared ends up with <b>{plural(seen.size + clashes, "item")}</b>
        {clashes > 0 && ` — ${plural(clashes, "name")} clash, both copies kept`}.
      </p>
    </div>
  );
}

function HowPicker({ how, onHow, noun }: { how: "link" | "clone"; onHow: (m: "link" | "clone") => void; noun: string }) {
  return (
    <div className="lw-how" role="radiogroup" aria-label={`How installations get this ${noun}`}>
      <button role="radio" aria-checked={how === "link"} className={how === "link" ? "on" : ""} onClick={() => onHow("link")}>
        <b>Link</b>
        <span>One {noun}, always in sync</span>
      </button>
      <button role="radio" aria-checked={how === "clone"} className={how === "clone" ? "on" : ""} onClick={() => onHow("clone")}>
        <b>Copy</b>
        <span>Each keeps its own</span>
      </button>
    </div>
  );
}

function FileDetail({
  l,
  versions,
  keeper,
  merging,
  comparison: c,
  picks,
  how,
  picked,
  texts,
  instOf,
  wantsMerge,
  dropped,
  onAll,
  onToggleMerge,
  onPick,
  onDrop,
  onHow,
}: {
  l: Linkable;
  versions: Version[];
  keeper: Version;
  merging: boolean;
  comparison?: Comparison;
  picks: Record<string, number>;
  how: "link" | "clone";
  picked: Installation[];
  texts: Record<string, string | null>;
  instOf: (n: string) => Installation | undefined;
  wantsMerge: boolean;
  dropped: string[];
  onAll: (version: number) => void;
  onToggleMerge: () => void;
  onPick: (key: string, version: number) => void;
  onDrop: (keys: string[], include: boolean) => void;
  onHow: (m: "link" | "clone") => void;
}) {
  const [peek, setPeek] = useState<string | null>(null);
  const missing = picked.filter((i) => !l.copies.some((c) => c.installation === i.name));
  const textual = TEXT.test(l.dest);
  const ki = Math.max(0, versions.findIndex((v) => v.hash === keeper.hash));
  const several = versions.length > 1;
  const canMerge = !!c?.mergeable && (c.kind === "combine" || c.kind === "conflict" || c.kind === "additive");
  const merged = canMerge && wantsMerge;
  const added = c ? c.keys.filter((k) => !c.conflicts.includes(k)) : [];
  const nameOf = (v: Version) =>
    v.copies.length > 1 ? `${v.copies[0].installation} +${v.copies.length - 1}` : v.copies[0].installation;
  const whoHas = (k: string) => c!.maps.flatMap((m, i) => (m.has(k) ? [nameOf(versions[i])] : [])).join(", ");
  const included = added.filter((k) => !dropped.includes(k)).length;
  // a version that lacks the setting can't supply it: the first that has it does
  const chosen = (key: string) => {
    const want = merging ? (picks[key] ?? ki) : ki;
    return c!.maps[want]?.has(key) ? want : c!.maps.findIndex((m) => m.has(key));
  };
  /** Whether "All A" describes what's chosen now. */
  const isAll = (k: number) =>
    merged
      ? !!c?.conflicts.length && c.conflicts.every((key) => c.maps[k].has(key) && sameValue(c.maps[k].get(key), c.maps[chosen(key)]?.get(key)))
      : k === ki;
  const summary = !several
    ? l.copies.length > 1
      ? "Identical everywhere."
      : "Only one installation has it."
    : !c
      ? "Reading…"
      : c.kind === "same"
        ? "Same settings — only the order or formatting differs. Nothing is lost either way."
        : c.kind === "additive"
          ? `${letter(c.superset)} has everything, plus ${plural(c.keys.length, "setting")} the others don't — usually a newer mod version. Using ${letter(c.superset)} loses nothing.`
          : c.kind === "combine"
            ? c.mergeable
              ? `No clashes: each has settings the others lack, so they combine cleanly.`
              : "Each has settings the others lack, and this format can't be combined safely. Pick the one to keep."
            : c.kind === "conflict"
              ? c.mergeable
                ? `${plural(c.conflicts.length, "setting")} ${c.conflicts.length === 1 ? "has" : "have"} different values. Click the value you want.`
                : `${plural(c.conflicts.length, "setting")} ${c.conflicts.length === 1 ? "has" : "have"} different values, and this format can't be combined safely. Pick the one to keep.`
              : "These can't be compared setting by setting. Pick the one to keep.";

  return (
    <div className="lw-detail-body">
      <h2 className="lw-detail-title">
        <code>{l.dest}</code>
      </h2>
      {/* Possible future action: a Resolve button here, see the note in LinkWizard's render. */}
      <p className="hint">
        {summary}
        {missing.length > 0 && ` Also goes to ${missing.map((i) => i.name).join(", ")}.`}
      </p>

      <HowPicker how={how} onHow={onHow} noun="file" />

      <div className="lw-picks">
        {canMerge && (
          <button className={`lw-pick ${merged ? "on" : ""}`} aria-pressed={merged} onClick={onToggleMerge}>
            <span className="lw-letter">+</span>
            <span className="lw-pick-name">Merge</span>
          </button>
        )}
        {versions.map((v, k) => {
          const active = several && isAll(k);
          return (
            <div key={v.hash} className={`lw-pick ${active ? "on" : ""}`}>
              <button
                className="lw-pick-main"
                aria-pressed={active}
                disabled={!several}
                title={several ? `Use ${nameOf(v)} for every clash in this file` : undefined}
                onClick={() => onAll(k)}
              >
                {several && <span className="lw-letter">{letter(k)}</span>}
                <span className="lw-who">
                  {v.copies.map((x) => (
                    <span key={x.installation} className="lw-member" title={x.link ? `linked from ${x.link}` : undefined}>
                      <Avatar inst={instOf(x.installation)} small /> {x.installation}
                    </span>
                  ))}
                </span>
                <span className="lw-meta">
                  {several && <b>All {letter(k)} · </b>}
                  {formatBytes(v.size)} · {ago(v.modified)}
                </span>
              </button>
              {textual && texts[v.hash] && (
                <button className="linklike lw-peek-btn" onClick={() => setPeek(peek === v.hash ? null : v.hash)}>
                  {peek === v.hash ? "hide" : "view"}
                </button>
              )}
            </div>
          );
        })}
      </div>
      {peek && texts[peek] && <pre className="lw-pre">{texts[peek]}</pre>}

      {several && c && c.kind !== "same" && (
        <div className="lw-diff">
          {c.kind === "unknown" ? (
            textual ? <LineDiff versions={versions} keeper={ki} texts={versions.map((v) => texts[v.hash] ?? "")} /> : null
          ) : (
            <>
              {c.conflicts.length > 0 && (
                <div className="lw-table-wrap">
                  <table className="lw-table">
                    <thead>
                      <tr>
                        <th>{plural(c.conflicts.length, "clash", "clashes")}</th>
                        {versions.map((v, k) => (
                          <th key={v.hash} className="lw-th-name" title={nameOf(v)}>
                            {letter(k)} · {nameOf(v)}
                          </th>
                        ))}
                      </tr>
                    </thead>
                    <tbody>
                      {c.conflicts.map((key) => (
                        <tr key={key}>
                          <td className="lw-key">{key}</td>
                          {c.maps.map((m, k) => {
                            const v = m.get(key);
                            const on = sameValue(v, c.maps[chosen(key)]?.get(key));
                            return (
                              <td key={k} className={on ? "kept" : ""}>
                                {v === undefined ? (
                                  <span className="lw-none">—</span>
                                ) : canMerge ? (
                                  <button className="lw-cell" title={v} aria-pressed={on} onClick={() => onPick(key, k)}>
                                    {v}
                                  </button>
                                ) : (
                                  v
                                )}
                              </td>
                            );
                          })}
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
              )}
              {added.length > 0 && (
                <details className="lw-only">
                  <summary>
                    {plural(added.length, "setting")} only some have
                    <span>{merged ? `${included} included` : "turn on Merge to choose"}</span>
                  </summary>
                  {merged && (
                    <div className="le-quick">
                      <button className="linklike" onClick={() => onDrop(added, true)}>
                        all
                      </button>
                      <button className="linklike" onClick={() => onDrop(added, false)}>
                        none
                      </button>
                    </div>
                  )}
                  <ul className="lw-added-list">
                    {added.map((k) => (
                      <li key={k}>
                        <label>
                          <input
                            type="checkbox"
                            disabled={!merged}
                            checked={merged ? !dropped.includes(k) : !!c.maps[ki]?.has(k)}
                            onChange={(e) => onDrop([k], e.target.checked)}
                          />
                          <code>{k}</code>
                        </label>
                        <span>in {whoHas(k)}</span>
                      </li>
                    ))}
                  </ul>
                </details>
              )}
            </>
          )}
        </div>
      )}
    </div>
  );
}
