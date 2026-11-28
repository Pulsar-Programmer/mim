import { MouseEvent as RMouseEvent, PointerEvent as RPointerEvent, useEffect, useMemo, useRef, useState } from "react";
import { api, Installation, Ping, Server, ServerList, Standard } from "./api";
import { instancePlaces, pickPlace, PlacePicker } from "./Places";
import { brief } from "./settings";
import { useCached, useConfirm } from "./hooks";

// pings survive view switches; refresh re-pings
const pings = new Map<string, Ping | "offline">();
const pingRequests = new Map<string, symbol>();
const noServers: Server[] = [];
const bulkRemoveKey = "bulk-remove";
let serverWrite: Promise<void> | null = null;
let serverWriteVersion = 0;

function iconSrc(s: Server, ping?: Ping | "offline"): string | null {
  if (ping && ping !== "offline" && ping.favicon) return ping.favicon;
  return s.icon ? `data:image/png;base64,${s.icon}` : null;
}

function Bars({ ms }: { ms: number }) {
  const level = ms < 80 ? 5 : ms < 150 ? 4 : ms < 250 ? 3 : ms < 500 ? 2 : 1;
  return (
    <span className="bars" title={`${ms} ms`}>
      {[1, 2, 3, 4, 5].map((i) => (
        <span key={i} className={i <= level ? "on" : ""} style={{ height: 3 + i * 2 }} />
      ))}
    </span>
  );
}

const same = (a: Server, b: Server) => a.ip.trim().toLowerCase() === b.ip.trim().toLowerCase();

function moved<T>(list: T[], from: number, to: number): T[] {
  const next = [...list];
  next.splice(to, 0, ...next.splice(from, 1));
  return next;
}

function rowKeys(path: string | undefined, servers: Server[]): string[] {
  const seen = new Map<string, number>();
  return servers.map((s) => {
    const entry = JSON.stringify([path, s.name, s.ip, s.icon, s.accept_textures, s.hidden]);
    const n = seen.get(entry) ?? 0;
    seen.set(entry, n + 1);
    return `${entry}#${n}`;
  });
}

type Drag = { from: number; to: number; dy: number; height: number };

function rowShift(i: number, d: Drag): number {
  if (i === d.from) return d.dy;
  if (d.from < i && i <= d.to) return -d.height;
  if (d.to <= i && i < d.from) return d.height;
  return 0;
}

