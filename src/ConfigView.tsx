import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import {
  api,
  ConfigFile,
  ConfigOverview,
  formatBytes,
  Installation,
  Mod,
  plural,
  Standard,
  timeAgo,
} from "./api";
import { brief } from "./settings";
import { useCached } from "./hooks";
import { instancePlaces, pickPlace, PlacePicker, StandardAvatar } from "./Places";
import { canDiff, ResolveDialog, ResolveDraft, stdKey } from "./Resolve";
import { Modal } from "./Modal";
import { NBT } from "./compare";

/**
 * Folders mods make right in the game folder instead of config/. `mod` is
 * matched against installed mod ids/names to show the owner's icon.
 */
const LOOSE: Record<string, { mod: string; note: string }> = {
  journeymap: {
    mod: "journeymap",
    note: "JourneyMap keeps its maps, waypoints and its own settings here — not in config/.",
  },
  xaerowaypoints: { mod: "xaerominimap", note: "Xaero's Minimap waypoints, per server and world." },
  xaero: { mod: "xaeroworldmap", note: "Xaero's World Map tiles and minimap data." },
  xaeroworldmap: { mod: "xaeroworldmap", note: "Xaero's World Map tiles." },
  voxelmap: { mod: "voxelmap", note: "VoxelMap waypoints and cached map." },
  schematics: { mod: "litematica", note: "Litematica schematics — your saved builds." },
  kubejs: { mod: "kubejs", note: "KubeJS scripts and assets — usually part of a modpack." },
  defaultconfigs: {
    mod: "",
    note: "Forge copies these into every new world's serverconfig/ — edit here to change new worlds.",
  },
  emotes: { mod: "emotecraft", note: "Emotecraft emotes." },
  replay_recordings: { mod: "replaymod", note: "Replay Mod recordings." },
  replay_videos: { mod: "replaymod", note: "Videos rendered by Replay Mod." },
  essential: { mod: "essential", note: "Essential's settings, cosmetics and friends data." },
  axiom: { mod: "axiom", note: "Axiom blueprints and settings." },
  patchouli_books: { mod: "patchouli", note: "Patchouli guide books." },
  customskinloader: { mod: "customskinloader", note: "CustomSkinLoader settings and cached skins." },
  simplebackups: { mod: "simplebackups", note: "World backups." },
  backups: { mod: "", note: "World backups, usually made by a backup mod." },
  moddata: { mod: "", note: "Data some mods share between worlds." },
};

const norm = (s: string) => s.toLowerCase().replace(/[^a-z0-9]/g, "");
const stem = (name: string) => name.replace(/\.[^.]+$/, "");

const parses = (t: string) => {
  try {
    JSON.parse(t);
    return null;
  } catch (e) {
    return String(e).replace(/^SyntaxError: /, "");
  }
};

/** The installed mod a config entry most likely belongs to: a known owner, else the longest name match. */
function modFor(entry: string, mods: Mod[], owner = ""): Mod | undefined {
  const known = owner && mods.find((m) => norm(m.id ?? "") === norm(owner));
  if (known) return known;
  const n = norm(stem(entry));
  let best: [Mod, number] | undefined;
  for (const m of mods) {
    for (const k of [norm(m.id ?? ""), norm(m.name)]) {
      if (k.length < 3) continue;
      const hit = n.startsWith(k) || (n.length >= 4 && k.startsWith(n));
      if (hit && (!best || k.length > best[1])) best = [m, k.length];
    }
  }
  return best?.[0];
}

const LINK = (
  <svg viewBox="0 0 16 16" width="13" height="13" aria-hidden>
    <path
      d="M6.6 9.4a2.6 2.6 0 0 0 3.7 0l2.3-2.3a2.6 2.6 0 0 0-3.7-3.7l-.9.9M9.4 6.6a2.6 2.6 0 0 0-3.7 0L3.4 8.9a2.6 2.6 0 0 0 3.7 3.7l.9-.9"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.5"
      strokeLinecap="round"
    />
  </svg>
);


