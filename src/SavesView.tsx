import { useState } from "react";
import { open as openDialog, save as saveDialog } from "@tauri-apps/plugin-dialog";
import { api, beginFileOperation, formatBytes, hasFileOperation, okToChangeShared, timeAgo, Installation, Standard, World, WorldDetails } from "./api";
import { PlacePicker, scopeName, sharedPlaces } from "./Places";
import { Drawer } from "./Modal";
import { useCached, useConfirm } from "./hooks";

const MODES = ["Survival", "Creative", "Adventure", "Spectator"];

function modeLabel(w: World): string {
  if (w.hardcore) return "Hardcore";
  return w.game_mode == null ? "Unknown" : (MODES[w.game_mode] ?? "Unknown");
}

const PART_NOTES: Record<string, string> = {
  region: "Overworld terrain",
  "DIM-1": "The Nether",
  DIM1: "The End",
  entities: "Mobs & item frames",
  poi: "Villager points of interest",
  playerdata: "Player inventories",
  advancements: "Advancement progress",
  stats: "Statistics",
  datapacks: "Data packs",
  data: "Maps, raids, scoreboards",
  "level.dat": "World settings",
  "level.dat_old": "Previous settings backup",
  "icon.png": "World icon",
  "session.lock": "Open-world lock",
};

export function SavesView({
  notify,
  installations,
}: {
  notify: (m: string) => void;
  installations: Installation[];
}) {
  const [worlds = [], reload] = useCached<World[]>("saves", api.listSaves, notify);
  const [location, setLocation] = useState("all");
  const [open, setOpen] = useState<World | null>(null);
  const [importing, setImporting] = useState(false);

  const [standards = [], reloadStandards] = useCached<Standard[]>("standards", api.listStandards, notify);
  const shown = worlds.filter((w) => location === "all" || w.location === location);
  const total = worlds.reduce((n, w) => n + w.size_bytes, 0);
  // imports land in the location being viewed ("all" → shared saves)
  const target = location === "all" ? "Shared" : location;

  async function importWorld(kind: "folder" | "zip") {
    if (importing || hasFileOperation()) return;
    const end = beginFileOperation();
    setImporting(true);
    try {
      const src = await openDialog({
        title: `Import a world into ${scopeName(target)}`,
        directory: kind === "folder",
        multiple: false,
        filters: kind === "zip" ? [{ name: "World zip", extensions: ["zip"] }] : undefined,
      });
      if (typeof src !== "string") return;
      const name = await api.importWorld(src, target === "Shared" ? null : target);
      notify(`Imported “${name}” into ${scopeName(target)}`);
      reload();
      reloadStandards();
    } catch (e) {
      notify(String(e));
    } finally {
      end();
      setImporting(false);
    }
  }

  return (
    <>
      <header className="page-head">
        <div>
          <h1>Saves</h1>
          <p className="sub">
            {worlds.length} world{worlds.length === 1 ? "" : "s"} · {formatBytes(total)}
          </p>
        </div>
        <div className="row-inline">
          <button className="btn" disabled={importing} onClick={() => importWorld("zip")}>
            Import .zip…
          </button>
          <button className="btn primary" disabled={importing} onClick={() => importWorld("folder")}>
            {importing ? "Importing…" : "+ Import World"}
          </button>
        </div>
      </header>

      <p className="hint wide">
        <b>Shared</b> worlds live in <code>minecraft/saves</code> and show up in every
        linked installation.<span className="more"> Installations that aren't linked keep their own saves.</span>
      </p>

      <PlacePicker
        places={sharedPlaces("saves", installations, standards, (l) =>
          worlds.filter((w) => w.location === l).length
        )}
        value={location}
        onChange={setLocation}
      />

      <div className="grid worlds">
        {shown.map((w) => (
          <button className="card world-card" key={w.path} onClick={(e) => {
            e.currentTarget.focus();
            setOpen(w);
          }}>
            <div
              className="world-icon"
              style={w.icon ? { backgroundImage: `url(${w.icon})` } : undefined}
            >
              {!w.icon && <span>{w.name[0]}</span>}
            </div>
            <div className="card-body">
              <div className="card-name" title={w.name}>
                {w.name}
              </div>
              <div className="card-meta">
                {w.version && <code>{w.version}</code>}
                <span className={`chip mode-${modeLabel(w).toLowerCase()}`}>{modeLabel(w)}</span>
              </div>
              <div className="card-meta">
                <span>
                  {w.last_played ? timeAgo(new Date(w.last_played).toISOString()) : "never played"}
                </span>
                <span>{formatBytes(w.size_bytes)}</span>
              </div>
              {w.location !== "Shared" && <div className="world-loc">{scopeName(w.location)}</div>}
            </div>
          </button>
        ))}
        {worlds.length > 0 && shown.length === 0 && <div className="empty">No worlds here.</div>}
        {worlds.length === 0 && <div className="empty">No worlds yet.</div>}
      </div>

      {open && (
        <WorldDrawer
          world={open}
          notify={notify}
          onClose={() => setOpen(null)}
          onDeleted={() => {
            setOpen(null);
            reload();
          }}
        />
      )}
    </>
  );
}