export function ServersView({
  notify,
  installations,
}: {
  notify: (m: string) => void;
  installations: Installation[];
}) {
  const [lists = [], reload] = useCached<ServerList[]>("servers", api.listServers, notify);
  const [selected, setSelected] = useState<string>();
  const [, bump] = useState(0);
  const [form, setForm] = useState<{ index: number | null; name: string; ip: string } | null>(
    null
  );
  const [drag, setDrag] = useState<Drag | null>(null);
  // shows a reorder immediately, until the saved list comes back
  const [pending, setPending] = useState<{ path: string; servers: Server[] } | null>(null);
  const [busy, setBusy] = useState(() => serverWrite !== null);
  const [needsRefresh, setNeedsRefresh] = useState(false);
  const listEl = useRef<HTMLUListElement>(null);
  const refocus = useRef<number | null>(null);
  const [picked, setPicked] = useState<Set<string>>(() => new Set());
  const lastClicked = useRef<string | null>(null);
  const allCheckRef = useRef<HTMLInputElement>(null);

  const [standards = [], reloadStandards] = useCached<Standard[]>("standards", api.listStandards, notify);
  const keyOf = (l: ServerList) => l.installation ?? "";
  const places = instancePlaces("servers.dat", installations, standards, (i) => {
    const n = lists.find((l) => l.installation === i.name)?.servers.length ?? 0;
    return `${n} server${n === 1 ? "" : "s"}`;
  });
  const section = pickPlace(places, selected);
  const list = lists.find((l) => keyOf(l) === section.key);
  const editingDisabled = busy || needsRefresh || !!list?.error;
  const sharers = (section.members ?? []).map((m) => m.name);
  const nameOf = (l: ServerList) => places.find((p) => p.key === keyOf(l))?.label ?? l.label;
  const others = lists.filter((l) => l !== list && places.some((p) => p.key === keyOf(l)));
  const servers = pending && pending.path === list?.path ? pending.servers : (list?.servers ?? noServers);
  const keys = useMemo(() => rowKeys(list?.path, servers), [list?.path, servers]);
  const { armed, confirm, disarm } = useConfirm(notify);

  const validKeys = new Set(keys);
  const pickedKeys = new Set([...picked].filter((k) => validKeys.has(k)));
  const pickedServers = servers.filter((_, i) => pickedKeys.has(keys[i]));
  const allSelected = servers.length > 0 && pickedServers.length === servers.length;
  const someSelected = pickedServers.length > 0 && !allSelected;

  useEffect(() => {
    if (allCheckRef.current) allCheckRef.current.indeterminate = someSelected;
  }, [someSelected]);

  useEffect(() => {
    if (pickedServers.length === 0 || drag || busy) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") clearPicked();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [pickedServers.length, drag, busy]);

  useEffect(() => {
    // A write can outlive this view if the user navigates away and back.
    if (serverWrite) {
      serverWrite.then(reload).then((loaded) => {
        setNeedsRefresh(!loaded);
        setBusy(false);
      });
    } else {
      setBusy(false);
    }
  }, [reload]);

  useEffect(() => {
    if (refocus.current == null) return;
    listEl.current?.querySelectorAll<HTMLElement>(".server-grip")[refocus.current]?.focus();
    refocus.current = null;
  }, [servers]);

  function pingAll(force = false) {
    for (const s of list?.servers ?? []) {
      if (!force && pings.has(s.ip)) continue;
      const request = Symbol();
      pingRequests.set(s.ip, request);
      pings.delete(s.ip);
      api
        .pingServer(s.ip)
        .catch(() => "offline" as const)
        .then((p) => {
          if (pingRequests.get(s.ip) !== request) return;
          pingRequests.delete(s.ip);
          pings.set(s.ip, p);
        })
        .finally(() => bump((n) => n + 1));
    }
    bump((n) => n + 1);
  }
  const addresses = list?.servers.map((s) => s.ip).join("\n");
  useEffect(() => pingAll(), [list?.path, addresses]);

  const cancelDrag = useRef<(() => void) | null>(null);
  useEffect(() => () => cancelDrag.current?.(), []);

  function mutate(run: () => Promise<string>, recovery = false) {
    if (busy || needsRefresh || serverWrite || (list?.error && !recovery)) return;
    setBusy(true);
    serverWriteVersion++;
    disarm(bulkRemoveKey);
    // Keep the guard through reload so another action can't write an old list back.
    serverWrite = Promise.resolve()
      .then(run)
      .then(notify, (e) => notify(String(e)))
      .then(reload)
      .then((loaded) => setNeedsRefresh(!loaded))
      .finally(() => {
        serverWrite = null;
        setPending(null);
        setBusy(false);
        reloadStandards();
      });
    return serverWrite;
  }

  function save(next: Server[], msg: string, target = list, onSaved?: () => void) {
    if (!target) return;
    return mutate(async () => {
      await api.writeServers(target.installation, next, target.servers);
      onSaved?.();
      return msg;
    });
  }

  function reorder(from: number, to: number) {
    if (!list || from === to || editingDisabled || serverWrite) return;
    const next = moved(servers, from, to);
    const previousAnchor = lastClicked.current;
    const previousPicked = picked;
    const movedKeys = moved(keys, from, to);
    const nextKeys = rowKeys(list.path, next);
    // Carry the selection even when two entries match in every field.
    setPicked(new Set(nextKeys.filter((_, i) => pickedKeys.has(movedKeys[i]))));
    lastClicked.current = nextKeys[movedKeys.indexOf(previousAnchor ?? "")] ?? null;
    setForm(null);
    setPending({ path: list.path, servers: next });
    return mutate(async () => {
      try {
        await api.writeServers(list.installation, next, list.servers);
      } catch (e) {
        setPicked(previousPicked);
        lastClicked.current = previousAnchor;
        throw e;
      }
      return "Reordered";
    });
  }

  function setArchived(s: Server, archived: boolean) {
    if (!list) return;
    return mutate(async () => {
      setForm(null);
      await api.setServerArchived(list.installation, s, archived);
      clearPicked();
      return archived ? `Archived ${s.name}` : `Restored ${s.name}`;
    });
  }

  function clearPicked() {
    disarm(bulkRemoveKey);
    setPicked(new Set());
    lastClicked.current = null;
  }

  function toggleAll() {
    disarm(bulkRemoveKey);
    setPicked(allSelected ? new Set() : new Set(keys));
    lastClicked.current = null;
  }

  function toggleRow(i: number, e: RMouseEvent<HTMLInputElement>) {
    disarm(bulkRemoveKey);
    const key = keys[i];
    const anchor = lastClicked.current == null ? -1 : keys.indexOf(lastClicked.current);
    if (e.shiftKey && anchor >= 0) {
      const a = Math.min(anchor, i);
      const b = Math.max(anchor, i);
      const next = new Set(pickedKeys);
      for (let idx = a; idx <= b; idx++) next.add(keys[idx]);
      setPicked(next);
    } else {
      const next = new Set(pickedKeys);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      setPicked(next);
      lastClicked.current = key;
    }
  }

  function archivePicked() {
    if (!list || pickedServers.length === 0) return;
    return mutate(async () => {
      setForm(null);
      await api.setServersArchived(list.installation, pickedServers, true);
      clearPicked();
      return `Archived ${pickedServers.length} server${pickedServers.length === 1 ? "" : "s"}`;
    });
  }

  function copyPickedTo(key: string) {
    const target = lists.find((l) => keyOf(l) === key);
    if (!target || pickedServers.length === 0) return;
    const name = nameOf(target);
    const toCopy = pickedServers.filter((s) => !target.servers.some((t) => same(t, s)));
    if (toCopy.length === 0) {
      return notify(
        `${name} already has ${pickedServers.length === 1 ? pickedServers[0].name : "all selected servers"}`
      );
    }
    return save(
      [...target.servers, ...toCopy],
      `Copied ${toCopy.length} server${toCopy.length === 1 ? "" : "s"} to ${name}`,
      target,
      clearPicked
    );
  }

  function removePicked() {
    if (!list || pickedServers.length === 0) return;
    const remaining = servers.filter((_, i) => !pickedKeys.has(keys[i]));
    const count = pickedServers.length;
    setForm(null);
    return save(
      remaining,
      brief(`Removed ${count} server${count === 1 ? "" : "s"} — they're still in the backup`),
      list,
      clearPicked
    );
  }

  function copyPickedAddresses() {
    if (pickedServers.length === 0) return;
    const text = pickedServers.map((s) => s.ip).join("\n");
    navigator.clipboard
      .writeText(text)
      .then(() => notify(`Copied ${pickedServers.length} address${pickedServers.length === 1 ? "" : "es"}`))
      .catch((e) => notify(String(e)));
  }

  function startDrag(e: RPointerEvent<HTMLLIElement>, from: number) {
    if (editingDisabled || serverWrite) return;
    if (e.button !== 0 || (e.target as Element).closest("button:not(.server-grip), select, code, input, label")) return;
    const rows = Array.from(listEl.current?.children ?? []) as HTMLElement[];
    const scroller = listEl.current?.closest<HTMLElement>(".content");
    if (rows.length < 2 || !scroller) return;
    cancelDrag.current?.();
    const boxes = rows.map((r) => r.getBoundingClientRect());
    const mids = boxes.map((b) => b.top + b.height / 2);
    const minDy = boxes[0].top - boxes[from].top;
    const maxDy = boxes[boxes.length - 1].bottom - boxes[from].bottom;
    const startY = e.clientY;
    const startScroll = scroller.scrollTop;
    const version = serverWriteVersion;
    let y = startY;
    let to = from;
    let frame = 0;

    const tick = () => {
      const edge = scroller.getBoundingClientRect();
      if (y < edge.top + 48) scroller.scrollTop -= 8;
      else if (y > edge.bottom - 48) scroller.scrollTop += 8;
      const dy = Math.min(maxDy, Math.max(minDy, y - startY + scroller.scrollTop - startScroll));
      const center = mids[from] + dy;
      // rows differ in height, so a row pinned to either end must still take that slot
      to = dy >= maxDy ? rows.length - 1 : dy <= minDy ? 0 : mids.filter((m, i) => i !== from && m < center).length;
      setDrag({ from, to, dy, height: boxes[from].height });
      frame = requestAnimationFrame(tick);
    };
    const onMove = (ev: PointerEvent) => {
      y = ev.clientY;
      if (!frame && Math.abs(y - startY) > 4) frame = requestAnimationFrame(tick);
    };
    const finish = (commit: boolean) => {
      cancelDrag.current = null;
      window.removeEventListener("pointermove", onMove);
      window.removeEventListener("pointerup", onUp);
      window.removeEventListener("pointercancel", onCancel);
      window.removeEventListener("keydown", onKey);
      cancelAnimationFrame(frame);
      setDrag(null);
      if (commit && frame && version === serverWriteVersion) reorder(from, to);
    };
    const onUp = () => finish(true);
    const onCancel = () => finish(false);
    const onKey = (ev: KeyboardEvent) => ev.key === "Escape" && finish(false);
    cancelDrag.current = onCancel;
    window.addEventListener("pointermove", onMove);
    window.addEventListener("pointerup", onUp);
    window.addEventListener("pointercancel", onCancel);
    window.addEventListener("keydown", onKey);
  }

  function submitForm() {
    if (!form || !list || editingDisabled) return;
    const original = form.index == null ? undefined : servers[form.index];
    const entry: Server = {
      icon: null,
      accept_textures: null,
      hidden: false,
      ...original,
      name: form.name.trim() || "Minecraft Server",
      ip: form.ip.trim(),
    };
    if (!entry.ip) return notify("Give it an address");
    const next = [...servers];
    if (form.index == null) next.push(entry);
    else next[form.index] = entry;
    setForm(null);
    save(next, form.index == null ? `Added ${entry.name}` : `Updated ${entry.name}`, list, clearPicked);
  }

  function copyTo(s: Server, key: string) {
    const target = lists.find((l) => keyOf(l) === key);
    if (!target) return;
    const name = nameOf(target);
    if (target.servers.some((t) => same(t, s))) return notify(`${name} already has ${s.name}`);
    save([...target.servers, s], `Copied ${s.name} to ${name}`, target);
  }

  const backupOnly = list
    ? list.backup.filter((b) => ![...servers, ...list.archived].some((s) => same(s, b)))
    : [];

  return (
    <>
      <header className="page-head">
        <div>
          <h1>Servers</h1>
          <p className="sub">servers.dat, per game folder</p>
        </div>
        <div className="row-inline">
          <button className="btn" disabled={busy} onClick={async () => {
            if (needsRefresh) {
              setBusy(true);
              setNeedsRefresh(!(await reload()));
              setBusy(false);
            }
            pingAll(true);
          }}>
            Refresh
          </button>
          <button className="btn primary" disabled={editingDisabled} onClick={() => setForm({ index: null, name: "", ip: "" })}>
            + Add Server
          </button>
        </div>
      </header>

      <PlacePicker
        places={places}
        value={section.key}
        onChange={(k) => {
          setSelected(k);
          setForm(null);
          clearPicked();
        }}
      />
      <div className="options-layout">

        <section className="options-editor">
          {sharers.length > 0 && (
            <p className="hint">
              Used by <b>{sharers.join(", ")}</b> — changes here apply to all of them.
            </p>
          )}
          {form && (
            <div className="server-form">
              <input
                className="search"
                placeholder="Server name"
                value={form.name}
                onChange={(e) => setForm({ ...form, name: e.target.value })}
                autoFocus
              />
              <input
                className="search mono"
                placeholder="play.example.net:25565"
                value={form.ip}
                onChange={(e) => setForm({ ...form, ip: e.target.value })}
                onKeyDown={(e) => {
                  if (e.key === "Enter" && !editingDisabled) submitForm();
                }}
              />
              <button className="btn primary" disabled={editingDisabled} onClick={submitForm}>
                {form.index == null ? "Add" : "Save"}
              </button>
              <button className="linklike" onClick={() => setForm(null)}>
                cancel
              </button>
            </div>
          )}

          {servers.length > 0 && (
            <div className="server-toolbar">
              <label className="inline-check">
                <input ref={allCheckRef} type="checkbox" checked={allSelected} disabled={busy} onChange={toggleAll} />
                Select all
              </label>
              {pickedServers.length > 0 && (
                <span className="hint">
                  {pickedServers.length} of {servers.length} selected
                </span>
              )}
            </div>
          )}

          <ul ref={listEl} className={`server-list${drag ? " dragging" : ""}`}>
            {servers.map((s, i) => {
              const p = pings.get(s.ip);
              const icon = iconSrc(s, p);
              const shift = drag ? rowShift(i, drag) : 0;
              const isPicked = pickedKeys.has(keys[i]);
              return (
                <li
                  key={keys[i]}
                  className={`server${drag?.from === i ? " lifted" : ""}${isPicked ? " selected" : ""}`}
                  style={shift ? { transform: `translateY(${shift}px)` } : undefined}
                  onPointerDown={(e) => startDrag(e, i)}
                >
                  <button
                    className="server-grip"
                    aria-label={`Reorder ${s.name}. Use the up and down arrow keys.`}
                    aria-disabled={editingDisabled}
                    title="Drag to reorder, or use the arrow keys"
                    onKeyDown={(e) => {
                      if (editingDisabled || serverWrite) return;
                      const to = e.key === "ArrowUp" ? i - 1 : e.key === "ArrowDown" ? i + 1 : -1;
                      if (to < 0 || to >= servers.length) return;
                      e.preventDefault();
                      refocus.current = to;
                      reorder(i, to);
                    }}
                  >
                    ⋮⋮
                  </button>
                  <input
                    type="checkbox"
                    className="server-check"
                    aria-label={`Select ${s.name}`}
                    checked={isPicked}
                    disabled={busy}
                    onChange={() => {}}
                    onClick={(e) => toggleRow(i, e)}
                  />
                  <div className="server-icon" style={icon ? { backgroundImage: `url(${icon})` } : undefined}>
                    {!icon && s.name[0]}
                  </div>
                  <div className="server-main">
                    <div className="server-top">
                      <span className="server-name">{s.name}</span>
                      {s.hidden && <span className="chip">hidden</span>}
                    </div>
                    {p && p !== "offline" && p.motd && <div className="server-motd">{p.motd}</div>}
                    <div className="server-meta">
                      <code
                        className="copyable"
                        title="Copy address"
                        onClick={() => navigator.clipboard.writeText(s.ip).then(() => notify("Address copied")).catch((e) => notify(String(e)))}
                      >
                        {s.ip}
                      </code>
                      {p && p !== "offline" && p.version && <span>{p.version}</span>}
                    </div>
                  </div>
                  <div className="server-actions">
                    <button disabled={editingDisabled} onClick={() => setForm({ index: i, name: s.name, ip: s.ip })}>Edit</button>
                    <button disabled={editingDisabled} onClick={() => setArchived(s, true)}>Archive</button>
                    <select
                      value=""
                      disabled={editingDisabled}
                      aria-label={`More actions for ${s.name}`}
                      title="More"
                      onChange={(e) => {
                        const v = e.target.value;
                        if (v === "remove") {
                          setForm(null);
                          save(
                            servers.filter((_, j) => j !== i),
                            brief(`Removed ${s.name} — it's still in the backup`),
                            list,
                            clearPicked
                          );
                        } else if (v) copyTo(s, v.slice(5));
                      }}
                    >
                      <option value="">⋯</option>
                      {others.length > 0 && (
                        <optgroup label="Copy to">
                          {others.map((l) => (
                            <option key={l.path} value={`copy:${keyOf(l)}`}>
                              {nameOf(l)}
                            </option>
                          ))}
                        </optgroup>
                      )}
                      <option value="remove">Remove</option>
                    </select>
                  </div>
                  <span className="server-status">
                    {p === undefined ? (
                      <span className="hint">pinging…</span>
                    ) : p === "offline" ? (
                      <span className="offline">can't reach</span>
                    ) : (
                      <>
                        <span className="players">
                          {p.online}/{p.max}
                        </span>
                        <Bars ms={p.latency_ms} />
                      </>
                    )}
                  </span>
                </li>
              );
            })}
          </ul>
          {list && servers.length === 0 && (
            <div className="empty">
              {list.error ?? (list.archived.length > 0 ? "Every server here is archived." : "No servers here yet. Add one above.")}
            </div>
          )}

          {list && list.archived.length > 0 && (
            <details className="pf-archive server-archive">
              <summary>
                Archived <span>{list.archived.length}</span>
              </summary>
              <ul className="server-list">
                {list.archived.map((s, i) => {
                  const icon = iconSrc(s);
                  const armKey = `delete:${list.path}:${s.ip}:${i}`;
                  return (
                    <li key={`${s.ip}-${i}`} className="server">
                      <div className="server-icon" style={icon ? { backgroundImage: `url(${icon})` } : undefined}>
                        {!icon && s.name[0]}
                      </div>
                      <div className="server-main">
                        <div className="server-top">
                          <span className="server-name">{s.name}</span>
                        </div>
                        <div className="server-meta">
                          <code>{s.ip}</code>
                        </div>
                      </div>
                      <div className="server-actions">
                        <button disabled={editingDisabled} onClick={() => setArchived(s, false)}>Restore</button>
                        <button
                          className={`danger${armed === armKey ? " armed" : ""}`}
                          disabled={editingDisabled}
                          onClick={() =>
                            confirm(armKey, () => mutate(async () => {
                              await api.deleteArchivedServer(list.installation, s);
                              return `Deleted ${s.name}`;
                            }))
                          }
                        >
                          {armed === armKey ? "Confirm delete" : "Delete"}
                        </button>
                      </div>
                    </li>
                  );
                })}
              </ul>
            </details>
          )}

          {list?.backup_exists && (
            <details className="pf-archive backup">
              <summary>
                Backup <span>{list.backup.length}</span>
                {backupOnly.length > 0 && <span> · {backupOnly.length} not in current list</span>}
              </summary>
              <ul className="pack-list">
                {list.backup.map((b, i) => {
                  const missing = backupOnly.includes(b);
                  return (
                    <li key={`${b.ip}-${i}`} className={missing ? "backup-missing" : ""}>
                      <span className="pack-name">
                        {b.name} <code>{b.ip}</code>
                      </span>
                      {missing ? (
                        <button className="linklike" disabled={editingDisabled} onClick={() => save([...servers, b], `Restored ${b.name}`)}>
                          restore
                        </button>
                      ) : (
                        <span className="hint">in current list</span>
                      )}
                    </li>
                  );
                })}
              </ul>
              <button
                className="btn small backup-restore"
                disabled={busy || needsRefresh}
                onClick={() => mutate(async () => {
                  await api.restoreServersBackup(list.installation);
                  clearPicked();
                  return "Restored the server backup";
                }, true)}
              >
                Restore whole backup
              </button>
            </details>
          )}

          <p className="hint wide folder-foot">
            Close Minecraft before editing, or it'll save its own copy over yours.
          </p>
        </section>
      </div>

      {pickedServers.length > 0 && (
        <div className="select-bar">
          <span>
            <b>{pickedServers.length}</b> selected
          </span>
          <button className="linklike" disabled={busy} onClick={toggleAll}>
            {allSelected ? "none" : "all"}
          </button>
          <button className="linklike" disabled={editingDisabled} onClick={archivePicked}>
            Archive
          </button>
          {others.length > 0 && (
            <select
              className="select-bar-pick"
              value=""
              disabled={editingDisabled}
              aria-label="Copy selected servers to"
              onChange={(e) => {
                if (e.target.value) copyPickedTo(e.target.value.slice(5));
              }}
            >
              <option value="">Copy to…</option>
              {others.map((l) => (
                <option key={l.path} value={`copy:${keyOf(l)}`}>
                  {nameOf(l)}
                </option>
              ))}
            </select>
          )}
          <button className="linklike" onClick={copyPickedAddresses}>
            Copy IPs
          </button>
          <button
            className="linklike danger-link"
            disabled={editingDisabled}
            onClick={() => confirm(bulkRemoveKey, removePicked)}
          >
            {armed === bulkRemoveKey ? `Remove ${pickedServers.length}?` : "Remove"}
          </button>
          <button className="select-x" disabled={busy} onClick={clearPicked} aria-label="Done selecting">
            ✕
          </button>
        </div>
      )}
    </>
  );
}