function ModBadge({ mod, fallback }: { mod?: Mod; fallback: string }) {
  return (
    <span className="cfg-mod">
      <span
        className="cfg-icon"
        style={mod?.icon ? { backgroundImage: `url(${mod.icon})` } : undefined}
      >
        {!mod?.icon && (mod?.name ?? fallback)[0]?.toUpperCase()}
      </span>
      <span className="cfg-mod-name">{mod?.name ?? fallback}</span>
      {mod && !mod.enabled && <span className="chip">disabled</span>}
    </span>
  );
}

export function ConfigView({
  notify,
  installations,
}: {
  notify: (m: string) => void;
  installations: Installation[];
}) {
  const [standards = [], reloadStandards] = useCached<Standard[]>(
    "standards",
    api.listStandards,
    notify
  );
  const places = useMemo(
    () => instancePlaces("config", installations, standards),
    [installations, standards]
  );
  const [picked, setPicked] = useState<string>();
  const section = pickPlace(places, picked);
  const scope = section.kind === "root" ? null : section.key;
  const isStandard = !!section.std && !section.std.builtin;
  // only an installation's own files can be shared; standards' live in the standard
  const shareScope = isStandard ? null : scope;
  const [overview, reload] = useCached<ConfigOverview>(
    `config:${scope}`,
    () => api.listConfig(scope),
    notify
  );
  const [mods = []] = useCached<Mod[]>(`mods:${scope}`, () => api.listMods(scope), notify);
  const [query, setQuery] = useState("");
  const [open, setOpen] = useState<ConfigFile | null>(null);
  const editorStatus = useRef({ dirty: false, pending: false });
  function canLeaveEditor() {
    const { dirty, pending } = editorStatus.current;
    return !pending && (!dirty || window.confirm("Discard unsaved config changes?"));
  }

  // the Share dialog: a mod's files, with the ones to share ticked
  const [sharing, setSharing] = useState<{ mod?: Mod; files: ConfigFile[]; picked: string[] } | null>(
    null
  );
  useEffect(() => {
    setOpen(null);
    setSharing(null);
  }, [scope]);
  const groupOf = (f: ConfigFile) => allGroups.find((g) => g.files.some((x) => x.path === f.path));
  const shareFile = (f: ConfigFile) => {
    if (canLeaveEditor()) setSharing({ mod: groupOf(f)?.mod, files: groupOf(f)?.files ?? [f], picked: [f.rel] });
  };

  // an installation shows what's standalone; linked files are edited in their standard
  const ownFiles = useMemo(
    () => (overview?.files ?? []).filter((f) => isStandard || !f.linked),
    [overview, isStandard]
  );

  // config/ grouped by the mod each top-level entry belongs to
  const allGroups = useMemo(() => {
    const map = new Map<string, { mod?: Mod; label: string; files: ConfigFile[] }>();
    for (const f of ownFiles) {
      const top = f.rel.split("/")[0];
      const mod = modFor(top, mods);
      const key = mod?.path ?? "";
      if (!map.has(key)) map.set(key, { mod, label: mod?.name ?? "Other configs", files: [] });
      map.get(key)!.files.push(f);
    }
    // matched mods A–Z, the unmatched pile last
    return [...map.values()].sort((a, b) =>
      !a.mod ? 1 : !b.mod ? -1 : a.label.localeCompare(b.label)
    );
  }, [ownFiles, mods]);
  const q = query.toLowerCase();
  const groups = allGroups.map((g) => ({
    ...g,
    files: g.files.filter((f) => f.rel.toLowerCase().includes(q) || g.mod?.name.toLowerCase().includes(q)),
  })).filter((g) => g.files.length > 0);

  const loose = (isStandard ? [] : overview?.loose ?? []).filter(
    (l) => !query || l.name.toLowerCase().includes(query.toLowerCase())
  );
  const total = ownFiles.length;
  const matched = groups.filter((g) => g.mod).length;

  return (
    <>
      <header className="page-head">
        <div>
          <h1>Config</h1>
          <p className="sub">
            {total} config file{total === 1 ? "" : "s"}
            {matched > 0 && ` · ${matched} mod${matched === 1 ? "" : "s"}`}
            {loose.length > 0 && ` · ${loose.length} outside config/`}
          </p>
        </div>
        {overview && (
          <button className="btn" onClick={() => api.revealPath(overview.dir, false).catch((e) => notify(String(e)))}>
            Open Folder
          </button>
        )}
      </header>

      <p className="hint wide more">
        Mods keep their settings in <code>config/</code>, and MIM matches each file to the mod it
        came from where it can — names don't always line up, so some land in "Other".{" "}
        <b>Share</b> moves a mod's config into a standard and links it back, so every installation
        linked to that standard uses the same settings. A few mods
        skip <code>config/</code> and make their own folder in the game folder instead, like{" "}
        <code>journeymap/</code>; those are listed at the bottom.
      </p>

      <PlacePicker places={places} value={section.key} onChange={(key) => {
        if (key !== section.key && canLeaveEditor()) setPicked(key);
      }} />

      <div className="config-layout">
        <section className="config-list">
          <div className="options-toolbar">
            <input
              className="search"
              placeholder="Search configs or mods…"
              value={query}
              onChange={(e) => setQuery(e.target.value)}
            />
          </div>

          {groups.map((g) => {
            const free = g.files.filter((f) => !f.linked);
            const linked = [...new Set(g.files.flatMap((f) => (f.linked ? [f.linked] : [])))];
            return (
              <div key={g.label} className="cfg-group">
                <div className="cfg-head">
                  {g.mod ? (
                    <ModBadge mod={g.mod} fallback={g.label} />
                  ) : (
                    <span className="cfg-mod">
                      <span className="cfg-icon other">?</span>
                      <span className="cfg-mod-name">Other configs</span>
                      <span className="hint">{brief("no matching mod — a library, or a leftover")}</span>
                    </span>
                  )}
                  <span className="cfg-head-end">
                    {linked.map((s) => (
                      <span key={s} className="chip" title={`linked from the "${s}" standard`}>
                        ↔ {s}
                      </span>
                    ))}
                    {shareScope && free.length > 0 && (
                      <button
                        className="cfg-share-btn"
                        onClick={() => {
                          if (canLeaveEditor())
                            setSharing({
                              mod: g.mod,
                              files: g.files,
                              picked: g.mod ? free.map((f) => f.rel) : [],
                            });
                        }}
                      >
                        {LINK} Share
                      </button>
                    )}
                    <span className="count">{g.files.length}</span>
                  </span>
                </div>
                <ul className="cfg-files">
                  {g.files.map((f) => (
                    <li key={f.path} className="cfg-row">
                      <button
                        className={`cfg-file ${open?.path === f.path ? "active" : ""}`}
                        onClick={() => { if (f.path !== open?.path && canLeaveEditor()) setOpen(f); }}
                        title={f.rel}
                      >
                        <span className="cfg-rel">{f.rel}</span>
                        {f.linked && (
                          <span className="chip cfg-linked" title={`linked from the "${f.linked}" standard`}>
                            {LINK} {f.linked}
                          </span>
                        )}
                        <span className="cfg-size">{formatBytes(f.size_bytes)}</span>
                      </button>
                      {shareScope && !f.linked && (
                        <button
                          className="cfg-row-share"
                          title="Share this file through a standard"
                          onClick={() => shareFile(f)}
                        >
                          {LINK}
                        </button>
                      )}
                    </li>
                  ))}
                </ul>
              </div>
            );
          })}
          {overview && total === 0 && (
            <div className="empty">{brief("No config/ folder here yet — mods make one the first time the game runs.")}</div>
          )}

          {loose.length > 0 && (
            <>
              <h3 className="pack-heading">Outside config/</h3>
              <ul className="cfg-loose">
                {loose.map((l) => {
                  const known = LOOSE[norm(l.name)] ?? LOOSE[l.name.toLowerCase()];
                  const mod = modFor(l.name, mods, known?.mod);
                  return (
                    <li key={l.path}>
                      <ModBadge mod={mod} fallback={l.name} />
                      <code className="cfg-rel">
                        {l.name}
                        {l.is_dir ? "/" : ""}
                      </code>
                      <p className="hint">
                        {brief(
                          known?.note ??
                            (mod ? `Made by ${mod.name}.` : "Not something Minecraft makes — probably a mod's.")
                        )}
                      </p>
                      <span className="cfg-size">{formatBytes(l.size_bytes)}</span>
                      <button className="linklike" onClick={() => api.revealPath(l.path).catch((e) => notify(String(e)))}>
                        reveal
                      </button>
                    </li>
                  );
                })}
              </ul>
            </>
          )}
        </section>

        <section className="config-editor">
          {open ? (
            <ConfigEditor
              key={open.path}
              file={open}
              status={editorStatus}
              mod={modFor(open.rel.split("/")[0], mods)}
              notify={notify}
              onSaved={reload}
              onShare={shareScope && !open.linked ? () => shareFile(open) : undefined}
            />
          ) : (
            <div className="empty">Pick a config file to read or edit it.</div>
          )}
        </section>
      </div>

      {sharing && shareScope && (
        <ShareDialog
          installation={shareScope}
          {...sharing}
          standards={standards.filter((s) => !s.builtin)}
          notify={notify}
          onClose={() => setSharing(null)}
          onDone={() => {
            setSharing(null);
            setOpen(null);
            reload();
            reloadStandards();
          }}
        />
      )}
    </>
  );
}