function WorldDrawer({
  world: w,
  notify,
  onClose,
  onDeleted,
}: {
  world: World;
  notify: (m: string) => void;
  onClose: () => void;
  onDeleted: () => void;
}) {
  const { armed, confirm } = useConfirm(notify);

  const [busy, setBusy] = useState(false);

  async function backup() {
    if (busy) return;
    setBusy(true);
    try {
      const day = new Date().toISOString().slice(0, 10);
      const dest = await saveDialog({
        title: `Back up ${w.name}`,
        defaultPath: `${w.folder} ${day}.zip`,
        filters: [{ name: "Zip", extensions: ["zip"] }],
      });
      if (!dest) return;
      notify("Zipping…");
      await api.backupWorld(w.path, dest);
      notify(`Backed up ${w.name}`);
    } catch (e) {
      notify(String(e));
    } finally {
      setBusy(false);
    }
  }

  const [details] = useCached<WorldDetails>(
    `world:${w.path}`,
    () => api.worldDetails(w.path),
    notify
  );
  const biggest = details?.parts[0]?.size_bytes || 1;

  return (
    <Drawer className="" sidebarToggle={null} label={w.name} locked={busy} onClose={onClose}>
      <div className="drawer-hero">
        <div
          className="world-icon big"
          style={w.icon ? { backgroundImage: `url(${w.icon})` } : undefined}
        >
          {!w.icon && <span>{w.name[0]}</span>}
        </div>
        <div>
          <h2 className="drawer-title">{w.name}</h2>
          <code>{w.folder}</code>
        </div>
        <button className="linklike drawer-close" disabled={busy} onClick={onClose}>
          close
        </button>
      </div>

      <dl className="facts">
        <dt>Mode</dt>
        <dd>
          <span className={`chip mode-${modeLabel(w).toLowerCase()}`}>{modeLabel(w)}</span>
          {w.cheats && <span className="chip">cheats on</span>}
        </dd>
        <dt>Version</dt>
        <dd>{w.version ?? "unknown"}</dd>
        <dt>Last played</dt>
        <dd>
          {w.last_played
            ? new Date(w.last_played).toLocaleString(undefined, {
                dateStyle: "medium",
                timeStyle: "short",
              })
            : "never"}
        </dd>
        <dt>Seed</dt>
        <dd>
          {w.seed ? (
            <button
              className="seed"
              disabled={busy}
              title="Copy seed"
              onClick={() =>
                navigator.clipboard.writeText(w.seed!).then(() => notify("Seed copied")).catch((e) => notify(String(e)))
              }
            >
              {w.seed}
            </button>
          ) : (
            "unknown"
          )}
        </dd>
        <dt>Lives in</dt>
        <dd>{w.location === "Shared" ? "Shared saves (all linked installations)" : scopeName(w.location)}</dd>
        <dt>Players</dt>
        <dd>{details ? details.players : "…"}</dd>
        <dt>Size</dt>
        <dd>{formatBytes(w.size_bytes)}</dd>
      </dl>

      <h3 className="drawer-h">What's inside</h3>
      <ul className="parts">
        {details?.parts.map((p) => (
          <li key={p.name}>
            <div className="part-row">
              <span className="part-name">
                {p.name}
                {p.is_dir ? "/" : ""}
              </span>
              <span className="part-note">{PART_NOTES[p.name] ?? ""}</span>
              <span className="pack-size">{formatBytes(p.size_bytes)}</span>
            </div>
            <div className="part-bar">
              <span style={{ width: `${(p.size_bytes / biggest) * 100}%` }} />
            </div>
          </li>
        ))}
      </ul>

      {details && details.datapacks.length > 0 && (
        <>
          <h3 className="drawer-h">Data packs</h3>
          <ul className="pack-list">
            {details.datapacks.map((d) => (
              <li key={d}>
                <span className="pack-name">{d}</span>
              </li>
            ))}
          </ul>
        </>
      )}

      <div className="drawer-actions">
        <button className="btn" disabled={busy} onClick={() => api.revealPath(w.path, false).catch((e) => notify(String(e)))}>
          Open in Finder
        </button>
        <button className="btn" disabled={busy} onClick={backup}>
          Back up as .zip…
        </button>
        <button
          className="btn danger"
          disabled={busy}
          onClick={() =>
            confirm("delete", async () => {
              setBusy(true);
              try {
                if (!(await okToChangeShared([w.path], `Deleting ${w.name}`))) return `Kept ${w.name}`;
                await api.trashItem(w.path);
                onDeleted();
                return `Moved ${w.name} to Trash`;
              } finally {
                setBusy(false);
              }
            })
          }
        >
          {armed === "delete" ? "Sure?" : "Delete"}
        </button>
      </div>
    </Drawer>
  );
}