function ConfigEditor({
  file,
  mod,
  notify,
  onSaved,
  onShare,
  status,
}: {
  file: ConfigFile;
  mod?: Mod;
  notify: (m: string) => void;
  onSaved: () => void;
  onShare?: () => void;
  status: { current: { dirty: boolean; pending: boolean } };
}) {
  const [text, setText] = useState<string | null>(null);
  const [draft, setDraft] = useState("");
  const saving = useRef(false);
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const editable = canDiff(file.rel);
  const nbt = NBT.test(file.rel); // shown as JSON, not editable

  useEffect(() => {
    if (!editable) return;
    let current = true;
    setText(null);
    setError(null);
    api
      .readConfig(file.path)
      .then((t) => {
        if (!current) return;
        setText(t);
        setDraft(t);
      })
      .catch((e) => { if (current) setError(String(e)); });
    return () => { current = false; };
  }, [file.path, editable]);

  const dirty = text !== null && draft !== text;
  useLayoutEffect(() => {
    status.current = { dirty, pending };
    return () => { status.current = { dirty: false, pending: false }; };
  }, [status, dirty, pending]);
  // .json that parsed when opened must still parse; some mods write comments
  // into .json (and json5/jsonc allow them), so those are left alone
  const jsonError = useMemo(
    () => (/\.json$/i.test(file.rel) && dirty && !parses(text) ? parses(draft) : null),
    [draft, dirty, text, file.rel]
  );

  async function save() {
    if (saving.current || text === null) return;
    saving.current = true;
    setPending(true);
    try {
      await api.writeConfig(file.path, draft, text);
      setText(draft);
      notify(`Saved ${file.rel}`);
      onSaved();
    } catch (e) {
      notify(String(e));
    } finally {
      saving.current = false;
      setPending(false);
    }
  }

  return (
    <div className="cfg-editor">
      <div className="cfg-editor-head">
        <div>
          <div className="mod-name">{file.rel.split("/").pop()}</div>
          <div className="mod-meta">
            {mod && <span>{mod.name}</span>}
            <span className="mod-file">config/{file.rel}</span>
            <span>{formatBytes(file.size_bytes)}</span>
            <span>changed {timeAgo(new Date(file.modified * 1000).toISOString())}</span>
            {file.linked && (
              <span className="cfg-linked-note">
                {LINK} from "{file.linked}" · edits reach every installation linked to it
              </span>
            )}
          </div>
        </div>
        <span className="row-inline">
          {onShare && (
            <button className="cfg-share-btn" onClick={onShare}>
              {LINK} Share
            </button>
          )}
          <button className="linklike" onClick={() => api.revealPath(file.path).catch((e) => notify(String(e)))}>
            reveal
          </button>
        </span>
      </div>
      {!editable ? (
        <div className="empty">{brief("Not a text file — reveal it to open it elsewhere.")}</div>
      ) : error ? (
        <div className="empty">{error}</div>
      ) : text === null ? null : (
        <>
          <textarea
            className="cfg-text"
            value={draft}
            readOnly={nbt || pending}
            spellCheck={false}
            onChange={(e) => setDraft(e.target.value)}
            onKeyDown={(e) => {
              if ((e.metaKey || e.ctrlKey) && e.key === "s") {
                e.preventDefault();
                if (dirty && !jsonError) save();
              }
            }}
          />
          {dirty && (
            <div className="save-bar">
              <span>Unsaved changes</span>
              {jsonError ? (
                <span className="hint bad">Not valid JSON: {jsonError}</span>
              ) : (
                <span className="hint">close Minecraft first or the mod may overwrite them · ⌘S</span>
              )}
              <button className="linklike" onClick={() => setDraft(text)}>
                revert
              </button>
              <button className="btn primary" onClick={save} disabled={!!jsonError || pending}>
                Save
              </button>
            </div>
          )}
        </>
      )}
    </div>
  );
}

/**
 * Pick files and a standard: the files move into the standard and are linked
 * back, so every installation linked to that standard uses the same copy.
 */
function ShareDialog({
  installation,
  mod,
  files,
  picked: initial,
  standards,
  notify,
  onClose,
  onDone,
}: {
  installation: string;
  mod?: Mod;
  files: ConfigFile[];
  picked: string[];
  standards: Standard[];
  notify: (m: string) => void;
  onClose: () => void;
  onDone: () => void;
}) {
  const [picked, setPicked] = useState(new Set(initial));
  const [std, setStd] = useState<string | null>(standards[0]?.name ?? null);
  // a standard typed in here, made when Share is clicked
  const [fresh, setFresh] = useState<string | null>(null);
  const [naming, setNaming] = useState<string | null>(standards.length ? null : "");
  const [busy, setBusy] = useState(false);
  const [diffing, setDiffing] = useState<string | null>(null);
  // resolved files, written only by Share; picking another standard or unticking drops them
  const [drafts, setDrafts] = useState<Record<string, ResolveDraft>>({});
  useEffect(() => setDrafts((d) => Object.fromEntries(Object.entries(d).filter(([r]) => picked.has(r)))), [picked]);
  const free = files.filter((f) => !f.linked);
  const rels = [...picked];
  const activeStd = naming !== null ? (naming.trim() || null) : std;
  const chosen = activeStd
    ? standards.find((s) => s.name.toLowerCase() === activeStd.toLowerCase())
    : undefined;
  const targetStd = chosen?.name ?? activeStd;
  useEffect(() => {
    if (targetStd) setDrafts({});
  }, [targetStd]);
  // files the standard already has: its copy wins
  const [had, setHad] = useState<string[]>([]);
  const relsKey = rels.join("\n");
  useEffect(() => {
    let current = true;
    setHad([]);
    if (chosen) api.standardHas(chosen.name, rels.map((r) => `config/${r}`)).then((files) => { if (current) setHad(files); }).catch(() => {});
    return () => { current = false; };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [chosen?.name, relsKey]);
  const inWay = rels.filter((r) => had.includes(`config/${r}`));
  const resolved = inWay.flatMap((r) => drafts[r] ?? []);

  function commitName() {
    const n = naming?.trim();
    setNaming(null);
    if (!n) return;
    const match = standards.find((s) => s.name.toLowerCase() === n.toLowerCase());
    if (!match) setFresh(n);
    setStd(match?.name ?? n);
  }

  async function share() {
    if (!targetStd || !rels.length) return;
    setBusy(true);
    try {
      // first, while both copies are still there: sharing keeps the standard's copy
      await api.writeMerged(...resolved);
      if (!chosen) await api.createStandard(targetStd);
      const blocked = await api.shareConfig(installation, targetStd, rels, inWay.length > 0);
      if (blocked.length && !inWay.length) {
        notify(`"${targetStd}" already has ${blocked.join(", ")} — pick again to use its copy`);
        return onDone();
      }
      notify(
        `Shared ${rels.length === 1 ? rels[0] : `${rels.length} files`} through "${targetStd}"` +
          (inWay.length ? ` · ${installation}'s own ${inWay.length === 1 ? "copy" : "copies"} moved to Trash` : "") +
          (resolved.length ? ` · ${resolved.length} resolved` : "")
      );
      onDone();
    } catch (e) {
      notify(String(e));
    } finally {
      setBusy(false);
    }
  }

  const card = (s: Standard, sub: string) => (
    <button
      key={s.name}
      className={`place ${std === s.name ? "active" : ""}`}
      onClick={() => setStd(s.name)}
    >
      <StandardAvatar s={s} />
      <span className="place-text">
        <span className="place-label">{s.name}</span>
        <span className="place-sub">{sub}</span>
      </span>
    </button>
  );

  return (
    <>
    <Modal className="share-dialog" label="Share configs" locked={busy} onClose={onClose}>
      <div className="share-body">
        <header className="share-head">
          <span
            className="cfg-icon big"
            style={mod?.icon ? { backgroundImage: `url(${mod.icon})` } : undefined}
          >
            {!mod?.icon && LINK}
          </span>
          <div>
            <h2>Share {mod ? `${mod.name} settings` : "configs"}</h2>
            <p className="hint">
              Installations linked to a standard all use one copy
              <span className="more"> — change it in one, it changes in all of them. Their other configs stay
              their own.</span>
            </p>
          </div>
        </header>

        <div className="share-label">
          Files
          {free.length > 1 && (
            <button
              className="linklike"
              onClick={() =>
                setPicked(new Set(picked.size === free.length ? [] : free.map((f) => f.rel)))
              }
            >
              {picked.size === free.length ? "none" : "all"}
            </button>
          )}
        </div>
        <div className="share-files">
          {files.map((f) => (
            <label
              key={f.path}
              className={`share-file ${picked.has(f.rel) ? "on" : ""} ${f.linked ? "done" : ""}`}
            >
              <input
                type="checkbox"
                disabled={!!f.linked}
                checked={picked.has(f.rel) || !!f.linked}
                onChange={() => {
                  const next = new Set(picked);
                  next.has(f.rel) ? next.delete(f.rel) : next.add(f.rel);
                  setPicked(next);
                }}
              />
              <span className="share-rel">{f.rel}</span>
              {f.linked ? (
                <span className="chip cfg-linked">
                  {LINK} {f.linked}
                </span>
              ) : (
                <span className="cfg-size">{formatBytes(f.size_bytes)}</span>
              )}
            </label>
          ))}
        </div>

        <div className="share-label">Standard</div>
        <div className="places share-stds">
          {standards.map((s) =>
            card(
              s,
              s.installations.length
                ? `${plural(s.installations.length, "installation")}`
                : "not linked yet"
            )
          )}
          {fresh && card({ name: fresh, path: "", builtin: false, installations: [], linked: {}, entries: [], images: [] }, "new")}
          {naming === null ? (
            <button className="place toggle share-new" onClick={() => setNaming("")}>
              <span className="ava">+</span>
              <span className="place-label">New standard</span>
            </button>
          ) : (
            <span className="place active share-new">
              <span className="ava">+</span>
              <input
                className="share-name"
                autoFocus
                placeholder="Name it, e.g. PvP"
                value={naming}
                onChange={(e) => setNaming(e.target.value)}
                onBlur={commitName}
                onKeyDown={(e) => {
                  if (e.key === "Enter") commitName();
                  if (e.key === "Escape") {
                    e.preventDefault();
                    e.stopPropagation();
                    setNaming(null);
                  }
                }}
              />
            </span>
          )}
        </div>

        {inWay.length > 0 && (
          <p className="share-note">
            "{targetStd}" already has {inWay.map((r) => <code key={r}>{r}</code>)}. Its copy will be used
            here, and {installation}'s own goes to the Trash.{" "}
            {inWay.filter(canDiff).map((r) => (
              <button key={r} className={`btn small ${drafts[r] ? "primary" : ""}`} onClick={() => setDiffing(r)}>
                {drafts[r] ? `${r} resolved · ${drafts[r].changes}` : `Resolve ${r}`}
              </button>
            ))}
          </p>
        )}

        <footer className="share-foot">
          <button className="btn" onClick={onClose} disabled={busy}>
            Cancel
          </button>
          <button className="btn primary" onClick={share} disabled={!targetStd || !rels.length || busy}>
            {!rels.length
              ? "Pick a file"
              : !targetStd
                ? "Pick a standard"
                : resolved.length
                  ? `Share and save ${resolved.length} resolved`
                  : inWay.length === rels.length
                  ? `Use ${targetStd}'s copy`
                  : `Share ${plural(rels.length, "file")} to ${targetStd}`}
          </button>
        </footer>
      </div>
    </Modal>
    {diffing && chosen && (
      <ResolveDialog
        dest={`config/${diffing}`}
        into={stdKey(chosen)}
        from={installation}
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
