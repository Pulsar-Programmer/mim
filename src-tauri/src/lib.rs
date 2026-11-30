use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};

/// Shadows the `trash` crate so every call skips Finder, which plays its sound
/// once per delete. Trade-off: Finder's "Put Back" may be missing; dragging out still works.
mod trash {
    use std::path::Path;

    fn context() -> ::trash::TrashContext {
        #[allow(unused_mut)]
        let mut c = ::trash::TrashContext::new();
        #[cfg(target_os = "macos")]
        {
            use ::trash::macos::{DeleteMethod, TrashContextExtMacos};
            c.set_delete_method(DeleteMethod::NsFileManager);
        }
        c
    }

    pub fn delete<T: AsRef<Path>>(path: T) -> Result<(), ::trash::Error> {
        context().delete(path)
    }

    pub fn delete_all<I, T>(paths: I) -> Result<(), ::trash::Error>
    where
        I: IntoIterator<Item = T>,
        T: AsRef<Path>,
    {
        context().delete_all(paths)
    }
}

type CmdResult<T> = Result<T, String>;

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// Set to point MIM at a sample folder instead of the real one (see `bun run dev:sample`).
const MC_DIR_ENV: &str = "MIM_MINECRAFT_DIR";

#[cfg(test)]
thread_local! {
    /// A test's own Minecraft folder, so tests needn't share the process-wide env var.
    static TEST_MC_DIR: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

fn mc_dir() -> PathBuf {
    #[cfg(test)]
    return TEST_MC_DIR.with(|d| d.borrow().clone()).expect("tests must set their own Minecraft folder");
    #[cfg(not(test))]
    {
        if let Some(dir) = std::env::var_os(MC_DIR_ENV) {
            return PathBuf::from(dir);
        }
        if cfg!(windows) {
            dirs::config_dir().expect("no AppData").join(".minecraft")
        } else if cfg!(target_os = "macos") {
            dirs::data_dir().expect("no data dir").join("minecraft")
        } else {
            dirs::home_dir().expect("no home dir").join(".minecraft")
        }
    }
}

/// A subprocess that doesn't flash a console window on Windows.
fn command(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    #[allow(unused_mut)]
    let mut cmd = std::process::Command::new(program);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000); // CREATE_NO_WINDOW
    cmd
}

/// Symlinks `dst` to `src` (relative targets resolve from `dst`'s folder).
#[cfg(unix)]
fn symlink(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> std::io::Result<()> {
    std::os::unix::fs::symlink(src, dst)
}

/// Windows needs Developer Mode (or admin) for real symlinks; folders fall
/// back to junctions, which need neither. Files have no such fallback.
#[cfg(windows)]
fn symlink(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> std::io::Result<()> {
    use std::os::windows::fs::{symlink_dir, symlink_file};
    let (src, dst) = (PathBuf::from(src.as_ref().to_string_lossy().replace('/', "\\")), dst.as_ref());
    let resolved = dst.parent().map_or(src.clone(), |d| d.join(&src));
    if !resolved.is_dir() {
        return symlink_file(&src, dst).map_err(|e| {
            std::io::Error::new(e.kind(), format!("{e} — turn on Developer Mode in Windows Settings so MIM can link files"))
        });
    }
    if symlink_dir(&src, dst).is_ok() {
        return Ok(());
    }
    junction::create(&resolved, dst)
}

/// Removes a symlink or junction itself, never what it points at. (Windows
/// removes links to folders with remove_dir.)
fn remove_link(p: &Path) -> std::io::Result<()> {
    fs::remove_file(p).or_else(|_| fs::remove_dir(p))
}

/// `p` as a "/"-separated string, the form the frontend and rel paths use.
fn slash_path(p: &Path) -> String {
    p.iter().map(|c| c.to_string_lossy()).collect::<Vec<_>>().join("/")
}

/// Canonical path, or an error if it's outside the minecraft folder.
fn inside_mc(path: &str) -> CmdResult<PathBuf> {
    let p = fs::canonicalize(path).map_err(err)?;
    let root = fs::canonicalize(mc_dir()).map_err(err)?;
    if p.starts_with(&root) {
        Ok(p)
    } else {
        Err("not a path inside the minecraft folder".into())
    }
}

/// Like `inside_mc`, but keeps the last part unresolved: acting on a linked
/// file changes the link, never the original other installations use.
fn entry_inside(root: &Path, path: &str) -> CmdResult<PathBuf> {
    let p = Path::new(path);
    let name = p.file_name().ok_or("bad path")?;
    let parent = fs::canonicalize(p.parent().ok_or("bad path")?).map_err(err)?;
    if parent.starts_with(fs::canonicalize(root).map_err(err)?) {
        Ok(parent.join(name))
    } else {
        Err("not a path inside the minecraft folder".into())
    }
}

/// Puts moved items back, newest first. False if any couldn't be.
fn undo_moves(moves: &[(PathBuf, PathBuf)]) -> bool {
    moves.iter().rev().fold(true, |ok, (from, to)| fs::rename(to, from).is_ok() && ok)
}

fn temporary_sibling(path: &Path) -> PathBuf {
    path.with_file_name(format!(".mim-{}", uuid::Uuid::new_v4()))
}

fn url_segment(value: &str) -> CmdResult<percent_encoding::PercentEncode<'_>> {
    use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
    const RESERVED: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-').remove(b'_').remove(b'.').remove(b'~');
    if matches!(value, "" | "." | "..") {
        return Err("Invalid URL path segment".into());
    }
    Ok(utf8_percent_encode(value, RESERVED))
}

fn fabric_profile_id(profile: &Value) -> CmdResult<&str> {
    profile["id"].as_str().filter(|id| valid_name(id)).ok_or_else(|| "bad fabric profile id".into())
}

/// Publishes new contents without truncating the live directory entry.
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = temporary_sibling(path);
    let result = (|| {
        let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        if let Ok(meta) = fs::metadata(path) {
            file.set_permissions(meta.permissions())?;
        }
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

fn is_link(p: &Path) -> bool {
    if p.is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        return p.symlink_metadata().is_ok_and(|meta| meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
            && junction::get_target(p).is_ok();
    }
    #[cfg(not(windows))]
    false
}

fn remove_entry(path: &Path) -> std::io::Result<()> {
    let meta = path.symlink_metadata()?;
    if is_link(path) {
        remove_link(path)
    } else if meta.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

/// Roll back a multi-entry directory update if a rename fails.
fn publish_entries(staged: &[(Option<PathBuf>, PathBuf)]) -> CmdResult<()> {
    let mut moves = vec![];
    let mut backups = vec![];
    let result = (|| -> std::io::Result<()> {
        for (incoming, dest) in staged {
            match dest.symlink_metadata() {
                Ok(_) => {
                    let dir = temporary_sibling(dest);
                    fs::create_dir(&dir)?;
                    let saved = dir.join(dest.file_name().ok_or_else(|| std::io::Error::other("missing filename"))?);
                    backups.push((dir, saved.clone(), is_link(dest)));
                    fs::rename(dest, &saved)?;
                    moves.push((dest.clone(), saved));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            if let Some(incoming) = incoming {
                fs::rename(incoming, dest)?;
                moves.push((incoming.clone(), dest.clone()));
            }
        }
        Ok(())
    })();
    if let Err(e) = result {
        let restored = undo_moves(&moves);
        for (dir, _, _) in &backups {
            let _ = fs::remove_dir(dir);
        }
        for (incoming, _) in staged {
            if let Some(path) = incoming {
                let _ = remove_entry(path);
            }
        }
        return Err(if restored { err(e) } else { format!("{e}. Some originals remain in recovery folders beside the affected files.") });
    }
    for (dir, saved, is_link) in backups {
        if is_link {
            remove_link(&saved).map_err(|e| format!("Changes saved. Couldn't remove the previous link at {}: {e}", saved.display()))?;
        } else {
            trash::delete(&saved).map_err(|e| format!("Changes saved. The previous copy is at {}: {e}", saved.display()))?;
        }
        let _ = fs::remove_dir(dir);
    }
    Ok(())
}

fn stage_entry(dest: &Path, build: impl FnOnce(&Path) -> std::io::Result<()>) -> CmdResult<PathBuf> {
    let parent = dest.parent().ok_or("missing parent folder")?;
    fs::create_dir_all(parent).map_err(err)?;
    let staged = temporary_sibling(dest);
    if let Err(e) = build(&staged) {
        let _ = remove_entry(&staged);
        return Err(err(e));
    }
    Ok(staged)
}

fn installations_dir() -> PathBuf {
    mc_dir().join("installations")
}

/// The main folder (None) or one installation's game folder.
fn game_dir(installation: Option<&str>) -> CmdResult<PathBuf> {
    match installation {
        None => Ok(mc_dir()),
        Some(n) if !valid_name(n) => {
            Err("invalid installation name".into())
        }
        Some(n) => {
            let d = installations_dir().join(n);
            if d.is_dir() && fs::canonicalize(&d).is_ok_and(|p| {
                fs::canonicalize(mc_dir()).is_ok_and(|root| p.starts_with(root.join("installations")))
            }) {
                Ok(d)
            } else {
                Err(format!("no installation named \"{n}\""))
            }
        }
    }
}

/// `game_dir`, or a standard's own folder for a "standards/<name>" scope.
fn scope_dir(scope: Option<&str>) -> CmdResult<PathBuf> {
    match scope.and_then(|s| s.strip_prefix("standards/")) {
        Some(SHARED) => Ok(mc_dir()),
        Some(name) => standard_dir(name),
        None => game_dir(scope),
    }
}

/// Installation folder names, sorted.
fn installation_names() -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(installations_dir())
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.path().is_dir())
                .map(|e| e.file_name().to_string_lossy().to_string())
                .filter(|n| !n.starts_with('.') && n != "Shared")
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

fn standards_dir() -> PathBuf {
    mc_dir().join("standards")
}

fn read_profiles() -> CmdResult<Value> {
    read_profiles_in(&mc_dir())
}

fn write_profiles(v: &Value) -> CmdResult<()> {
    write_profiles_in(&mc_dir(), v)
}

static PROFILE_WRITES: tauri::async_runtime::Mutex<()> = tauri::async_runtime::Mutex::const_new(());

fn try_profile_write() -> CmdResult<impl std::ops::Deref<Target = ()>> {
    #[cfg(test)]
    {
        Ok(PROFILE_WRITES.blocking_lock())
    }
    #[cfg(not(test))]
    {
        PROFILE_WRITES.try_lock().map_err(|_| "Another launcher profile update is in progress".into())
    }
}

fn now_iso() -> String {
    chrono::Utc::now()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Folders Essential shares between installations by symlinking to the root
/// minecraft folder. We do the same.
const SHARED_DIRS: [&str; 3] = ["resourcepacks", "saves", "screenshots"];

fn copy_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    for (path, is_dir) in complete_tree(src)? {
        if path != src && path.file_name().is_some_and(|n| n == ".DS_Store") {
            continue;
        }
        let rel = path.strip_prefix(src).map_err(std::io::Error::other)?;
        let target = if rel.as_os_str().is_empty() { dst.to_path_buf() } else { dst.join(rel) };
        if is_dir {
            fs::create_dir_all(&target)?;
        } else {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&path, &target)?;
        }
    }
    Ok(())
}

/// Follows readable links, but fails on cycles, unreadable entries, and special files.
fn complete_tree(root: &Path) -> std::io::Result<Vec<(PathBuf, bool)>> {
    fn visit(
        path: &Path,
        dirs: &mut std::collections::HashSet<PathBuf>,
        out: &mut Vec<(PathBuf, bool)>,
    ) -> std::io::Result<()> {
        let meta = fs::metadata(path).map_err(|e| std::io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
        if meta.is_file() {
            out.push((path.to_path_buf(), false));
            return Ok(());
        }
        if !meta.is_dir() {
            return Err(std::io::Error::other(format!("Unsupported file: {}", path.display())));
        }
        let at = fs::canonicalize(path)?;
        if !dirs.insert(at.clone()) {
            return Err(std::io::Error::other(format!("Folder link cycle at {}", path.display())));
        }
        out.push((path.to_path_buf(), true));
        for child in fs::read_dir(path)? {
            visit(&child?.path(), dirs, out)?;
        }
        dirs.remove(&at);
        Ok(())
    }
    let mut out = Vec::new();
    visit(root, &mut std::collections::HashSet::new(), &mut out)?;
    Ok(out)
}

/// Total bytes under `p`. Symlinks aren't followed, so shared folders linked
/// into installations are counted once, and link cycles can't hang us.
fn dir_size(p: &Path) -> u64 {
    let mut total = 0;
    if let Ok(entries) = fs::read_dir(p) {
        for entry in entries.flatten() {
            match entry.file_type() {
                Ok(t) if t.is_dir() => total += dir_size(&entry.path()),
                Ok(t) if t.is_file() => total += entry.metadata().map(|m| m.len()).unwrap_or(0),
                _ => {}
            }
        }
    }
    total
}

/// Runs `f` over `items` on one thread each — sizing big folders one by one
/// is the slow part of every scan.
// ponytail: one thread per item, swap for a pool if folders hold thousands
fn par_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    std::thread::scope(|sc| {
        let f = &f;
        let hs: Vec<_> = items.iter().map(|i| sc.spawn(move || f(i))).collect();
        hs.into_iter().filter_map(|h| h.join().ok()).collect()
    })
}

/// "1.21.10", "26.1.2" — standards subfolders named like versions are
/// version-scoped; everything else at the top level is global.
fn is_version_name(name: &str) -> bool {
    name.chars().next().is_some_and(|c| c.is_ascii_digit()) && name.contains('.')
}

fn parse_version_id(version_id: &str) -> (String, String) {
    // returns (loader, game_version)
    if let Some(rest) = version_id.strip_prefix("fabric-loader-") {
        if let Some((_, game)) = rest.split_once('-') {
            return ("fabric".into(), game.into());
        }
    }
    if let Some(v) = version_id.strip_prefix("neoforge-") {
        return ("neoforge".into(), neoforge_game(v));
    }
    if version_id.to_lowercase().contains("forge") {
        // "1.20.1-forge-47.2.0"
        let game = version_id.split('-').next().unwrap_or(version_id);
        return ("forge".into(), game.into());
    }
    ("vanilla".into(), version_id.into())
}

/// NeoForge numbers its builds after the game: 21.1.77 is for 1.21.1, 21.0.x
/// for 1.21, and since the year-based versions 26.1.0.x is for 26.1.
fn neoforge_game(neo: &str) -> String {
    let p: Vec<&str> = neo.split(['.', '-']).collect();
    let year_based = p[0].parse::<u32>().is_ok_and(|n| n >= 25);
    match (year_based, p.as_slice()) {
        (true, [y, m, "0", ..]) => format!("{y}.{m}"),
        (true, [y, m, patch, ..]) => format!("{y}.{m}.{patch}"),
        (false, [a, "0", ..]) => format!("1.{a}"),
        (false, [a, b, ..]) => format!("1.{a}.{b}"),
        _ => neo.into(),
    }
}

/// The start every NeoForge build for `game` shares: "1.21.1" -> "21.1.", "26.1" -> "26.1.0.".
fn neoforge_prefix(game: &str) -> String {
    let p: Vec<&str> = game.split('.').collect();
    match p.as_slice() {
        ["1", a] => format!("{a}.0."),
        ["1", a, b] => format!("{a}.{b}."),
        [y, m] => format!("{y}.{m}.0."),
        [y, m, patch] => format!("{y}.{m}.{patch}."),
        _ => format!("{game}."),
    }
}

fn data_url_from_png(bytes: &[u8]) -> String {
    format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

// ---------------------------------------------------------------------------
// Installations
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct Installation {
    name: String,
    path: String,
    version_id: Option<String>,
    game_version: Option<String>,
    loader: Option<String>,
    icon: Option<String>,
    last_used: Option<String>,
    created: Option<String>,
    mods_count: usize,
    /// which of INSTANCE_ITEMS are links, and to what
    links: std::collections::HashMap<String, ItemLink>,
    /// which of INSTANCE_ITEMS it keeps itself, outside any standard
    standalone: Vec<String>,
    registered: bool,
    linked: Vec<String>,
    unlinked: Vec<String>,
}

#[derive(Serialize)]
struct ItemLink {
    /// the standard it comes from, or "Shared" for the Minecraft folder's
    from: String,
    /// the real path: installations with the same one are one instance
    dir: String,
}

/// What installations can share whole, so the views can group them.
const INSTANCE_ITEMS: [&str; 9] =
    ["mods", "resourcepacks", "shaderpacks", "saves", "screenshots", "options.txt", "servers.dat", "config", "logs"];

/// Any real file under `dir`, not counting links.
fn has_own_file(dir: &Path) -> bool {
    fs::read_dir(dir).into_iter().flatten().flatten().any(|e| match e.file_type() {
        Ok(t) if t.is_dir() => has_own_file(&e.path()),
        Ok(t) => t.is_file(),
        _ => false,
    })
}

/// The installation has its own `item`: not the top-level one of a standard.
fn is_standalone(game: &Path, item: &str) -> bool {
    if let Some(l) = item_link(game, item) {
        let real = PathBuf::from(l.dir);
        return real != canon(&mc_dir().join(item)) && real != canon(&standards_dir().join(l.from).join(item));
    }
    let p = game.join(item);
    if item == MERGED { has_own_file(&p) } else { p.exists() }
}

fn item_link(game: &Path, name: &str) -> Option<ItemLink> {
    let item = game.join(name);
    if !is_link(&item) {
        return None;
    }
    let dir = canon(&item);
    let from = if dir == canon(&mc_dir().join(name)) {
        SHARED.to_string()
    } else {
        link_source(&item).unwrap_or_else(|| "Linked folder".into())
    };
    Some(ItemLink { from, dir: dir.to_string_lossy().into() })
}

#[tauri::command(async)]
fn list_installations() -> CmdResult<Vec<Installation>> {
    let dir = installations_dir();
    if !dir.exists() {
        return Ok(vec![]);
    }
    let profiles = read_profiles()?;
    let empty = serde_json::Map::new();
    let profile_map = profiles["profiles"].as_object().unwrap_or(&empty);

    let mut out = vec![];
    for entry in fs::read_dir(&dir).map_err(err)?.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if !path.is_dir() || name.starts_with('.') || name == "Shared" {
            continue;
        }

        let profile = find_install_profile(profile_map, &mc_dir(), &path);

        let version_id = profile
            .and_then(|p| p["lastVersionId"].as_str())
            .map(String::from);
        let (loader, game_version) = match &version_id {
            Some(v) => {
                let (l, g) = parse_version_id(v);
                (Some(l), Some(g))
            }
            None => (None, None),
        };

        // custom image takes priority over launcher icon
        let custom = path.join(".mim").join("icon.png");
        let icon = if custom.exists() {
            fs::read(&custom).ok().map(|b| data_url_from_png(&b))
        } else {
            profile.and_then(|p| p["icon"].as_str()).map(String::from)
        };

        let mods_count = fs::read_dir(path.join("mods"))
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|e| e.path().extension().is_some_and(|x| x == "jar"))
                    .count()
            })
            .unwrap_or(0);

        let mut linked = vec![];
        let mut unlinked = vec![];
        for d in SHARED_DIRS {
            if is_link(&path.join(d)) {
                linked.push(d.to_string());
            } else if path.join(d).exists() {
                unlinked.push(d.to_string());
            }
        }

        out.push(Installation {
            links: INSTANCE_ITEMS
                .iter()
                .filter_map(|n| item_link(&path, n).map(|l| (n.to_string(), l)))
                .collect(),
            standalone: INSTANCE_ITEMS
                .iter()
                .filter(|n| is_standalone(&path, n))
                .map(|n| n.to_string())
                .collect(),
            name,
            path: path.to_string_lossy().into(),
            version_id,
            game_version,
            loader,
            icon,
            last_used: profile.and_then(|p| p["lastUsed"].as_str()).map(String::from),
            created: profile.and_then(|p| p["created"].as_str()).map(String::from),
            mods_count,
            registered: profile.is_some(),
            linked,
            unlinked,
        });
    }
    // most recently used first
    out.sort_by(|a, b| b.last_used.cmp(&a.last_used));
    Ok(out)
}

// ---------------------------------------------------------------------------
// Version metadata (Mojang + Fabric)
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
struct GameVersion {
    id: String,
    #[serde(rename = "type")]
    kind: String,
}

#[tauri::command]
async fn list_game_versions() -> CmdResult<Vec<GameVersion>> {
    let manifest = send_json(http().get("https://launchermeta.mojang.com/mc/game/version_manifest_v2.json")).await?;
    let versions = manifest["versions"].as_array().ok_or("bad manifest")?;
    Ok(versions
        .iter()
        .filter_map(|v| {
            Some(GameVersion {
                id: v["id"].as_str()?.into(),
                kind: v["type"].as_str()?.into(),
            })
        })
        .collect())
}

#[derive(Serialize)]
struct LoaderVersion {
    version: String,
    stable: bool,
}

/// Loader versions for a game version, newest first. Forge marks its
/// recommended build as stable.
#[tauri::command]
async fn list_loader_versions(loader: String, game_version: String) -> CmdResult<Vec<LoaderVersion>> {
    match loader.as_str() {
        "forge" => return forge_versions(&game_version).await,
        "neoforge" => return neoforge_versions(&game_version).await,
        _ => {}
    }
    let segment = url_segment(&game_version)?;
    let url = format!("https://meta.fabricmc.net/v2/versions/loader/{segment}");
    let list = send_json(http().get(&url)).await?;
    let arr = list.as_array().ok_or("no fabric loaders for this version")?;
    Ok(arr
        .iter()
        .filter_map(|v| {
            Some(LoaderVersion {
                version: v["loader"]["version"].as_str()?.into(),
                stable: v["loader"]["stable"].as_bool().unwrap_or(false),
            })
        })
        .collect())
}

const FORGE_MAVEN: &str = "https://maven.minecraftforge.net/net/minecraftforge/forge";

async fn forge_versions(game: &str) -> CmdResult<Vec<LoaderVersion>> {
    let promos = send_json(
        http().get("https://files.minecraftforge.net/net/minecraftforge/forge/promotions_slim.json"),
    )
    .await?;
    let recommended = promos["promos"][format!("{game}-recommended")].as_str().map(String::from);
    let xml = http()
        .get(format!("{FORGE_MAVEN}/maven-metadata.xml"))
        .send()
        .await
        .map_err(err)?
        .text()
        .await
        .map_err(err)?;
    let mut vs: Vec<String> = forge_list(&xml, game);
    vs.sort_by_key(|v| std::cmp::Reverse(v.split('.').map(|n| n.parse::<u32>().unwrap_or(0)).collect::<Vec<_>>()));
    Ok(vs
        .into_iter()
        .map(|v| LoaderVersion { stable: recommended.as_ref() == Some(&v), version: v })
        .collect())
}

const NEO_MAVEN: &str = "https://maven.neoforged.net/releases/net/neoforged/neoforge";

async fn neoforge_versions(game: &str) -> CmdResult<Vec<LoaderVersion>> {
    let list = send_json(
        http().get("https://maven.neoforged.net/api/maven/versions/releases/net/neoforged/neoforge"),
    )
    .await?;
    let prefix = neoforge_prefix(game);
    let mut vs: Vec<String> = strs(&list["versions"]).into_iter().filter(|v| v.starts_with(&prefix)).collect();
    vs.sort_by_key(|v| {
        std::cmp::Reverse(v.split(['.', '-']).map(|n| n.parse::<u32>().unwrap_or(0)).collect::<Vec<_>>())
    });
    Ok(vs
        .into_iter()
        .map(|v| LoaderVersion { stable: !v.contains("beta"), version: v })
        .collect())
}

/// Forge builds for `game` out of maven-metadata.xml ("1.20.1-47.2.0" -> "47.2.0").
fn forge_list(xml: &str, game: &str) -> Vec<String> {
    xml.split(&format!("<version>{game}-"))
        .skip(1)
        .filter_map(|s| s.split('<').next())
        .filter(|v| !v.is_empty() && v.chars().all(|c| c.is_ascii_digit() || c == '.'))
        .map(String::from)
        .collect()
}

/// The newest Java the Minecraft launcher downloaded for itself, else `java` on PATH.
fn find_java() -> Option<PathBuf> {
    let mut javas = vec![];
    let roots = [
        Some(mc_dir()),
        (!cfg!(test) && std::env::var_os(MC_DIR_ENV).is_none())
            .then(|| dirs::data_dir().map(|d| d.join("minecraft"))).flatten(),
    ];
    for root in roots.into_iter().flatten() {
        let mut files = vec![];
        walk_files(&root.join("runtime"), &mut files);
        javas.extend(files.into_iter().filter(|f| f.ends_with("bin/java") || f.ends_with("bin/java.exe")));
    }
    // each runtime's Home has a `release` file with JAVA_VERSION="21.0.3"
    let major = |java: &PathBuf| {
        let release = fs::read_to_string(java.parent()?.parent()?.join("release")).ok()?;
        let v = release.lines().find_map(|l| l.strip_prefix("JAVA_VERSION=\""))?;
        v.split(['.', '"']).next()?.parse::<u32>().ok()
    };
    javas
        .into_iter()
        .filter_map(|j| Some((major(&j)?, j)))
        .max_by_key(|(m, _)| *m)
        .map(|(_, j)| j)
        .or_else(|| {
            let ok = command("java").arg("-version").output().is_ok_and(|o| o.status.success());
            ok.then(|| "java".into())
        })
}

/// Runs Forge's or NeoForge's own installer headless against the minecraft
/// folder; returns the launcher version id it made, e.g. "1.20.1-forge-47.2.0".
async fn install_forge(loader: &str, game: &str, ver: &str, p: &Progress) -> CmdResult<String> {
    let segment = url_segment(ver)?;
    let (name, url) = if loader == "neoforge" {
        ("NeoForge", format!("{NEO_MAVEN}/{segment}/neoforge-{segment}-installer.jar"))
    } else {
        let full = format!("{}-{segment}", url_segment(game)?);
        ("Forge", format!("{FORGE_MAVEN}/{full}/forge-{full}-installer.jar"))
    };
    let work = std::env::temp_dir().join(format!("mim-loader-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&work).map_err(err)?;
    let jar = work.join("installer.jar");
    let result = install_forge_jar(name, &url, ver, &jar, p).await;
    let _ = fs::remove_dir_all(&work);
    result
}

async fn install_forge_jar(name: &str, url: &str, ver: &str, jar: &Path, p: &Progress) -> CmdResult<String> {
    p.say(format!("Downloading {name} {ver}"));
    download(url, None, jar).await?;
    let id = zip_read(jar, &|n| n == "install_profile.json")
        .first()
        .and_then(|(_, b)| serde_json::from_slice::<Value>(b).ok())
        .and_then(|v| v["version"].as_str().map(String::from))
        .filter(|id| valid_name(id))
        .ok_or(format!("This {name} version is too old for MIM to install"))?;
    let mc = mc_dir();
    if !mc.join("versions").join(&id).join(format!("{id}.json")).exists() {
        let java = find_java().ok_or("Couldn't find Java — open the Minecraft launcher once so it downloads its own")?;
        let stores: Vec<_> = [CLASSIC_PROFILES, STORE_PROFILES].into_iter().map(|s| mc.join(s))
            .filter(|path| path.is_file()).map(|path| Ok((read_profiles_file(&path)?, path)))
            .collect::<CmdResult<_>>()?;
        if stores.is_empty() {
            return Err("Open the Minecraft Launcher once to initialize its profile file before installing Forge or NeoForge".into());
        }
        launcher_closed()?;
        let (jar, app, name, game_dir) = (jar.to_path_buf(), p.app.clone(), name.to_string(), mc.clone());
        let res = tauri::async_runtime::spawn_blocking(move || run_forge_installer(&name, &java, &jar, &game_dir, app))
            .await
            .map_err(err)?;
        // Both launcher variants may receive the installer's default profile.
        for (before, path) in stores {
            let mut after = read_profiles_file(&path)?;
            let generated: Vec<String> = after["profiles"].as_object().into_iter().flatten()
                .filter(|(k, profile)| profile["lastVersionId"].as_str() == Some(&id)
                    && profile["gameDir"].is_null() && before["profiles"].get(k) != Some(profile))
                .map(|(k, _)| k.clone()).collect();
            if generated.is_empty() { continue; }
            let map = after["profiles"].as_object_mut().ok_or("invalid launcher profile file")?;
            for key in generated {
                if let Some(profile) = before["profiles"].get(&key) {
                    map.insert(key, profile.clone());
                } else {
                    map.remove(&key);
                }
            }
            write_profiles_file(&mc, &path, &after)?;
        }
        res?;
    }
    Ok(id)
}

fn run_forge_installer(name: &str, java: &Path, jar: &Path, mc: &Path, app: Option<tauri::AppHandle>) -> CmdResult<()> {
    use std::io::BufRead;
    let p = Progress::new(app);
    let mut child = command(java)
        .arg("-jar")
        .arg(jar)
        .arg("--installClient")
        .arg(mc)
        .current_dir(jar.parent().unwrap_or_else(|| Path::new(".")))
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(err)?;
    let out = child.stdout.take().ok_or("no installer output")?;
    let mut last = std::time::Instant::now();
    let mut tail = String::new();
    for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
        // it prints thousands of lines; a few updates a second is plenty
        if last.elapsed().as_millis() > 120 {
            p.say(format!("{name}: {}", line.trim()));
            last = std::time::Instant::now();
        }
        tail = line;
    }
    if child.wait().map_err(err)?.success() {
        Ok(())
    } else {
        Err(format!("{name}'s installer failed: {tail}"))
    }
}

// ---------------------------------------------------------------------------
// Install
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct InstallSpec {
    name: String,
    game_version: String,
    /// "vanilla", "fabric", "forge" or "neoforge"
    loader: String,
    loader_version: Option<String>,
    /// linked: changes stay in sync
    standards: Vec<String>,
    /// copied once: the new installation's own from then on
    #[serde(default)]
    copies: Vec<String>,
}

#[tauri::command]
async fn create_installation(app: tauri::AppHandle, spec: InstallSpec) -> CmdResult<()> {
    let _guard = PROFILE_WRITES.lock().await;
    create_in(spec, &Progress::new(Some(app))).await
}

async fn create_in(spec: InstallSpec, p: &Progress) -> CmdResult<()> {
    launcher_closed()?;
    let name = new_inst_name(&spec.name)?;
    let inst = installations_dir().join(name);
    if inst.symlink_metadata().is_ok() {
        return Err(format!("\"{name}\" already exists"));
    }
    let mut destinations: Vec<PathBuf> = vec![];
    for rel in spec.standards.iter().chain(&spec.copies) {
        let dest = standard_dest(rel).filter(|_| valid_rel(rel)).ok_or("invalid standards path")?;
        let path = PathBuf::from(if cfg!(windows) || cfg!(target_os = "macos") { dest.to_lowercase() } else { dest.into() });
        if destinations.iter().any(|p| p.starts_with(&path) || path.starts_with(p)) {
            return Err(format!("Only one Standard can supply {dest} or its parent folder"));
        }
        destinations.push(path);
    }
    let version_id = install_loader(&spec.loader, &spec.game_version, spec.loader_version, p).await?;
    let _standards = STANDARDS_WRITE.lock().await;
    let links = spec.standards.iter().map(|r| entry_src(r)).collect::<CmdResult<Vec<_>>>()?;
    let copies = spec.copies.iter().map(|r| entry_src(r)).collect::<CmdResult<Vec<_>>>()?;
    let stds = spec.standards.iter().filter_map(|r| r.split_once('/').map(|(s, _)| s))
        .filter(|s| *s != SHARED).map(standard_dir).collect::<CmdResult<std::collections::BTreeSet<_>>>()?;

    let mut profiles = read_profiles()?;
    if !profiles["profiles"].is_object() {
        profiles["profiles"] = json!({});
    }
    let key = uuid::Uuid::new_v4().simple().to_string();
    let now = now_iso();
    profiles["profiles"][key] = json!({
        "created": now,
        "gameDir": inst.to_string_lossy(),
        "icon": if spec.loader.contains("forge") { "Furnace" } else { "Grass" },
        "lastUsed": now,
        "lastVersionId": version_id,
        "name": name,
        "type": "custom"
    });
    let staged = stage_entry(&inst, |dir| {
        fs::create_dir(dir)?;
        link_entries(dir, &links, true).map_err(std::io::Error::other)?;
        for (src, dest) in &copies {
            copy_recursive(src, &dir.join(dest))?;
        }
        Ok(())
    })?;
    if let Err(e) = fs::rename(&staged, &inst) {
        let _ = remove_entry(&staged);
        return Err(err(e));
    }
    let result = (|| {
        for std in &stds {
            add_link(std, name)?;
        }
        write_profiles(&profiles)
    })();
    if let Err(e) = result {
        fs::rename(&inst, &staged).map_err(|rollback| format!("{e}. Couldn't roll back {}: {rollback}", inst.display()))?;
        let _ = remove_entry(&staged);
        for std in stds {
            let _ = write_links(&std, &read_links(&std));
        }
        return Err(e);
    }
    Ok(())
}

/// Installs `loader` (latest stable unless `loader_version`) for `game` into the
/// minecraft folder and returns the launcher version id to run it with.
async fn install_loader(loader: &str, game: &str, loader_version: Option<String>, p: &Progress) -> CmdResult<String> {
    if loader == "forge" || loader == "neoforge" {
        let ver = match loader_version {
            Some(v) => v,
            None => {
                let vs = list_loader_versions(loader.into(), game.into()).await?;
                vs.iter().find(|l| l.stable).or(vs.first()).ok_or("no loader build for this version")?.version.clone()
            }
        };
        install_forge(loader, game, &ver, p).await
    } else if loader == "fabric" {
        let loader = match loader_version {
            Some(v) => v,
            None => {
                let loaders = list_loader_versions("fabric".into(), game.into()).await?;
                loaders
                    .iter()
                    .find(|l| l.stable)
                    .or(loaders.first())
                    .ok_or("no fabric loader available")?
                    .version
                    .clone()
            }
        };
        let url = format!(
            "https://meta.fabricmc.net/v2/versions/loader/{}/{}/profile/json",
            url_segment(game)?, url_segment(&loader)?
        );
        let profile = send_json(http().get(&url)).await?;
        let id = fabric_profile_id(&profile)?;
        let mc = mc_dir();
        let versions = mc.join("versions");
        if is_link(&versions) && fs::canonicalize(&versions).map_or(true, |p| !p.starts_with(canon(&mc))) {
            return Err("Fabric versions folder points outside Minecraft".into());
        }
        let vdir = versions.join(id);
        if is_link(&vdir) { return Err("Fabric version folder is linked".into()); }
        fs::create_dir_all(&vdir).map_err(err)?;
        write_atomic(
            &vdir.join(format!("{id}.json")),
            &serde_json::to_vec_pretty(&profile).map_err(err)?,
        )
        .map_err(err)?;
        Ok(id.to_owned())
    } else {
        // vanilla: the launcher fetches the version json itself
        Ok(game.into())
    }
}

/// Moves everything in `own` into `shared`, then removes `own`. A name both
/// have keeps both: the moved one becomes "name (tag)". Returns those names.
fn merge_children(own: &Path, shared: &Path, tag: &str, moves: &mut Vec<(PathBuf, PathBuf)>) -> CmdResult<Vec<String>> {
    fs::create_dir_all(shared).map_err(err)?;
    let mut renamed = vec![];
    let mut children = fs::read_dir(own).map_err(err)?.collect::<Result<Vec<_>, _>>().map_err(err)?;
    children.sort_unstable_by_key(|e| e.file_name());
    for child in children {
        let p = child.path();
        let name = child.file_name();
        if links_to(&p, &shared.join(&name)) {
            continue;
        }
        let name_text = name.to_string_lossy();
        let (stem, ext) = match name_text.rsplit_once('.') {
            Some((s, e)) if p.is_file() && !s.is_empty() => (s.to_string(), format!(".{e}")),
            _ => (name_text.into_owned(), String::new()),
        };
        let mut dst = shared.join(name);
        for k in 1.. {
            match dst.symlink_metadata() {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(e) => return Err(err(e)),
                Ok(_) => {}
            }
            let n = if k == 1 { tag.to_string() } else { format!("{tag} {k}") };
            dst = shared.join(format!("{stem} ({n}){ext}"));
        }
        if dst.file_name() != p.file_name() {
            renamed.push(dst.file_name().unwrap().to_string_lossy().into());
        }
        fs::rename(&p, &dst).map_err(err)?; // same disk, so a plain move
        moves.push((p, dst));
    }
    Ok(renamed)
}

#[cfg(test)]
fn merge_into(own: &Path, shared: &Path, tag: &str) -> CmdResult<Vec<String>> {
    let mut moves = vec![];
    let result = merge_children(own, shared, tag, &mut moves).and_then(|renamed| {
        fs::remove_dir(own).map_err(err)?;
        Ok(renamed)
    });
    if result.is_err() { undo_moves(&moves); }
    result
}

fn merge_and_link(inst: &Path, pairs: &[(PathBuf, String)], tag: &str) -> CmdResult<Vec<String>> {
    let mut staged = vec![];
    let mut moves = vec![];
    let result = (|| -> CmdResult<Vec<String>> {
        let mut renamed = vec![];
        for (shared, name) in pairs {
            let own = inst.join(name);
            if links_to(&own, shared) { continue; }
            let link = stage_entry(&own, |p| symlink(shared, p))?;
            staged.push((Some(link), own.clone()));
            if own.is_dir() {
                renamed.extend(merge_children(&own, shared, tag, &mut moves)?);
            }
        }
        publish_entries(&staged)?;
        Ok(renamed)
    })();
    if result.is_err() {
        // If publication completed and only Trash cleanup failed, the new links own the moved contents.
        if !staged.iter().any(|(_, own)| is_link(own)) {
            let _ = undo_moves(&moves);
        }
        for (link, _) in &staged {
            let _ = remove_link(link.as_ref().unwrap());
        }
    }
    result
}

/// Moves an installation's own folders (saves, journeymap, …) into the Shared
/// ones and links them, so nothing is lost. Returns what had to be renamed.
#[tauri::command(async)]
fn merge_shared(installation: String, folders: Vec<String>) -> CmdResult<Vec<String>> {
    let _standards = try_standards_write()?;
    let inst = game_dir(Some(&installation))?;
    let mut pairs = vec![];
    for d in &folders {
        let (own, shared) = (inst.join(d), mc_dir().join(d));
        if !valid_name(d) || !shareable(d) || d == MERGED || is_link(&shared) || (shared.exists() && !shared.is_dir()) {
            return Err(format!("not a shared folder: {d}"));
        }
        if is_link(&own) {
            if links_to(&own, &shared) {
                continue;
            }
            return Err(format!("{d} is linked from somewhere else — unlink it first"));
        }
        if own.exists() && !own.is_dir() {
            return Err(format!("{d} is a file, not a folder"));
        }
        fs::create_dir_all(&shared).map_err(err)?;
        if !pairs.iter().any(|(_, n)| n == d) {
            pairs.push((shared, d.clone()));
        }
    }
    merge_and_link(&inst, &pairs, &installation)
}

// ---------------------------------------------------------------------------
// Standards
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct StandardEntry {
    name: String,
    rel_path: String, // relative to standards/, starts with the standard's name
    scope: String,    // "global" or a game version like "1.21.10"
    is_dir: bool,
    /// on Shared's list, but the Minecraft folder doesn't have it (yet)
    missing: bool,
}

/// One named folder in `standards/`, plus the installations linked to it.
#[derive(Serialize)]
struct Standard {
    name: String,
    path: String,
    /// the Minecraft folder's own shared folders, always there
    builtin: bool,
    installations: Vec<String>,
    /// installation -> the entries (rel_path) that are live links in it
    linked: std::collections::HashMap<String, Vec<String>>,
    entries: Vec<StandardEntry>,
    /// pictures at the standard's top level, offered as installation images
    images: Vec<String>,
}

fn is_image(name: &str, p: &Path) -> bool {
    let n = name.to_lowercase();
    p.is_file() && [".png", ".jpg", ".jpeg", ".webp"].iter().any(|x| n.ends_with(x))
}

fn images_in(dir: &Path) -> Vec<String> {
    visible_children(dir)
        .into_iter()
        .filter(|(n, p)| is_image(n, p))
        .map(|(_, p)| p.to_string_lossy().into())
        .collect()
}

/// Hidden, so listing and applying skip it.
static STANDARDS_WRITE: tauri::async_runtime::Mutex<()> = tauri::async_runtime::Mutex::const_new(());

fn try_standards_write() -> CmdResult<impl std::ops::Deref<Target = ()>> {
    #[cfg(test)]
    {
        Ok(STANDARDS_WRITE.blocking_lock())
    }
    #[cfg(not(test))]
    {
        STANDARDS_WRITE.try_lock().map_err(|_| "Another Standard update is in progress".into())
    }
}

const LINKS_FILE: &str = ".mim.json";

/// The built-in standard: the Minecraft folder itself. Everything at its top
/// level can be linked, except what the launcher or MIM keeps for itself.
const SHARED: &str = "Shared";

/// Launcher and MIM folders/files in the Minecraft folder, never shared.
const NOT_SHARED: [&str; 16] = [
    "installations", "standards", "versions", "libraries", "assets", "runtime", "bin", "natives",
    "launcher", "downloads", "webcache", "webcache2", "treatment_tags.json", "updateSourceCache.json",
    "realms_persistence.json", "quickPlay",
];

/// A top-level name in the Minecraft folder that Shared can link. Logs and
/// caches can be; launcher files and backups (servers.dat_old, options.txt.bak) can't.
fn shareable(name: &str) -> bool {
    valid_name(name)
        && !NOT_SHARED.contains(&name)
        && !["launcher_", "clientId", "nativeUpdaterLog"].iter().any(|p| name.starts_with(p))
        && !name.ends_with("_old")
        && !name.ends_with(".bak")
}

/// What Shared offers until the user adds or removes something.
const SHARED_DEFAULT: [&str; 5] = ["resourcepacks", "saves", "screenshots", "options.txt", "servers.dat"];

/// Shared's list of items, kept in standards/ (hidden, so it's no standard).
const SHARED_FILE: &str = ".shared.json";

fn read_shared_in(dir: &Path) -> Vec<String> {
    fs::read_to_string(dir.join(SHARED_FILE))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| SHARED_DEFAULT.iter().map(|n| n.to_string()).collect())
}

fn write_shared_in(dir: &Path, items: &[String]) -> CmdResult<()> {
    fs::create_dir_all(dir).map_err(err)?;
    write_atomic(&dir.join(SHARED_FILE), &serde_json::to_vec_pretty(items).map_err(err)?).map_err(err)
}

fn shared_item_ok(n: &str) -> bool {
    valid_dest(n) && shareable(n.split('/').next().unwrap_or_default())
}

/// Shared links installations already have, so none become invisible when
/// they aren't on the list.
fn live_shared_links() -> Vec<String> {
    let Ok(mc) = fs::canonicalize(mc_dir()) else { return vec![] };
    let mut out = vec![];
    for name in installation_names() {
        let inst = installations_dir().join(name);
        let mut links: Vec<PathBuf> =
            visible_children(&inst).into_iter().map(|(_, p)| p).filter(|p| is_link(p)).collect();
        if !is_link(&inst.join(MERGED)) {
            links_under(&inst.join(MERGED), &mut links);
        }
        for l in links.iter().filter(|l| link_source(l).as_deref() == Some(SHARED)) {
            let target = fs::canonicalize(l).ok();
            let rel = target.as_deref().and_then(|t| t.strip_prefix(&mc).ok()).map(slash_path);
            if let Some(r) = rel.filter(|r| l.strip_prefix(&inst).is_ok_and(|x| slash_path(x) == *r)) {
                out.push(r);
            }
        }
    }
    out
}

fn shared_items() -> Vec<String> {
    let mut items = read_shared_in(&standards_dir());
    items.extend(live_shared_links());
    let mut seen = std::collections::HashSet::new();
    items.retain(|n| shared_item_ok(n) && seen.insert(n.clone()));
    // an item inside a listed folder is already part of it
    let all = items.clone();
    items.retain(|n| !all.iter().any(|a| n.starts_with(&format!("{a}/"))));
    items
}

fn shared_entries() -> Vec<StandardEntry> {
    let mc = mc_dir();
    let mut entries = vec![];
    for n in shared_items() {
        let (p, rel) = (mc.join(&n), format!("{SHARED}/{n}"));
        let folder = SHARED_DIRS.contains(&n.as_str());
        if folder || p.symlink_metadata().is_err() {
            entries.push(StandardEntry { rel_path: rel, scope: "global".into(), is_dir: folder, missing: !folder, name: n });
        } else {
            push_entry(&mut entries, rel, "global", n, &p);
        }
    }
    entries
}

fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && !n.starts_with('.')
        && !n.contains(['/', '\\', '\0'])
        && (!cfg!(windows)
            || (!n.ends_with(['.', ' '])
                && !n.chars().any(|c| c.is_control() || "<>:\"|?*".contains(c))
                && !matches!(n.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase().as_str(),
                    "CON" | "PRN" | "AUX" | "NUL" | "COM1" | "COM2" | "COM3" | "COM4" | "COM5" | "COM6" | "COM7" | "COM8" | "COM9"
                    | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5" | "LPT6" | "LPT7" | "LPT8" | "LPT9")))
}

fn standard_dir(name: &str) -> CmdResult<PathBuf> {
    let d = standards_dir().join(name);
    if valid_name(name) && d.is_dir() && fs::canonicalize(&d).is_ok_and(|p| {
        fs::canonicalize(mc_dir()).is_ok_and(|root| p.starts_with(root.join("standards")))
    }) {
        Ok(d)
    } else {
        Err(format!("no standard named \"{name}\""))
    }
}

fn visible_children(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut v: Vec<_> = fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| (e.file_name().to_string_lossy().to_string(), e.path()))
                .filter(|(n, _)| !n.starts_with('.'))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

fn read_links(dir: &Path) -> Vec<String> {
    let v: Value = fs::read_to_string(dir.join(LINKS_FILE))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null);
    let existing = installation_names();
    v["installations"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str())
                .filter(|n| existing.iter().any(|e| e == n)) // drop deleted installs
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

/// Kept for the Config page's single-file sharing and the link wizard.
const MERGED: &str = "config";

fn push_entry(entries: &mut Vec<StandardEntry>, rel: String, scope: &str, name: String, path: &Path) {
    entries.push(StandardEntry { rel_path: rel, scope: scope.into(), is_dir: path.is_dir(), missing: false, name });
}

/// "fabric/indigo.properties": plain names joined by '/', nothing hidden, no "..".
fn valid_rel(r: &str) -> bool {
    !r.is_empty() && r.split('/').all(valid_name)
}

/// "options.txt", or anything inside a folder like "config/fabric/indigo.properties".
fn valid_dest(d: &str) -> bool {
    valid_rel(d)
}

/// Symlinks anywhere under `dir`, without following them.
fn links_under(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        match e.file_type() {
            Ok(_) if is_link(&e.path()) => out.push(e.path()),
            Ok(t) if t.is_dir() => links_under(&e.path(), out),
            _ => {}
        }
    }
}

/// The first symlinked folder on the way from `inst` down to `dest`.
fn linked_ancestor(inst: &Path, dest: &Path) -> Option<PathBuf> {
    let rel: Vec<_> = dest.strip_prefix(inst).ok()?.iter().collect();
    let mut p = inst.to_path_buf();
    for c in &rel[..rel.len().saturating_sub(1)] {
        p.push(c);
        if is_link(&p) {
            return Some(p);
        }
    }
    None
}

#[tauri::command(async)]
fn list_standards() -> CmdResult<Vec<Standard>> {
    let names = installation_names();
    // installation -> its live entries, for those with any
    let linked_of = |entries: &[StandardEntry]| -> std::collections::HashMap<String, Vec<String>> {
        names
            .iter()
            .map(|n| (n.clone(), linked_entries(&installations_dir().join(n), entries)))
            .filter(|(_, v)| !v.is_empty())
            .collect()
    };
    let shared_entries = shared_entries();
    let shared_linked = linked_of(&shared_entries);
    let mut out = vec![Standard {
        name: SHARED.into(),
        path: mc_dir().to_string_lossy().into(),
        builtin: true,
        installations: names.iter().filter(|n| shared_linked.contains_key(*n)).cloned().collect(),
        linked: shared_linked,
        entries: shared_entries,
        // loose pictures in standards/ itself belong to no standard, so they show here
        images: images_in(&standards_dir()),
    }];
    // loose files at the top level aren't part of any standard and are ignored
    for (std_name, std_path) in visible_children(&standards_dir()) {
        if !std_path.is_dir() || std_name == SHARED {
            continue;
        }
        let mut entries = vec![];
        for (name, path) in visible_children(&std_path) {
            if path.is_dir() && is_version_name(&name) {
                // old version subfolders stay readable so existing links keep working;
                // the app no longer limits them to one version (see entriesFor in api.ts)
                for (cname, cpath) in visible_children(&path) {
                    push_entry(&mut entries, format!("{std_name}/{name}/{cname}"), &name, cname, &cpath);
                }
            } else if !is_image(&name, &path) && !name.ends_with("_old") && !name.ends_with(".bak") {
                // top-level pictures are the standard's images, not game files
                push_entry(&mut entries, format!("{std_name}/{name}"), "global", name, &path);
            }
        }
        entries.sort_by(|a, b| (&a.scope, &a.name).cmp(&(&b.scope, &b.name)));
        let installations = read_links(&std_path);
        let mut linked = linked_of(&entries);
        linked.retain(|n, _| installations.contains(n));
        out.push(Standard {
            images: images_in(&std_path),
            builtin: false,
            installations,
            linked,
            path: std_path.to_string_lossy().into(),
            name: std_name,
            entries,
        });
    }
    Ok(out)
}

fn new_std_name(n: &str) -> CmdResult<&str> {
    let n = n.trim();
    if !valid_name(n) || n.contains('\\') {
        return Err("Invalid standard name".into());
    }
    if n.eq_ignore_ascii_case(SHARED) {
        return Err("\"Shared\" is the built-in standard".into());
    }
    Ok(n)
}

#[tauri::command(async)]
fn ensure_standards_dir() -> CmdResult<String> {
    let _standards = try_standards_write()?;
    let dir = standards_dir();
    fs::create_dir_all(&dir).map_err(err)?;
    Ok(dir.to_string_lossy().into())
}

#[tauri::command(async)]
fn create_standard(name: String) -> CmdResult<String> {
    let _standards = try_standards_write()?;
    let name = new_std_name(&name)?;
    let d = standards_dir().join(name);
    if d.exists() {
        return Err(format!("\"{name}\" already exists"));
    }
    fs::create_dir_all(&d).map_err(err)?;
    Ok(d.to_string_lossy().into())
}

fn write_links(dir: &Path, installations: &[String]) -> CmdResult<()> {
    let text = serde_json::to_string_pretty(&json!({ "installations": installations }))
        .map_err(err)?;
    write_atomic(&dir.join(LINKS_FILE), text.as_bytes()).map_err(err)
}

fn add_link(dir: &Path, inst: &str) -> CmdResult<()> {
    let mut v = read_links(dir);
    if !v.iter().any(|n| n == inst) {
        v.push(inst.into());
    }
    write_links(dir, &v)
}

fn points_into(p: &Path, dir: &Path) -> bool {
    is_link(p) && fs::canonicalize(p).is_ok_and(|target| target.starts_with(canon(dir)))
}

/// `link` is a symlink that ends up at `src` (however the link was written,
/// e.g. Essential's relative ones).
fn links_to(link: &Path, src: &Path) -> bool {
    is_link(link) && fs::canonicalize(link).is_ok_and(|target| fs::canonicalize(src).is_ok_and(|s| target == s))
}

/// "PvP/1.21.10/config" -> "config", "PvP/options.txt" -> "options.txt"
fn standard_dest(rel: &str) -> Option<&str> {
    let (_std, rest) = rel.split_once('/')?;
    Some(match rest.split_once('/') {
        Some((first, inner)) if is_version_name(first) => inner,
        _ => rest,
    })
}

/// Where an entry lives and its name inside an installation.
fn entry_src(rel: &str) -> CmdResult<(PathBuf, String)> {
    let dest = match standard_dest(rel) {
        Some(d) if valid_rel(rel) && valid_dest(d) => d.to_string(),
        _ => return Err("invalid standards path".into()),
    };
    if rel.split_once('/').map(|(s, _)| s) == Some(SHARED) {
        let top = dest.split('/').next().unwrap_or_default();
        if !shareable(top) || rel != format!("{SHARED}/{dest}") {
            return Err(format!("can't share {dest} from the Minecraft folder"));
        }
        let src = mc_dir().join(&dest);
        if SHARED_DIRS.contains(&dest.as_str()) {
            fs::create_dir_all(&src).map_err(err)?;
        } else if src.symlink_metadata().is_err() {
            return Err(format!("the Minecraft folder has no {dest}"));
        }
        return Ok((src, dest));
    }
    let (name, sub) = rel.split_once('/').ok_or("invalid standards path")?;
    let src = standard_dir(name)?.join(sub);
    if !src.exists() || inside_mc(&src.to_string_lossy()).is_err() {
        return Err(format!("standard not found: {rel}"));
    }
    Ok((src, dest))
}

/// The entries that are live links in `inst`.
fn linked_entries(inst: &Path, entries: &[StandardEntry]) -> Vec<String> {
    entries
        .iter()
        // through its own link or a whole linked folder
        .filter(|e| entry_src(&e.rel_path).is_ok_and(|(src, dest)| matches!(link_state(inst, &src, &dest).0.state, "linked" | "partial")))
        .map(|e| e.rel_path.clone())
        .collect()
}

/// The live links from `inst` into standard `std`, at any depth.
// ponytail: walks the whole installation; fine for game folders, index if it isn't
fn links_of(inst: &Path, std: &str) -> Vec<PathBuf> {
    let mut all = vec![];
    for (_, p) in visible_children(inst) {
        if is_link(&p) {
            all.push(p);
        } else if p.is_dir() {
            links_under(&p, &mut all);
        }
    }
    if std == SHARED {
        // a link to the same spot in the Minecraft folder, at or inside an item on Shared's list
        let (mc, items) = (mc_dir(), shared_items());
        all.retain(|l| {
            l.strip_prefix(inst)
                .is_ok_and(|r| items.iter().any(|n| r.starts_with(n)) && links_to(l, &mc.join(r)))
        });
    } else {
        let dir = standards_dir().join(std);
        all.retain(|p| points_into(p, &dir));
    }
    all
}

/// Symlinks each (source, name) into `inst`, so edits on either side are live.
/// Returns what's in the way. With anything in the way and `replace` false,
/// nothing changes; with `replace`, those items go to the Trash first.
fn link_entries(inst: &Path, pairs: &[(PathBuf, String)], replace: bool) -> CmdResult<Vec<String>> {
    let mut todo = vec![];
    let mut blocked = vec![];
    for (src, name) in pairs {
        let dest = inst.join(name);
        if links_to(&dest, src) {
            continue;
        }
        if let Some(a) = linked_ancestor(inst, &dest) {
            // a folder on the way (like config/) is a link. One to the matching
            // folder here is how whole folders used to be linked: swap it for
            // per-file links quietly. Anything else is in the way.
            let depth = dest.strip_prefix(&a).map_or(0, |r| r.iter().count());
            let a_name = slash_path(a.strip_prefix(inst).unwrap_or(&a));
            if !src.ancestors().nth(depth).is_some_and(|s| links_to(&a, s)) && !blocked.contains(&a_name) {
                blocked.push(a_name);
            }
            todo.push((src, dest));
            continue;
        }
        if dest.symlink_metadata().is_ok() {
            blocked.push(name.clone());
        }
        todo.push((src, dest));
    }
    if !blocked.is_empty() && !replace {
        return Ok(blocked);
    }
    let mut staged = vec![];
    let result = (|| -> CmdResult<()> {
        for (src, dest) in todo {
            while let Some(ancestor) = linked_ancestor(inst, &dest) {
                expand_link(&ancestor).map_err(err)?;
            }
            let link = stage_entry(&dest, |p| symlink(src, p))?;
            staged.push((Some(link), dest));
        }
        Ok(())
    })();
    if let Err(e) = result {
        for (link, _) in staged {
            let _ = remove_link(&link.unwrap());
        }
        return Err(e);
    }
    publish_entries(&staged)?;
    Ok(blocked)
}

/// Removes links; with `keep`, each becomes a real copy of what it pointed at.
/// The originals are never touched.
fn detach(links: &[PathBuf], keep: bool) -> CmdResult<()> {
    let mut staged: Vec<(Option<PathBuf>, PathBuf)> = vec![];
    for p in links {
        if staged.iter().any(|(_, dest)| dest == p) {
            continue;
        }
        let copy = if keep {
            match stage_entry(p, |dest| copy_recursive(&fs::canonicalize(p)?, dest)) {
                Ok(copy) => Some(copy),
                Err(e) => {
                    for (copy, _) in staged {
                        let _ = remove_entry(&copy.unwrap());
                    }
                    return Err(e);
                }
            }
        } else {
            None
        };
        staged.push((copy, p.clone()));
    }
    publish_entries(&staged)
}

/// Returns the items in the way (see `link_entries`); when non-empty and
/// `replace` is false, nothing was linked.
#[tauri::command(async)]
fn link_standard(
    name: String,
    installation: String,
    rel_paths: Vec<String>,
    replace: bool,
) -> CmdResult<Vec<String>> {
    let _standards = try_standards_write()?;
    let std = if name == SHARED { None } else { Some(standard_dir(&name)?) };
    let inst = game_dir(Some(&installation))?;
    let pairs = rel_paths.iter().map(|r| entry_of(&name, r)).collect::<CmdResult<Vec<_>>>()?;
    let blocked = link_entries(&inst, &pairs, replace)?;
    if let Some(std) = std.filter(|_| blocked.is_empty() || replace) {
        add_link(&std, &installation)?;
    }
    Ok(blocked)
}

/// The standard's folder holding entries `rels`. For Shared that's the Minecraft
/// folder's own, so a folder link shares all of it, not just the listed files.
fn folder_src(name: &str, folder: &str, rels: &[String]) -> CmdResult<PathBuf> {
    if !(folder == MERGED || folder.starts_with("config/")) || !valid_dest(folder) {
        return Err(format!("can't link {folder} as a folder"));
    }
    let mut found: Option<PathBuf> = None;
    for r in rels {
        let (src, dest) = entry_of(name, r)?;
        let inner = dest.strip_prefix(&format!("{folder}/")).ok_or(format!("{r} isn't in {folder}"))?;
        let dir = src.ancestors().nth(inner.split('/').count()).map(Path::to_path_buf);
        if found.is_some() && found != dir {
            return Err(format!("{folder} is spread over version folders"));
        }
        found = dir;
    }
    found.ok_or(format!("{folder} is empty"))
}

/// Files and links under `dir`, without following links.
fn items_under(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        match e.file_type() {
            Ok(t) if t.is_dir() => items_under(&e.path(), out),
            Ok(_) => out.push(e.path()),
            _ => {}
        }
    }
}

/// What a folder link to `src` would replace. Links to the same files don't count.
fn folder_in_way(inst: &Path, src: &Path, folder: &str) -> Vec<String> {
    let dir = inst.join(folder);
    if links_to(&dir, src) {
        return vec![];
    }
    if is_link(&dir) {
        return vec![folder.to_string()];
    }
    let mut items = vec![];
    items_under(&dir, &mut items);
    let mut way: Vec<String> = items
        .iter()
        .filter(|p| p.file_name().is_some_and(|n| n != ".DS_Store"))
        .filter(|p| !p.strip_prefix(&dir).is_ok_and(|r| links_to(p, &src.join(r))))
        .filter_map(|p| p.strip_prefix(inst).ok().map(slash_path))
        .collect();
    way.sort();
    way
}

/// Makes `folder` one link to `src`. Returns what's in the way; unless
/// `replace`, nothing changes then. Real files go to the Trash, links just go.
fn link_folder_in(inst: &Path, src: &Path, folder: &str, replace: bool) -> CmdResult<Vec<String>> {
    let dest = inst.join(folder);
    if let Some(a) = linked_ancestor(inst, &dest) {
        return Err(format!("{} is already a linked folder", slash_path(a.strip_prefix(inst).unwrap_or(&a))));
    }
    if links_to(&dest, src) {
        return Ok(vec![]);
    }
    let way = folder_in_way(inst, src, folder);
    if !way.is_empty() && !replace {
        return Ok(way);
    }
    let staged = stage_entry(&dest, |p| symlink(src, p))?;
    publish_entries(&[(Some(staged), dest)])?;
    Ok(way)
}

/// Links a whole config folder, so new files in it are shared too.
#[tauri::command(async)]
fn link_folder(name: String, installation: String, folder: String, rel_paths: Vec<String>, replace: bool) -> CmdResult<Vec<String>> {
    let _standards = try_standards_write()?;
    let src = folder_src(&name, &folder, &rel_paths)?;
    let inst = game_dir(Some(&installation))?;
    let dest = inst.join(&folder);
    if replace && dest.is_dir() && !links_to(&dest, &src) {
        let reviewed: std::collections::HashSet<_> = rel_paths.iter().filter_map(|r| standard_dest(r)).collect();
        for (path, is_dir) in complete_tree(&dest).map_err(err)? {
            if is_dir || path.file_name().is_some_and(|n| n == ".DS_Store") {
                continue;
            }
            let rel = slash_path(path.strip_prefix(&inst).map_err(err)?);
            let inner = path.strip_prefix(&dest).map_err(err)?;
            if !reviewed.contains(rel.as_str()) && !links_to(&path, &src.join(inner)) {
                return Err(format!("{rel} wasn't part of this comparison. Link the reviewed files individually."));
            }
        }
    }
    let way = link_folder_in(&inst, &src, &folder, replace)?;
    if (way.is_empty() || replace) && name != SHARED {
        add_link(&standard_dir(&name)?, &installation)?;
    }
    Ok(way)
}

/// Unlinks all of standard `name`, or with `rel_paths` just those entries;
/// with `keep`, each becomes a real copy. Once nothing is linked any more,
/// the installation leaves the standard's list.
#[tauri::command(async)]
fn unlink_standard(
    name: String,
    installation: String,
    keep: bool,
    rel_paths: Option<Vec<String>>,
) -> CmdResult<()> {
    let _standards = try_standards_write()?;
    let inst = game_dir(Some(&installation))?;
    let mut links = vec![];
    match &rel_paths {
        None => links = links_of(&inst, &name),
        Some(rels) => {
            for r in rels {
                let (src, dest) = entry_of(&name, r)?;
                let item = inst.join(&dest);
                let (state, _) = link_state(&inst, &src, &dest);
                if state.state == "partial" {
                    for p in state.parts {
                        let child = item.join(p);
                        if !links.contains(&child) {
                            links.push(child);
                        }
                    }
                } else if state.state == "linked" {
                    while let Some(ancestor) = linked_ancestor(&inst, &item) {
                        expand_link(&ancestor).map_err(err)?;
                    }
                    if !links.contains(&item) {
                        links.push(item);
                    }
                }
            }
        }
    }
    detach(&links, keep)?;
    forget_if_unlinked(&name, &inst, &installation)
}

/// Once nothing of a standard is linked, the installation leaves its list.
fn forget_if_unlinked(name: &str, inst: &Path, installation: &str) -> CmdResult<()> {
    if name == SHARED || !links_of(inst, name).is_empty() {
        return Ok(());
    }
    let std = standard_dir(name)?;
    let v: Vec<String> = read_links(&std).into_iter().filter(|n| n != installation).collect();
    write_links(&std, &v)
}

/// An entry of standard `name`: where it lives and its name inside an installation.
fn entry_of(name: &str, rel: &str) -> CmdResult<(PathBuf, String)> {
    match rel.split_once('/') {
        Some((s, _)) if s == name => entry_src(rel),
        _ => Err(format!("{rel} isn't part of \"{name}\"")),
    }
}

#[derive(Serialize, Debug, PartialEq)]
struct LinkState {
    /// "linked"; "free": nothing there yet; "own": the installation's own copy,
    /// which linking moves to the Trash; "other": a link to somewhere else
    state: &'static str,
    /// for "other": the standard it's linked from, when it's one
    from: Option<String>,
    /// for "partial": the installation's own folder with some of the entry
    /// linked inside it, those paths relative to the entry
    parts: Vec<String>,
}

/// How entry `src` stands in `inst` under `name`, and the link that does (or
/// would) carry it: the item itself, or a linked folder on the way to it (how
/// whole folders like config/ used to be linked).
fn link_state(inst: &Path, src: &Path, name: &str) -> (LinkState, PathBuf) {
    let dest = inst.join(name);
    let link = linked_ancestor(inst, &dest).unwrap_or_else(|| dest.clone());
    let depth = dest.strip_prefix(&link).map_or(0, |r| r.iter().count());
    let state = if src.ancestors().nth(depth).is_some_and(|s| links_to(&link, s)) {
        "linked"
    } else if is_link(&link) {
        "other"
    } else if link.symlink_metadata().is_ok() {
        "own"
    } else {
        "free"
    };
    let parts = if state == "own" && src.is_dir() { parts_linked(&dest, src) } else { vec![] };
    let state = if parts.is_empty() { state } else { "partial" };
    let from = (state == "other").then(|| link_source(&link)).flatten();
    (LinkState { state, from, parts }, link)
}

/// Links inside the real folder `dir` to the same spots inside `src`, relative to `dir`.
// ponytail: walks the whole folder each time; cache per installation if big saves/ get slow
fn parts_linked(dir: &Path, src: &Path) -> Vec<String> {
    let mut links = vec![];
    links_under(dir, &mut links);
    let mut out: Vec<String> = links
        .iter()
        .filter_map(|l| l.strip_prefix(dir).ok().filter(|r| links_to(l, &src.join(r))).map(slash_path))
        .collect();
    out.sort();
    out
}

/// The standard a link points into, if any.
fn link_source(link: &Path) -> Option<String> {
    let t = fs::canonicalize(link).ok()?;
    if let Some(r) = fs::canonicalize(standards_dir()).ok().and_then(|s| t.strip_prefix(s).ok().map(PathBuf::from)) {
        return r.iter().next().map(|c| c.to_string_lossy().into());
    }
    let mc = fs::canonicalize(mc_dir()).ok()?;
    let r = t.strip_prefix(&mc).ok()?;
    let top = r.iter().next()?.to_string_lossy();
    shareable(&top).then(|| SHARED.into())
}

/// What's inside a folder entry: (name, is a folder), for picking part of it.
#[tauri::command(async)]
fn entry_children(name: String, rel: String) -> CmdResult<Vec<(String, bool)>> {
    let (src, _) = entry_of(&name, &rel)?;
    Ok(visible_children(&src).into_iter().map(|(n, p)| (n, p.is_dir())).collect())
}

/// Which of `dests` ("config/sodium.json") the standard has already.
#[tauri::command(async)]
fn standard_has(name: String, dests: Vec<String>) -> CmdResult<Vec<String>> {
    let dir = standard_dir(&name)?;
    Ok(dests.into_iter().filter(|d| valid_dest(d) && dir.join(d).symlink_metadata().is_ok()).collect())
}

/// How each entry stands in an installation, in the order asked.
#[tauri::command(async)]
fn link_states(name: String, installation: String, rel_paths: Vec<String>) -> CmdResult<Vec<LinkState>> {
    let inst = game_dir(Some(&installation))?;
    rel_paths
        .iter()
        .map(|r| entry_of(&name, r).map(|(src, dest)| link_state(&inst, &src, &dest).0))
        .collect()
}

/// Moves files from an installation's config/ (`names` relative to it, like
/// "fabric/indigo.properties") into standard `standard` and links them back.
/// Where it already has one: returned, and nothing changes unless `replace`.
#[tauri::command(async)]
fn share_config(installation: String, standard: String, names: Vec<String>, replace: bool) -> CmdResult<Vec<String>> {
    let _standards = try_standards_write()?;
    let names: Vec<String> = names.iter().map(|n| format!("{MERGED}/{n}")).collect();
    let std = standard_dir(&standard)?;
    let blocked = share_in(&game_dir(Some(&installation))?, &std, &names, replace)?;
    if blocked.is_empty() || replace {
        add_link(&std, &installation)?;
    }
    Ok(blocked.iter().map(|n| n[MERGED.len() + 1..].to_string()).collect())
}

/// Puts items into a standard ("journeymap", "options.txt", "config/x.json").
/// From an installation they move in and
/// are linked back; from the Minecraft folder they're copied (for Shared,
/// which is that folder, they just join the list). Where the standard already
/// has one, returns those names and changes nothing unless `replace`
/// (the standard's copy wins) or, for folders, `merge` (both kept).
#[tauri::command(async)]
fn add_to_standard(
    standard: String,
    from: Option<String>,
    names: Vec<String>,
    replace: bool,
    merge: bool,
) -> CmdResult<Vec<String>> {
    let _standards = try_standards_write()?;
    let shared = standard == SHARED;
    let std = if shared { mc_dir() } else { standard_dir(&standard)? };
    let here = game_dir(from.as_deref())?;
    let mut seen = std::collections::HashSet::new();
    let names: Vec<String> = names
        .iter()
        .map(|n| n.trim().trim_matches('/').to_string())
        .filter(|n| seen.insert(n.clone()))
        .collect();
    for n in &names {
        let top = n.split('/').next().unwrap_or_default();
        if !valid_dest(n) || (shared && !shared_item_ok(n)) || (!shared && is_version_name(top)) {
            return Err(format!("can't add {n}"));
        }
    }
    let blocked = match &from {
        Some(tag) => match add_linked(&here, &std, &names, replace, merge, tag) {
            Ok(blocked) => blocked,
            Err(e) => {
                if !shared && !links_of(&here, &standard).is_empty() {
                    let _ = add_link(&std, tag);
                }
                return Err(e);
            }
        },
        None if shared => match names.iter().find(|n| std.join(n).symlink_metadata().is_err()) {
            Some(n) => return Err(format!("the Minecraft folder has no {n}")),
            None => vec![],
        },
        None => add_copied(&here, &std, &names, replace)?,
    };
    if !blocked.is_empty() && !replace {
        return Ok(blocked);
    }
    if shared {
        let mut items = read_shared_in(&standards_dir());
        items.extend(names.iter().filter(|n| !items.contains(n)).cloned().collect::<Vec<_>>());
        write_shared_in(&standards_dir(), &items)?;
    } else if let Some(inst) = &from {
        add_link(&std, inst)?;
    }
    Ok(blocked)
}

fn add_linked(inst: &Path, std: &Path, names: &[String], replace: bool, merge: bool, tag: &str) -> CmdResult<Vec<String>> {
    let (dirs, rest): (Vec<String>, Vec<String>) = names.iter().cloned().partition(|n| {
        let own = inst.join(n);
        let dst = std.join(n);
        merge && !n.contains('/') && own.is_dir() && !is_link(&own) && dst.is_dir()
    });
    let mut dir_pairs = vec![];
    for n in &dirs {
        let (own, dst) = (inst.join(n), std.join(n));
        if rest.iter().any(|entry| Path::new(entry).starts_with(n)) {
            return Err(format!("Select either {n} or its individual files"));
        }
        if is_link(&dst) {
            return Err(format!("{n} is a linked folder in the Standard"));
        }
        if linked_ancestor(inst, &own).is_some() {
            return Err(format!("{n} is inside a linked folder — relink it under Standards first"));
        }
        if linked_ancestor(std, &dst).is_some() {
            return Err(format!("{n} is inside a linked Standard folder"));
        }
        if canon(&own) == canon(&dst) {
            return Err(format!("{n} is already the same folder"));
        }
        dir_pairs.push((dst, n.clone()));
    }
    let (pairs, blocked) = share_plan(inst, std, &rest)?;
    if !blocked.is_empty() && !replace {
        return Ok(blocked);
    }
    share_apply(inst, pairs)?;
    merge_and_link(inst, &dir_pairs, tag)?;
    Ok(blocked)
}

fn add_copied(here: &Path, std: &Path, names: &[String], replace: bool) -> CmdResult<Vec<String>> {
    if let Some(n) = names.iter().find(|n| here.join(n).symlink_metadata().is_err()) {
        return Err(format!("no {n} here"));
    }
    let blocked: Vec<String> = names.iter().filter(|n| std.join(n).symlink_metadata().is_ok()).cloned().collect();
    if !blocked.is_empty() && !replace {
        return Ok(blocked);
    }
    let mut staged = vec![];
    for n in names {
        let dest = std.join(n);
        let prepared = if linked_ancestor(std, &dest).is_none() {
            stage_entry(&dest, |p| copy_recursive(&here.join(n), p))
        } else {
            Err(format!("{n} is inside a linked Standard folder"))
        };
        match prepared {
            Ok(copy) => staged.push((Some(copy), dest)),
            Err(e) => {
                for (copy, _) in staged {
                    let _ = remove_entry(&copy.unwrap());
                }
                return Err(e);
            }
        }
    }
    publish_entries(&staged)?;
    Ok(blocked)
}

/// Shared's list without `gone`. A listed folder losing only some files
/// becomes the rest of its files (`listed`: every entry now shown).
fn shared_without(items: &[String], gone: &[String], listed: &[String]) -> Vec<String> {
    let mut out = vec![];
    for n in items {
        let under = format!("{n}/");
        if gone.contains(n) || gone.iter().any(|g| n.starts_with(&format!("{g}/"))) {
            continue;
        }
        if gone.iter().any(|g| g.starts_with(&under)) {
            out.extend(listed.iter().filter(|l| l.starts_with(&under) && !gone.contains(l)).cloned());
        } else {
            out.push(n.clone());
        }
    }
    out
}

/// Swaps a folder link for a real folder of links to what's inside it, so one
/// item in it can become a real copy while the rest stay linked.
fn expand_link(link: &Path) -> std::io::Result<()> {
    let real = fs::canonicalize(link)?;
    let name = link.file_name().unwrap_or_default().to_string_lossy();
    let staged = link.with_file_name(format!(".{name}.mim-expand"));
    let built = fs::create_dir(&staged).and_then(|_| {
        fs::read_dir(&real)?.try_for_each(|e| {
            let e = e?;
            symlink(e.path(), staged.join(e.file_name()))
        })
    });
    if let Err(e) = built {
        let _ = fs::remove_dir_all(&staged); // only links; doesn't follow them
        return Err(e);
    }
    remove_link(link)?;
    fs::rename(&staged, link).inspect_err(|_| {
        let _ = symlink(&real, link);
        let _ = fs::remove_dir_all(&staged);
    })
}

/// Removes every installation's links to these entries; with `keep`, each
/// becomes a real copy. An entry seen through a whole linked folder just
/// follows that folder, unless it's keeping a copy: then the folder opens up.
fn free_entries(insts: &[PathBuf], pairs: &[(PathBuf, String)], keep: bool) -> CmdResult<()> {
    let mut links = vec![];
    for i in insts {
        for (src, dest) in pairs {
            let (state, link) = link_state(i, src, dest);
            if state.state == "partial" {
                links.extend(state.parts.iter().map(|p| i.join(dest).join(p)));
                continue;
            }
            if state.state != "linked" {
                continue;
            }
            let item = i.join(dest);
            if link != item {
                if !keep {
                    continue;
                }
                while let Some(folder) = linked_ancestor(i, &item) {
                    expand_link(&folder).map_err(err)?;
                }
            }
            links.push(item);
        }
    }
    detach(&links, keep)
}

/// Takes items out of a standard. Installations linking them keep a real copy
/// with `keep`, otherwise lose the link. A standard's own files go to the
/// Trash; Shared's stay in the Minecraft folder and just leave its list.
#[tauri::command(async)]
fn remove_from_standard(name: String, rel_paths: Vec<String>, keep: bool) -> CmdResult<()> {
    let _standards = try_standards_write()?;
    let shared = name == SHARED;
    let (mut pairs, mut gone) = (vec![], vec![]);
    for r in &rel_paths {
        if shared {
            let item = r
                .strip_prefix(&format!("{SHARED}/"))
                .filter(|n| shared_item_ok(n))
                .ok_or(format!("can't remove {r}"))?;
            gone.push(item.to_string());
            // listed but not in the folder: nothing can link it
            if mc_dir().join(item).symlink_metadata().is_err() {
                continue;
            }
        }
        let (src, dest) = entry_of(&name, r)?;
        if !shared && is_version_name(&dest) {
            return Err(format!("can't remove all of {dest}"));
        }
        pairs.push((src, dest));
    }
    let names = installation_names();
    let dirs: Vec<PathBuf> = names.iter().map(|n| installations_dir().join(n)).collect();
    let archives: Vec<PathBuf> = visible_children(&mc_dir().join(".mim/archive"))
        .into_iter()
        .map(|(_, arch)| arch.join("game"))
        .collect();
    let all_dirs: Vec<PathBuf> = dirs.iter().cloned().chain(archives).collect();
    free_entries(&all_dirs, &pairs, keep)?;
    if shared {
        let listed: Vec<String> = shared_entries().into_iter().map(|e| e.name).collect();
        let items = shared_without(&read_shared_in(&standards_dir()), &gone, &listed);
        return write_shared_in(&standards_dir(), &items);
    }
    for (n, d) in names.iter().zip(&dirs) {
        forget_if_unlinked(&name, d, n)?;
    }
    for (src, _) in pairs {
        trash::delete(src).map_err(err)?;
    }
    Ok(())
}

/// Gives an installation its own copy of standard entries instead of a link.
#[tauri::command(async)]
fn copy_standard(name: String, installation: String, rel_paths: Vec<String>) -> CmdResult<()> {
    let _standards = try_standards_write()?;
    let inst = game_dir(Some(&installation))?;
    for r in &rel_paths {
        let (src, dest) = entry_of(&name, r)?;
        copy_entry(&inst, &src, &dest)?;
    }
    forget_if_unlinked(&name, &inst, &installation)
}

/// A link to `src` becomes a real copy; another link is swapped; the
/// installation's own different copy goes to the Trash.
fn copy_entry(inst: &Path, src: &Path, name: &str) -> CmdResult<()> {
    let dest = inst.join(name);
    while let Some(ancestor) = linked_ancestor(inst, &dest) {
        expand_link(&ancestor).map_err(err)?;
    }
    let (state, _) = link_state(inst, src, name);
    if state.state == "linked" {
        return detach(&[dest], true);
    }
    if !is_link(&dest) && dest.is_file() && src.is_file() {
        if fs::read(&dest).map_err(err)? == fs::read(src).map_err(err)? {
            return Ok(());
        }
    }
    let staged = stage_entry(&dest, |p| copy_recursive(src, p))?;
    publish_entries(&[(Some(staged), dest)])
}

fn share_plan(inst: &Path, std: &Path, names: &[String]) -> CmdResult<(Vec<(PathBuf, PathBuf, String)>, Vec<String>)> {
    let mut pairs = vec![];
    let mut blocked = vec![];
    for n in names {
        let (own, dst) = (inst.join(n), std.join(n));
        // inside config/ only single files, so other mod configs stay the installation's
        if !valid_dest(n) || own.symlink_metadata().is_err() || (n.contains('/') && !own.is_file()) {
            return Err(format!("no {n} here"));
        }
        if linked_ancestor(inst, &own).is_some() {
            return Err(format!("{n} is inside a linked folder — relink it under Standards first"));
        }
        if linked_ancestor(std, &dst).is_some() {
            return Err(format!("{n} is inside a linked Standard folder"));
        }
        if is_link(&own) && !links_to(&own, &dst) {
            return Err(format!("{n} is already linked from somewhere else"));
        }
        if dst.symlink_metadata().is_ok() && !links_to(&own, &dst) {
            blocked.push(n.clone());
        }
        pairs.push((own, dst, n.clone()));
    }
    Ok((pairs, blocked))
}

fn share_apply(inst: &Path, pairs: Vec<(PathBuf, PathBuf, String)>) -> CmdResult<()> {
    let mut moves = vec![];
    let result = (|| -> CmdResult<()> {
        for (own, dst, _) in &pairs {
            if dst.symlink_metadata().is_err() {
                fs::create_dir_all(dst.parent().unwrap()).map_err(err)?;
                fs::rename(own, dst).map_err(err)?;
                moves.push((own.clone(), dst.clone()));
            }
        }
        let links: Vec<_> = pairs.into_iter().map(|(_, dst, name)| (dst, name)).collect();
        link_entries(inst, &links, true)?;
        Ok(())
    })();
    if let Err(e) = result {
        for (own, dst) in moves.iter().rev() {
            if own.symlink_metadata().is_err() {
                fs::rename(dst, own).map_err(|rollback| format!("{e}. Original remains at {}: {rollback}", dst.display()))?;
            }
        }
        return Err(e);
    }
    Ok(())
}

fn share_in(inst: &Path, std: &Path, names: &[String], replace: bool) -> CmdResult<Vec<String>> {
    let (pairs, blocked) = share_plan(inst, std, names)?;
    if !blocked.is_empty() && !replace {
        return Ok(blocked);
    }
    share_apply(inst, pairs)?;
    Ok(blocked)
}

/// What's at the top of a game folder that could join a standard
/// (name, is folder). Links and launcher files are left out.
#[tauri::command(async)]
fn list_items(from: Option<String>) -> CmdResult<Vec<(String, bool)>> {
    Ok(visible_children(&game_dir(from.as_deref())?)
        .into_iter()
        .filter(|(n, p)| shareable(n) && !is_link(p))
        .map(|(n, p)| (n, p.is_dir()))
        .collect())
}

#[tauri::command(async)]
fn delete_standard(name: String) -> CmdResult<()> {
    let _standards = try_standards_write()?;
    if name == SHARED {
        return Err("The Shared standard is the Minecraft folder itself".into());
    }
    let std = standard_dir(&name)?;
    let mut links = vec![];
    for inst in installation_names() {
        links.extend(links_of(&installations_dir().join(inst), &name));
    }
    for (_, arch) in visible_children(&mc_dir().join(".mim/archive")) {
        links.extend(links_of(&arch.join("game"), &name));
    }
    detach(&links, true)?;
    trash::delete(std).map_err(err)
}

/// Renames a standard's folder and repoints every installation's links at it.
/// If a link can't be remade, everything goes back as it was.
#[tauri::command(async)]
fn rename_standard(name: String, new_name: String) -> CmdResult<()> {
    let _standards = try_standards_write()?;
    if name == SHARED {
        return Err("The Shared standard can't be renamed".into());
    }
    let new = new_std_name(&new_name)?;
    if new == name {
        return Ok(());
    }
    let old = standard_dir(&name)?;
    let dest = standards_dir().join(new);
    // "pvp" -> "PvP" is the same folder on macOS and Windows
    if dest.symlink_metadata().is_ok() && canon(&dest) != canon(&old) {
        return Err(format!("\"{new}\" already exists"));
    }
    // resolved before the move: afterwards these links are broken
    let root = canon(&old);
    let mut links = vec![];
    let installs = installation_names().into_iter().map(|i| installations_dir().join(i));
    let archives = visible_children(&mc_dir().join(".mim/archive")).into_iter().map(|(_, arch)| arch.join("game"));
    for inst in installs.chain(archives) {
        let all = links_of(&inst, &name);
        links.extend(all.into_iter().filter_map(|p| {
            let rel = fs::canonicalize(&p).ok()?.strip_prefix(&root).ok()?.to_path_buf();
            Some((p, rel))
        }));
    }
    fs::rename(&old, &dest).map_err(err)?;
    for (n, (link, rel)) in links.iter().enumerate() {
        if let Err(e) = remove_link(link).and_then(|_| symlink(dest.join(rel), link)) {
            let _ = fs::rename(&dest, &old);
            for (l, r) in &links[..=n] {
                let _ = remove_link(l);
                let _ = symlink(old.join(r), l);
            }
            return Err(err(e));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Link Existing: compare what installations already have, then link it
// ---------------------------------------------------------------------------

/// Top-level settings files worth sharing (config/ is scanned whole).
const LINK_FILES: [&str; 5] = ["options.txt", "optionsof.txt", "optionsshaders.txt", "servers.dat", "hotbar.nbt"];

/// One installation's copy of a linkable thing.
#[derive(Serialize)]
struct InstCopy {
    installation: String,
    path: String,
    /// where it's linked from (a standard's name, "Shared", "elsewhere"); None: its own
    link: Option<String>,
    size_bytes: u64,
    modified: u64,
    /// files: same hash, same content
    hash: String,
    /// folders: what's inside
    names: Vec<String>,
}

#[derive(Serialize)]
struct Linkable {
    /// "options.txt", "config/sodium.json", "saves"
    dest: String,
    is_dir: bool,
    copies: Vec<InstCopy>,
    /// folders: what Shared already has
    shared: Vec<String>,
}

fn copy_of(installation: &str, inst: &Path, p: &Path, is_dir: bool) -> Option<InstCopy> {
    let meta = fs::metadata(p).ok()?; // follows links; a broken one counts as missing
    if meta.is_dir() != is_dir {
        return None;
    }
    // the item itself, or a folder on the way (the old whole-config/ links)
    let linked = is_link(p) || linked_ancestor(inst, p).is_some();
    let link = linked.then(|| link_source(p).unwrap_or_else(|| "elsewhere".into()));
    let (hash, names) = if is_dir {
        (String::new(), visible_children(p).into_iter().map(|(n, _)| n).collect())
    } else {
        (sha512_hex(&fs::read(p).ok()?), vec![])
    };
    Some(InstCopy {
        installation: installation.into(),
        path: p.to_string_lossy().into(),
        link,
        size_bytes: if is_dir { 0 } else { meta.len() },
        modified: modified_secs(p),
        hash,
        names,
    })
}

fn scan_in(insts: &[(String, PathBuf)], mc: &Path) -> Vec<Linkable> {
    let mut out: Vec<Linkable> = SHARED_DIRS
        .iter()
        .map(|d| Linkable {
            dest: d.to_string(),
            is_dir: true,
            copies: insts.iter().filter_map(|(n, p)| copy_of(n, p, &p.join(d), true)).collect(),
            shared: visible_children(&mc.join(d)).into_iter().map(|(n, _)| n).collect(),
        })
        .collect();
    let mut files: Vec<String> = LINK_FILES.iter().map(|s| s.to_string()).collect();
    let mut cfg = std::collections::BTreeSet::new();
    for (_, p) in insts {
        let mut found = vec![];
        walk_files(&p.join(MERGED), &mut found);
        cfg.extend(
            found
                .iter()
                .map(|f| slash_path(f.strip_prefix(p.join(MERGED)).unwrap_or(f)))
                .filter(|r| valid_rel(r))
                .map(|r| format!("{MERGED}/{r}")),
        );
    }
    files.extend(cfg);
    out.extend(files.into_iter().filter_map(|dest| {
        let copies: Vec<_> = insts.iter().filter_map(|(n, p)| copy_of(n, p, &p.join(&dest), false)).collect();
        (!copies.is_empty()).then_some(Linkable { dest, is_dir: false, copies, shared: vec![] })
    }));
    out
}

/// Everything the installations could share, with each one's copy, so they can be compared.
#[tauri::command(async)]
fn scan_linkables(installations: Vec<String>) -> CmdResult<Vec<Linkable>> {
    let insts = installations
        .iter()
        .map(|n| game_dir(Some(n)).map(|p| (n.clone(), p)))
        .collect::<CmdResult<Vec<_>>>()?;
    Ok(scan_in(&insts, &mc_dir()))
}

/// A revision for the destination files and everyone currently linked to them.
#[tauri::command(async)]
fn link_target_revision(name: String, mut dests: Vec<String>) -> CmdResult<String> {
    use sha2::{Digest, Sha256};
    if !valid_name(&name) || name.eq_ignore_ascii_case(SHARED) || dests.iter().any(|d| !valid_dest(d)) {
        return Err("invalid Standard destination".into());
    }
    let std = standards_dir().join(&name);
    let mut digest = Sha256::new();
    match std.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok("missing".into()),
        Err(e) => return Err(err(e)),
        Ok(_) => { standard_dir(&name)?; }
    }
    digest.update(canon(&std).as_os_str().as_encoded_bytes());
    dests.sort_unstable();
    dests.dedup();
    for dest in dests {
        digest.update([0]);
        digest.update(dest.as_bytes());
        let path = std.join(&dest);
        match path.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => digest.update(b"\0missing"),
            Err(e) => return Err(err(e)),
            Ok(_) if is_link(&path) => {
                digest.update(b"\0link");
                digest.update(fs::read_link(&path).map_err(err)?.as_os_str().as_encoded_bytes());
                if path.is_file() {
                    digest.update(fs::read(&path).map_err(err)?);
                }
            }
            Ok(meta) if meta.is_file() => {
                digest.update(b"\0file");
                digest.update(fs::read(&path).map_err(err)?);
            }
            Ok(_) => digest.update(b"\0folder"),
        }
    }
    for i in installation_names() {
        let inst = installations_dir().join(&i);
        let mut links = links_of(&inst, &name);
        links.sort_unstable();
        for link in links {
            digest.update([0]);
            digest.update(link.as_os_str().as_encoded_bytes());
            digest.update([0]);
            digest.update(canon(&link).as_os_str().as_encoded_bytes());
        }
    }
    Ok(format!("{:x}", digest.finalize()))
}

/// Copies `src` into the standard as `dest`. What the standard had there goes
/// to the Trash, unless it's the same file or the same content.
fn adopt_in(std: &Path, src: &Path, dest: &str) -> CmdResult<()> {
    if !valid_dest(dest) {
        return Err(format!("can't share {dest}"));
    }
    let target = std.join(dest);
    if linked_ancestor(std, &target).is_some() {
        return Err(format!("{dest} is inside a linked Standard folder"));
    }
    if target.symlink_metadata().is_ok() {
        if fs::canonicalize(src).is_ok_and(|s| fs::canonicalize(&target).is_ok_and(|t| s == t))
            || (target.is_file() && fs::read(&target).map_err(err)? == fs::read(src).map_err(err)?)
        {
            return Ok(());
        }
    }
    let staged = stage_entry(&target, |p| fs::copy(src, p).map(|_| ()))?;
    publish_entries(&[(Some(staged), target)])
}

/// Writes a merged file into a standard as `dest`. What it had goes to the
/// Trash, unless the content is the same.
#[tauri::command(async)]
fn adopt_text(standard: String, dest: String, text: String) -> CmdResult<()> {
    let _standards = try_standards_write()?;
    adopt_text_in(&standard_dir(&standard)?, &dest, &text)
}

fn adopt_text_in(std: &Path, dest: &str, text: &str) -> CmdResult<()> {
    if !valid_dest(dest) {
        return Err(format!("can't share {dest}"));
    }
    let target = std.join(dest);
    if linked_ancestor(std, &target).is_some() {
        return Err(format!("{dest} is inside a linked Standard folder"));
    }
    if target.symlink_metadata().is_ok() {
        if fs::read(&target).ok().as_deref() == Some(text.as_bytes()) {
            return Ok(());
        }
    }
    let staged = stage_entry(&target, |p| fs::write(p, text))?;
    publish_entries(&[(Some(staged), target)])
}

/// Puts one installation's copy of a file (the one picked to keep) into a standard.
/// The entry must be in an installation and its target must stay inside Minecraft.
#[tauri::command(async)]
fn adopt_file(standard: String, source: String, dest: String) -> CmdResult<()> {
    let _standards = try_standards_write()?;
    let src = entry_inside(&installations_dir(), &source)?;
    inside_mc(src.to_str().ok_or("invalid source path")?)?;
    adopt_in(&standard_dir(&standard)?, &src, &dest)
}

// ---------------------------------------------------------------------------
// Custom images
// ---------------------------------------------------------------------------

/// A 128px square PNG, the size the launcher shows profile icons at.
/// A file path, or a picture another installation already uses, passed as its data URL.
fn icon_png(image_path: &Path) -> CmdResult<Vec<u8>> {
    let img = match image_path.to_str().and_then(|s| s.strip_prefix("data:image/png;base64,")) {
        Some(b64) => image::load_from_memory(&base64::engine::general_purpose::STANDARD.decode(b64).map_err(err)?),
        None => image::open(image_path),
    }
    .map_err(err)?;
    let thumb = img.resize_to_fill(128, 128, image::imageops::FilterType::Lanczos3);
    let mut buf = Vec::new();
    thumb
        .write_to(&mut Cursor::new(&mut buf), image::ImageFormat::Png)
        .map_err(err)?;
    Ok(buf)
}

#[tauri::command(async)]
fn set_custom_icon(name: String, image_path: String) -> CmdResult<String> {
    let _guard = try_profile_write()?;
    launcher_closed()?;
    let inst = game_dir(Some(&name))?;
    let buf = icon_png(Path::new(&image_path))?;
    let mim = inst.join(".mim");
    fs::create_dir_all(&mim).map_err(err)?;
    let icon = mim.join("icon.png");
    let before = match fs::read(&icon) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(err(e)),
    };

    // mirror into the launcher profile so the official launcher shows it too
    let data_url = data_url_from_png(&buf);
    let mut profiles = read_profiles()?;
    let here = canon(&inst);
    let mut changed = false;
    if let Some(map) = profiles["profiles"].as_object_mut() {
        for profile in map.values_mut() {
            if profile_dir(&mc_dir(), profile) == here {
                profile["icon"] = json!(data_url);
                changed = true;
            }
        }
    }
    write_atomic(&icon, &buf).map_err(err)?;
    if changed {
        if let Err(e) = write_profiles(&profiles) {
            let rolled_back = match before {
                Some(bytes) => write_atomic(&icon, &bytes),
                None => fs::remove_file(&icon),
            };
            rolled_back.map_err(|rollback| format!("{e}. Couldn't restore the previous icon: {rollback}"))?;
            return Err(e);
        }
    }
    Ok(data_url)
}

// ---------------------------------------------------------------------------
// Resource packs
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct Pack {
    name: String,
    size_bytes: u64,
    is_dir: bool,
}

/// A resource pack's pack.mcmeta and pack.png, from a zip or a folder.
#[derive(Serialize)]
struct PackInfo {
    file: String,
    path: String,
    description: Option<String>,
    icon: Option<String>,
    format: Option<i64>,
    is_dir: bool,
    size_bytes: u64,
    modified: u64,
}

fn read_pack(p: &Path) -> PackInfo {
    let files: Vec<(String, Vec<u8>)> = if p.is_dir() {
        ["pack.mcmeta", "pack.png"]
            .iter()
            .filter_map(|n| Some((n.to_string(), fs::read(p.join(n)).ok()?)))
            .collect()
    } else {
        zip_read(p, &|n| n == "pack.mcmeta" || n == "pack.png")
    };
    let get = |n: &str| files.iter().find(|(f, _)| f == n).map(|(_, b)| b);
    // some packs start pack.mcmeta with a BOM
    let meta: Value = get("pack.mcmeta")
        .and_then(|b| serde_json::from_slice(b.strip_prefix(b"\xef\xbb\xbf").unwrap_or(b)).ok())
        .unwrap_or(Value::Null);
    let description = plain_text(&meta["pack"]["description"]);
    PackInfo {
        file: p.file_name().unwrap_or_default().to_string_lossy().into(),
        path: p.to_string_lossy().into(),
        description: (!description.trim().is_empty()).then_some(description),
        icon: get("pack.png").map(|b| data_url_from_png(b)),
        format: meta["pack"]["pack_format"].as_i64(),
        is_dir: p.is_dir(),
        size_bytes: entry_size(p),
        modified: modified_secs(p),
    }
}

#[derive(Serialize)]
struct PackList {
    dir: String,
    /// the folder is a link to the shared one
    linked: bool,
    /// turned-on packs from options.txt, top (winning) one first
    enabled: Vec<String>,
    packs: Vec<PackInfo>,
}

/// options.txt's resourcePacks list, bottom first like Minecraft keeps it.
fn pack_order(game: &Path) -> Vec<String> {
    let text = fs::read_to_string(game.join("options.txt")).unwrap_or_default();
    parse_options(&text)
        .into_iter()
        .find(|(k, _)| k == "resourcePacks")
        .and_then(|(_, v)| serde_json::from_str(&v).ok())
        .unwrap_or_default()
}

#[tauri::command(async)]
fn list_packs(installation: Option<String>) -> CmdResult<PackList> {
    let game = scope_dir(installation.as_deref())?;
    let dir = game.join("resourcepacks");
    let paths: Vec<PathBuf> = fs::read_dir(&dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| {
                    let n = p.file_name().unwrap_or_default().to_string_lossy();
                    !n.starts_with('.') && (p.is_dir() || n.ends_with(".zip"))
                })
                .collect()
        })
        .unwrap_or_default();
    let mut packs = par_map(&paths, |p| read_pack(p));
    packs.sort_by_key(|p| p.file.to_lowercase());
    Ok(PackList {
        dir: dir.to_string_lossy().into(),
        linked: is_link(&dir),
        enabled: pack_order(&game)
            .iter()
            .rev()
            .filter_map(|e| e.strip_prefix("file/").map(String::from))
            .collect(),
        packs,
    })
}

/// Sets which packs are on, top (winning) one first. Built-in entries like
/// "vanilla" and mod-provided ones stay underneath, as Minecraft expects.
#[tauri::command(async)]
fn set_packs(installation: Option<String>, enabled: Vec<String>) -> CmdResult<()> {
    let _standards = try_standards_write()?;
    set_packs_in(&scope_dir(installation.as_deref())?, &enabled)
}

fn set_packs_in(game: &Path, enabled: &[String]) -> CmdResult<()> {
    let _guard = OPTIONS_WRITE.lock().map_err(err)?;
    let opts = game.join("options.txt");
    let mut entries = read_option_entries(&opts)?;
    let mut order: Vec<String> = entries.iter().find(|(key, _)| key == "resourcePacks")
        .map(|(_, value)| serde_json::from_str::<Vec<String>>(value).map_err(err))
        .transpose()?.unwrap_or_default().into_iter().filter(|e| !e.starts_with("file/")).collect();
    if order.is_empty() {
        order.push("vanilla".into());
    }
    order.extend(enabled.iter().rev().map(|f| format!("file/{f}")));
    let value = serde_json::to_string(&order).map_err(err)?;
    match entries.iter_mut().find(|(k, _)| k == "resourcePacks") {
        Some(e) => e.1 = value,
        None => entries.push(("resourcePacks".into(), value)),
    }
    // Minecraft uses incompatibleResourcePacks as approvals. Keep them when
    // the player changes pack order or temporarily disables one.
    write_options_at(&opts, &entries)
}

#[tauri::command(async)]
fn add_packs(installation: Option<String>, files: Vec<String>) -> CmdResult<usize> {
    let _standards = try_standards_write()?;
    copy_in(&scope_dir(installation.as_deref())?.join("resourcepacks"), &files, ".zip")
}

// ---------------------------------------------------------------------------
// Mod configs — config/ plus the folders mods drop straight into the game
// folder (journeymap/, XaeroWaypoints/, schematics/ …)
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct ConfigFile {
    /// relative to config/, e.g. "sodium-options.json" or "fabric/indigo-renderer.properties"
    rel: String,
    path: String,
    size_bytes: u64,
    modified: u64,
    /// the standard its top-level entry in config/ is linked from
    linked: Option<String>,
}

#[derive(Serialize)]
struct ConfigOverview {
    dir: String,
    files: Vec<ConfigFile>,
    /// top-level things in the game folder that Minecraft itself doesn't make
    loose: Vec<FolderItem>,
}

/// Any UTF-8 file without NULs, whatever its extension (mods use many).
fn is_text_config(p: &Path) -> bool {
    fs::read(p).is_ok_and(|b| !b.contains(&0) && std::str::from_utf8(&b).is_ok())
}

/// level.dat, servers.dat, hotbar.nbt… binary NBT, gzipped or not.
fn is_nbt(p: &Path) -> bool {
    p.extension().is_some_and(|e| matches!(e.to_string_lossy().to_lowercase().as_str(), "dat" | "dat_old" | "nbt"))
}

#[tauri::command(async)]
fn list_config(installation: Option<String>) -> CmdResult<ConfigOverview> {
    let game = scope_dir(installation.as_deref())?;
    let dir = game.join("config");
    let mut paths = vec![];
    walk_files(&dir, &mut paths);
    // a standard's own files aren't linked from anywhere
    let stds = fs::canonicalize(standards_dir()).ok().filter(|s| !canon(&game).starts_with(s));
    let mut files: Vec<ConfigFile> = paths
        .iter()
        .map(|p| ConfigFile {
            rel: slash_path(p.strip_prefix(&dir).unwrap_or(p)),
            path: p.to_string_lossy().into(),
            size_bytes: fs::metadata(p).map(|m| m.len()).unwrap_or(0),
            modified: modified_secs(p),
            linked: stds.as_ref().and_then(|s| {
                Some(fs::canonicalize(p).ok()?.strip_prefix(s).ok()?.iter().next()?.to_string_lossy().into())
            }).or_else(|| is_link(p).then(|| link_source(p)).flatten()),
        })
        .collect();
    files.sort_by_key(|f| f.rel.to_lowercase());
    let loose = root_entries(&game, "other")
        .into_iter()
        .filter(|p| !p.file_name().unwrap_or_default().to_string_lossy().starts_with('.'))
        .map(|p| FolderItem {
            name: p.file_name().unwrap_or_default().to_string_lossy().into(),
            category: "other",
            size_bytes: entry_size(&p),
            is_dir: p.is_dir(),
            path: p.to_string_lossy().into(),
        })
        .collect();
    Ok(ConfigOverview { dir: dir.to_string_lossy().into(), files, loose })
}

#[tauri::command(async)]
fn read_config(path: String) -> CmdResult<String> {
    let p = inside_mc(&path)?;
    read_config_at(&p)
}

fn read_config_at(p: &Path) -> CmdResult<String> {
    config_text(p, &read_config_bytes(p)?)
}

fn read_config_bytes(p: &Path) -> CmdResult<Vec<u8>> {
    use std::io::Read;
    const MAX: u64 = 2 << 20;
    if !p.is_file() {
        return Err("That path isn't a readable config file".into());
    }
    let mut bytes = Vec::new();
    fs::File::open(p).map_err(err)?.take(MAX + 1).read_to_end(&mut bytes).map_err(err)?;
    if bytes.len() as u64 > MAX {
        return Err("That file is too big to edit here — reveal it instead".into());
    }
    Ok(bytes)
}

fn config_text(p: &Path, bytes: &[u8]) -> CmdResult<String> {
    if is_nbt(p) {
        // read-only view, merged on the real tags (see write_merged)
        if let Some(v) = unpack_nbt(bytes).ok().and_then(|(_, buf)| nbt_view(&buf)) {
            let json = serde_json::to_string_pretty(&v).map_err(err)?;
            if json.len() > 8 << 20 {
                return Err("That file is too big to compare here — reveal it instead".into());
            }
            return Ok(json);
        }
        // some mods keep plain text in a .dat: read on as text
    }
    let text = std::str::from_utf8(bytes).map_err(|_| "That file isn't plain text")?;
    if text.contains('\0') {
        return Err("That file isn't plain text".into());
    }
    Ok(text.into())
}

#[tauri::command(async)]
fn write_config(path: String, text: String, expected: Option<String>) -> CmdResult<()> {
    let _standards = try_standards_write()?;
    let _guard = CONFIG_WRITES.lock().map_err(err)?;
    let p = inside_mc(&path)?;
    if !is_text_config(&p) || !p.is_file() {
        return Err("MIM only edits existing text config files".into());
    }
    if let Some(expected) = expected {
        if read_config_at(&p)? != expected {
            return Err("This file changed since you opened it — reopen it to edit".into());
        }
    }
    write_atomic(&p, text.as_bytes()).map_err(err)
}

static CONFIG_WRITES: std::sync::Mutex<()> = std::sync::Mutex::new(());
type NbtListPicks = Vec<(String, Vec<(u8, usize)>)>;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MergeDraft {
    path: String,
    text: String,
    other_path: String,
    whole: bool,
    take: Option<Vec<String>>,
    skip: Option<Vec<String>>,
    lists: Option<NbtListPicks>,
    seen: [String; 2],
}

struct PreparedMerge {
    path: PathBuf,
    original: Vec<u8>,
    merged: Vec<u8>,
}

fn prepare_merge(draft: MergeDraft) -> CmdResult<PreparedMerge> {
    let p = inside_mc(&draft.path)?;
    let other = inside_mc(&draft.other_path)?;
    if !p.is_file() || !other.is_file() {
        return Err("MIM only edits existing config files".into());
    }
    let original = read_config_bytes(&p)?;
    let donor = read_config_bytes(&other)?;
    if config_text(&p, &original)? != draft.seen[0] || config_text(&other, &donor)? != draft.seen[1] {
        return Err(format!("{} changed since you resolved it — open Resolve again", p.display()));
    }
    let plain = !original.contains(&0) && std::str::from_utf8(&original).is_ok();
    let merged = if draft.whole {
        donor
    } else if is_nbt(&p) && (draft.take.is_some() || draft.lists.is_some()) {
        match nbt_merge(
            &original,
            &donor,
            &draft.take.unwrap_or_default(),
            &draft.skip.unwrap_or_default(),
            &draft.lists.unwrap_or_default(),
        ) {
            Ok(b) => b,
            // a .dat that's really text was merged as text in the dialog
            Err(_) if plain => draft.text.into_bytes(),
            Err(e) => return Err(e),
        }
    } else if plain {
        draft.text.into_bytes()
    } else {
        return Err("MIM only edits existing text config files".into());
    };
    Ok(PreparedMerge { path: p, original, merged })
}

/// Prepare every result from the original files before changing any of them.
#[tauri::command(async)]
fn write_merged(drafts: Vec<MergeDraft>) -> CmdResult<()> {
    let _standards = try_standards_write()?;
    let _guard = CONFIG_WRITES.lock().map_err(err)?;
    let _options = OPTIONS_WRITE.lock().map_err(err)?;
    let _servers = SERVER_WRITE.lock().map_err(err)?;
    let mut writes = drafts.into_iter().map(prepare_merge).collect::<CmdResult<Vec<_>>>()?;
    let mut seen = std::collections::HashSet::new();
    if writes.iter().any(|entry| !seen.insert(&entry.path)) {
        return Err("More than one draft edits the same linked file — reopen Resolve and keep one draft".into());
    }
    writes.retain(|entry| entry.original != entry.merged);
    for entry in &writes {
        if read_config_bytes(&entry.path)? != entry.original {
            return Err(format!("{} changed during save — open Resolve again", entry.path.display()));
        }
        let dir = std::env::temp_dir().join(format!("mim-before-merge-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).map_err(err)?;
        let old = dir.join(entry.path.file_name().ok_or("bad path")?);
        let saved = fs::write(&old, &entry.original).map_err(err).and_then(|_| trash::delete(&old).map_err(err));
        let _ = fs::remove_dir_all(&dir);
        saved?;
    }
    for (i, entry) in writes.iter().enumerate() {
        let result = read_config_bytes(&entry.path).and_then(|current| {
            if current != entry.original {
                return Err(format!("{} changed during save — open Resolve again", entry.path.display()));
            }
            write_atomic(&entry.path, &entry.merged).map_err(err)
        });
        if let Err(e) = result {
            let rollback_failed = writes[..i].iter().rev().fold(false, |failed, old| {
                let restored = read_config_bytes(&old.path).is_ok_and(|data| data == old.merged)
                    && write_atomic(&old.path, &old.original).is_ok();
                !restored || failed
            });
            return Err(if rollback_failed { format!("{e}; some originals are in the Trash") } else { e });
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Misc
// ---------------------------------------------------------------------------

#[tauri::command(async)]
fn delete_installation(name: String, remove_profile: bool) -> CmdResult<()> {
    let _guard = try_profile_write()?;
    let _standards = try_standards_write()?;
    launcher_closed()?;
    let inst = game_dir(Some(&name))?;
    if is_link(&inst) {
        return Err("Unlink this installation folder before deleting it".into());
    }
    if !remove_profile {
        return trash::delete(&inst).map_err(err);
    }
    let mut profiles = read_profiles()?;
    let here = canon(&inst);
    if let Some(map) = profiles["profiles"].as_object_mut() {
        map.retain(|_, p| profile_dir(&mc_dir(), p) != here);
    }
    let recovery = temporary_sibling(&inst);
    fs::create_dir(&recovery).map_err(err)?;
    let staged = recovery.join(&name);
    if let Err(e) = fs::rename(&inst, &staged) {
        let _ = fs::remove_dir(&recovery);
        return Err(err(e));
    }
    if let Err(e) = write_profiles(&profiles) {
        fs::rename(&staged, &inst).map_err(|rollback| format!("{e}. The installation remains at {}: {rollback}", staged.display()))?;
        let _ = fs::remove_dir(&recovery);
        return Err(e);
    }
    trash::delete(&staged).map_err(|e| format!("The profile was removed. The installation remains at {}: {e}", staged.display()))?;
    let _ = fs::remove_dir(&recovery);
    Ok(())
}

fn new_inst_name(n: &str) -> CmdResult<&str> {
    let n = n.trim();
    if !valid_name(n) || n.eq_ignore_ascii_case(SHARED) {
        return Err("That name can't be a folder name".into());
    }
    Ok(n)
}

/// Copies a folder tree, recreating symlinks as symlinks so shared folders
/// and standards stay linked instead of being copied in.
fn copy_keep_links(src: &Path, dst: &Path) -> std::io::Result<()> {
    let ft = src.symlink_metadata()?.file_type();
    if is_link(src) {
        symlink(fs::read_link(src)?, dst)
    } else if ft.is_dir() {
        fs::create_dir(dst)?;
        for e in fs::read_dir(src)? {
            let e = e?;
            copy_keep_links(&e.path(), &dst.join(e.file_name()))?;
        }
        Ok(())
    } else {
        fs::copy(src, dst).map(|_| ())
    }
}

/// Copies an installation under a new name: its folder (links stay links),
/// a launcher profile of its own and the same standards.
#[tauri::command(async)]
fn duplicate_installation(name: String, new_name: String) -> CmdResult<()> {
    let _guard = try_profile_write()?;
    let _standards = try_standards_write()?;
    launcher_closed()?;
    let new = new_inst_name(&new_name)?;
    let old = game_dir(Some(&name))?;
    let dest = installations_dir().join(new);
    if dest.symlink_metadata().is_ok() {
        return Err(format!("\"{new}\" already exists"));
    }
    let mc = mc_dir();
    let mut profiles = read_profiles()?;
    let here = canon(&old);
    let copies: Vec<Value> = profiles["profiles"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.values())
        .filter(|p| profile_dir(&mc, p) == here)
        .map(|p| {
            let mut p = p.clone();
            let now = now_iso();
            p["gameDir"] = json!(dest.to_string_lossy());
            p["name"] = json!(new);
            p["created"] = json!(now);
            p["lastUsed"] = json!(now);
            p
        })
        .collect();
    if let Err(e) = copy_keep_links(&old, &dest) {
        let _ = fs::remove_dir_all(&dest); // only ever our half-made copy; doesn't follow links
        return Err(err(e));
    }
    if !copies.is_empty() {
        for p in copies {
            profiles["profiles"][uuid::Uuid::new_v4().simple().to_string()] = p;
        }
        if let Err(e) = write_profiles(&profiles) {
            let _ = fs::remove_dir_all(&dest);
            return Err(e);
        }
    }
    for (_, std) in visible_children(&standards_dir()) {
        if std.is_dir() && read_links(&std).contains(&name) {
            add_link(&std, new)?;
        }
    }
    Ok(())
}

/// Renames an installation everywhere it's known: its folder, its launcher
/// profile (name and game folder) and the standards linked into it.
#[tauri::command(async)]
fn rename_installation(name: String, new_name: String) -> CmdResult<()> {
    let _guard = try_profile_write()?;
    let _standards = try_standards_write()?;
    launcher_closed()?;
    let new = new_inst_name(&new_name)?;
    if new == name {
        return Ok(());
    }
    let old = game_dir(Some(&name))?;
    let dest = installations_dir().join(new);
    // "pack" -> "Pack" is the same folder on macOS and Windows
    if dest.symlink_metadata().is_ok() && canon(&dest) != canon(&old) {
        return Err(format!("\"{new}\" already exists"));
    }
    let mc = mc_dir();
    let mut profiles = read_profiles()?;
    let here = canon(&old);
    let mut found = false;
    for p in profiles["profiles"].as_object_mut().into_iter().flat_map(|m| m.values_mut()) {
        if profile_dir(&mc, p) == here {
            p["gameDir"] = json!(dest.to_string_lossy());
            p["name"] = json!(new);
            found = true;
        }
    }
    let mut links = vec![];
    for (_, std) in visible_children(&standards_dir()) {
        if !std.is_dir() {
            continue;
        }
        let file = std.join(LINKS_FILE);
        let original = match fs::read(&file) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(err(e)),
        };
        // read_links filters names against the filesystem and drops stale entries.
        let mut v: Value = serde_json::from_slice(&original).map_err(err)?;
        let list = strs(&v["installations"]);
        if list.iter().any(|n| n == &name) {
            v["installations"] = json!(list.into_iter().map(|n| if n == name { new.to_owned() } else { n }).collect::<Vec<_>>());
            let updated = serde_json::to_vec_pretty(&v).map_err(err)?;
            links.push((file, original, updated));
        }
    }
    fs::rename(&old, &dest).map_err(err)?;
    let mut written = 0;
    let result = (|| {
        for (file, _, updated) in &links {
            write_atomic(file, updated).map_err(err)?;
            written += 1;
        }
        // Publish the atomic launcher update last so it needs no rollback.
        if found { write_profiles(&profiles)?; }
        Ok(())
    })();
    if let Err(e) = result {
        let mut restored = true;
        for (file, original, _) in links[..written].iter().rev() {
            restored &= write_atomic(file, original).is_ok();
        }
        restored &= fs::rename(&dest, &old).is_ok();
        return Err(if restored { e } else { format!("{e}. Installation rename rollback was incomplete.") });
    }
    Ok(())
}

#[tauri::command]
fn reveal_path(path: String, select: bool) -> CmdResult<()> {
    let root = mc_dir();
    let path = if Path::new(&path) == root {
        root
    } else {
        entry_inside(&root, &path)?
    };
    if select {
        tauri_plugin_opener::reveal_item_in_dir(&path).map_err(err)
    } else {
        let target = inside_mc(path.to_str().ok_or("invalid path")?)?;
        tauri_plugin_opener::open_path(&target, None::<&str>).map_err(err)
    }
}

#[tauri::command]
fn open_launcher() -> CmdResult<()> {
    let mut cmd = if cfg!(target_os = "macos") {
        let mut c = command("open");
        c.args(["-a", "Minecraft"]);
        c
    } else if cfg!(windows) {
        let legacy = classic_launcher();
        if legacy.is_file() && launcher_profiles_path(&mc_dir()).ends_with(CLASSIC_PROFILES) {
            command(legacy)
        } else {
            // the Microsoft Store launcher
            let mut c = command("explorer.exe");
            c.arg(r"shell:AppsFolder\Microsoft.4297127D64EC6_8wekyb3d8bbwe!Minecraft");
            c
        }
    } else {
        command("minecraft-launcher")
    };
    cmd.spawn().map_err(|e| format!("Couldn't open the Minecraft Launcher: {e}"))?;
    Ok(())
}

fn classic_launcher() -> PathBuf {
    PathBuf::from(r"C:\Program Files (x86)\Minecraft Launcher\MinecraftLauncher.exe")
}

#[derive(Serialize)]
struct McDir {
    path: String,
    sample: bool,
}

#[tauri::command]
fn minecraft_dir() -> McDir {
    McDir {
        path: mc_dir().to_string_lossy().into(),
        sample: std::env::var_os(MC_DIR_ENV).is_some(),
    }
}

// ---------------------------------------------------------------------------
// Minecraft folder cleanup (logs + caches)
// ---------------------------------------------------------------------------

/// Where a stray root-level log belongs under logs/, or None if it isn't one.
fn log_home(name: &str) -> Option<&'static str> {
    if name.starts_with("hs_err_pid") && name.ends_with(".log") {
        Some("old")
    } else if name.starts_with("launcher_") && name.contains("log") && name.ends_with(".txt") {
        Some("launcher")
    } else if name.starts_with("nativeUpdaterLog") && name.ends_with(".txt") {
        Some("updater")
    } else {
        None
    }
}

fn log_kind(rel: &Path) -> &'static str {
    let name = rel.file_name().unwrap_or_default().to_string_lossy();
    if rel.starts_with("crash-reports") || name.starts_with("hs_err_pid") {
        "crash"
    } else if name.starts_with("launcher_") || rel.starts_with("logs/launcher") {
        "launcher"
    } else if name.starts_with("nativeUpdaterLog") || rel.starts_with("logs/updater") {
        "updater"
    } else if name.starts_with("debug") || rel.starts_with("debug") {
        "debug"
    } else {
        "game"
    }
}

const LOG_DIRS: [&str; 3] = ["logs", "crash-reports", "debug"];

/// What a top-level entry of the minecraft folder is. Purges act on exactly
/// the "logs" and "cache" buckets, so the overview and the purge agree.
fn category(name: &str) -> &'static str {
    match name {
        _ if LOG_DIRS.contains(&name) || log_home(name).is_some() => "logs",
        "webcache" | "webcache2" | "downloads" | "server-resource-packs" | ".fabric"
        | "updateSourceCache.json" | "usercache.json" => "cache",
        "assets" | "libraries" | "versions" | "runtime" | "bin" => "game",
        "saves" | "resourcepacks" | "shaderpacks" | "screenshots" | "mods" | "config"
        | "installations" | "standards" | ".mim" | "servers.dat" | "servers.dat_old" | "hotbar.nbt"
        | "command_history.txt" | "options.txt" | "options.txt.bak" | "optionsof.txt" | "optionsshaders.txt" => {
            "yours"
        }
        _ if name.starts_with("launcher")
            || matches!(
                name,
                "clientId_v2.txt" | "treatment_tags.json" | "realms_persistence.json" | "quickPlay"
            ) =>
        {
            "launcher"
        }
        _ => "other",
    }
}

fn root_entries(root: &Path, cat: &str) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = fs::read_dir(root)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_name() != ".DS_Store")
                // a link (Links drawer) points at shared data, never purge through it
                .filter(|e| !is_link(&e.path()))
                .filter(|e| category(&e.file_name().to_string_lossy()) == cat)
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

fn entry_size(p: &Path) -> u64 {
    if p.is_dir() {
        dir_size(p)
    } else {
        fs::metadata(p).map(|m| m.len()).unwrap_or(0)
    }
}

fn walk_files(dir: &Path, out: &mut Vec<PathBuf>) {
    walk_depth(dir, out, 0)
}

/// Follows linked folders, so a link loop would recurse forever: stop deep down.
fn walk_depth(dir: &Path, out: &mut Vec<PathBuf>, depth: u8) {
    if depth > 24 {
        return;
    }
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_name() == ".DS_Store" {
                continue;
            }
            if path.is_dir() {
                walk_depth(&path, out, depth + 1);
            } else {
                out.push(path);
            }
        }
    }
}

fn stray_logs(root: &Path) -> Vec<(PathBuf, &'static str)> {
    let mut out = vec![];
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(home) = log_home(&name) {
                if entry.path().is_file() {
                    out.push((entry.path(), home));
                }
            }
        }
    }
    out
}

#[derive(Serialize)]
struct LogEntry {
    path: String,
    rel: String,
    name: String,
    kind: &'static str,
    modified: Option<String>,
    size_bytes: u64,
    sorted: bool,
}

fn list_logs_in(root: &Path) -> Vec<LogEntry> {
    let mut files: Vec<PathBuf> = stray_logs(root).into_iter().map(|(p, _)| p).collect();
    for d in LOG_DIRS {
        walk_files(&root.join(d), &mut files);
    }
    let mut out: Vec<LogEntry> = files
        .into_iter()
        .map(|p| {
            let rel = p.strip_prefix(root).unwrap_or(&p).to_path_buf();
            let meta = fs::metadata(&p).ok();
            LogEntry {
                kind: log_kind(&rel),
                sorted: rel.components().count() > 1,
                name: p.file_name().unwrap_or_default().to_string_lossy().into(),
                rel: rel.to_string_lossy().into(),
                path: p.to_string_lossy().into(),
                size_bytes: meta.as_ref().map(|m| m.len()).unwrap_or(0),
                modified: meta.and_then(|m| m.modified().ok()).map(|t| {
                    chrono::DateTime::<chrono::Utc>::from(t)
                        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
                }),
            }
        })
        .collect();
    out.sort_by(|a, b| b.modified.cmp(&a.modified));
    out
}

/// `thumb://localhost/<path>` → a 720px JPEG of a screenshot, cached on disk
/// so the gallery never decodes full-size PNGs.
fn screenshot_thumb(uri_path: &str) -> CmdResult<Vec<u8>> {
    let raw = percent_encoding::percent_decode(uri_path.trim_start_matches('/').as_bytes())
        .decode_utf8_lossy()
        .to_string();
    let cache = dirs::cache_dir().ok_or("no cache dir")?.join("mim/thumbs");
    make_thumb(&inside_mc(&raw)?, &cache)
}

fn make_thumb(src: &Path, cache_dir: &Path) -> CmdResult<Vec<u8>> {
    use std::hash::{Hash, Hasher};
    let meta = fs::metadata(src).map_err(err)?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (src, meta.len(), meta.modified().ok()).hash(&mut h);
    let cache = cache_dir.join(format!("{:016x}.jpg", h.finish()));
    if let Ok(bytes) = fs::read(&cache) {
        return Ok(bytes);
    }
    let img = image::open(src).map_err(err)?;
    let thumb = img.resize(720, 720, image::imageops::FilterType::Triangle).to_rgb8();
    let mut buf = vec![];
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 84)
        .encode_image(&thumb)
        .map_err(err)?;
    let _ = fs::create_dir_all(cache_dir).and_then(|_| write_atomic(&cache, &buf));
    Ok(buf)
}

/// `dir/name`, or `dir/stem-N.ext` if that's taken.
fn free_path(dir: &Path, name: &str) -> PathBuf {
    let p = dir.join(name);
    if p.symlink_metadata().is_err() {
        return p;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) => (s, format!(".{e}")),
        None => (name, String::new()),
    };
    (1..)
        .map(|n| dir.join(format!("{stem}-{n}{ext}")))
        .find(|p| p.symlink_metadata().is_err())
        .unwrap()
}

fn sort_logs_in(root: &Path) -> std::io::Result<usize> {
    let strays = stray_logs(root);
    for (path, home) in &strays {
        let dir = root.join("logs").join(home);
        fs::create_dir_all(&dir)?;
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        fs::rename(path, free_path(&dir, &name))?;
    }
    Ok(strays.len())
}

#[tauri::command(async)]
fn list_logs(installation: Option<String>) -> CmdResult<Vec<LogEntry>> {
    Ok(list_logs_in(&scope_dir(installation.as_deref())?))
}

#[tauri::command(async)]
fn sort_logs(installation: Option<String>) -> CmdResult<usize> {
    let _standards = try_standards_write()?;
    sort_logs_in(&scope_dir(installation.as_deref())?).map_err(err)
}

/// Reads a log (gunzipping .gz) — last 2 MB only, logs can be huge.
#[tauri::command(async)]
fn read_log(path: String) -> CmdResult<String> {
    let p = inside_mc(&path)?;
    use std::io::{Read, Seek, SeekFrom};
    const MAX: usize = 2 * 1024 * 1024;
    let mut file = fs::File::open(&p).map_err(err)?;
    let (bytes, truncated) = if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("gz")) {
        let mut decoder = flate2::read::MultiGzDecoder::new(file);
        let mut tail = std::collections::VecDeque::with_capacity(MAX);
        let mut chunk = [0; 64 * 1024];
        let mut truncated = false;
        loop {
            let n = decoder.read(&mut chunk).map_err(err)?;
            if n == 0 { break; }
            let discard = (tail.len() + n).saturating_sub(MAX);
            truncated |= discard != 0;
            tail.drain(..discard);
            tail.extend(&chunk[..n]);
        }
        (Vec::from(tail), truncated)
    } else {
        let offset = file.metadata().map_err(err)?.len().saturating_sub(MAX as u64);
        file.seek(SeekFrom::Start(offset)).map_err(err)?;
        let mut bytes = Vec::new();
        file.take(MAX as u64).read_to_end(&mut bytes).map_err(err)?;
        (bytes, offset != 0)
    };
    let start = if truncated {
        bytes.iter().position(|b| b & 0xc0 != 0x80).unwrap_or(bytes.len())
    } else { 0 };
    Ok(String::from_utf8_lossy(&bytes[start..]).into())
}

/// What a purge trashes: stray logs and what's inside the log folders. The
/// folders stay, since installations may link to them.
fn log_items(root: &Path) -> Vec<PathBuf> {
    root_entries(root, "logs")
        .into_iter()
        .flat_map(|p| {
            if p.is_dir() {
                fs::read_dir(&p).into_iter().flatten().flatten().map(|e| e.path()).collect()
            } else {
                vec![p]
            }
        })
        .collect()
}

#[tauri::command(async)]
fn purge_logs(installation: Option<String>) -> CmdResult<usize> {
    let _standards = try_standards_write()?;
    let t = log_items(&scope_dir(installation.as_deref())?);
    if !t.is_empty() {
        trash::delete_all(&t).map_err(err)?;
    }
    Ok(t.len())
}

#[derive(Serialize)]
struct FolderItem {
    name: String,
    path: String,
    category: &'static str,
    size_bytes: u64,
    is_dir: bool,
}

/// Every top-level entry of the minecraft folder (or an installation's game
/// folder), categorized. async so the size walk (assets/libraries can be GBs)
/// runs off the main thread.
#[tauri::command]
async fn folder_overview(installation: Option<String>) -> CmdResult<Vec<FolderItem>> {
    let paths: Vec<PathBuf> = fs::read_dir(game_dir(installation.as_deref())?)
        .map_err(err)?
        .flatten()
        .filter(|e| e.file_name() != ".DS_Store")
        .map(|e| e.path())
        .collect();
    let mut out = par_map(&paths, |p| {
        let name = p.file_name().unwrap_or_default().to_string_lossy().to_string();
        FolderItem {
            category: category(&name),
            size_bytes: entry_size(p),
            is_dir: p.is_dir(),
            path: p.to_string_lossy().into(),
            name,
        }
    });
    out.sort_by(|a, b| b.size_bytes.cmp(&a.size_bytes));
    Ok(out)
}

#[tauri::command(async)]
fn purge_cache(installation: Option<String>) -> CmdResult<usize> {
    let _standards = try_standards_write()?;
    let t = root_entries(&game_dir(installation.as_deref())?, "cache");
    if !t.is_empty() {
        trash::delete_all(&t).map_err(err)?;
    }
    Ok(t.len())
}


// ---------------------------------------------------------------------------
// NBT — just enough to read level.dat
// ---------------------------------------------------------------------------

fn take<'a>(r: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    if r.len() < n {
        return None;
    }
    let (a, b) = r.split_at(n);
    *r = b;
    Some(a)
}

fn be<const N: usize>(r: &mut &[u8]) -> Option<[u8; N]> {
    take(r, N)?.try_into().ok()
}

fn nbt_str(r: &mut &[u8]) -> Option<String> {
    let n = u16::from_be_bytes(be(r)?) as usize;
    Some(mutf8(take(r, n)?))
}

/// Java's "modified UTF-8": plain UTF-8 except NUL is C0 80 and characters past
/// U+FFFF are two 3-byte surrogates. Plain UTF-8 (older MIM writes) still reads.
fn mutf8(b: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(b) {
        return s.into();
    }
    let mut u = vec![];
    let mut i = 0;
    let at = |j: usize| b.get(j).map_or(0, |x| (x & 0x3F) as u16);
    while i < b.len() {
        let c = b[i];
        let (v, n) = if c < 0x80 {
            (c as u16, 1)
        } else if c & 0xE0 == 0xC0 {
            (((c & 0x1F) as u16) << 6 | at(i + 1), 2)
        } else if c & 0xF0 == 0xE0 {
            (((c & 0x0F) as u16) << 12 | at(i + 1) << 6 | at(i + 2), 3)
        } else {
            (0xFFFD, 1)
        };
        u.push(v);
        i += n;
    }
    String::from_utf16_lossy(&u)
}

/// One tag as JSON for comparing, typed the way Minecraft writes SNBT ("1b",
/// "2s", "3L", "0.5f", "1.0d", "[I; 1, 2]") so no two different values look
/// alike. Ints stay numbers; arrays are one value, like any number.
fn nbt_show(t: u8, r: &mut &[u8], depth: u8) -> Option<Value> {
    if depth > 64 {
        return None;
    }
    Some(match t {
        1 => json!(format!("{}b", i8::from_be_bytes(be(r)?))),
        2 => json!(format!("{}s", i16::from_be_bytes(be(r)?))),
        3 => json!(i32::from_be_bytes(be(r)?)),
        4 => json!(format!("{}L", i64::from_be_bytes(be(r)?))),
        5 => json!(format!("{:?}f", f32::from_be_bytes(be(r)?))),
        6 => json!(format!("{:?}d", f64::from_be_bytes(be(r)?))),
        7 | 11 | 12 => {
            let n = i32::from_be_bytes(be(r)?).max(0) as usize;
            let w = [1, 4, 8][(t == 11) as usize + 2 * (t == 12) as usize];
            let raw = take(r, n.checked_mul(w)?)?;
            let items: Vec<String> = raw
                .chunks(w)
                .map(|c| match t {
                    7 => format!("{}b", c[0] as i8),
                    11 => i32::from_be_bytes(c.try_into().unwrap()).to_string(),
                    _ => format!("{}L", i64::from_be_bytes(c.try_into().unwrap())),
                })
                .collect();
            let kind = ["B", "I", "L"][(t == 11) as usize + 2 * (t == 12) as usize];
            json!(format!("[{kind}; {}]", items.join(", ")))
        }
        8 => {
            let text = nbt_str(r)?;
            // Quote strings that could otherwise be mistaken for typed SNBT values.
            let typed = text.strip_suffix(['b', 's', 'L']).is_some_and(|n| n.parse::<i64>().is_ok())
                || text.strip_suffix(['f', 'd']).is_some_and(|n| n.parse::<f64>().is_ok())
                || ["[B; ", "[I; ", "[L; "].iter().any(|prefix| text.starts_with(prefix));
            if typed || text.starts_with('"') {
                json!(serde_json::to_string(&text).ok()?)
            } else {
                json!(text)
            }
        }
        9 => {
            let item = be::<1>(r)?[0];
            let n = i32::from_be_bytes(be(r)?).max(0);
            let mut v = vec![];
            for _ in 0..n {
                v.push(nbt_show(item, r, depth + 1)?);
            }
            Value::Array(v)
        }
        10 => {
            let mut m = serde_json::Map::new();
            loop {
                let ct = be::<1>(r)?[0];
                if ct == 0 {
                    break;
                }
                let name = nbt_str(r)?;
                // two keys that read alike can't be told apart: not comparable
                if m.insert(name, nbt_show(ct, r, depth + 1)?).is_some() {
                    return None;
                }
            }
            Value::Object(m)
        }
        _ => return None,
    })
}

fn nbt_view(buf: &[u8]) -> Option<Value> {
    let mut r = buf;
    let t = be::<1>(&mut r)?[0];
    nbt_str(&mut r)?;
    nbt_show(t, &mut r, 0)
}

/// One tag payload as JSON. Longs become strings (seeds overflow JS numbers);
/// byte/int/long arrays come out as arrays.
fn nbt_payload(t: u8, r: &mut &[u8], depth: u8) -> Option<Value> {
    if depth > 64 {
        return None;
    }
    Some(match t {
        1 => json!(i8::from_be_bytes(be(r)?)),
        2 => json!(i16::from_be_bytes(be(r)?)),
        3 => json!(i32::from_be_bytes(be(r)?)),
        4 => json!(i64::from_be_bytes(be(r)?).to_string()),
        5 => json!(f32::from_be_bytes(be(r)?)),
        6 => json!(f64::from_be_bytes(be(r)?)),
        7 | 11 | 12 => {
            let n = i32::from_be_bytes(be(r)?).max(0) as usize;
            let width = match t {
                7 => 1,
                11 => 4,
                _ => 8,
            };
            let raw = take(r, n.checked_mul(width)?)?;
            Value::Array(
                raw.chunks(width)
                    .map(|c| match t {
                        7 => json!(c[0] as i8),
                        11 => json!(i32::from_be_bytes(c.try_into().unwrap())),
                        _ => json!(i64::from_be_bytes(c.try_into().unwrap()).to_string()),
                    })
                    .collect(),
            )
        }
        8 => json!(nbt_str(r)?),
        9 => {
            let item = be::<1>(r)?[0];
            let n = i32::from_be_bytes(be(r)?).max(0);
            let mut v = vec![];
            for _ in 0..n {
                v.push(nbt_payload(item, r, depth + 1)?);
            }
            Value::Array(v)
        }
        10 => {
            let mut m = serde_json::Map::new();
            loop {
                let ct = be::<1>(r)?[0];
                if ct == 0 {
                    break;
                }
                let name = nbt_str(r)?;
                m.insert(name, nbt_payload(ct, r, depth + 1)?);
            }
            Value::Object(m)
        }
        _ => return None,
    })
}

fn nbt_root(buf: &[u8]) -> Option<Value> {
    let mut r = buf;
    let t = be::<1>(&mut r)?[0];
    nbt_str(&mut r)?;
    nbt_payload(t, &mut r, 0)
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Packed {
    Plain,
    Gzip,
    Zlib,
}

/// An NBT file's bytes, unpacked (and how they were packed). Capped, since a
/// small gzipped file can unpack to far more.
#[cfg(test)]
fn nbt_bytes(p: &Path) -> CmdResult<(Packed, Vec<u8>)> {
    unpack_nbt(&fs::read(p).map_err(err)?)
}

const MAX_NBT_BYTES: u64 = 32 << 20;

fn unpack_nbt(raw: &[u8]) -> CmdResult<(Packed, Vec<u8>)> {
    use std::io::Read;
    let packed = match raw {
        [0x1f, 0x8b, ..] => Packed::Gzip,
        [0x78, b, ..] if (0x7800u16 | *b as u16).is_multiple_of(31) => Packed::Zlib,
        _ => return Ok((Packed::Plain, raw.to_vec())),
    };
    let mut v = vec![];
    let n = match packed {
        Packed::Gzip => flate2::read::MultiGzDecoder::new(&raw[..]).take(MAX_NBT_BYTES + 1).read_to_end(&mut v),
        _ => flate2::read::ZlibDecoder::new(&raw[..]).take(MAX_NBT_BYTES + 1).read_to_end(&mut v),
    }
    .map_err(err)?;
    if n as u64 > MAX_NBT_BYTES {
        return Err("That file is too big to compare here".into());
    }
    Ok((packed, v))
}

/// A lossless NBT tree for merging: compounds are walked, every other tag and
/// every key stays as its original bytes, so nothing is re-encoded.
#[derive(Clone)]
enum Tag {
    Compound(Vec<(Vec<u8>, Tag)>),
    Raw(u8, Vec<u8>),
}

fn nbt_tree(t: u8, r: &mut &[u8], depth: u8) -> Option<Tag> {
    if t != 10 {
        let start = *r;
        nbt_payload(t, r, depth)?;
        return Some(Tag::Raw(t, start[..start.len() - r.len()].to_vec()));
    }
    if depth > 64 {
        return None;
    }
    let mut v = vec![];
    loop {
        let ct = be::<1>(r)?[0];
        if ct == 0 {
            return Some(Tag::Compound(v));
        }
        let n = u16::from_be_bytes(be(r)?) as usize;
        let name = take(r, n)?.to_vec();
        v.push((name, nbt_tree(ct, r, depth + 1)?));
    }
}

fn nbt_write(b: &mut Vec<u8>, t: &Tag) {
    match t {
        Tag::Raw(_, raw) => b.extend(raw),
        Tag::Compound(v) => {
            for (k, c) in v {
                b.push(match c {
                    Tag::Compound(_) => 10,
                    Tag::Raw(id, _) => *id,
                });
                b.extend((k.len() as u16).to_be_bytes());
                b.extend(k);
                nbt_write(b, c);
            }
            b.push(0);
        }
    }
}

type Entries = Vec<(Vec<u8>, Tag)>;

/// The first segment of a comparison path, with literal dots and backslashes
/// escaped the same way as the JSON comparison in the frontend.
fn nbt_find<'a>(v: &[(Vec<u8>, Tag)], path: &'a str) -> Option<(usize, Option<&'a str>)> {
    v.iter()
        .enumerate()
        .find_map(|(i, (k, _))| {
            let name = mutf8(k);
            let k = if name.is_empty() { "\\0".into() } else { name.replace('\\', "\\\\").replace('.', "\\.") };
            if path == k {
                return Some((i, None));
            }
            path.strip_prefix(&k[..])?.strip_prefix('.').map(|rest| (i, Some(rest)))
        })
}

/// Copies `other`'s tag at `path` into `base`, making compounds on the way.
fn nbt_take(base: &mut Entries, other: &[(Vec<u8>, Tag)], path: &str) {
    let Some((i, rest)) = nbt_find(other, path) else { return };
    let (k, from) = &other[i];
    let at = base.iter().position(|(b, _)| b == k).unwrap_or_else(|| {
        base.push((k.clone(), Tag::Compound(vec![])));
        base.len() - 1
    });
    match (rest, from) {
        (Some(rest), Tag::Compound(inner)) => {
            if !matches!(base[at].1, Tag::Compound(_)) {
                base[at].1 = Tag::Compound(vec![]);
            }
            if let Tag::Compound(b) = &mut base[at].1 {
                nbt_take(b, inner, rest);
            }
        }
        _ => base[at].1 = from.clone(),
    }
}

/// A list tag's item type and each item's bytes.
fn nbt_items(raw: &[u8]) -> Option<(u8, Vec<&[u8]>)> {
    let mut r = raw;
    let t = be::<1>(&mut r)?[0];
    let n = i32::from_be_bytes(be(&mut r)?).max(0);
    let mut v = vec![];
    for _ in 0..n {
        let start = r;
        nbt_payload(t, &mut r, 0)?;
        v.push(&start[..start.len() - r.len()]);
    }
    Some((t, v))
}

/// Rebuilds the list at `path` (in both files) from picked items: (0, i) is
/// item i of `base`'s list, (1, i) of `other`'s, each kept as its bytes.
fn nbt_list(base: &mut Entries, other: &[(Vec<u8>, Tag)], path: &str, picks: &[(u8, usize)]) -> CmdResult<()> {
    let bad = || "That list changed since it was read".to_string();
    let (i, rest) = nbt_find(other, path).ok_or_else(bad)?;
    let (k, from) = &other[i];
    let at = base.iter().position(|(b, _)| b == k).ok_or_else(bad)?;
    match (rest, from, &mut base[at].1) {
        (Some(rest), Tag::Compound(inner), Tag::Compound(b)) => nbt_list(b, inner, rest, picks),
        (None, Tag::Raw(9, theirs), Tag::Raw(9, mine)) => {
            let sides = [nbt_items(mine).ok_or_else(bad)?, nbt_items(theirs).ok_or_else(bad)?];
            let mut items = vec![];
            let mut t = None;
            for &(side, n) in picks {
                let (ty, list) = &sides[(side as usize).min(1)];
                if t.is_some_and(|t| t != *ty) {
                    return Err("Those lists hold different kinds of items".into());
                }
                t = Some(*ty);
                items.push(*list.get(n).ok_or_else(bad)?);
            }
            let mut raw = vec![t.unwrap_or(sides[0].0)];
            raw.extend((items.len() as i32).to_be_bytes());
            items.iter().for_each(|x| raw.extend(*x));
            *mine = raw;
            Ok(())
        }
        _ => Err(bad()),
    }
}

fn nbt_drop(base: &mut Entries, path: &str) {
    let Some((i, rest)) = nbt_find(base, path) else { return };
    match (rest, &mut base[i].1) {
        (None, _) => {
            base.remove(i);
        }
        (Some(rest), Tag::Compound(inner)) => nbt_drop(inner, rest),
        _ => {}
    }
}

/// `base`'s NBT with the `take` tags from `other` and without the `skip` ones,
/// gzipped again if `base` was.
fn nbt_merge(
    base: &[u8],
    other: &[u8],
    take: &[String],
    skip: &[String],
    lists: &[(String, Vec<(u8, usize)>)],
) -> CmdResult<Vec<u8>> {
    let read = |bytes: &[u8]| -> CmdResult<(Packed, Vec<u8>, Tag)> {
        let (gz, buf) = unpack_nbt(bytes)?;
        let bad = || "That file isn't readable NBT".to_string();
        let mut r = &buf[..];
        if be::<1>(&mut r).ok_or_else(bad)?[0] != 10 {
            return Err(bad());
        }
        let n = u16::from_be_bytes(be(&mut r).ok_or_else(bad)?) as usize;
        let name = self::take(&mut r, n).ok_or_else(bad)?.to_vec();
        Ok((gz, name, nbt_tree(10, &mut r, 0).ok_or_else(bad)?))
    };
    let (gz, name, mut tree) = read(base)?;
    let (_, _, o) = read(other)?;
    if let (Tag::Compound(b), Tag::Compound(o)) = (&mut tree, &o) {
        take.iter().for_each(|k| nbt_take(b, o, k));
        for (k, picks) in lists {
            nbt_list(b, o, k, picks)?;
        }
        skip.iter().for_each(|k| nbt_drop(b, k));
    }
    let mut out = vec![10];
    out.extend((name.len() as u16).to_be_bytes());
    out.extend(name);
    nbt_write(&mut out, &tree);
    use std::io::Write;
    match gz {
        Packed::Plain => Ok(out),
        Packed::Gzip => {
            let mut e = flate2::write::GzEncoder::new(vec![], flate2::Compression::default());
            e.write_all(&out).map_err(err)?;
            e.finish().map_err(err)
        }
        Packed::Zlib => {
            let mut e = flate2::write::ZlibEncoder::new(vec![], flate2::Compression::default());
            e.write_all(&out).map_err(err)?;
            e.finish().map_err(err)
        }
    }
}

fn read_nbt_gz(p: &Path) -> Option<Value> {
    use std::io::Read;
    let mut buf = vec![];
    let len = flate2::read::MultiGzDecoder::new(fs::File::open(p).ok()?)
        .take(MAX_NBT_BYTES + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if len as u64 > MAX_NBT_BYTES { return None; }
    nbt_root(&buf)
}

// ---------------------------------------------------------------------------
// Saves
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct World {
    folder: String,
    path: String,
    location: String, // "Shared" or the installation keeping its own saves
    name: String,
    icon: Option<String>,
    last_played: Option<i64>,
    game_mode: Option<i64>,
    hardcore: bool,
    cheats: bool,
    version: Option<String>,
    seed: Option<String>,
    size_bytes: u64,
}

fn read_world(dir: &Path, location: &str) -> World {
    let d = read_nbt_gz(&dir.join("level.dat"))
        .map(|v| v["Data"].clone())
        .unwrap_or(Value::Null);
    let folder: String = dir.file_name().unwrap_or_default().to_string_lossy().into();
    World {
        name: d["LevelName"].as_str().map(String::from).unwrap_or(folder.clone()),
        icon: fs::read(dir.join("icon.png")).ok().map(|b| data_url_from_png(&b)),
        last_played: d["LastPlayed"].as_str().and_then(|s| s.parse().ok()),
        game_mode: d["GameType"].as_i64(),
        hardcore: d["hardcore"].as_i64() == Some(1),
        cheats: d["allowCommands"].as_i64() == Some(1),
        version: d["Version"]["Name"].as_str().map(String::from),
        seed: d["WorldGenSettings"]["seed"]
            .as_str()
            .or(d["RandomSeed"].as_str())
            .map(String::from),
        size_bytes: dir_size(dir),
        path: dir.to_string_lossy().into(),
        location: location.into(),
        folder,
    }
}

/// The Minecraft folder's `sub`, each standard's, then each other real folder
/// installations use, once, under the first installation that uses it.
fn instance_dirs(root: &Path, sub: &str) -> Vec<(String, PathBuf)> {
    let shared = root.join(sub);
    let mut seen = std::collections::HashSet::from([canon(&shared)]);
    let mut out = vec![(SHARED.to_string(), shared)];
    let stds = root.join("standards");
    for name in names_in(&stds) {
        let d = stds.join(&name).join(sub);
        if d.is_dir() && seen.insert(canon(&d)) {
            out.push((format!("standards/{name}"), d));
        }
    }
    let insts = root.join("installations");
    for name in names_in(&insts) {
        let d = insts.join(&name).join(sub);
        if name != SHARED && d.is_dir() && seen.insert(canon(&d)) {
            out.push((name, d));
        }
    }
    out
}

fn world_dirs(root: &Path) -> Vec<(String, PathBuf)> {
    let mut out = vec![];
    for (loc, saves) in instance_dirs(root, "saves") {
        for e in fs::read_dir(&saves).into_iter().flatten().flatten() {
            if e.path().is_dir() && !e.file_name().to_string_lossy().starts_with('.') {
                out.push((loc.clone(), e.path()));
            }
        }
    }
    out
}

#[tauri::command(async)]
fn list_saves() -> Vec<World> {
    let mut worlds = par_map(&world_dirs(&mc_dir()), |(loc, p)| read_world(p, loc));
    worlds.sort_by(|a, b| b.last_played.cmp(&a.last_played));
    worlds
}

#[derive(Serialize)]
struct WorldDetails {
    parts: Vec<Pack>,
    datapacks: Vec<String>,
    players: usize,
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().to_string())
                .filter(|n| !n.starts_with('.'))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

#[tauri::command(async)]
fn world_details(path: String) -> CmdResult<WorldDetails> {
    let dir = inside_mc(&path)?;
    let paths: Vec<PathBuf> = names_in(&dir).iter().map(|n| dir.join(n)).collect();
    let mut parts = par_map(&paths, |p| Pack {
        name: p.file_name().unwrap_or_default().to_string_lossy().into(),
        size_bytes: entry_size(p),
        is_dir: p.is_dir(),
    });
    parts.sort_by(|a, b| b.size_bytes.cmp(&a.size_bytes));
    Ok(WorldDetails {
        parts,
        datapacks: names_in(&dir.join("datapacks")),
        players: names_in(&dir.join("playerdata"))
            .iter()
            .filter(|n| n.ends_with(".dat"))
            .count(),
    })
}

// ---------------------------------------------------------------------------
// options.txt
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct OptionsSource {
    label: String,
    kind: &'static str, // "base" | "installation"
    path: String,
    exists: bool,
    /// where it's linked from (a standard, "Shared", "elsewhere"); None: its own
    link: Option<String>,
    /// the file it really is, so two linked to the same one can be told apart
    target: String,
}

fn options_source(label: String, kind: &'static str, p: PathBuf) -> OptionsSource {
    let link = is_link(&p).then(|| link_source(&p).unwrap_or_else(|| "elsewhere".into()));
    OptionsSource {
        label,
        kind,
        exists: p.exists(),
        link,
        target: fs::canonicalize(&p).unwrap_or_else(|_| p.clone()).to_string_lossy().into(),
        path: p.to_string_lossy().into(),
    }
}

#[tauri::command(async)]
fn options_sources() -> Vec<OptionsSource> {
    file_sources("options.txt")
}

/// Every place that could hold a copy of `dest`.
#[tauri::command(async)]
fn diff_sources(dest: String, standard_entry: Option<String>) -> CmdResult<Vec<OptionsSource>> {
    if !valid_dest(&dest) {
        return Err(format!("can't compare {dest}"));
    }
    let mut sources = file_sources(&dest);
    if let Some(rel) = standard_entry {
        let (path, name) = entry_src(&rel)?;
        if name != dest || !path.is_file() {
            return Err("The selected Standard file couldn't be opened".into());
        }
        let label = rel.strip_suffix(&format!("/{dest}")).unwrap_or(&rel).to_string();
        sources.insert(0, options_source(label, "entry", path));
    }
    Ok(sources)
}

fn file_sources(file: &str) -> Vec<OptionsSource> {
    let root = mc_dir();
    let base = root.join(file);
    let mut out = vec![options_source("Base game".into(), "base", base)];
    let inst_dir = root.join("installations");
    for name in names_in(&inst_dir) {
        let dir = inst_dir.join(&name);
        if !dir.is_dir() || name == "Shared" {
            continue;
        }
        out.push(options_source(name, "installation", dir.join(file)));
    }
    for (name, dir) in visible_children(&root.join("standards")) {
        if dir.is_dir() {
            out.push(options_source(name, "standard", dir.join(file)));
        }
    }
    out
}

fn parse_options(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| l.trim_end_matches('\r').split_once(':'))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// An options.txt path inside the minecraft folder (the file may not exist yet).
fn options_path(path: &str) -> CmdResult<PathBuf> {
    let p = PathBuf::from(path);
    if p.file_name().is_none_or(|n| n != "options.txt") {
        return Err("not an options.txt".into());
    }
    let parent = inside_mc(&p.parent().ok_or("bad path")?.to_string_lossy())?;
    Ok(parent.join("options.txt"))
}

#[tauri::command(async)]
fn read_options(path: String) -> CmdResult<Vec<(String, String)>> {
    read_option_entries(&options_path(&path)?)
}

/// Rewrites options.txt, keeping the previous version as options.txt.bak.
#[tauri::command(async)]
fn write_options(path: String, entries: Vec<(String, String)>, expected: Option<Vec<(String, String)>>) -> CmdResult<()> {
    let _standards = try_standards_write()?;
    let _guard = OPTIONS_WRITE.lock().map_err(err)?;
    let p = options_path(&path)?;
    if let Some(expected) = expected {
        if read_option_entries(&p)? != expected {
            return Err("Options changed since they were opened. Reload before saving.".into());
        }
    }
    write_options_at(&p, &entries)
}

static OPTIONS_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn read_option_entries(p: &Path) -> CmdResult<Vec<(String, String)>> {
    match fs::read_to_string(p) {
        Ok(text) => Ok(parse_options(&text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
            && p.symlink_metadata().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) => Ok(vec![]),
        Err(e) => Err(err(e)),
    }
}

fn write_options_at(p: &Path, entries: &[(String, String)]) -> CmdResult<()> {
    let mut text = String::new();
    for (k, v) in entries {
        if k.is_empty() || k.contains([':', '\n', '\r']) || v.contains(['\n', '\r']) {
            return Err(format!("invalid option \"{k}\""));
        }
        text.push_str(&format!("{k}:{v}\n"));
    }
    let target = match p.symlink_metadata() {
        Ok(_) if is_link(p) => fs::canonicalize(p).map_err(err)?,
        Ok(_) => p.to_path_buf(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => p.to_path_buf(),
        Err(e) => return Err(err(e)),
    };
    if target.symlink_metadata().is_ok() {
        write_atomic(&target.with_extension("txt.bak"), &fs::read(&target).map_err(err)?).map_err(err)?;
    }
    write_atomic(&target, text.as_bytes()).map_err(err)
}

// ---------------------------------------------------------------------------
// Servers (servers.dat is uncompressed NBT; Minecraft keeps the previous
// version as servers.dat_old)
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
struct Server {
    name: String,
    ip: String,
    icon: Option<String>, // base64 PNG, no data: prefix
    accept_textures: Option<i64>,
    hidden: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    original_nbt: Option<String>,
}

fn server_root(bytes: &[u8]) -> Option<(Vec<u8>, Entries)> {
    let mut r = bytes;
    if be::<1>(&mut r)? != [10] { return None; }
    let n = u16::from_be_bytes(be(&mut r)?) as usize;
    let name = take(&mut r, n)?.to_vec();
    let Tag::Compound(tags) = nbt_tree(10, &mut r, 0)? else { return None };
    r.is_empty().then_some((name, tags))
}

fn parse_servers(bytes: &[u8]) -> Option<Vec<Server>> {
    let (_, tags) = server_root(bytes)?;
    let (_, Tag::Raw(9, raw)) = tags.iter().find(|(key, _)| key == b"servers")? else { return None };
    let (kind, items) = nbt_items(raw)?;
    if kind != 10 && !(kind == 0 && items.is_empty()) { return None; }
    items.into_iter().map(|mut item| {
        let mut raw = item;
        let Tag::Compound(mut extra) = nbt_tree(10, &mut raw, 0)? else { return None };
        extra.retain(|(key, _)| !matches!(key.as_slice(), b"name" | b"ip" | b"icon" | b"acceptTextures" | b"hidden"));
        let s = nbt_payload(10, &mut item, 0)?;
        Some(Server {
            name: s["name"].as_str().unwrap_or_default().into(),
            ip: s["ip"].as_str()?.into(),
            icon: s["icon"].as_str().map(String::from),
            accept_textures: s["acceptTextures"].as_i64(),
            hidden: s["hidden"].as_i64() == Some(1),
            original_nbt: (!extra.is_empty()).then(|| {
                let mut metadata = vec![];
                nbt_write(&mut metadata, &Tag::Compound(extra));
                base64::engine::general_purpose::STANDARD.encode(metadata)
            }),
        })
    }).collect()
}

fn server_bytes(p: &Path) -> CmdResult<Option<Vec<u8>>> {
    match fs::read(p) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !is_link(&p) => Ok(None),
        Err(e) => Err(format!("Couldn't read {}: {e}", p.display())),
    }
}

fn read_servers_checked(p: &Path) -> CmdResult<Vec<Server>> {
    match server_bytes(p)? {
        Some(bytes) => parse_servers(&bytes).ok_or_else(|| format!("{} is damaged", p.display())),
        None => Ok(vec![]),
    }
}

#[cfg(test)]
fn read_servers(p: &Path) -> Vec<Server> {
    read_servers_checked(p).unwrap()
}

/// Writes a string in Java's modified UTF-8 (see `mutf8`).
fn nbt_put_str(b: &mut Vec<u8>, s: &str) {
    let mut v: Vec<u8> = vec![];
    for c in s.chars() {
        let mut enc = vec![];
        if c == '\0' {
            enc.extend([0xC0, 0x80]);
        } else if (c as u32) > 0xFFFF {
            for u in c.encode_utf16(&mut [0; 2]) {
                enc.extend([0xE0 | (*u >> 12) as u8, 0x80 | ((*u >> 6) & 0x3F) as u8, 0x80 | (*u & 0x3F) as u8]);
            }
        } else {
            enc.extend(c.encode_utf8(&mut [0; 4]).as_bytes());
        }
        if v.len() + enc.len() > u16::MAX as usize {
            break;
        }
        v.extend(enc);
    }
    b.extend((v.len() as u16).to_be_bytes());
    b.extend(v);
}

#[cfg(test)]
fn servers_nbt(servers: &[Server]) -> Vec<u8> {
    servers_nbt_with_root(servers, None)
}

fn servers_nbt_with_root(servers: &[Server], root: Option<&[u8]>) -> Vec<u8> {
    let str_tag = |b: &mut Vec<u8>, k: &str, v: &str| {
        b.push(8);
        nbt_put_str(b, k);
        nbt_put_str(b, v);
    };
    let byte_tag = |b: &mut Vec<u8>, k: &str, v: i64| {
        b.push(1);
        nbt_put_str(b, k);
        b.push(v as u8);
    };
    let mut b = vec![10];
    b.extend((servers.len() as i32).to_be_bytes());
    for s in servers {
        str_tag(&mut b, "name", &s.name);
        str_tag(&mut b, "ip", &s.ip);
        if let Some(icon) = &s.icon {
            str_tag(&mut b, "icon", icon);
        }
        if let Some(a) = s.accept_textures {
            byte_tag(&mut b, "acceptTextures", a);
        }
        if s.hidden {
            byte_tag(&mut b, "hidden", 1);
        }
        if let Some(original) = s.original_nbt.as_ref().and_then(|raw| {
            base64::engine::general_purpose::STANDARD.decode(raw).ok()
        }) {
            let mut bytes = original.as_slice();
            if let Some(Tag::Compound(mut tags)) = nbt_tree(10, &mut bytes, 0) {
                tags.retain(|(key, _)| !matches!(key.as_slice(), b"name" | b"ip" | b"icon" | b"acceptTextures" | b"hidden"));
                let mut extra = vec![];
                nbt_write(&mut extra, &Tag::Compound(tags));
                b.extend_from_slice(&extra[..extra.len() - 1]);
            }
        }
        b.push(0);
    }
    let (name, mut tags) = root.and_then(server_root).unwrap_or_default();
    tags.retain(|(key, _)| key != b"servers");
    tags.push((b"servers".to_vec(), Tag::Raw(9, b)));
    let mut out = vec![10];
    out.extend((name.len() as u16).to_be_bytes());
    out.extend(name);
    nbt_write(&mut out, &Tag::Compound(tags));
    out
}

#[derive(Serialize)]
struct ServerList {
    installation: Option<String>,
    label: String,
    path: String,
    exists: bool,
    servers: Vec<Server>,
    backup: Vec<Server>,
    backup_exists: bool,
    archived: Vec<Server>,
    error: Option<String>,
}

#[tauri::command(async)]
fn list_servers() -> Vec<ServerList> {
    let mut scopes: Vec<Option<String>> = vec![None];
    scopes.extend(installation_names().into_iter().map(Some));
    scopes.extend(
        visible_children(&standards_dir())
            .into_iter()
            .filter(|(_, p)| p.is_dir())
            .map(|(n, _)| Some(format!("standards/{n}"))),
    );
    scopes
        .into_iter()
        .filter_map(|inst| {
            let dir = scope_dir(inst.as_deref()).ok()?;
            let p = dir.join("servers.dat");
            let servers = read_servers_checked(&p);
            let backup_path = dir.join("servers.dat_old");
            let backup = read_servers_checked(&backup_path);
            Some(ServerList {
                label: inst.as_deref().map_or("Main folder", |s| s.trim_start_matches("standards/")).into(),
                exists: p.exists(),
                error: servers.as_ref().err().cloned(),
                servers: servers.unwrap_or_default(),
                backup_exists: backup_path.exists() && backup.is_ok(),
                backup: backup.unwrap_or_default(),
                archived: read_archived(&dir).unwrap_or_default(),
                path: p.to_string_lossy().into(),
                installation: inst,
            })
        })
        .collect()
}

/// Saves the list the way Minecraft does: current file becomes servers.dat_old.
#[tauri::command(async)]
fn write_servers(installation: Option<String>, servers: Vec<Server>, expected: Option<Vec<Server>>) -> CmdResult<()> {
    let _standards = try_standards_write()?;
    let dir = scope_dir(installation.as_deref())?;
    let _guard = SERVER_WRITE.lock().map_err(err)?;
    if let Some(expected) = expected {
        if read_servers_checked(&dir.join("servers.dat"))? != expected {
            return Err("Servers changed since they were opened. Reload before saving.".into());
        }
    }
    if servers.iter().any(|s| s.ip.trim().is_empty()) {
        return Err("every server needs an address".into());
    }
    store_servers(&dir, &servers)
}

static SERVER_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn store_servers(dir: &Path, servers: &[Server]) -> CmdResult<()> {
    let p = dir.join("servers.dat");
    // a reorder loses nothing, so it must not push a removed server out of the backup
    let sorted = |l: &[Server]| {
        let mut v: Vec<String> = l.iter().map(|s| serde_json::to_string(s).unwrap_or_default()).collect();
        v.sort();
        v
    };
    let current = server_bytes(&p)?;
    let target = if is_link(&p) { fs::canonicalize(&p).map_err(err)? } else { p.clone() };
    if let Some(bytes) = &current {
        let prior = parse_servers(bytes).ok_or("The server list is damaged. Restore a usable backup first.")?;
        if sorted(&prior) != sorted(servers) {
            write_atomic(&dir.join("servers.dat_old"), bytes).map_err(err)?;
        }
    }
    write_atomic(&target, &servers_nbt_with_root(servers, current.as_deref())).map_err(err)
}

/// Minecraft would drop unknown entries from servers.dat, so archived servers
/// sit in a hidden file beside the real one and follow a linked list.
fn archive_file(dir: &Path) -> PathBuf {
    let p = dir.join("servers.dat");
    fs::canonicalize(&p).unwrap_or(p).with_file_name(".servers_archived.json")
}

fn read_archived(dir: &Path) -> CmdResult<Vec<Server>> {
    match fs::read_to_string(archive_file(dir)) {
        Ok(t) => serde_json::from_str(&t).map_err(|e| format!("archived servers file is damaged: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(err(e)),
    }
}

fn write_archived(dir: &Path, servers: &[Server]) -> CmdResult<()> {
    let p = archive_file(dir);
    write_atomic(&p, &serde_json::to_vec_pretty(servers).map_err(err)?).map_err(err)
}

fn take_server(list: &mut Vec<Server>, s: &Server) -> CmdResult<Server> {
    let ip = s.ip.trim().to_lowercase();
    let i = list
        .iter()
        .position(|x| x == s)
        .or_else(|| list.iter().position(|x| x.ip.trim().to_lowercase() == ip))
        .ok_or("that server is no longer in the list")?;
    Ok(list.remove(i))
}

/// Writes the list gaining the server(s) first: a failure leaves a duplicate, never a loss.
fn set_servers_archived_in(dir: &Path, servers: &[Server], archived: bool) -> CmdResult<()> {
    if servers.is_empty() {
        return Ok(());
    }
    let _guard = SERVER_WRITE.lock().map_err(err)?;
    let mut active = read_servers_checked(&dir.join("servers.dat"))?;
    let mut stored = read_archived(dir)?;
    if archived {
        let before = stored.clone();
        for server in servers {
            stored.push(take_server(&mut active, server)?);
        }
        write_archived(dir, &stored)?;
        if let Err(e) = store_servers(dir, &active) {
            return match write_archived(dir, &before) {
                Ok(()) => Err(e),
                Err(rollback) => Err(format!("{e}. The archive still has a copy: {rollback}")),
            };
        }
    } else {
        let cur = dir.join("servers.dat");
        let current = server_bytes(&cur)?;
        let target = if is_link(&cur) { fs::canonicalize(&cur).map_err(err)? } else { cur };
        for server in servers {
            active.push(take_server(&mut stored, server)?);
        }
        store_servers(dir, &active)?;
        if let Err(e) = write_archived(dir, &stored) {
            let rollback = match current {
                Some(bytes) => write_atomic(&target, &bytes),
                None => fs::remove_file(&target),
            };
            return match rollback {
                Ok(()) => Err(e),
                Err(rollback) => Err(format!("{e}. The restored entries remain in the active list: {rollback}")),
            };
        }
    }
    Ok(())
}

#[cfg(test)]
fn set_server_archived_in(dir: &Path, server: &Server, archived: bool) -> CmdResult<()> {
    set_servers_archived_in(dir, std::slice::from_ref(server), archived)
}

#[tauri::command(async)]
fn set_server_archived(installation: Option<String>, server: Server, archived: bool) -> CmdResult<()> {
    let _standards = try_standards_write()?;
    set_servers_archived_in(&scope_dir(installation.as_deref())?, &[server], archived)
}

#[tauri::command(async)]
fn set_servers_archived(installation: Option<String>, servers: Vec<Server>, archived: bool) -> CmdResult<()> {
    let _standards = try_standards_write()?;
    set_servers_archived_in(&scope_dir(installation.as_deref())?, &servers, archived)
}

#[tauri::command(async)]
fn delete_archived_server(installation: Option<String>, server: Server) -> CmdResult<()> {
    let _standards = try_standards_write()?;
    let _guard = SERVER_WRITE.lock().map_err(err)?;
    let dir = scope_dir(installation.as_deref())?;
    let mut stored = read_archived(&dir)?;
    take_server(&mut stored, &server)?;
    write_archived(&dir, &stored)
}

/// Swaps servers.dat and servers.dat_old, so a restore can itself be undone.
#[tauri::command(async)]
fn restore_servers_backup(installation: Option<String>) -> CmdResult<()> {
    let _standards = try_standards_write()?;
    restore_servers_in(&scope_dir(installation.as_deref())?)
}

fn restore_servers_in(dir: &Path) -> CmdResult<()> {
    let _guard = SERVER_WRITE.lock().map_err(err)?;
    let cur = dir.join("servers.dat");
    let old = dir.join("servers.dat_old");
    let backup = server_bytes(&old)?.ok_or("No backup to restore")?;
    parse_servers(&backup).ok_or("The server backup is damaged")?;
    let current = server_bytes(&cur)?;
    let target = if is_link(&cur) { fs::canonicalize(&cur).map_err(err)? } else { cur };
    if let Some(bytes) = current.filter(|bytes| parse_servers(bytes).is_some()) {
        write_atomic(&old, &bytes).map_err(err)?;
        if let Err(e) = write_atomic(&target, &backup) {
            return match write_atomic(&old, &backup) {
                Ok(()) => Err(err(e)),
                Err(rollback) => Err(format!("{e}. Couldn't restore the original backup: {rollback}")),
            };
        }
    } else {
        write_atomic(&target, &backup).map_err(err)?;
    }
    Ok(())
}

#[derive(Serialize)]
struct Ping {
    online: i64,
    max: i64,
    version: String,
    motd: String,
    latency_ms: u128,
    favicon: Option<String>,
}

fn put_varint(mut v: u32, b: &mut Vec<u8>) {
    loop {
        if v & !0x7f == 0 {
            b.push(v as u8);
            return;
        }
        b.push((v as u8 & 0x7f) | 0x80);
        v >>= 7;
    }
}

fn read_varint(r: &mut impl std::io::Read) -> std::io::Result<u32> {
    let mut v = 0u32;
    for i in 0..5 {
        let mut x = [0u8];
        r.read_exact(&mut x)?;
        v |= ((x[0] & 0x7f) as u32) << (7 * i);
        if x[0] & 0x80 == 0 {
            return Ok(v);
        }
    }
    Err(std::io::Error::other("bad varint"))
}

/// Chat component → plain text, without § formatting codes.
fn plain_text(v: &Value) -> String {
    let raw = match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(plain_text).collect(),
        Value::Object(o) => {
            let mut s = o.get("text").map(plain_text).unwrap_or_default();
            if let Some(Value::Array(extra)) = o.get("extra") {
                s.extend(extra.iter().map(plain_text));
            }
            s
        }
        _ => String::new(),
    };
    let mut out = String::new();
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '§' {
            chars.next();
        } else {
            out.push(c);
        }
    }
    out
}

/// Server List Ping (what the multiplayer screen does).
// ponytail: no SRV lookup, so servers that rely on SRV records show offline
fn ping_address(address: &str) -> std::io::Result<(&str, u16)> {
    let address = address.trim();
    let invalid = || std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid server address");
    let (host, suffix) = if let Some(bracketed) = address.strip_prefix('[') {
        let (host, rest) = bracketed.split_once(']').ok_or_else(invalid)?;
        if host.parse::<std::net::Ipv6Addr>().is_err() { return Err(invalid()); }
        (host, if rest.is_empty() { None } else { Some(rest.strip_prefix(':').ok_or_else(invalid)?) })
    } else if address.parse::<std::net::Ipv6Addr>().is_ok() {
        (address, None)
    } else if let Some((host, port)) = address.split_once(':') {
        (host, Some(port))
    } else {
        (address, None)
    };
    if host.is_empty() || host.contains(['[', ']']) { return Err(invalid()); }
    let port = suffix.map_or(Ok(25565), str::parse).map_err(|_| invalid())?;
    Ok((host, port))
}

fn ping(address: &str) -> std::io::Result<Ping> {
    use std::io::{Read, Write};
    use std::net::ToSocketAddrs;
    use std::time::{Duration, Instant};
    let (host, port) = ping_address(address)?;
    let addr = (host, port)
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| std::io::Error::other("no address"))?;
    let start = Instant::now();
    let mut s = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
    s.set_read_timeout(Some(Duration::from_secs(3)))?;
    s.set_write_timeout(Some(Duration::from_secs(3)))?;

    let mut body = vec![0x00];
    put_varint(767, &mut body);
    put_varint(host.len() as u32, &mut body);
    body.extend(host.as_bytes());
    body.extend(port.to_be_bytes());
    put_varint(1, &mut body);
    let mut pkt = vec![];
    put_varint(body.len() as u32, &mut pkt);
    pkt.extend(body);
    pkt.extend([1, 0]); // status request
    s.write_all(&pkt)?;

    read_varint(&mut s)?; // packet length
    read_varint(&mut s)?; // packet id
    let n = read_varint(&mut s)? as usize;
    if n > 1 << 20 {
        return Err(std::io::Error::other("response too large"));
    }
    let mut buf = vec![0; n];
    s.read_exact(&mut buf)?;
    let latency_ms = start.elapsed().as_millis();
    let v: Value = serde_json::from_slice(&buf)?;
    Ok(Ping {
        online: v["players"]["online"].as_i64().unwrap_or(0),
        max: v["players"]["max"].as_i64().unwrap_or(0),
        version: plain_text(&v["version"]["name"]),
        motd: plain_text(&v["description"]),
        favicon: v["favicon"].as_str().map(String::from),
        latency_ms,
    })
}

#[tauri::command(async)]
fn ping_server(address: String) -> CmdResult<Ping> {
    ping(&address).map_err(err)
}

// ---------------------------------------------------------------------------
// Worlds: import / back up
// ---------------------------------------------------------------------------

fn find_world(dir: &Path) -> Option<PathBuf> {
    if dir.join("level.dat").exists() {
        return Some(dir.to_path_buf());
    }
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .find(|p| p.join("level.dat").exists())
}

/// Copies a world folder or .zip into a saves folder. Returns the new folder name.
#[tauri::command(async)]
fn import_world(source: String, installation: Option<String>) -> CmdResult<String> {
    let _standards = try_standards_write()?;
    import_world_into(&scope_dir(installation.as_deref())?.join("saves"), &source)
}

const MAX_ARCHIVE_ENTRIES: usize = 100_000;
const MAX_WORLD_ENTRY: u64 = 1 << 30;
const MAX_WORLD_BYTES: u64 = 8 << 30;
const MAX_OVERRIDE_ENTRY: u64 = 256 << 20;
const MAX_OVERRIDE_BYTES: u64 = 2 << 30;

fn copy_archive_entry(
    entry: impl std::io::Read, target: &Path, declared: u64, per_entry: u64, remaining: &mut u64,
) -> CmdResult<()> {
    let limit = per_entry.min(*remaining);
    if declared > limit { return Err("Archive exceeds the extraction size limit".into()); }
    let mut out = fs::OpenOptions::new().write(true).create_new(true).open(target).map_err(err)?;
    let written = std::io::copy(&mut entry.take(limit + 1), &mut out).map_err(err)?;
    if written > limit { return Err("Archive exceeds the extraction size limit".into()); }
    *remaining -= written;
    Ok(())
}

fn extract_world(src: &Path, into: &Path) -> CmdResult<()> {
    let mut zip = zip::ZipArchive::new(fs::File::open(src).map_err(err)?).map_err(err)?;
    if zip.len() > MAX_ARCHIVE_ENTRIES { return Err("Too many entries in world archive".into()); }
    fs::create_dir(into).map_err(err)?;
    let mut remaining = MAX_WORLD_BYTES;
    for i in 0..zip.len() {
        let entry = zip.by_index(i).map_err(err)?;
        let name = entry.name().map_err(err)?;
        if entry.is_symlink() { return Err("World archives cannot contain symbolic links".into()); }
        let dest = safe_join(into, if entry.is_dir() { name.trim_end_matches('/') } else { &name })?;
        if entry.is_dir() {
            fs::create_dir_all(&dest).map_err(err)?;
        } else {
            fs::create_dir_all(dest.parent().ok_or("Missing world entry parent")?).map_err(err)?;
            let size = entry.size();
            copy_archive_entry(entry, &dest, size, MAX_WORLD_ENTRY, &mut remaining)?;
        }
    }
    Ok(())
}

fn import_world_into(saves: &Path, source: &str) -> CmdResult<String> {
    fs::create_dir_all(saves).map_err(err)?;
    let src = PathBuf::from(source);
    let stem = src.file_stem().unwrap_or_default().to_string_lossy().to_string();

    let tmp = std::env::temp_dir().join(format!("mim-import-{}", uuid::Uuid::new_v4()));
    let world = if src.is_dir() {
        find_world(&src)
    } else {
        if let Err(e) = extract_world(&src, &tmp) {
            let _ = fs::remove_dir_all(&tmp);
            return Err(format!("Couldn't unzip that file: {e}"));
        }
        find_world(&tmp)
    };
    let result = match world {
        None => Err("no level.dat found — that isn't a Minecraft world".into()),
        Some(w) => {
            let raw_name: String = if w == src {
                src.file_name().unwrap_or_default().to_string_lossy().into()
            } else if w == tmp {
                stem
            } else {
                w.file_name().unwrap_or_default().to_string_lossy().into()
            };
            let trimmed = raw_name.trim().trim_start_matches('.');
            let name = if valid_name(trimmed) { trimmed } else { "World" };
            let dest = free_path(saves, name);
            match copy_recursive(&w, &dest) {
                Ok(()) => Ok(dest.file_name().unwrap_or_default().to_string_lossy().into()),
                Err(e) => {
                    let _ = fs::remove_dir_all(&dest); // only ever our half-made copy
                    Err(err(e))
                }
            }
        }
    };
    let _ = fs::remove_dir_all(&tmp);
    result
}

#[tauri::command(async)]
fn backup_world(path: String, dest: String) -> CmdResult<()> {
    let world = inside_mc(&path)?;
    if !world.join("level.dat").exists() {
        return Err("not a world".into());
    }
    zip_dir(&world, Path::new(&dest)).map_err(|e| format!("zipping the world failed: {e}"))
}

/// Zips `dir` into `dest`, with `dir`'s own folder at the top (like ditto --keepParent).
/// Goes through a .part file, so a failure can't damage an older backup at `dest`.
fn zip_dir(dir: &Path, dest: &Path) -> zip::result::ZipResult<()> {
    let parent = dest.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    if fs::canonicalize(parent)?.starts_with(fs::canonicalize(dir)?) {
        return Err(std::io::Error::other("Save the backup outside the world directory").into());
    }
    let part = temporary_sibling(dest);
    let done = write_zip(dir, &part).and_then(|_| fs::rename(&part, dest).map_err(Into::into));
    if done.is_err() {
        let _ = fs::remove_file(&part);
    }
    done
}

fn write_zip(dir: &Path, dest: &Path) -> zip::result::ZipResult<()> {
    let parent = dir.parent().unwrap_or(dir);
    let files = complete_tree(dir)?;
    let mut zw = zip::ZipWriter::new(fs::OpenOptions::new().write(true).create_new(true).open(dest)?);
    for (f, is_dir) in files {
        let filename = slash_path(f.strip_prefix(parent).unwrap_or(&f));
        if is_dir {
            zw.add_directory(filename, zip::write::SimpleFileOptions::default())?;
            continue;
        }
        let size = fs::metadata(&f)?.len();
        let opts = zip::write::SimpleFileOptions::default().large_file(size > u32::MAX as u64);
        zw.start_file(filename, opts)?;
        std::io::copy(&mut fs::File::open(&f)?, &mut zw)?;
    }
    zw.finish()?;
    Ok(())
}

/// Moves a world, mod, or screenshot to the Trash — nothing else.
#[tauri::command(async)]
fn trash_item(path: String) -> CmdResult<()> {
    let _standards = try_standards_write()?;
    trash::delete(release_item(&mc_dir(), &path)?).map_err(err)
}

/// Readies an item for the Trash. Inside a shared folder that's the shared
/// item, gone for everyone; links to just this item go too, so none dangle.
/// Removing a link itself leaves the original alone.
fn release_item(mc: &Path, path: &str) -> CmdResult<PathBuf> {
    let p = trash_target(mc, path)?;
    if !is_link(&p) {
        let (Some(name), Some(folder)) = (p.file_name(), p.parent().and_then(|d| d.file_name())) else {
            return Err("bad path".into());
        };
        let rel = format!("{}/{}", folder.to_string_lossy(), name.to_string_lossy());
        let mut games = vec![mc.to_path_buf()];
        games.extend(visible_children(&mc.join("installations")).into_iter().map(|(_, g)| g));
        free_entries(&games, &[(p.clone(), rel)], false)?;
    }
    Ok(p)
}

fn trash_target(mc: &Path, path: &str) -> CmdResult<PathBuf> {
    let p = entry_inside(mc, path)?;
    let parent = p
        .parent()
        .and_then(|d| d.file_name())
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    if !["saves", "mods", "screenshots", "resourcepacks", "shaderpacks"].contains(&parent.as_str()) {
        return Err("MIM only trashes worlds, mods, packs and screenshots".into());
    }
    Ok(p)
}

/// Who else a change to these items reaches because they're shared. A linked
/// file's target only counts with `follow_links`: removing one just removes the
/// link, though that's everyone's loss when the folder holding it is shared.
#[tauri::command(async)]
fn shared_with(paths: Vec<String>, follow_links: bool) -> Vec<String> {
    shared_with_in(&mc_dir(), &paths, follow_links)
}

fn shared_with_in(mc: &Path, paths: &[String], follow_links: bool) -> Vec<String> {
    let mut games = vec![("the Minecraft folder".to_string(), mc.to_path_buf())];
    games.extend(visible_children(&mc.join("installations")));
    let mut who = std::collections::BTreeSet::new();
    for p in paths.iter().map(Path::new) {
        let (Some(name), Some(parent)) = (p.file_name(), p.parent()) else { continue };
        let (Some(folder), Some(own)) = (parent.file_name(), parent.parent().map(canon)) else { continue };
        let link = is_link(&p);
        // the same folder entry (what release_item removes), or the same file behind it
        let (entry, real) = (canon(parent).join(name), canon(p));
        let others: Vec<_> = games
            .iter()
            .filter(|(_, g)| {
                let theirs = g.join(folder);
                canon(g) != own
                    && (canon(&theirs).join(name) == entry
                        || ((follow_links || !link) && canon(&theirs.join(name)) == real))
            })
            .map(|(n, _)| n.clone())
            .collect();
        if others.is_empty() && ((link && follow_links) || is_link(&parent)) {
            who.insert("the linked standard".to_string());
        }
        who.extend(others);
    }
    who.into_iter().collect()
}

// ---------------------------------------------------------------------------
// Mods — a tiny zip reader so we can look inside jars without a new dependency
// ---------------------------------------------------------------------------

/// Reads the entries `want` accepts out of a zip (stored or deflated; no zip64).
fn zip_read(path: &Path, want: &dyn Fn(&str) -> bool) -> Vec<(String, Vec<u8>)> {
    use std::io::{Read, Seek, SeekFrom};
    let le16 = |b: &[u8], i: usize| u16::from_le_bytes([b[i], b[i + 1]]) as usize;
    let le32 = |b: &[u8], i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]) as u64;
    let mut out = vec![];
    let Ok(mut f) = fs::File::open(path) else { return out };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let tail_len = len.min(65_557);
    let mut tail = vec![0; tail_len as usize];
    if f.seek(SeekFrom::End(-(tail_len as i64))).is_err() || f.read_exact(&mut tail).is_err() {
        return out;
    }
    let Some(e) = tail.windows(4).rposition(|w| w == [0x50, 0x4b, 0x05, 0x06]) else {
        return out;
    };
    if tail.len() < e + 22 {
        return out;
    }
    let (cd_size, cd_off) = (le32(&tail, e + 12), le32(&tail, e + 16));
    if cd_off + cd_size > len {
        return out;
    }
    let mut cd = vec![0; cd_size as usize];
    if f.seek(SeekFrom::Start(cd_off)).is_err() || f.read_exact(&mut cd).is_err() {
        return out;
    }
    let mut i = 0;
    while i + 46 <= cd.len() && cd[i..i + 4] == [0x50, 0x4b, 0x01, 0x02] {
        let method = le16(&cd, i + 10);
        let csize = le32(&cd, i + 20);
        let (nlen, xlen, clen) = (le16(&cd, i + 28), le16(&cd, i + 30), le16(&cd, i + 32));
        let lho = le32(&cd, i + 42);
        let Some(name_bytes) = cd.get(i + 46..i + 46 + nlen) else { break };
        let name = String::from_utf8_lossy(name_bytes).to_string();
        i += 46 + nlen + xlen + clen;
        if !want(&name) || csize > 16 << 20 {
            continue;
        }
        let mut lh = [0u8; 30];
        if f.seek(SeekFrom::Start(lho)).is_err() || f.read_exact(&mut lh).is_err() {
            continue;
        }
        let skip = 30 + le16(&lh, 26) + le16(&lh, 28);
        let mut data = vec![0; csize as usize];
        if f.seek(SeekFrom::Start(lho + skip as u64)).is_err() || f.read_exact(&mut data).is_err() {
            continue;
        }
        let bytes = match method {
            0 => data,
            8 => {
                let mut v = vec![];
                if flate2::read::DeflateDecoder::new(&data[..])
                    .take(32 << 20)
                    .read_to_end(&mut v)
                    .is_err()
                {
                    continue;
                }
                v
            }
            _ => continue,
        };
        out.push((name, bytes));
    }
    out
}

#[derive(Serialize)]
struct Mod {
    file: String,
    path: String,
    enabled: bool,
    id: Option<String>,
    name: String,
    version: Option<String>,
    description: Option<String>,
    authors: Vec<String>,
    loader: Option<&'static str>,
    icon: Option<String>,
    size_bytes: u64,
    /// unix seconds the file was last changed — roughly when it was added
    modified: u64,
    /// a library other mods need rather than something you'd notice in game
    library: bool,
}

/// Mod Menu's "library" badge, or an id that reads like one.
// ponytail: name heuristic, Modrinth's "library" category would be exact but costs a request
fn looks_like_library(id: &str) -> bool {
    let id = id.to_lowercase();
    ["api", "lib", "config", "kotlin", "architectury", "mixinextras", "fabric-language", "forgified"]
        .iter()
        .any(|k| id.contains(k))
}

fn modified_secs(p: &Path) -> u64 {
    fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

const MOD_META: [&str; 4] = [
    "fabric.mod.json",
    "quilt.mod.json",
    "META-INF/mods.toml",
    "META-INF/neoforge.mods.toml",
];

/// First `key = "value"` in a mods.toml (good enough for display fields).
// Forge puts display metadata in the first [[mods]] table.
fn toml_field(text: &str, key: &str) -> Option<String> {
    let mut lines = text.lines();
    let mut root = None;
    let mut in_root = true;
    let mut in_mods = false;
    while let Some(line) = lines.next() {
        let line = line.trim_start();
        if line.starts_with('[') {
            if in_mods { return None; }
            in_root = false;
            in_mods = line.split('#').next()?.trim_end() == "[[mods]]";
            continue;
        }
        if line.starts_with('#') { continue; }
        let Some((field, raw)) = line.split_once('=') else { continue };
        let raw = raw.trim_start();
        let value = if let Some(delim) = ["'''", "\"\"\""].into_iter().find(|d| raw.starts_with(d)) {
            let mut line = &raw[delim.len()..];
            let mut value = String::new();
            loop {
                if let Some(end) = toml_string_end(line, delim) {
                    value.push_str(&line[..end]);
                    break value;
                }
                value.push_str(line);
                value.push('\n');
                line = lines.next()?;
            }
        } else if raw.starts_with(['\'', '"']) {
            let delim = &raw[..1];
            let body = &raw[1..];
            let Some(end) = toml_string_end(body, delim) else { continue };
            body[..end].to_owned()
        } else {
            raw.split('#').next()?.to_owned()
        };
        let value = value.trim();
        if field.trim() != key || value.is_empty() || value.starts_with("${") { continue; }
        if in_mods { return Some(value.to_owned()); }
        if in_root && root.is_none() { root = Some(value.to_owned()); }
    }
    if in_mods { None } else { root }
}

fn toml_string_end(body: &str, delimiter: &str) -> Option<usize> {
    let mut escaped = false;
    for (i, c) in body.char_indices() {
        if !escaped && body[i..].starts_with(delimiter) { return Some(i); }
        escaped = delimiter.starts_with('"') && c == '\\' && !escaped;
    }
    None
}

fn read_mod(path: &Path) -> Mod {
    let file = path.file_name().unwrap_or_default().to_string_lossy().to_string();
    let mut m = Mod {
        name: file.trim_end_matches(".disabled").trim_end_matches(".jar").into(),
        enabled: !file.ends_with(".disabled"),
        size_bytes: fs::metadata(path).map(|m| m.len()).unwrap_or(0),
        path: path.to_string_lossy().into(),
        file,
        id: None,
        version: None,
        description: None,
        authors: vec![],
        loader: None,
        icon: None,
        modified: modified_secs(path),
        library: false,
    };
    let metas = zip_read(path, &|n| MOD_META.contains(&n));
    let mut icon_path = None;
    if let Some((_, b)) = metas.iter().find(|(n, _)| n.ends_with(".json")) {
        let v: Value = serde_json::from_slice(b).unwrap_or(Value::Null);
        let quilt = v.get("quilt_loader").is_some();
        let meta = if quilt { &v["quilt_loader"]["metadata"] } else { &v };
        let root = if quilt { &v["quilt_loader"] } else { &v };
        m.loader = Some(if quilt { "quilt" } else { "fabric" });
        m.id = root["id"].as_str().map(String::from);
        m.version = root["version"].as_str().map(String::from);
        if let Some(n) = meta["name"].as_str().filter(|n| !n.trim().is_empty()) {
            m.name = n.into();
        }
        m.description = meta["description"].as_str().map(String::from);
        m.library = strs(&v["custom"]["modmenu"]["badges"]).iter().any(|b| b == "library");
        let people = if quilt { &meta["contributors"] } else { &v["authors"] };
        m.authors = match people {
            Value::Array(a) => a
                .iter()
                .filter_map(|p| p.as_str().or(p["name"].as_str()).map(String::from))
                .collect(),
            Value::Object(o) => o.keys().cloned().collect(),
            _ => vec![],
        };
        // icon is a path, or {"16": path, "128": path} — take the biggest
        icon_path = match &meta["icon"] {
            Value::String(s) => Some(s.clone()),
            Value::Object(o) => o
                .iter()
                .max_by_key(|(k, _)| k.parse::<u32>().unwrap_or(0))
                .and_then(|(_, v)| v.as_str().map(String::from)),
            _ => None,
        };
    } else if let Some((n, b)) = metas.first() {
        let t = String::from_utf8_lossy(b);
        m.loader = Some(if n.contains("neoforge") { "neoforge" } else { "forge" });
        m.id = toml_field(&t, "modId");
        m.version = toml_field(&t, "version");
        if let Some(d) = toml_field(&t, "displayName") {
            m.name = d;
        }
        m.description = toml_field(&t, "description");
        m.authors = toml_field(&t, "authors").into_iter().collect();
        icon_path = toml_field(&t, "logoFile");
    }
    m.library = m.library || looks_like_library(m.id.as_deref().unwrap_or(&m.file));
    if let Some(ip) = icon_path {
        let ip = ip.trim_start_matches('/').to_string();
        if let Some((_, b)) = zip_read(path, &|n| n == ip).first() {
            m.icon = Some(data_url_from_png(b));
        }
    }
    m
}

fn mods_dir(installation: Option<&str>) -> CmdResult<PathBuf> {
    Ok(scope_dir(installation)?.join("mods"))
}

#[tauri::command(async)]
fn list_mods(installation: Option<String>) -> CmdResult<Vec<Mod>> {
    let dir = mods_dir(installation.as_deref())?;
    let jars: Vec<PathBuf> = fs::read_dir(&dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| {
                    let n = p.to_string_lossy();
                    n.ends_with(".jar") || n.ends_with(".jar.disabled")
                })
                .collect()
        })
        .unwrap_or_default();
    let mut mods = par_map(&jars, |p| read_mod(p));
    mods.sort_by_key(|m| m.name.to_lowercase());
    Ok(mods)
}

/// Enables/disables a mod the way launchers do: foo.jar <-> foo.jar.disabled.
#[tauri::command(async)]
fn toggle_mod(path: String) -> CmdResult<String> {
    let _standards = try_standards_write()?;
    let _guard = MOD_WRITES.try_lock().map_err(|_| "Another mod operation is in progress")?;
    let mc = mc_dir();
    toggle_entry(&mc, entry_inside(&mc, &path)?)
}

/// foo.jar <-> foo.jar.disabled
fn toggled(p: &Path) -> CmdResult<PathBuf> {
    let s = p.to_string_lossy();
    match s.strip_suffix(".disabled") {
        Some(enabled) => Ok(PathBuf::from(enabled)),
        None if s.ends_with(".jar") => Ok(PathBuf::from(format!("{s}.disabled"))),
        None => Err("not a jar".into()),
    }
}

fn is_off(p: &Path) -> bool {
    p.to_string_lossy().ends_with(".disabled")
}

fn name_free(p: &Path) -> CmdResult<()> {
    match p.symlink_metadata() {
        Ok(_) => Err("a file with that name already exists".into()),
        Err(_) => Ok(()),
    }
}

/// A linked mod is one mod: turning it off renames the original and moves
/// every link to it along, so all installations using it stay in step.
fn toggle_entry(mc: &Path, p: PathBuf) -> CmdResult<String> {
    if p.parent().and_then(|d| d.file_name()).is_none_or(|n| n != "mods") {
        return Err("not a mod".into());
    }
    let next = toggled(&p)?;
    let real = fs::canonicalize(&p).map_err(err)?;
    // A link 0.1.3 turned off by itself keeps that independent state.
    if is_off(&real) != is_off(&p) {
        name_free(&next)?;
        fs::rename(&p, &next).map_err(err)?;
        return Ok(next.to_string_lossy().into());
    }
    let real_next = toggled(&real)?;
    name_free(&real_next)?;

    let links = mod_links(mc, &real).into_iter().map(|link| {
        let to = if is_off(&link) == is_off(&real) { toggled(&link)? } else { link.clone() };
        Ok((link, to))
    }).collect::<CmdResult<Vec<_>>>()?;
    for (link, to) in &links {
        if to != link {
            name_free(to)?;
        }
    }
    fs::rename(&real, &real_next).map_err(err)?;
    for (n, (link, to)) in links.iter().enumerate() {
        if let Err(e) = remove_link(link).and_then(|_| symlink(&real_next, to)) {
            let _ = fs::rename(&real_next, &real);
            for (l, t) in &links[..=n] {
                let _ = remove_link(t);
                let _ = remove_link(l);
                let _ = symlink(&real, l);
            }
            return Err(err(e));
        }
    }
    Ok(next.to_string_lossy().into())
}

fn mod_links(mc: &Path, real: &Path) -> Vec<PathBuf> {
    let mut games = vec![mc.to_path_buf()];
    for area in ["installations", "standards"] {
        games.extend(visible_children(&mc.join(area)).into_iter().map(|(_, g)| g));
    }
    let dirs: std::collections::BTreeSet<_> = games.into_iter().map(|g| canon(&g.join("mods"))).collect();
    dirs.into_iter().flat_map(|mods| visible_children(&mods).into_iter().map(|(_, p)| p))
        .filter(|p| is_link(p) && fs::canonicalize(p).is_ok_and(|p| p == real))
        .collect()
}

/// Copies the picked files ending in `ext` into `dir`, never overwriting.
fn copy_in(dir: &Path, files: &[String], ext: &str) -> CmdResult<usize> {
    fs::create_dir_all(dir).map_err(err)?;
    let mut n = 0;
    for f in files {
        let src = PathBuf::from(f);
        let name = src.file_name().unwrap_or_default().to_string_lossy().to_string();
        if !name.to_ascii_lowercase().ends_with(ext) {
            continue;
        }
        fs::copy(&src, free_path(dir, &name)).map_err(err)?;
        n += 1;
    }
    Ok(n)
}

#[tauri::command(async)]
fn add_mods(installation: Option<String>, files: Vec<String>) -> CmdResult<usize> {
    let _standards = try_standards_write()?;
    let _guard = MOD_WRITES.try_lock().map_err(|_| "Another mod operation is in progress")?;
    copy_in(&mods_dir(installation.as_deref())?, &files, ".jar")
}

// ---------------------------------------------------------------------------
// Modrinth — import mods, collections and modpacks from a pasted link, and
// update mods in place. CurseForge's API needs a private key, so CurseForge
// links go through the same project's Modrinth page (most big mods are on both).
// ---------------------------------------------------------------------------

const MR: &str = "https://api.modrinth.com";

fn http() -> &'static reqwest::Client {
    static C: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    C.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(15))
            .read_timeout(std::time::Duration::from_secs(30))
            // Modrinth asks every client to identify itself
            .user_agent(concat!("MIM/", env!("CARGO_PKG_VERSION"), " (Minecraft Installation Manager)"))
            .build()
            .expect("http client")
    })
}

async fn send_json(rb: reqwest::RequestBuilder) -> CmdResult<Value> {
    let r = rb.timeout(std::time::Duration::from_secs(60)).send().await.map_err(err)?;
    match r.status() {
        s if s.is_success() => r.json().await.map_err(err),
        s if s == 404 => Err("Nothing on Modrinth at that link".into()),
        s => Err(format!("Modrinth said {s}")),
    }
}

/// What a pasted link points at: ("project", slug), ("collection", id) or
/// ("curseforge", slug). A bare word counts as a Modrinth slug.
fn modrinth_id(id: &str) -> CmdResult<&str> {
    if matches!(id, "" | "." | "..") || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)) {
        return Err("Invalid project or version ID".into());
    }
    Ok(id)
}

fn parse_link(link: &str) -> CmdResult<(&'static str, String)> {
    let s = link.trim().split(['?', '#']).next().unwrap_or("");
    let s = s.trim_start_matches("https://").trim_start_matches("http://");
    let parts: Vec<&str> = s.trim_end_matches('/').split('/').collect();
    let host = parts[0].to_ascii_lowercase();
    let curseforge = (host == "curseforge.com" || host.ends_with(".curseforge.com"))
        && host.split('.').all(|label| !label.is_empty()
            && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
    let (kind, id) = match parts.as_slice() {
        [_, "collection", id, ..] if matches!(host.as_str(), "modrinth.com" | "www.modrinth.com") => ("collection", *id),
        [_, kind, slug, ..] if !kind.is_empty() && matches!(host.as_str(), "modrinth.com" | "www.modrinth.com") => ("project", *slug),
        [_, "minecraft", kind, slug, ..] if !kind.is_empty() && curseforge => ("curseforge", *slug),
        [slug] if !link.trim().contains('/') => ("project", *slug),
        _ => return Err("Paste a Modrinth or CurseForge link".into()),
    };
    Ok((kind, modrinth_id(id)?.to_owned()))
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default()
}

#[derive(Serialize)]
struct LinkInfo {
    /// "mod", "modpack", "resourcepack", "shader", … or "collection"
    kind: String,
    title: String,
    icon: Option<String>,
    projects: Vec<String>,
    game_versions: Vec<String>,
    loaders: Vec<String>,
    /// set when a CurseForge link was matched to Modrinth
    note: Option<String>,
}

#[tauri::command]
async fn resolve_link(link: String) -> CmdResult<LinkInfo> {
    let (kind, id) = parse_link(&link)?;
    if kind == "collection" {
        let c = send_json(http().get(format!("{MR}/v3/collection/{id}"))).await?;
        return Ok(LinkInfo {
            kind: "collection".into(),
            title: c["name"].as_str().unwrap_or("Collection").into(),
            icon: c["icon_url"].as_str().map(String::from),
            projects: strs(&c["projects"]),
            game_versions: vec![],
            loaders: vec![],
            note: None,
        });
    }
    let p = match send_json(http().get(format!("{MR}/v2/project/{id}"))).await {
        Err(_) if kind == "curseforge" => {
            return Err(format!(
                "\"{id}\" isn't on Modrinth under the same name — MIM reads CurseForge links through Modrinth, since CurseForge's API needs a private key"
            ))
        }
        r => r?,
    };
    Ok(LinkInfo {
        kind: p["project_type"].as_str().unwrap_or("mod").into(),
        title: p["title"].as_str().unwrap_or(&id).into(),
        icon: p["icon_url"].as_str().map(String::from),
        projects: strs(&json!([p["id"]])),
        game_versions: strs(&p["game_versions"]),
        loaders: strs(&p["loaders"]),
        note: (kind == "curseforge").then(|| "found on Modrinth".into()),
    })
}

/// An installation's folder, game version and loader ("fabric", "forge", "vanilla").
fn inst_target(name: &str) -> CmdResult<(PathBuf, String, String)> {
    let dir = game_dir(Some(name))?;
    let profiles = read_profiles()?;
    let here = canon(&dir);
    let mut matching = profiles["profiles"]
        .as_object()
        .into_iter().flat_map(|m| m.values()).filter(|p| profile_dir(&mc_dir(), p) == here);
    let vid = matching.next()
        .and_then(|p| p["lastVersionId"].as_str())
        .ok_or(format!("\"{name}\" isn't in the launcher, so MIM can't tell its version"))?;
    if matching.any(|p| p["lastVersionId"].as_str() != Some(vid)) {
        return Err(format!("Launcher profiles sharing \"{name}\" run different versions. Give them separate game folders first."));
    }
    let (loader, game) = parse_version_id(vid);
    Ok((dir, game, loader))
}

fn sha512_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    format!("{:x}", sha2::Sha512::digest(bytes))
}

/// Downloads to `dest` (via a .part file), checking the hash when given.
async fn download(url: &str, sha512: Option<&str>, dest: &Path) -> CmdResult<()> {
    use sha2::Digest;
    use std::io::Write;
    let mut r = http().get(url).send().await.map_err(err)?;
    if !r.status().is_success() {
        return Err(format!("download failed ({})", r.status()));
    }
    fs::create_dir_all(dest.parent().ok_or("bad path")?).map_err(err)?;
    let part = temporary_sibling(dest);
    let result = async {
        let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&part).map_err(err)?;
        let mut hash = sha2::Sha512::new();
        while let Some(chunk) = r.chunk().await.map_err(err)? {
            if sha512.is_some() { hash.update(&chunk); }
            file.write_all(&chunk).map_err(err)?;
        }
        if sha512.is_some_and(|expected| format!("{:x}", hash.finalize()) != expected) {
            return Err("download didn't match its checksum".into());
        }
        file.sync_all().map_err(err)?;
        drop(file);
        fs::rename(&part, dest).map_err(err)
    }.await;
    if result.is_err() { let _ = fs::remove_file(part); }
    result
}

/// Newest version for the game version (and loader, for mods and modpacks) —
/// releases before betas. Nothing for that version means nothing is installed.
async fn pick_version(project: &str, kind: &str, game: &str, loader: &str) -> CmdResult<Option<Value>> {
    let project = modrinth_id(project)?;
    let url = format!("{MR}/v2/project/{project}/version");
    let mut q = vec![("game_versions", json!([game]).to_string())];
    if kind == "mod" || kind == "modpack" {
        q.push(("loaders", json!([loader]).to_string()));
    }
    let vs = send_json(http().get(&url).query(&q)).await?;
    let vs = vs.as_array().cloned().unwrap_or_default();
    Ok(vs
        .iter()
        .find(|v| v["version_type"] == "release")
        .or(vs.first())
        .cloned())
}

/// (url, safe file name, sha512) of a version's main file.
fn primary_file(v: &Value) -> Option<(String, String, Option<String>)> {
    let files = v["files"].as_array()?;
    let f = files.iter().find(|f| f["primary"] == true).or(files.first())?;
    let name = Path::new(f["filename"].as_str()?).file_name()?.to_string_lossy().to_string();
    Some((
        f["url"].as_str()?.into(),
        name,
        f["hashes"]["sha512"].as_str().map(String::from),
    ))
}

/// (sha512, path) of every mod jar in `dir`, disabled ones too.
fn jar_hashes(dir: &Path, with_disabled: bool) -> Vec<(String, PathBuf)> {
    let jars: Vec<PathBuf> = fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| {
                    let n = p.to_string_lossy();
                    n.ends_with(".jar") || (with_disabled && n.ends_with(".jar.disabled"))
                })
                .collect()
        })
        .unwrap_or_default();
    par_map(&jars, |p| (fs::read(p).map(|b| sha512_hex(&b)).unwrap_or_default(), p.clone()))
}

#[derive(Clone, Serialize)]
struct ProgressMsg {
    done: usize,
    total: usize, // 0 while the amount of work isn't known yet
    label: String,
}

/// Reports a long job to the window as "progress" events (silent in tests).
struct Progress {
    app: Option<tauri::AppHandle>,
    done: std::sync::atomic::AtomicUsize,
    total: std::sync::atomic::AtomicUsize,
}

impl Progress {
    fn new(app: Option<tauri::AppHandle>) -> Self {
        Self { app, done: 0.into(), total: 0.into() }
    }
    fn say(&self, label: impl Into<String>) {
        use std::sync::atomic::Ordering::Relaxed;
        use tauri::Emitter;
        if let Some(app) = &self.app {
            let _ = app.emit(
                "progress",
                ProgressMsg { done: self.done.load(Relaxed), total: self.total.load(Relaxed), label: label.into() },
            );
        }
    }
    fn add(&self, n: usize) {
        self.total.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
    }
    fn tick(&self, label: impl Into<String>) {
        self.done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.say(label)
    }
}

/// Runs the jobs a few at a time, so big packs download in parallel without
/// tripping Modrinth's rate limit, ticking `p` as each one lands.
// ponytail: fixed chunks of 8, a semaphore would keep the pipe fuller
async fn in_chunks<T: Send + 'static>(
    jobs: Vec<impl std::future::Future<Output = T> + Send + 'static>,
    p: &Progress,
    label: impl Fn(&T) -> String,
) -> CmdResult<Vec<T>> {
    p.add(jobs.len());
    let mut out = vec![];
    let mut it = jobs.into_iter().peekable();
    while it.peek().is_some() {
        let handles: Vec<_> = it.by_ref().take(8).map(tauri::async_runtime::spawn).collect();
        for h in handles {
            let r = h.await.map_err(err)?;
            p.tick(label(&r));
            out.push(r);
        }
    }
    Ok(out)
}

fn done_label(r: &Result<String, String>) -> String {
    match r {
        Ok(n) => n.clone(),
        Err(e) => format!("skipped {e}"),
    }
}

#[derive(Serialize, Default, Debug)]
struct ImportReport {
    title: String,
    added: Vec<String>,
    skipped: Vec<String>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct ModRequirement {
    project: Option<String>,
    version: Option<String>,
}

fn required_mods(version: &Value) -> Vec<ModRequirement> {
    version["dependencies"].as_array().into_iter().flatten()
        .filter(|dep| dep["dependency_type"] == "required")
        .map(|dep| ModRequirement {
            project: dep["project_id"].as_str().map(String::from),
            version: dep["version_id"].as_str().map(String::from),
        }).collect()
}

fn mod_satisfies(version: &Value, requirement: &ModRequirement) -> bool {
    if requirement.version.is_none() && requirement.project.is_none() { return false; }
    requirement.project.as_ref().is_none_or(|id| version["project_id"] == id.as_str())
        && requirement.version.as_ref().is_none_or(|id| version["id"] == id.as_str())
}

fn compatible_mod(version: &Value, game: &str, loader: &str) -> bool {
    strs(&version["game_versions"]).iter().any(|v| v == game)
        && strs(&version["loaders"]).iter().any(|v| v == loader)
}

async fn versions_for_hashes(hashes: &[String]) -> CmdResult<Value> {
    if hashes.is_empty() { return Ok(json!({})); }
    send_json(http().post(format!("{MR}/v2/version_files")).json(&json!({"hashes": hashes, "algorithm": "sha512"}))).await
}

struct ProjectDownload {
    title: String,
    rel: PathBuf,
    url: String,
    hash: Option<String>,
}

async fn plan_project_downloads(
    ids: Vec<String>,
    dir: &Path,
    game: &str,
    loader: &str,
    only: Option<&str>,
    report: &mut ImportReport,
) -> CmdResult<Vec<ProjectDownload>> {
    use std::collections::{HashSet, VecDeque};
    let hashes: Vec<_> = if only.is_none() {
        jar_hashes(&dir.join("mods"), false).into_iter().map(|(hash, _)| hash).collect()
    } else { vec![] };
    let installed = versions_for_hashes(&hashes).await?;
    let mut enabled: Vec<_> = installed.as_object().into_iter().flat_map(|map| map.values())
        .filter(|v| compatible_mod(v, game, loader)).cloned().collect();
    let mut queue: VecDeque<_> = ids.into_iter().map(|project| (ModRequirement { project: Some(project), version: None }, false)).collect();
    let mut seen = HashSet::new();
    let mut destinations = HashSet::new();
    let mut downloads = vec![];
    while let Some((req, dependency)) = queue.pop_front() {
        if !seen.insert(req.clone()) { continue; }
        let pinned = match &req.version {
            Some(id) => Some(send_json(http().get(format!("{MR}/v2/version/{}", modrinth_id(id)?))).await?),
            None => None,
        };
        let project_id = req.project.as_deref().or_else(|| pinned.as_ref()?.get("project_id")?.as_str())
            .ok_or("A required mod is missing its Modrinth project or version ID")?;
        let project_id = modrinth_id(project_id)?;
        let project = send_json(http().get(format!("{MR}/v2/project/{project_id}"))).await?;
        let title = project["title"].as_str().unwrap_or(project_id).to_string();
        let kind = project["project_type"].as_str().unwrap_or("");
        if only.is_some_and(|wanted| kind != wanted) {
            report.skipped.push(format!("{title} (not a {})", if only == Some("shader") { "shader" } else { "resource pack" }));
            continue;
        }
        if enabled.iter().any(|v| mod_satisfies(v, &req)) {
            if !dependency { report.skipped.push(format!("{title} (already installed)")); }
            continue;
        }
        if enabled.iter().any(|v| v["project_id"] == project_id) {
            return Err(format!("{title} is already enabled at a different version than required"));
        }
        let folder = match kind {
            "mod" if loader != "vanilla" => "mods",
            "resourcepack" => "resourcepacks",
            "shader" => "shaderpacks",
            _ if dependency => return Err(format!("Can't install required mod {title}")),
            _ => { report.skipped.push(format!("{title} (unsupported project for {loader})")); continue; }
        };
        let version = match pinned {
            Some(version) if mod_satisfies(&version, &req) && compatible_mod(&version, game, loader) => Some(version),
            Some(_) => None,
            None => pick_version(project_id, kind, game, loader).await?,
        };
        let file = version.as_ref().and_then(primary_file);
        let Some((url, name, hash)) = file else {
            if dependency { return Err(format!("No compatible required build for {title}")); }
            report.skipped.push(format!("{title} (no {game} {loader} build)"));
            continue;
        };
        let rel = safe_join(Path::new(folder), &name)?;
        if dir.join(&rel).symlink_metadata().is_ok() || !destinations.insert(rel.clone()) {
            if dependency { return Err(format!("{title} conflicts with an existing file")); }
            report.skipped.push(format!("{title} (a file with that name already exists)"));
            continue;
        }
        let version = version.unwrap();
        queue.extend(required_mods(&version).into_iter().map(|req| (req, true)));
        if kind == "mod" { enabled.push(version); }
        downloads.push(ProjectDownload { title, rel, url, hash });
    }
    Ok(downloads)
}

/// `dir/rel` if `rel` stays inside `dir` (pack paths come from strangers).
fn safe_join(dir: &Path, rel: &str) -> CmdResult<PathBuf> {
    let p = Path::new(rel);
    if rel.is_empty() || rel.contains(['\\', ':', '\0'])
        || rel.split('/').any(|part| matches!(part, "" | "." | "..")
            || (cfg!(windows) && !valid_name(part.trim_start_matches('.'))))
        || !p.components().all(|c| matches!(c, std::path::Component::Normal(_))) {
        return Err(format!("unsafe path in pack: {rel}"));
    }
    Ok(dir.join(p))
}

/// Hosts a .mrpack may download from, per Modrinth's pack format.
fn allowed_host(url: &str) -> bool {
    ["cdn.modrinth.com", "github.com", "raw.githubusercontent.com", "gitlab.com"]
        .iter()
        .any(|h| url.starts_with(&format!("https://{h}/")))
}

struct ModStaging(PathBuf);

impl ModStaging {
    fn new(dir: &Path) -> CmdResult<Self> {
        let path = dir.join(format!(".mim-stage-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&path).map_err(err)?;
        Ok(Self(path))
    }
}

impl Drop for ModStaging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Walk actual directory entries to ensure an imported pack cannot change shared data.
fn pack_destination(dir: &Path, rel: &Path) -> CmdResult<PathBuf> {
    let mut at = dir.to_path_buf();
    for component in rel.components() {
        at.push(component);
        match at.symlink_metadata() {
            Ok(_) if is_link(&at) => return Err(format!("{} is linked. Import into a private installation.", at.display())),
            Ok(meta) if at != dir.join(rel) && !meta.is_dir() => return Err(format!("{} is not a folder", at.display())),
            Ok(_) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(err(e)),
        }
    }
    Ok(at)
}

fn publish_pack(dir: &Path, inputs: &std::collections::BTreeMap<PathBuf, PathBuf>) -> CmdResult<()> {
    let mut jobs = vec![];
    for (rel, staged) in inputs {
        let dest = pack_destination(dir, rel)?;
        match dest.symlink_metadata() {
            Ok(meta) if meta.is_file() && fs::read(staged).map_err(err)? == fs::read(&dest).map_err(err)? => (),
            Ok(_) => return Err(format!("The pack would replace {}. Import into a clean installation.", rel.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => jobs.push((rel, staged)),
            Err(e) => return Err(err(e)),
        }
    }
    let mut made = vec![];
    let mut folders = vec![];
    let result = (|| {
        for (rel, staged) in jobs {
            let dest = pack_destination(dir, rel)?;
            let mut parent = dir.to_path_buf();
            for part in rel.parent().ok_or("missing pack folder")?.components() {
                parent.push(part);
                match fs::create_dir(&parent) {
                    Ok(()) => folders.push(parent.clone()),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && parent.is_dir() && !is_link(&parent) => (),
                    Err(e) => return Err(err(e)),
                }
            }
            // A hard link publishes a complete file and fails if a file appeared
            // at the destination since preflight.
            fs::hard_link(staged, &dest).map_err(err)?;
            made.push(dest);
        }
        Ok(())
    })();
    if result.is_err() {
        for path in made { let _ = fs::remove_file(path); }
        for path in folders.into_iter().rev() { let _ = fs::remove_dir(path); }
    }
    result
}

async fn install_mrpack(
    project: &str,
    dir: &Path,
    game: &str,
    loader: &str,
    report: &mut ImportReport,
    p: &Progress,
) -> CmdResult<()> {
    if is_link(&dir) {
        return Err("This installation points to a shared folder. Import into a private installation.".into());
    }
    let v = pick_version(project, "modpack", game, loader).await?
        .ok_or(format!("This pack has no {game} {loader} version"))?;
    let (url, name, hash) = primary_file(&v).ok_or("This pack has no file")?;
    p.say(format!("Downloading {name}"));
    let staging = ModStaging::new(dir)?;
    let archive = staging.0.join("pack.mrpack");
    download(&url, hash.as_deref(), &archive).await?;

    let (index, overrides) = read_pack_layers(&archive, &staging.0)?;
    let files = index["files"].as_array().ok_or("Modpack index has no files list")?;
    let mut jobs = vec![];
    let mut inputs = std::collections::BTreeMap::new();
    for f in files {
        if f["env"]["client"] == "unsupported" { continue; }
        let path = f["path"].as_str().ok_or("Modpack file has no path")?;
        let rel = safe_join(Path::new(""), path)?;
        if inputs.contains_key(&rel) { return Err(format!("Duplicate modpack path: {path}")); }
        let url = strs(&f["downloads"]).into_iter().find(|u| allowed_host(u))
            .ok_or_else(|| format!("No allowed download for {path}"))?;
        let hash = f["hashes"]["sha512"].as_str().ok_or_else(|| format!("Missing checksum for {path}"))?.to_string();
        let label = path.to_owned();
        let staged = staging.0.join(format!("download-{}", jobs.len()));
        inputs.insert(rel, staged.clone());
        jobs.push(async move {
            download(&url, Some(&hash), &staged).await.map(|_| label.clone()).map_err(|e| format!("{label}: {e}"))
        });
    }
    let results = in_chunks(jobs, p, done_label).await?;
    for r in results { r?; }
    // Index downloads are first, general overrides second, client overrides last.
    for (_, layer) in overrides { inputs.extend(layer); }
    publish_pack(dir, &inputs)?;
    report.added.extend(inputs.keys().map(|rel| rel.to_string_lossy().into_owned()));
    Ok(())
}

type PackLayers = std::collections::BTreeMap<u8, std::collections::BTreeMap<PathBuf, PathBuf>>;

fn read_pack_layers(archive: &Path, staging: &Path) -> CmdResult<(Value, PackLayers)> {
    use std::io::Read;
    let mut zip = zip::ZipArchive::new(fs::File::open(archive).map_err(err)?).map_err(err)?;
    if zip.len() > MAX_ARCHIVE_ENTRIES { return Err("Too many entries in modpack".into()); }
    let mut remaining = MAX_OVERRIDE_BYTES;
    let mut layers = PackLayers::new();
    let mut index = None;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(err)?;
        let name = entry.name().map_err(err)?.into_owned();
        if name == "modrinth.index.json" {
            let mut bytes = vec![];
            entry.by_ref().take((16 << 20) + 1).read_to_end(&mut bytes).map_err(err)?;
            if bytes.len() > 16 << 20 || index.is_some() { return Err("Invalid Modrinth pack index".into()); }
            index = Some(serde_json::from_slice(&bytes).map_err(err)?);
            continue;
        }
        if entry.is_dir() { continue; }
        let (layer, rel) = if let Some(rel) = name.strip_prefix("client-overrides/") {
            (1, rel)
        } else if let Some(rel) = name.strip_prefix("overrides/") {
            (0, rel)
        } else {
            continue;
        };
        let rel = safe_join(Path::new(""), rel)?;
        let staged = staging.join(format!("override-{i}"));
        if layers.entry(layer).or_default().insert(rel, staged.clone()).is_some() {
            return Err("Duplicate override in one modpack layer".into());
        }
        let size = entry.size();
        copy_archive_entry(entry, &staged, size, MAX_OVERRIDE_ENTRY, &mut remaining)?;
    }
    Ok((index.ok_or("Not a Modrinth pack")?, layers))
}

/// Imports whatever the links point at into an installation, matching its
/// game version and loader, and pulls in required dependencies.
static MOD_WRITES: tauri::async_runtime::Mutex<()> = tauri::async_runtime::Mutex::const_new(());

#[tauri::command]
async fn import_links(app: tauri::AppHandle, links: Vec<String>, installation: String, only: Option<String>) -> CmdResult<ImportReport> {
    let _guard = MOD_WRITES.lock().await;
    let _standards = STANDARDS_WRITE.lock().await;
    import_in(&links, &installation, only.as_deref(), &Progress::new(Some(app))).await
}

/// `only` ("resourcepack" or "shader") takes that kind and reports anything else as skipped.
async fn import_in(links: &[String], installation: &str, only: Option<&str>, p: &Progress) -> CmdResult<ImportReport> {
    // a shared mods folder's newest version says nothing about this one's packs
    let (dir, game, loader) = if only.is_some() && !installation.starts_with("standards/") {
        inst_target(installation)?
    } else {
        import_target(installation)?
    };
    let only_label = if only == Some("shader") { "shader" } else { "resource pack" };
    let mut report = ImportReport::default();
    let mut titles = vec![];
    let mut queue = vec![];
    for link in links.iter().map(|l| l.trim()).filter(|l| !l.is_empty()) {
        p.say(format!("Looking up {link}"));
        let info = match resolve_link(link.to_string()).await {
            Ok(i) => i,
            Err(e) => {
                report.skipped.push(format!("{link} ({e})"));
                continue;
            }
        };
        if only.is_some_and(|k| info.kind != k && info.kind != "collection") {
            report.skipped.push(format!("{} (not a {only_label})", info.title));
            continue;
        }
        titles.push(info.title.clone());
        if info.kind == "modpack" {
            let modpack_id = info.projects.first().ok_or("Modpack is missing its Modrinth ID")?;
            install_mrpack(modpack_id, &dir, &game, &loader, &mut report, p).await?;
        } else {
            queue.extend(info.projects);
        }
    }
    report.title = titles.join(", ");
    if queue.is_empty() {
        return Ok(report);
    }
    p.say("Checking what's already installed");

    let downloads = plan_project_downloads(queue, &dir, &game, &loader, only, &mut report).await?;
    if downloads.is_empty() { return Ok(report); }
    let staging = ModStaging::new(&dir)?;
    let mut inputs = vec![];
    let jobs: Vec<_> = downloads.into_iter().enumerate().map(|(i, job)| {
        let staged = staging.0.join(format!("download-{i}"));
        inputs.push((job.rel, staged.clone()));
        async move { download(&job.url, job.hash.as_deref(), &staged).await.map(|_| job.title) }
    }).collect();
    let completed = in_chunks(jobs, p, done_label).await?.into_iter().collect::<CmdResult<Vec<_>>>()?;

    let mut made = vec![];
    for (rel, staged) in inputs {
        let dest = dir.join(rel);
        let result = (|| {
            fs::create_dir_all(dest.parent().ok_or("Missing download folder")?).map_err(err)?;
            let parent = fs::canonicalize(dest.parent().unwrap()).map_err(err)?;
            let dest = parent.join(dest.file_name().unwrap());
            if !parent.starts_with(canon(&mc_dir())) { return Err("The download folder is outside Minecraft".to_string()); }
            match fs::hard_link(&staged, &dest) {
                Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
                    let local = stage_entry(&dest, |path| fs::copy(&staged, path).map(|_| ()))?;
                    // Publish on the destination volume without replacing a file that appeared.
                    let result = match fs::hard_link(&local, &dest) {
                        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
                            match dest.symlink_metadata() {
                                Err(e) if e.kind() == std::io::ErrorKind::NotFound => fs::rename(&local, &dest),
                                Err(e) => Err(e),
                                Ok(_) => Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "download destination exists")),
                            }
                        }
                        result => result,
                    };
                    let _ = fs::remove_file(local);
                    result.map_err(err)?;
                }
                result => result.map_err(err)?,
            }
            Ok(dest)
        })();
        match result {
            Ok(dest) => made.push(dest),
            Err(e) => {
                for path in made { let _ = fs::remove_file(path); }
                return Err(e);
            }
        }
    }
    report.added.extend(completed);
    Ok(report)
}

/// Swaps every enabled mod Modrinth knows for its newest build for this
/// installation's version and loader. Old jars go to the Trash.
#[tauri::command]
async fn update_mods(app: tauri::AppHandle, installation: String) -> CmdResult<ImportReport> {
    let _guard = MOD_WRITES.lock().await;
    let _standards = STANDARDS_WRITE.lock().await;
    update_in(&installation, &Progress::new(Some(app))).await
}

/// Who uses this game folder's real mods folder, and on what version.
fn mods_sharing(dir: &Path) -> Vec<(String, String)> {
    let real = canon(&dir.join("mods"));
    installation_names()
        .into_iter()
        .filter(|n| canon(&installations_dir().join(n).join("mods")) == real)
        .filter_map(|n| inst_target(&n).ok().map(|(_, g, l)| (g, l)))
        .collect()
}

/// The version a shared mods folder gets builds for: its newest modded one.
/// Vanilla members never load mods. On a tie, `game` and `loader` win.
fn newest_version(game: String, loader: String, sharing: Vec<(String, String)>) -> (String, String) {
    let key = |g: &str| -> Vec<u32> { g.split(['.', '-']).map_while(|n| n.parse().ok()).collect() };
    sharing
        .into_iter()
        .chain(std::iter::once((game.clone(), loader.clone())))
        .filter(|(_, l)| l != "vanilla")
        .max_by_key(|(g, _)| key(g))
        .unwrap_or((game, loader))
}

/// Where an installation or "standards/<name>" scope downloads to, and the
/// version it matches: the newest of what uses it. A standard nothing modded
/// uses yet follows the newest modded installation.
fn import_target(scope: &str) -> CmdResult<(PathBuf, String, String)> {
    if !scope.starts_with("standards/") {
        let (dir, game, loader) = inst_target(scope)?;
        let (game, loader) = newest_version(game, loader, mods_sharing(&dir));
        return Ok((dir, game, loader));
    }
    let dir = scope_dir(Some(scope))?;
    let versions = |names: Vec<String>| -> Vec<(String, String)> {
        names.iter().filter_map(|n| inst_target(n).ok().map(|(_, g, l)| (g, l))).collect()
    };
    let mut users = mods_sharing(&dir);
    users.extend(versions(read_links(&dir)));
    if users.iter().all(|(_, l)| l == "vanilla") {
        users.extend(versions(installation_names()));
    }
    let (game, loader) = users.first().cloned().ok_or("Create an installation first, so MIM knows which version to match")?;
    let (game, loader) = newest_version(game, loader, users);
    Ok((dir, game, loader))
}

async fn update_in(installation: &str, p: &Progress) -> CmdResult<ImportReport> {
    let (dir, game, loader) = import_target(installation)?;
    p.say("Checking for updates");
    let mods = dir.join("mods");
    let current = jar_hashes(&mods, false);
    let mut report = ImportReport { title: installation.trim_start_matches("standards/").into(), ..Default::default() };
    if current.is_empty() {
        return Ok(report);
    }
    let hashes: Vec<String> = current.iter().map(|(h, _)| h.clone()).collect();
    let latest = latest_for(&hashes, &loader, &game).await?;
    let staging = ModStaging::new(&dir)?;
    let mut swaps = vec![];
    let mut changed = vec![];
    let mut jobs = vec![];
    for (hash, old) in &current {
        let Some(version) = latest.get(hash) else { continue };
        let Some((url, name, new_hash)) = primary_file(version) else { continue };
        if new_hash.as_deref() == Some(hash.as_str()) { continue; }
        if is_link(old) || !mod_links(&mc_dir(), &canon(old)).is_empty() {
            return Err(format!("{} is linked. Make it private before updating.", file_name(old)));
        }
        let staged = staging.0.join(format!("download-{}", jobs.len()));
        swaps.push((old.clone(), staged.clone(), name.clone()));
        changed.push((hash.clone(), version.clone()));
        jobs.push(async move {
            download(&url, new_hash.as_deref(), &staged).await.map(|_| name)
        });
    }
    if swaps.is_empty() { return Ok(report); }
    verify_mod_dependencies(&current, &changed, &[], &game, &loader).await?;
    let names = in_chunks(jobs, p, done_label).await?.into_iter().collect::<CmdResult<Vec<_>>>()?;
    if !same_mods(&mods, &current) { return Err("Mods changed while updating. Try again.".into()); }
    let replaced = dir.join(format!(".mim-replaced-mods-{}", uuid::Uuid::new_v4()));
    swap_mods_and_remove(&mods, &replaced, &swaps, &[])?;
    report.added.extend(names);
    if trash::delete(&replaced).is_err() {
        report.skipped.push(format!("Previous jars kept in {}", replaced.display()));
    }
    Ok(report)
}

/// Newest build of each mod (keyed by its sha512) for one game version and
/// loader. Mods with no such build are left out.
async fn latest_for(hashes: &[String], loader: &str, game: &str) -> CmdResult<Value> {
    if hashes.is_empty() {
        return Ok(json!({}));
    }
    send_json(http().post(format!("{MR}/v2/version_files/update")).json(&json!({
        "hashes": hashes,
        "algorithm": "sha512",
        "loaders": [loader],
        "game_versions": [game],
    })))
    .await
}

// ---------------------------------------------------------------------------
// Upgrade — move an installation, loader and mods, to a newer game version
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct UpgradeMod {
    file: String,
    name: String,
    icon: Option<String>,
    /// on Modrinth, so MIM can check and update it
    known: bool,
}

#[derive(Serialize)]
struct UpgradeTarget {
    game: String,
    /// the installation's loader has a build for this version
    loader_ok: bool,
    /// files of the known mods that have no build for it
    missing: Vec<String>,
}

#[derive(Serialize)]
struct UpgradeScan {
    game: String,
    loader: String,
    revision: String,
    mods: Vec<UpgradeMod>,
    /// newer releases, newest first
    targets: Vec<UpgradeTarget>,
}

/// Game versions `loader` has builds for; None means any (vanilla).
async fn loader_games(loader: &str) -> CmdResult<Option<std::collections::HashSet<String>>> {
    let games: Vec<String> = match loader {
        "fabric" => send_json(http().get("https://meta.fabricmc.net/v2/versions/game"))
            .await?
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v["version"].as_str().map(String::from))
            .collect(),
        "forge" => {
            let resp = http().get(format!("{FORGE_MAVEN}/maven-metadata.xml"))
                .timeout(std::time::Duration::from_secs(60)).send().await.map_err(err)?;
            if !resp.status().is_success() {
                return Err(format!("Forge Maven returned {}", resp.status()));
            }
            let xml = resp.text().await.map_err(err)?;
            // "<version>1.20.1-47.2.0</version>"
            xml.split("<version>").skip(1).filter_map(|v| v.split('-').next().map(String::from)).collect()
        }
        "neoforge" => {
            let list = send_json(
                http().get("https://maven.neoforged.net/api/maven/versions/releases/net/neoforged/neoforge"),
            )
            .await?;
            strs(&list["versions"]).iter().map(|v| neoforge_game(v)).collect()
        }
        _ => return Ok(None),
    };
    Ok(Some(games.into_iter().collect()))
}

fn file_name(p: &Path) -> String {
    p.file_name().unwrap_or_default().to_string_lossy().into()
}

/// Which newer game versions each enabled mod has a build for, one Modrinth
/// request per version.
#[tauri::command]
async fn scan_upgrade(app: tauri::AppHandle, installation: String) -> CmdResult<UpgradeScan> {
    scan_upgrade_in(&installation, &Progress::new(Some(app))).await
}

async fn scan_upgrade_in(installation: &str, p: &Progress) -> CmdResult<UpgradeScan> {
    let (dir, game, loader) = inst_target(installation)?;
    p.say("Reading mods");
    let current = jar_hashes(&dir.join("mods"), false);
    let hashes: Vec<String> = current.iter().map(|(h, _)| h.clone()).collect();
    let known = if hashes.is_empty() {
        json!({})
    } else {
        send_json(http().post(format!("{MR}/v2/version_files")).json(&json!({"hashes": hashes, "algorithm": "sha512"})))
            .await?
    };
    let mut mods = par_map(&current, |(h, path)| {
        let m = read_mod(path);
        UpgradeMod { file: m.file, name: m.name, icon: m.icon, known: known.get(h).is_some() }
    });
    mods.sort_by_key(|m| m.name.to_lowercase());
    let checkable: Vec<(String, String)> = current
        .iter()
        .filter(|(h, _)| known.get(h).is_some())
        .map(|(h, path)| (h.clone(), file_name(path)))
        .collect();

    p.say("Looking for newer versions");
    let newer = newer_game_versions(&game).await?.into_iter().take(40);
    let supported = loader_games(&loader).await?;
    let jobs: Vec<_> = newer
        .into_iter()
        .map(|g| {
            let (mods, loader) = (checkable.clone(), loader.clone());
            async move {
                let hashes: Vec<String> = mods.iter().map(|(h, _)| h.clone()).collect();
                let missing = latest_for(&hashes, &loader, &g)
                    .await
                    .map(|latest| mods.into_iter().filter(|(h, _)| latest.get(h).is_none()).map(|(_, f)| f).collect());
                (g, missing)
            }
        })
        .collect();
    let checked = in_chunks(jobs, p, |(g, _): &(String, CmdResult<Vec<String>>)| format!("Checked {g}")).await?;
    let targets = checked
        .into_iter()
        .map(|(g, missing)| {
            Ok(UpgradeTarget { loader_ok: supported.as_ref().is_none_or(|s| s.contains(&g)), missing: missing?, game: g })
        })
        .collect::<CmdResult<_>>()?;
    let revision = upgrade_revision(&game, &loader, &current);
    Ok(UpgradeScan { game, loader, revision, mods, targets })
}

fn upgrade_revision(game: &str, loader: &str, mods: &[(String, PathBuf)]) -> String {
    let mut mods = mods.to_vec();
    mods.sort();
    sha512_hex(json!([game, loader, mods.iter().map(|(hash, path)| (hash, file_name(path))).collect::<Vec<_>>()]).to_string().as_bytes())
}

async fn newer_game_versions(game: &str) -> CmdResult<Vec<String>> {
    newer_releases(list_game_versions().await?, game)
}

fn newer_releases(mut versions: Vec<GameVersion>, game: &str) -> CmdResult<Vec<String>> {
    let current = match game {
        "latest-release" => versions.iter().find(|v| v.kind == "release").map(|v| v.id.as_str()),
        "latest-snapshot" => versions.first().map(|v| v.id.as_str()),
        id => Some(id),
    };
    let index = versions.iter().position(|v| Some(v.id.as_str()) == current)
        .ok_or_else(|| format!("Can't determine which versions are newer than {game}"))?;
    versions.truncate(index);
    Ok(versions.into_iter().filter(|v| v.kind == "release").map(|v| v.id).collect())
}

fn same_mods(dir: &Path, expected: &[(String, PathBuf)]) -> bool {
    let mut now = jar_hashes(dir, false);
    now.sort();
    let mut expected = expected.to_vec();
    expected.sort();
    now == expected
}

async fn verify_mod_dependencies(
    current: &[(String, PathBuf)], changed: &[(String, Value)], removed: &[PathBuf], game: &str, loader: &str,
) -> CmdResult<()> {
    if changed.is_empty() { return Ok(()); }
    let unchanged: Vec<_> = current.iter()
        .filter(|(hash, path)| !removed.contains(path) && !changed.iter().any(|(old, _)| old == hash))
        .map(|(hash, _)| hash.clone()).collect();
    let installed = versions_for_hashes(&unchanged).await?;
    let enabled: Vec<_> = installed.as_object().into_iter().flat_map(|map| map.values())
        .filter(|v| compatible_mod(v, game, loader))
        .chain(changed.iter().map(|(_, version)| version)).collect();
    for version in &enabled {
        for req in required_mods(version) {
            if !enabled.iter().any(|v| mod_satisfies(v, &req)) {
                let id = req.version.or(req.project).unwrap_or_default();
                return Err(format!("A required mod build ({id}) would be missing after this change"));
            }
        }
    }
    Ok(())
}

/// Moves the installation to `game`: installs its loader there, swaps every
/// enabled mod for its build for that version and trashes the `remove` ones.
/// Mods with no build that aren't in `remove` are left as they are. Every
/// download lands before anything is swapped, so a failure changes nothing.
#[tauri::command]
async fn upgrade_installation(
    app: tauri::AppHandle,
    installation: String,
    game: String,
    remove: Vec<String>,
    keep: Vec<String>,
    revision: String,
) -> CmdResult<ImportReport> {
    let _mods = MOD_WRITES.lock().await;
    let _profiles = PROFILE_WRITES.lock().await;
    let _standards = STANDARDS_WRITE.lock().await;
    upgrade_in(&installation, &game, &remove, &keep, &revision, &Progress::new(Some(app))).await
}

async fn upgrade_in(installation: &str, game: &str, remove: &[String], keep: &[String], revision: &str, p: &Progress) -> CmdResult<ImportReport> {
    launcher_closed()?;
    let (dir, current_game, loader) = inst_target(installation)?;
    let mods = dir.join("mods");
    let game_identity = canon(&dir);
    let view = read_profiles()?;
    let matches = view["profiles"].as_object().into_iter().flat_map(|m| m.values())
        .filter(|profile| profile_dir(&mc_dir(), profile) == game_identity).count();
    let mods_identity = canon(&mods);
    let shared_mods = installation_names().iter().filter(|name| name.as_str() != installation)
        .any(|name| canon(&installations_dir().join(name).join("mods")) == mods_identity);
    if matches != 1 || shared_mods || is_link(&mods) {
        return Err("This installation shares a game or mods folder. Make it private before upgrading.".into());
    }
    let current = jar_hashes(&mods, false);
    if revision != upgrade_revision(&current_game, &loader, &current) {
        return Err("The installation changed since the upgrade scan. Reopen Upgrade to scan again.".into());
    }
    if !newer_game_versions(&current_game).await?.iter().any(|target| target == game) {
        return Err(format!("{game} isn't a newer release than {current_game}"));
    }
    let hashes: Vec<String> = current.iter().map(|(h, _)| h.clone()).collect();
    p.say(format!("Checking mods for {game}"));
    let latest = latest_for(&hashes, &loader, game).await?;
    // the loader first: if it can't be installed, nothing else has changed
    let version_id = install_loader(&loader, game, None, p).await?;

    let staging = ModStaging::new(&dir)?;
    let mut report = ImportReport { title: game.into(), ..Default::default() };
    let (mut swaps, mut removed, mut jobs) = (vec![], vec![], vec![]);
    let mut changed = vec![];
    for (hash, old) in &current {
        let file = file_name(old);
        if remove.contains(&file) {
            removed.push(old.clone());
            report.skipped.push(file);
            continue;
        }
        let Some((version, (url, name, new_hash))) = latest.get(hash).and_then(|v| Some((v, primary_file(v)?))) else {
            if keep.contains(&file) { continue; }
            return Err(format!("{file} no longer has a compatible build. Scan again before upgrading."));
        };
        if new_hash.as_deref() == Some(hash.as_str()) { continue; }
        if is_link(old) || !mod_links(&mc_dir(), &canon(old)).is_empty() {
            return Err(format!("{file} is linked. Make it private before upgrading."));
        }
        let staged = staging.0.join(format!("download-{}", jobs.len()));
        swaps.push((old.clone(), staged.clone(), name.clone()));
        changed.push((hash.clone(), version.clone()));
        jobs.push(async move { download(&url, new_hash.as_deref(), &staged).await.map(|_| name) });
    }
    verify_mod_dependencies(&current, &changed, &removed, game, &loader).await?;
    let names = in_chunks(jobs, p, done_label).await?.into_iter().collect::<CmdResult<Vec<_>>>()?;
    launcher_closed()?;
    if !same_mods(&mods, &current) {
        return Err("Mods changed after the upgrade started. Try again.".into());
    }
    let mut profiles = read_profiles()?;
    let mut matching = profiles["profiles"].as_object_mut().into_iter().flat_map(|m| m.values_mut())
        .filter(|profile| profile_dir(&mc_dir(), profile) == game_identity);
    let profile = matching.next().ok_or("The launcher profile disappeared")?;
    if matching.next().is_some() { return Err("Multiple launcher profiles now use this folder".into()); }
    if profile["lastVersionId"].as_str().map(parse_version_id) != Some((loader, current_game)) {
        return Err("The launcher profile changed during the upgrade. Scan again.".into());
    }
    profile["lastVersionId"] = json!(version_id);

    p.say("Swapping in the new mods");
    let replaced = dir.join(format!(".mim-replaced-mods-{}", uuid::Uuid::new_v4()));
    let moves = swap_mods_and_remove(&mods, &replaced, &swaps, &removed)?;
    if let Err(e) = write_profiles(&profiles) {
        if undo_moves(&moves) {
            let _ = fs::remove_dir(&replaced);
            return Err(e);
        }
        return Err(format!("{e}. Some mods could not be restored automatically. See {}", replaced.display()));
    }
    report.added.extend(names);
    if replaced.exists() && trash::delete(&replaced).is_err() {
        report.skipped.push(format!("Previous jars kept in {}", replaced.display()));
    }
    Ok(report)
}

/// Switches an installation to another build of the loader it already runs,
/// on the same game version. Mods stay as they are.
#[tauri::command]
async fn set_loader_version(app: tauri::AppHandle, installation: String, version: String) -> CmdResult<String> {
    let _profiles = PROFILE_WRITES.lock().await;
    set_loader_in(&installation, version, &Progress::new(Some(app))).await
}

async fn set_loader_in(installation: &str, version: String, p: &Progress) -> CmdResult<String> {
    launcher_closed()?;
    let (dir, game, loader) = inst_target(installation)?;
    if loader == "vanilla" {
        return Err("Vanilla has no mod loader to change".into());
    }
    let version_id = install_loader(&loader, &game, Some(version), p).await?;
    launcher_closed()?;
    let here = canon(&dir);
    let mut profiles = read_profiles()?;
    for profile in profiles["profiles"].as_object_mut().into_iter().flat_map(|m| m.values_mut())
        .filter(|profile| profile_dir(&mc_dir(), profile) == here)
    {
        if profile["lastVersionId"].as_str().map(parse_version_id) != Some((loader.clone(), game.clone())) {
            return Err("The launcher profile changed while the loader installed. Try again.".into());
        }
        profile["lastVersionId"] = json!(version_id);
    }
    write_profiles(&profiles)?;
    Ok(version_id)
}

/// Moves every old jar into `replaced`, then every staged jar into `mods`.
/// All or nothing; returns the moves so a later failure can undo them.
#[cfg(test)]
fn swap_mods(mods: &Path, replaced: &Path, swaps: &[(PathBuf, PathBuf, String)]) -> CmdResult<Vec<(PathBuf, PathBuf)>> {
    swap_mods_and_remove(mods, replaced, swaps, &[])
}

fn same_mod_path(a: &Path, b: &Path) -> bool {
    a == b || (cfg!(any(windows, target_os = "macos"))
        && a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
        && a.parent().is_some_and(|parent| {
            // On case-sensitive volumes both spellings can exist as separate entries.
            fs::read_dir(parent).is_ok_and(|entries| !entries.flatten().any(|entry| Some(entry.file_name().as_os_str()) == b.file_name()))
        }))
}

fn swap_mods_and_remove(
    mods: &Path, replaced: &Path, swaps: &[(PathBuf, PathBuf, String)], removed: &[PathBuf],
) -> CmdResult<Vec<(PathBuf, PathBuf)>> {
    if swaps.is_empty() && removed.is_empty() { return Ok(vec![]); }
    let olds: Vec<&PathBuf> = swaps.iter().map(|(old, ..)| old).chain(removed).collect();
    let mut names = std::collections::HashSet::new();
    for (_, _, new) in swaps {
        if !names.insert(new.to_lowercase()) { return Err(format!("Two updates use the same filename: {new}")); }
    }
    if let Some((.., n)) =
        swaps.iter().find(|(.., n)| {
            let dest = mods.join(n);
            dest.symlink_metadata().is_ok() && !olds.iter().any(|old| same_mod_path(old, &dest))
        })
    {
        return Err(format!("another mod is already named {n}"));
    }
    fs::create_dir_all(replaced).map_err(err)?;
    let steps = olds.into_iter()
        .map(|old| (old.clone(), replaced.join(file_name(old))))
        .chain(swaps.iter().map(|(_, staged, n)| (staged.clone(), mods.join(n))));
    let mut moves = vec![];
    for (from, to) in steps {
        if let Err(e) = fs::rename(&from, &to) {
            if undo_moves(&moves) {
                let _ = fs::remove_dir(replaced);
            }
            return Err(err(e));
        }
        moves.push((from, to));
    }
    Ok(moves)
}

// ---------------------------------------------------------------------------
// Screenshots
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct Screenshot {
    path: String,
    name: String,
    location: String,
    modified: Option<String>,
    size_bytes: u64,
    width: u32,
    height: u32,
}

#[tauri::command(async)]
fn list_screenshots() -> Vec<Screenshot> {
    let mut out = vec![];
    for (loc, d) in instance_dirs(&mc_dir(), "screenshots") {
        for e in fs::read_dir(&d).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if !name.to_lowercase().ends_with(".png") {
                continue;
            }
            let meta = e.metadata().ok();
            // header-only read, so listing stays cheap
            let (width, height) = image::image_dimensions(e.path()).unwrap_or((16, 9));
            out.push(Screenshot {
                width,
                height,
                path: e.path().to_string_lossy().into(),
                location: loc.clone(),
                size_bytes: meta.as_ref().map(|m| m.len()).unwrap_or(0),
                modified: meta.and_then(|m| m.modified().ok()).map(|t| {
                    chrono::DateTime::<chrono::Utc>::from(t)
                        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
                }),
                name,
            });
        }
    }
    out.sort_by(|a, b| b.modified.cmp(&a.modified));
    out
}

// ---------------------------------------------------------------------------
// Shader packs — read-only, with screenshots from each pack's Modrinth gallery
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct ShaderPack {
    file: String,
    path: String,
    is_dir: bool,
    size_bytes: u64,
    modified: u64,
}

#[derive(Serialize)]
struct ShaderList {
    dir: String,
    /// the folder is a link to a shared one
    linked: bool,
    /// the pack Iris or OptiFine has on
    active: Option<String>,
    /// the settings files that choice lives in; none until a shader mod has run
    configs: Vec<String>,
    packs: Vec<ShaderPack>,
}

#[derive(Serialize)]
struct ShaderImage {
    url: String,
    raw_url: String,
    title: Option<String>,
}

#[derive(Serialize)]
struct ShaderInfo {
    title: String,
    description: String,
    icon: Option<String>,
    page: String,
    downloads: u64,
    images: Vec<ShaderImage>,
}

fn shader_packs(dir: &Path) -> Vec<ShaderPack> {
    let mut out = vec![];
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let (p, file) = (e.path(), e.file_name().to_string_lossy().to_string());
        if file.starts_with('.') || !(p.is_dir() || file.to_lowercase().ends_with(".zip")) {
            continue;
        }
        out.push(ShaderPack {
            is_dir: p.is_dir(),
            size_bytes: entry_size(&p),
            modified: modified_secs(&p),
            path: p.to_string_lossy().into(),
            file,
        });
    }
    out.sort_by_key(|p| p.file.to_lowercase());
    out
}

const IRIS_CONFIG: &str = "config/iris.properties";
const OPTIFINE_CONFIG: &str = "optionsshaders.txt";

/// A value as java.util.Properties writes it, which both Iris and OptiFine read.
fn prop_escape(v: &str) -> String {
    let mut out = String::new();
    for (i, c) in v.chars().enumerate() {
        match c {
            ' ' if i == 0 => out.push_str("\\ "),
            '\\' | '=' | ':' | '#' | '!' => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_ascii() => out.push(c),
            c => {
                let mut units = [0; 2];
                for u in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{u:04X}"));
                }
            }
        }
    }
    out
}

fn prop_unescape(v: &str) -> String {
    let units: Vec<char> = v.chars().collect();
    let mut utf16: Vec<u16> = vec![];
    let mut i = 0;
    while i < units.len() {
        if units[i] != '\\' || i + 1 == units.len() {
            let mut b = [0; 2];
            utf16.extend_from_slice(units[i].encode_utf16(&mut b));
            i += 1;
            continue;
        }
        i += 1;
        if units[i] == 'u' && i + 4 < units.len() {
            let hex: String = units[i + 1..i + 5].iter().collect();
            if let Ok(u) = u16::from_str_radix(&hex, 16) {
                utf16.push(u);
                i += 5;
                continue;
            }
        }
        let c = match units[i] {
            't' => '\t',
            'n' => '\n',
            'r' => '\r',
            'f' => '\u{c}',
            c => c,
        };
        let mut b = [0; 2];
        utf16.extend_from_slice(c.encode_utf16(&mut b));
        i += 1;
    }
    String::from_utf16_lossy(&utf16)
}

fn prop_split(line: &str) -> Option<(&str, &str)> {
    let t = line.trim_start();
    if t.is_empty() || t.starts_with(['#', '!']) {
        return None;
    }
    let at = t.find(['=', ':'])?;
    Some((t[..at].trim_end(), t[at + 1..].trim_start()))
}

fn prop_get(text: &str, key: &str) -> Option<String> {
    text.lines().filter_map(prop_split).find(|(k, _)| *k == key).map(|(_, v)| prop_unescape(v))
}

/// Changes one key and leaves every other line, comments included, alone.
fn prop_set(text: &str, key: &str, value: &str) -> String {
    let line = format!("{key}={}", prop_escape(value));
    let mut found = false;
    let mut out: Vec<String> = text
        .lines()
        .map(|l| {
            if !found && prop_split(l).is_some_and(|(k, _)| k == key) {
                found = true;
                line.clone()
            } else {
                l.to_string()
            }
        })
        .collect();
    if !found {
        out.push(line);
    }
    out.join("\n") + "\n"
}

fn active_shader(game: &Path) -> Option<String> {
    if let Ok(t) = fs::read_to_string(game.join(IRIS_CONFIG)) {
        return (prop_get(&t, "enableShaders").as_deref() != Some("false"))
            .then(|| prop_get(&t, "shaderPack"))
            .flatten()
            .filter(|p| !p.is_empty());
    }
    let t = fs::read_to_string(game.join(OPTIFINE_CONFIG)).ok()?;
    prop_get(&t, "shaderPack").filter(|p| !p.is_empty() && p != "OFF" && p != "(internal)")
}

fn set_shader_in(game: &Path, file: Option<&str>) -> CmdResult<()> {
    if file.is_some_and(|f| f.is_empty() || f.contains(['/', '\\', '\n', '\r'])) {
        return Err("That isn't a shader pack name".into());
    }
    let mut backups = vec![];
    let mut writes = vec![];
    for rel in [IRIS_CONFIG, OPTIFINE_CONFIG] {
        let p = game.join(rel);
        let Ok(text) = fs::read_to_string(&p) else { continue };
        let target = if is_link(&p) { fs::canonicalize(&p).map_err(err)? } else { p };
        let next = if rel == IRIS_CONFIG {
            let t = prop_set(&text, "enableShaders", if file.is_some() { "true" } else { "false" });
            file.map_or(t.clone(), |f| prop_set(&t, "shaderPack", f))
        } else {
            prop_set(&text, "shaderPack", file.unwrap_or("OFF"))
        };
        let name = target.file_name().unwrap_or_default().to_string_lossy();
        let bak = target.with_file_name(format!("{name}.bak"));
        backups.push((target.clone(), bak, text));
        writes.push((target, next));
    }
    if writes.is_empty() {
        return Err("Launch this instance once with Iris or OptiFine, then pick a shader here".into());
    }
    for (_, bak, text) in &backups {
        write_atomic(bak, text.as_bytes()).map_err(err)?;
    }
    for (i, (target, next)) in writes.iter().enumerate() {
        if let Err(e) = write_atomic(target, next.as_bytes()) {
            for (prev, _, orig) in backups[..i].iter().rev() {
                let _ = write_atomic(prev, orig.as_bytes());
            }
            return Err(err(e));
        }
    }
    Ok(())
}

#[tauri::command(async)]
fn list_shaders(installation: Option<String>) -> CmdResult<ShaderList> {
    let game = scope_dir(installation.as_deref())?;
    let dir = game.join("shaderpacks");
    Ok(ShaderList {
        linked: is_link(&dir),
        active: active_shader(&game),
        configs: [IRIS_CONFIG, OPTIFINE_CONFIG]
            .iter()
            .map(|r| game.join(r))
            .filter(|p| p.exists())
            .map(|p| p.to_string_lossy().into())
            .collect(),
        packs: shader_packs(&dir),
        dir: dir.to_string_lossy().into(),
    })
}

#[tauri::command(async)]
fn set_shader(installation: Option<String>, file: Option<String>) -> CmdResult<()> {
    let _standards = try_standards_write()?;
    let _config = CONFIG_WRITES.lock().map_err(err)?;
    let _options = OPTIONS_WRITE.lock().map_err(err)?;
    set_shader_in(&scope_dir(installation.as_deref())?, file.as_deref())
}

#[tauri::command(async)]
fn add_shaders(installation: Option<String>, files: Vec<String>) -> CmdResult<usize> {
    let _standards = try_standards_write()?;
    copy_in(&scope_dir(installation.as_deref())?.join("shaderpacks"), &files, ".zip")
}

/// `ComplementaryReimagined_r5.5.1.zip` → `Complementary Reimagined`
fn shader_query(file: &str) -> String {
    let stem = file.strip_suffix(".zip").unwrap_or(file);
    let mut spaced = String::new();
    let mut lower = false;
    for c in stem.chars() {
        if lower && c.is_uppercase() {
            spaced.push(' ');
        }
        lower = c.is_lowercase();
        spaced.push(if c.is_alphanumeric() { c } else { ' ' });
    }
    let words: Vec<&str> = spaced.split_whitespace().take_while(|w| !w.chars().any(|c| c.is_ascii_digit())).collect();
    words.join(" ")
}

/// The search hit this file is named after, if any. Hashes come first; this
/// catches packs downloaded from a creator's own site.
// ponytail: filename-prefix heuristic, a fork named after its parent shows the parent's gallery
fn shader_hit<'a>(file: &str, hits: &'a [Value]) -> Option<&'a Value> {
    let norm = |s: &str| s.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_lowercase();
    let name = norm(file.strip_suffix(".zip").unwrap_or(file));
    let score = |h: &Value| {
        ["title", "slug"]
            .iter()
            .flat_map(|k| {
                let full = norm(h[k].as_str().unwrap_or(""));
                let short = full.trim_end_matches("shaders").trim_end_matches("shader").to_string();
                [full, short]
            })
            .filter(|c| c.len() >= 3 && name.starts_with(c.as_str()))
            .map(|c| c.len())
            .max()
    };
    hits.iter().filter_map(|h| Some((score(h)?, h))).max_by_key(|(s, _)| *s).map(|(_, h)| h)
}

fn shader_info(project: &Value) -> ShaderInfo {
    let mut gallery: Vec<&Value> = project["gallery"].as_array().into_iter().flatten().collect();
    gallery.sort_by_key(|g| (!g["featured"].as_bool().unwrap_or(false), g["ordering"].as_i64().unwrap_or(0)));
    let images = gallery
        .into_iter()
        .filter_map(|g| {
            let url = g["url"].as_str().filter(|u| allowed_host(u))?;
            let raw = g["raw_url"].as_str().filter(|u| allowed_host(u)).unwrap_or(url);
            Some(ShaderImage { url: url.into(), raw_url: raw.into(), title: g["title"].as_str().map(String::from) })
        })
        .collect();
    ShaderInfo {
        title: project["title"].as_str().unwrap_or("").into(),
        description: project["description"].as_str().unwrap_or("").into(),
        icon: project["icon_url"].as_str().filter(|u| allowed_host(u)).map(String::from),
        page: format!("https://modrinth.com/shader/{}", project["slug"].as_str().unwrap_or("")),
        downloads: project["downloads"].as_u64().unwrap_or(0),
        images,
    }
}

/// Modrinth details for every shader pack, keyed by file name. Packs it doesn't know are left out.
#[tauri::command]
async fn shader_gallery() -> CmdResult<std::collections::HashMap<String, ShaderInfo>> {
    use std::collections::HashMap;
    let (packs, hashes) = tauri::async_runtime::spawn_blocking(|| {
        let mut seen = std::collections::HashSet::new();
        let packs: Vec<ShaderPack> = instance_dirs(&mc_dir(), "shaderpacks")
            .iter()
            .flat_map(|(_, d)| shader_packs(d))
            .filter(|p| seen.insert(p.file.clone()))
            .collect();
        let hashes = par_map(&packs, |p| {
            use sha2::Digest;
            if p.is_dir { return None; }
            let mut file = fs::File::open(&p.path).ok()?;
            let mut hash = sha2::Sha512::new();
            std::io::copy(&mut file, &mut hash).ok()?;
            Some((p.file.clone(), format!("{:x}", hash.finalize())))
        }).into_iter().flatten().collect::<HashMap<_, _>>();
        (packs, hashes)
    })
    .await
    .map_err(err)?;

    let known: Vec<&String> = hashes.values().collect();
    let found = if known.is_empty() {
        Value::Null
    } else {
        send_json(http().post(format!("{MR}/v2/version_files")).json(&json!({"hashes": known, "algorithm": "sha512"}))).await?
    };

    let mut project_of: HashMap<String, String> = HashMap::new(); // file → project
    for p in &packs {
        if let Some(id) = hashes.get(&p.file).and_then(|h| found[h]["project_id"].as_str()) {
            project_of.insert(p.file.clone(), id.into());
            continue;
        }
        let query = shader_query(&p.file);
        if query.is_empty() {
            continue;
        }
        let hits = send_json(http().get(format!("{MR}/v2/search")).query(&[
            ("query", query.as_str()),
            ("limit", "5"),
            ("facets", r#"[["project_type:shader"]]"#),
        ]))
        .await
        .unwrap_or(Value::Null);
        let hit = hits["hits"].as_array().and_then(|h| shader_hit(&p.file, h));
        if let Some(id) = hit.and_then(|h| h["project_id"].as_str()) {
            project_of.insert(p.file.clone(), id.into());
        }
    }
    if project_of.is_empty() {
        return Ok(HashMap::new());
    }

    let mut ids: Vec<&String> = project_of.values().collect();
    ids.sort();
    ids.dedup();
    let projects = send_json(http().get(format!("{MR}/v2/projects")).query(&[("ids", json!(ids).to_string())])).await?;
    let projects: HashMap<&str, &Value> =
        projects.as_array().into_iter().flatten().filter_map(|p| Some((p["id"].as_str()?, p))).collect();
    Ok(project_of
        .iter()
        .filter_map(|(file, id)| Some((file.clone(), shader_info(projects.get(id.as_str())?))))
        .collect())
}

#[cfg(test)]
mod shader_tests {
    use super::*;

    #[test]
    fn shader_names_find_their_project() {
        assert_eq!(shader_query("ComplementaryReimagined_r5.5.1.zip"), "Complementary Reimagined");
        assert_eq!(shader_query("BSL_v8.4.zip"), "BSL");
        let hits = [
            json!({"title": "Rethinking Voxels", "slug": "rethinking-voxels"}),
            json!({"title": "Complementary Shaders - Reimagined", "slug": "complementary-reimagined"}),
            json!({"title": "BSL Shaders", "slug": "bsl-shaders"}),
        ];
        let slug = |f: &str| shader_hit(f, &hits).map(|h| h["slug"].as_str().unwrap().to_string());
        assert_eq!(slug("ComplementaryReimagined_r5.5.1.zip").as_deref(), Some("complementary-reimagined"));
        assert_eq!(slug("BSL_v8.4.zip").as_deref(), Some("bsl-shaders"));
        assert_eq!(slug("Sildurs Vibrant.zip"), None);
    }

    #[test]
    fn shader_choice_round_trips_and_keeps_other_settings() {
        let game = std::env::temp_dir().join(format!("mim-shader-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(game.join("config")).unwrap();
        assert!(set_shader_in(&game, Some("A.zip")).is_err()); // no shader mod has run yet
        fs::write(game.join(IRIS_CONFIG), "#comment\nenableShaders=false\nmaxShadowRenderDistance=32\n").unwrap();
        fs::write(game.join(OPTIFINE_CONFIG), "shaderPack=OFF\nantialiasingLevel=2\n").unwrap();
        assert_eq!(active_shader(&game), None);

        let name = "Déjà Vu: v1=2 #!.zip";
        set_shader_in(&game, Some(name)).unwrap();
        assert_eq!(active_shader(&game).as_deref(), Some(name));
        let iris = fs::read_to_string(game.join(IRIS_CONFIG)).unwrap();
        assert!(iris.contains("#comment") && iris.contains("maxShadowRenderDistance=32") && iris.contains("enableShaders=true"));
        assert!(iris.is_ascii()); // Properties files are Latin-1 with \\u escapes
        let optifine = fs::read_to_string(game.join(OPTIFINE_CONFIG)).unwrap();
        assert!(optifine.contains("antialiasingLevel=2"));
        assert_eq!(prop_get(&optifine, "shaderPack").as_deref(), Some(name));
        assert!(game.join("config/iris.properties.bak").exists());

        set_shader_in(&game, None).unwrap();
        assert_eq!(active_shader(&game), None);
        assert_eq!(prop_get(&fs::read_to_string(game.join(OPTIFINE_CONFIG)).unwrap(), "shaderPack").as_deref(), Some("OFF"));
        assert!(set_shader_in(&game, Some("../evil.zip")).is_err());
        fs::remove_dir_all(&game).unwrap();
    }

    #[test]
    fn shader_gallery_puts_featured_first_and_drops_foreign_hosts() {
        let info = shader_info(&json!({"slug": "x", "gallery": [
            {"url": "https://cdn.modrinth.com/a.png", "ordering": 0},
            {"url": "https://evil.example/b.png", "featured": true, "ordering": 0},
            {"url": "https://cdn.modrinth.com/c.png", "featured": true, "ordering": 5},
        ]}));
        let urls: Vec<&str> = info.images.iter().map(|i| i.url.as_str()).collect();
        assert_eq!(urls, ["https://cdn.modrinth.com/c.png", "https://cdn.modrinth.com/a.png"]);
    }
}

// ---------------------------------------------------------------------------
// Launcher profiles — every edit backs up launcher_profiles.json first, and
// archives keep everything they move so a restore puts it all back.
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct Profile {
    id: String,
    name: String,
    kind: String,
    version_id: Option<String>,
    last_used: Option<String>,
    /// gameDir resolved the launcher's way: unset means the Minecraft folder
    game_dir: String,
    shares_root: bool,
    /// not under installations/ (and not the Minecraft folder itself)
    outside: bool,
    missing: bool,
    /// a launcher preset name ("Grass") or a data: URL
    icon: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct ArchivedProfile {
    id: String,
    profile: Value,
    game_dir: String,
    /// the game folder went into the archive; false when it was shared
    moved_dir: bool,
    /// version folders moved into the archive (ones nothing else used)
    versions: Vec<String>,
    archived: String,
}

#[derive(Serialize)]
struct ProfilesOverview {
    profiles: Vec<Profile>,
    archived: Vec<ArchivedProfile>,
    /// launcher preset name -> its block texture from an installed version
    preset_icons: std::collections::HashMap<String, String>,
    launcher_running: bool,
    backups: String,
}

fn canon(p: &Path) -> PathBuf {
    fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

const CLASSIC_PROFILES: &str = "launcher_profiles.json";
const STORE_PROFILES: &str = "launcher_profiles_microsoft_store.json";

fn profile_store(mc: &Path, windows: bool, classic_installed: bool) -> PathBuf {
    let classic = mc.join(CLASSIC_PROFILES);
    let store = mc.join(STORE_PROFILES);
    let has_classic = classic.is_file();
    let use_store = if store.is_file() { !classic_installed || !has_classic } else { !classic_installed && !has_classic };
    if windows && use_store {
        store
    } else {
        classic
    }
}

fn launcher_profiles_path(mc: &Path) -> PathBuf {
    profile_store(mc, cfg!(windows), cfg!(windows) && classic_launcher().is_file())
}

fn read_profiles_in(mc: &Path) -> CmdResult<Value> {
    read_profiles_file(&launcher_profiles_path(mc))
}

fn read_profiles_file(path: &Path) -> CmdResult<Value> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(err),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({ "profiles": {}, "version": 3 })),
        Err(e) => Err(err(e)),
    }
}

/// Backs up the current file, then writes `v`.
fn write_profiles_in(mc: &Path, v: &Value) -> CmdResult<()> {
    write_profiles_file(mc, &launcher_profiles_path(mc), v)
}

fn write_profiles_file(mc: &Path, path: &Path, v: &Value) -> CmdResult<()> {
    launcher_closed()?;
    let bytes = serde_json::to_vec_pretty(v).map_err(err)?;
    match fs::read(path) {
        Ok(old) => {
            if old == bytes {
                return Ok(());
            }
            let dir = mc.join(".mim/profile-backups");
            fs::create_dir_all(&dir).map_err(err)?;
            let stamp = chrono::Local::now().format("%Y-%m-%d_%H.%M.%S");
            let name = path.file_stem().unwrap_or_default().to_string_lossy();
            write_atomic(&free_path(&dir, &format!("{name}-{stamp}.json")), &old).map_err(err)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(err(e)),
    }
    write_atomic(path, &bytes).map_err(err)
}

fn profile_dir(mc: &Path, p: &Value) -> PathBuf {
    match p["gameDir"].as_str().filter(|d| !d.trim().is_empty()) {
        Some(d) => canon(&mc.join(d)), // an absolute gameDir replaces mc
        None => canon(mc),
    }
}

fn find_install_profile<'a>(profiles: &'a serde_json::Map<String, Value>, mc: &Path, folder: &Path) -> Option<&'a Value> {
    let folder = canon(folder);
    profiles.values().filter(|p| profile_dir(mc, p) == folder)
        .max_by_key(|p| p["lastUsed"].as_str())
}

fn version_parent(mc: &Path, vid: &str) -> Option<String> {
    if !valid_name(vid) { return None; }
    let text = fs::read_to_string(mc.join("versions").join(vid).join(format!("{vid}.json"))).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    v["inheritsFrom"].as_str().map(String::from)
}

fn archive_dir(mc: &Path, id: &str) -> CmdResult<PathBuf> {
    if !valid_name(id) || id.contains('\\') {
        return Err("invalid profile id".into());
    }
    Ok(mc.join(".mim/archive").join(id))
}

fn list_profiles_in(mc: &Path) -> CmdResult<ProfilesOverview> {
    let root = canon(mc);
    let insts = canon(&mc.join("installations"));
    let file = read_profiles_in(mc)?;
    let empty = serde_json::Map::new();
    let mut profiles: Vec<Profile> = file["profiles"]
        .as_object()
        .unwrap_or(&empty)
        .iter()
        .map(|(id, p)| {
            let dir = profile_dir(mc, p);
            let s = |k: &str| p[k].as_str().map(String::from);
            Profile {
                id: id.clone(),
                name: s("name").filter(|n| !n.is_empty()).unwrap_or_else(|| id.clone()),
                kind: s("type").unwrap_or_else(|| "custom".into()),
                version_id: s("lastVersionId"),
                last_used: s("lastUsed"),
                icon: s("icon"),
                shares_root: dir == root,
                outside: dir != root && !dir.starts_with(&insts),
                missing: !dir.is_dir(),
                game_dir: dir.to_string_lossy().into(),
            }
        })
        .collect();
    profiles.sort_by(|a, b| b.last_used.cmp(&a.last_used));

    let mut archived: Vec<ArchivedProfile> = fs::read_dir(mc.join(".mim/archive"))
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| fs::read_to_string(e.path().join("archive.json")).ok())
                .filter_map(|t| serde_json::from_str(&t).ok())
                .collect()
        })
        .unwrap_or_default();
    archived.sort_by(|a, b| b.archived.cmp(&a.archived));
    let presets: Vec<String> = profiles
        .iter()
        .filter_map(|p| p.icon.clone())
        .chain(archived.iter().filter_map(|a| a.profile["icon"].as_str().map(String::from)))
        .collect();

    Ok(ProfilesOverview {
        preset_icons: preset_icons_in(mc, &presets),
        profiles,
        archived,
        launcher_running: false,
        backups: mc.join(".mim/profile-backups").to_string_lossy().into(),
    })
}

fn relink_profile_in(mc: &Path, id: &str, dir: &Path) -> CmdResult<()> {
    if !dir.is_dir() {
        return Err("pick an existing folder".into());
    }
    let mut file = read_profiles_in(mc)?;
    let p = file["profiles"].get_mut(id).filter(|p| p.is_object()).ok_or("no such profile")?;
    p["gameDir"] = json!(canon(dir).to_string_lossy());
    write_profiles_in(mc, &file)
}

/// Moves a profile's own folder into installations/<name> and points it there.
fn move_profile_in(mc: &Path, id: &str) -> CmdResult<String> {
    let mut file = read_profiles_in(mc)?;
    let p = file["profiles"].get(id).filter(|p| p.is_object()).ok_or("no such profile")?;
    let dir = profile_dir(mc, p);
    let insts = mc.join("installations");
    if canon(mc).starts_with(&dir) {
        return Err("it uses the Minecraft folder itself — archive it instead".into());
    }
    if !dir.is_dir() {
        return Err("its folder is missing — re-link it first".into());
    }
    if dir.starts_with(canon(&insts)) {
        return Err("already in installations/".into());
    }
    if file["profiles"].as_object().into_iter().flatten().any(|(key, profile)| key != id && {
        let other = profile_dir(mc, profile);
        other.starts_with(&dir) || (other != canon(mc) && dir.starts_with(other))
    }) {
        return Err("Another launcher profile uses this folder. Change that profile's folder before moving it.".into());
    }
    let name = p["name"].as_str().unwrap_or("").replace(['/', '\\'], "-");
    let name = name.trim().trim_start_matches('.');
    let name = if cfg!(windows) { name.trim_end_matches(['.', ' ']) } else { name };
    let name = if new_inst_name(name).is_ok() { name } else { new_inst_name(id)? };
    let dest = (0..)
        .map(|n| insts.join(if n == 0 { name.to_string() } else { format!("{name} {n}") }))
        .find(|d| d.symlink_metadata().is_err())
        .unwrap();
    fs::create_dir_all(&insts).map_err(err)?;
    // ponytail: rename only, so a folder on another drive errors instead of copying
    fs::rename(&dir, &dest).map_err(|e| format!("couldn't move the folder: {e}"))?;
    file["profiles"][id]["gameDir"] = json!(dest.to_string_lossy());
    if let Err(e) = write_profiles_in(mc, &file) {
        let _ = fs::rename(&dest, &dir);
        return Err(e);
    }
    Ok(dest.to_string_lossy().into())
}

/// Takes a profile out of the launcher. Its own folder and any version folders
/// nothing else uses move into .mim/archive/<id>; a folder it shares (like the
/// Minecraft folder) stays put.
fn archive_profile_in(mc: &Path, id: &str) -> CmdResult<()> {
    let arch = archive_dir(mc, id)?;
    if arch.exists() {
        return Err("already archived".into());
    }
    let mut file = read_profiles_in(mc)?;
    let map = file["profiles"].as_object().ok_or("no profiles")?;
    let p = map.get(id).ok_or("no such profile")?.clone();
    let others: Vec<&Value> = map.iter().filter(|(k, _)| *k != id).map(|(_, v)| v).collect();
    let dir = profile_dir(mc, &p);
    let shared = canon(mc).starts_with(&dir) || others.iter().any(|o| profile_dir(mc, o).starts_with(&dir));

    // ponytail: "latest-release" profiles aren't resolved; vanilla versions re-download anyway
    let lone_version = p["lastVersionId"].as_str().filter(|v| valid_name(v)).map(String::from).filter(|vid| {
        !others.iter().any(|o| {
            let ov = o["lastVersionId"].as_str().unwrap_or("");
            ov == vid || version_parent(mc, ov).as_deref() == Some(vid)
        }) && mc.join("versions").join(vid).is_dir()
    });
    let moved_dir = !shared && dir.is_dir();
    let mut moves = vec![];
    let done = (|| {
        fs::create_dir_all(&arch).map_err(err)?;
        if moved_dir {
            fs::rename(&dir, arch.join("game")).map_err(|e| format!("couldn't move the folder: {e}"))?;
            moves.push((dir.clone(), arch.join("game")));
        }
        let mut versions = vec![];
        if let Some(vid) = lone_version {
            fs::create_dir_all(arch.join("versions")).map_err(err)?;
            let (src, to) = (mc.join("versions").join(&vid), arch.join("versions").join(&vid));
            if fs::rename(&src, &to).is_ok() {
                moves.push((src, to));
                versions.push(vid);
            }
        }
        let record = ArchivedProfile {
            id: id.into(),
            profile: p,
            game_dir: dir.to_string_lossy().into(),
            moved_dir,
            versions,
            archived: now_iso(),
        };
        fs::write(arch.join("archive.json"), serde_json::to_string_pretty(&record).map_err(err)?)
            .map_err(err)?;
        file["profiles"].as_object_mut().unwrap().remove(id);
        write_profiles_in(mc, &file)
    })();
    // arch didn't exist before this call, so once everything's back it's only ours
    if done.is_err() && undo_moves(&moves) {
        let _ = fs::remove_dir_all(&arch);
    }
    done
}

fn restore_profile_in(mc: &Path, id: &str) -> CmdResult<()> {
    let arch = archive_dir(mc, id)?;
    let text = fs::read_to_string(arch.join("archive.json")).map_err(|_| "not archived")?;
    let record: ArchivedProfile = serde_json::from_str(&text).map_err(err)?;
    let mut file = read_profiles_in(mc)?;
    if !file["profiles"].is_object() {
        file["profiles"] = json!({});
    }
    if file["profiles"].get(id).is_some() {
        return Err("a profile with this id is back in the launcher already".into());
    }
    let dir = PathBuf::from(&record.game_dir);
    let mut moves = vec![];
    let result = (|| -> CmdResult<()> {
        if record.moved_dir {
            if dir.symlink_metadata().is_ok() {
                return Err(format!("something is already at {}", dir.display()));
            }
            fs::create_dir_all(dir.parent().unwrap_or(mc)).map_err(err)?;
            let src = arch.join("game");
            fs::rename(&src, &dir).map_err(err)?;
            moves.push((src, dir.clone()));
        }
        for v in &record.versions {
            if !valid_name(v) { return Err("Invalid archived version".into()); }
            let dest = mc.join("versions").join(v);
            if dest.symlink_metadata().is_err() {
                fs::create_dir_all(mc.join("versions")).map_err(err)?;
                let src = arch.join("versions").join(v);
                fs::rename(&src, &dest).map_err(err)?;
                moves.push((src, dest));
            }
        }
        file["profiles"][id] = record.profile;
        write_profiles_in(mc, &file)
    })();
    if let Err(e) = result {
        return Err(if undo_moves(&moves) { e } else { format!("{e}. Some files couldn't be moved back into the archive.") });
    }
    // only empties go; anything left over (a version that came back meanwhile) stays
    let _ = fs::remove_file(arch.join("archive.json"));
    let _ = fs::remove_dir(arch.join("versions"));
    let _ = fs::remove_dir(&arch);
    Ok(())
}

/// The block texture for a launcher preset, with the color the game would tint
/// it. Presets with no single block face (Chest, skulls) have none.
fn preset_texture(preset: &str) -> Option<(String, Option<[u8; 3]>)> {
    const SAME: &[&str] = &[
        "Bedrock", "Bookshelf", "Carved_Pumpkin", "Clay", "Coal_Block", "Coal_Ore", "Cobblestone",
        "Diamond_Block", "Diamond_Ore", "Dirt", "Emerald_Block", "Emerald_Ore", "End_Stone", "Glass",
        "Glowstone", "Gold_Block", "Gold_Ore", "Gravel", "Iron_Block", "Iron_Ore", "Lapis_Ore",
        "Netherrack", "Obsidian", "Red_Sand", "Red_Sandstone", "Redstone_Block", "Redstone_Ore",
        "Sand", "Sandstone", "Snow", "Soul_Sand", "Stone",
    ];
    let wood = |w: &str| match w {
        "Acacia" | "Birch" | "Jungle" | "Oak" | "Spruce" => Some(w.to_lowercase()),
        "DarkOak" => Some("dark_oak".to_string()),
        _ => None,
    };
    if SAME.contains(&preset) {
        return Some((preset.to_lowercase(), None));
    }
    if let Some(w) = preset.strip_prefix("Log_") {
        return Some((format!("{}_log", wood(w)?), None));
    }
    if let Some(w) = preset.strip_prefix("Planks_") {
        return Some((format!("{}_planks", wood(w)?), None));
    }
    if let Some(c) = preset.strip_prefix("Glazed_Terracotta_") {
        if c.is_empty() || !c.chars().all(|ch| ch.is_ascii_alphabetic() || ch == '_') {
            return None;
        }
        return Some((format!("{}_glazed_terracotta", c.to_lowercase()), None));
    }
    let (tex, tint) = match preset {
        "Brick" => ("bricks", None),
        "Cake" => ("cake_side", None),
        "Crafting_Table" => ("crafting_table_front", None),
        "Dirt_Podzol" => ("podzol_side", None),
        "Dirt_Snow" => ("grass_block_snow", None),
        "Enchanting_Table" => ("enchanting_table_top", None),
        "Farmland" => ("farmland_moist", None),
        "Furnace" => ("furnace_front", None),
        "Furnace_On" => ("furnace_front_on", None),
        "Grass" => ("grass_block_side", None),
        "Hardened_Clay" => ("terracotta", None),
        "Ice_Packed" => ("packed_ice", None),
        "Leaves_Birch" => ("birch_leaves", Some([0x80, 0xA7, 0x55])),
        "Leaves_Jungle" => ("jungle_leaves", Some([0x30, 0xBB, 0x0B])),
        "Leaves_Oak" => ("oak_leaves", Some([0x48, 0xB5, 0x18])),
        "Leaves_Spruce" => ("spruce_leaves", Some([0x61, 0x99, 0x61])),
        "Lectern_Book" => ("lectern_front", None),
        "Mycelium" => ("mycelium_side", None),
        "Nether_Brick" => ("nether_bricks", None),
        "Quartz_Ore" => ("nether_quartz_ore", None),
        "Stone_Andesite" => ("andesite", None),
        "Stone_Diorite" => ("diorite", None),
        "Stone_Granite" => ("granite", None),
        "TNT" => ("tnt_side", None),
        "Water" => ("water_still", Some([0x3F, 0x76, 0xE4])),
        "Wool" => ("white_wool", None),
        _ => return None,
    };
    Some((tex.to_string(), tint))
}

/// One frame of a block texture; animated ones are vertical strips.
fn jar_texture(jar: &mut zip::ZipArchive<fs::File>, tex: &str, tint: Option<[u8; 3]>) -> Option<image::RgbaImage> {
    let mut bytes = vec![];
    {
        let f = jar.by_name(&format!("assets/minecraft/textures/block/{tex}.png")).ok()?;
        std::io::Read::read_to_end(&mut std::io::Read::take(f, 4 << 20), &mut bytes).ok()?;
    }
    let img = image::load_from_memory(&bytes).ok()?;
    let side = img.width().min(img.height());
    let mut img = img.crop_imm(0, 0, side, side).to_rgba8();
    if let Some(t) = tint {
        for px in img.pixels_mut() {
            for i in 0..3 {
                px[i] = (px[i] as u16 * t[i] as u16 / 255) as u8;
            }
        }
    }
    Some(img)
}

/// The newest installed version that holds vanilla block textures. Modded
/// version folders often have no jar, or one without them.
fn textures_jar(mc: &Path) -> Option<zip::ZipArchive<fs::File>> {
    let mut jars: Vec<(std::time::SystemTime, PathBuf)> = fs::read_dir(mc.join("versions"))
        .ok()?
        .flatten()
        .map(|e| e.path().join(format!("{}.jar", e.file_name().to_string_lossy())))
        .filter_map(|j| Some((fs::metadata(&j).ok()?.modified().ok()?, j)))
        .collect();
    jars.sort_by(|a, b| b.0.cmp(&a.0));
    jars.into_iter().find_map(|(_, j)| {
        let mut zip = zip::ZipArchive::new(fs::File::open(j).ok()?).ok()?;
        zip.by_name("assets/minecraft/textures/block/stone.png").is_ok().then_some(())?;
        Some(zip)
    })
}

/// Textures come from the user's own game files and are cached in .mim, so
/// the jar is only opened for a preset not seen before.
fn preset_icons_in(mc: &Path, presets: &[String]) -> std::collections::HashMap<String, String> {
    let cache = mc.join(".mim/preset-icons");
    let mut out = std::collections::HashMap::new();
    let mut jar = None;
    let mut opened = false;
    for preset in presets {
        if out.contains_key(preset) {
            continue;
        }
        let Some((tex, tint)) = preset_texture(preset) else { continue };
        let file = cache.join(format!("{tex}.png"));
        if let Ok(b) = fs::read(&file) {
            out.insert(preset.clone(), data_url_from_png(&b));
            continue;
        }
        if !opened {
            opened = true;
            jar = textures_jar(mc);
        }
        let Some(zip) = jar.as_mut() else { continue };
        let Some(mut img) = jar_texture(zip, &tex, tint) else { continue };
        if tex == "grass_block_side" {
            // the green edge is a grey overlay the game tints
            if let Some(top) = jar_texture(zip, "grass_block_side_overlay", Some([0x91, 0xBD, 0x59])) {
                image::imageops::overlay(&mut img, &top, 0, 0);
            }
        }
        let mut png = vec![];
        if img.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png).is_ok() {
            let _ = fs::create_dir_all(&cache);
            let _ = fs::write(&file, &png);
            out.insert(preset.clone(), data_url_from_png(&png));
        }
    }
    out
}

/// Sets or clears a profile's image. A profile living in installations/ keeps
/// that installation's card image in step.
fn set_profile_icon_in(mc: &Path, id: &str, image: Option<&Path>) -> CmdResult<()> {
    let png = image.map(icon_png).transpose()?;
    let mut file = read_profiles_in(mc)?;
    let p = file["profiles"].get_mut(id).filter(|p| p.is_object()).ok_or("no such profile")?;
    let dir = profile_dir(mc, p);
    match &png {
        Some(b) => p["icon"] = json!(data_url_from_png(b)),
        None => {
            p.as_object_mut().unwrap().remove("icon");
        }
    }
    write_profiles_in(mc, &file)?;
    if dir.parent() == Some(canon(&mc.join("installations")).as_path()) && dir.is_dir() {
        let icon = dir.join(".mim/icon.png");
        match &png {
            Some(b) => {
                fs::create_dir_all(dir.join(".mim")).map_err(err)?;
                fs::write(icon, b).map_err(err)?;
            }
            None => {
                let _ = fs::remove_file(icon);
            }
        }
    }
    Ok(())
}

/// Only an archived profile can be deleted. Its stored files go to the Trash;
/// a shared game folder was never moved into the archive, so it's untouched.
fn delete_archived_profile_in(mc: &Path, id: &str) -> CmdResult<()> {
    let arch = archive_dir(mc, id)?;
    if !arch.join("archive.json").is_file() {
        return Err("not archived".into());
    }
    trash::delete(&arch).map_err(err)
}

/// The launcher rewrites launcher_profiles.json when it quits, undoing edits.
fn launcher_running() -> bool {
    !cfg!(test) && std::env::var_os(MC_DIR_ENV).is_none() // a sample folder isn't the launcher's
        && if cfg!(windows) {
            command("tasklist").args(["/NH", "/FO", "CSV"]).output().is_ok_and(|o| {
                let out = String::from_utf8_lossy(&o.stdout).to_lowercase();
                out.contains("\"minecraftlauncher.exe\"") || out.contains("\"minecraft.exe\"")
            })
        } else {
            let pattern = if cfg!(target_os = "macos") { "Minecraft|Minecraft Launcher" } else { "minecraft-launc|minecraft-launcher" };
            command("pgrep")
                .args(["-x", pattern])
                .stdout(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        }
}

fn launcher_closed() -> CmdResult<()> {
    if launcher_running() {
        Err("Quit the Minecraft Launcher first — it would overwrite these edits".into())
    } else {
        Ok(())
    }
}

#[tauri::command(async)]
fn list_profiles() -> CmdResult<ProfilesOverview> {
    let mut o = list_profiles_in(&mc_dir())?;
    o.launcher_running = launcher_running();
    Ok(o)
}

#[tauri::command(async)]
fn relink_profile(id: String, dir: String) -> CmdResult<()> {
    let _guard = try_profile_write()?;
    launcher_closed()?;
    relink_profile_in(&mc_dir(), &id, Path::new(&dir))
}

#[tauri::command(async)]
fn move_profile(id: String) -> CmdResult<String> {
    let _guard = try_profile_write()?;
    let _standards = try_standards_write()?;
    launcher_closed()?;
    move_profile_in(&mc_dir(), &id)
}

#[tauri::command(async)]
fn archive_profile(id: String) -> CmdResult<()> {
    let _guard = try_profile_write()?;
    let _standards = try_standards_write()?;
    launcher_closed()?;
    archive_profile_in(&mc_dir(), &id)
}

#[tauri::command(async)]
fn restore_profile(id: String) -> CmdResult<()> {
    let _guard = try_profile_write()?;
    let _standards = try_standards_write()?;
    launcher_closed()?;
    restore_profile_in(&mc_dir(), &id)
}

#[tauri::command(async)]
fn set_profile_icon(id: String, image_path: Option<String>) -> CmdResult<()> {
    let _guard = try_profile_write()?;
    launcher_closed()?;
    set_profile_icon_in(&mc_dir(), &id, image_path.as_deref().map(Path::new))
}

// the archive isn't the launcher's file, so this works while it's open
#[tauri::command(async)]
fn delete_archived_profile(id: String) -> CmdResult<()> {
    let _guard = try_profile_write()?;
    delete_archived_profile_in(&mc_dir(), &id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switching_one_nested_link_preserves_its_siblings() {
        let root = temp_root("nested-switch");
        let old = root.join("old");
        let new = root.join("new");
        let inst = root.join("instance");
        for path in [&old, &new, &inst] {
            fs::create_dir_all(path).unwrap();
        }
        fs::write(old.join("chosen.txt"), "old").unwrap();
        fs::write(old.join("sibling.txt"), "keep").unwrap();
        fs::write(new.join("chosen.txt"), "new").unwrap();
        symlink(&old, inst.join("config")).unwrap();
        link_entries(&inst, &[(new.join("chosen.txt"), "config/chosen.txt".into())], true).unwrap();
        assert_eq!(fs::read(inst.join("config/chosen.txt")).unwrap(), b"new");
        assert_eq!(fs::read(inst.join("config/sibling.txt")).unwrap(), b"keep");
        assert_eq!(fs::read(old.join("chosen.txt")).unwrap(), b"old");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn detach_keeps_the_original_link_when_copy_fails() {
        let root = temp_root("failed-detach");
        let original = root.join("original");
        let link = root.join("link");
        fs::create_dir_all(&original).unwrap();
        fs::write(original.join("readable"), "keep").unwrap();
        symlink(original.join("missing-target"), original.join("missing")).unwrap();
        symlink(&original, &link).unwrap();
        assert!(detach(&[link.clone()], true).is_err());
        assert!(links_to(&link, &original));
        assert_eq!(fs::read(link.join("readable")).unwrap(), b"keep");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn windows_profile_stores_match_the_installed_launcher() {
        let root = temp_root("profile-store");
        let classic = root.join(CLASSIC_PROFILES);
        let store = root.join(STORE_PROFILES);
        assert_eq!(profile_store(&root, true, false), store);
        fs::write(&store, "{}").unwrap();
        assert_eq!(profile_store(&root, true, true), store);
        fs::write(&classic, "{}").unwrap();
        assert_eq!(profile_store(&root, true, true), classic);
        assert_eq!(profile_store(&root, true, false), store);
        fs::remove_file(&store).unwrap();
        assert_eq!(profile_store(&root, true, false), classic);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn world_backup_preserves_deep_files_and_an_older_copy_on_failure() {
        let root = temp_root("deep-world");
        let world = root.join("world");
        let deep = (0..30).fold(world.clone(), |p, _| p.join("depth"));
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("keep.dat"), "keep").unwrap();
        let backup = root.join("world.zip");
        zip_dir(&world, &backup).unwrap();
        let archive = zip::ZipArchive::new(fs::File::open(&backup).unwrap()).unwrap();
        assert!(archive.file_names().any(|name| name.unwrap().ends_with("/keep.dat")));
        drop(archive);
        let previous = fs::read(&backup).unwrap();
        symlink(&world, deep.join("cycle")).unwrap();
        assert!(zip_dir(&world, &backup).is_err());
        assert_eq!(fs::read(&backup).unwrap(), previous);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn standard_dest_strips_name_and_version() {
        assert_eq!(standard_dest("PvP/options.txt"), Some("options.txt"));
        assert_eq!(standard_dest("PvP/1.21.10/config"), Some("config"));
        assert_eq!(standard_dest("PvP/config/sodium.json"), Some("config/sodium.json"));
        assert_eq!(standard_dest("options.txt"), None); // loose, not in a standard
    }

    // throwaway temp folder, never the real minecraft dir
    #[test]
    fn any_text_file_reads_and_nbt_is_binary() {
        let root = std::env::temp_dir().join(format!("mim-text-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let (odd, dat) = (root.join("mod.config"), root.join("servers.dat"));
        fs::write(&odd, "a=1\n").unwrap();
        let s = Server { name: "Hi".into(), ip: "x".into(), icon: None, accept_textures: None, hidden: false, original_nbt: None };
        fs::write(&dat, servers_nbt(&[s])).unwrap();
        assert!(is_text_config(&odd) && !is_nbt(&odd));
        assert!(!is_text_config(&dat) && is_nbt(&dat));
        assert_eq!(nbt_root(&fs::read(&dat).unwrap()).unwrap()["servers"][0]["ip"], "x");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn nbt_view_keeps_types_and_names() {
        // {b: 1b, i: 1, d: -0.0d, n: "a\0😀", u: [I; 1, 2]}
        let mut b = vec![10, 0, 0];
        b.push(1);
        nbt_put_str(&mut b, "b");
        b.push(1);
        b.push(3);
        nbt_put_str(&mut b, "i");
        b.extend(1i32.to_be_bytes());
        b.push(6);
        nbt_put_str(&mut b, "d");
        b.extend((-0.0f64).to_be_bytes());
        b.push(8);
        nbt_put_str(&mut b, "n");
        nbt_put_str(&mut b, "a\0😀");
        b.push(11);
        nbt_put_str(&mut b, "u");
        b.extend(2i32.to_be_bytes());
        b.extend(1i32.to_be_bytes());
        b.extend(2i32.to_be_bytes());
        b.push(0);
        let v = nbt_view(&b).unwrap();
        assert_eq!(v, json!({"b": "1b", "i": 1, "d": "-0.0d", "n": "a\0😀", "u": "[I; 1, 2]"}));
        // modified UTF-8 on disk: no plain 4-byte emoji, no raw NUL
        assert!(!b.windows(4).any(|w| w == "😀".as_bytes()) && b.windows(2).any(|w| w == [0xC0, 0x80]));
    }

    #[test]
    fn nbt_view_separates_snbt_from_text() {
        let mut raw = vec![10, 0, 0, 1];
        nbt_put_str(&mut raw, "byte");
        raw.extend([1, 8]);
        nbt_put_str(&mut raw, "text");
        nbt_put_str(&mut raw, "1b");
        raw.push(0);
        let view = nbt_view(&raw).unwrap();
        assert_eq!(view["byte"], "1b");
        assert_eq!(view["text"], "\"1b\"");
    }

    #[test]
    fn scoped_resolve_and_donor_snapshots_keep_distinct_files() {
        let root = temp_root("resolve");
        TEST_MC_DIR.with(|d| *d.borrow_mut() = Some(root.clone()));
        let parent = root.join("standards/PvP");
        let version = parent.join("1.21.10");
        fs::create_dir_all(&version).unwrap();
        let global = parent.join("options.txt");
        let scoped = version.join("options.txt");
        fs::write(&global, "mode:global").unwrap();
        fs::write(&scoped, "mode:scoped").unwrap();
        let sources = diff_sources("options.txt".into(), Some("PvP/1.21.10/options.txt".into())).unwrap();
        assert_eq!(sources[0].kind, "entry");
        assert_eq!(Path::new(&sources[0].path), scoped);
        let whole = |path: &Path, other: &Path| MergeDraft {
            path: path.to_string_lossy().into(),
            other_path: other.to_string_lossy().into(),
            whole: true,
            text: String::new(),
            take: None,
            skip: None,
            lists: None,
            seen: [fs::read_to_string(path).unwrap(), fs::read_to_string(other).unwrap()],
        };
        let a = prepare_merge(whole(&global, &scoped)).unwrap();
        let b = prepare_merge(whole(&scoped, &global)).unwrap();
        write_atomic(&a.path, &a.merged).unwrap();
        write_atomic(&b.path, &b.merged).unwrap();
        assert_eq!(fs::read_to_string(&global).unwrap(), "mode:scoped");
        assert_eq!(fs::read_to_string(&scoped).unwrap(), "mode:global");
        assert!(write_config(scoped.to_string_lossy().into(), "bad".into(), Some("stale".into())).is_err());
        assert_eq!(fs::read_to_string(&scoped).unwrap(), "mode:global");
        TEST_MC_DIR.with(|d| *d.borrow_mut() = None);
        fs::remove_dir_all(root).unwrap();
    }

    // throwaway temp folder, never the real minecraft dir
    #[test]
    fn nbt_merge_keeps_zlib() {
        use std::io::Write;
        let s = Server { name: "A".into(), ip: "x".into(), icon: None, accept_textures: None, hidden: false, original_nbt: None };
        let z = |b: &[u8]| {
            let mut e = flate2::write::ZlibEncoder::new(vec![], flate2::Compression::default());
            e.write_all(b).unwrap();
            e.finish().unwrap()
        };
        let root = std::env::temp_dir().join(format!("mim-zlib-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let (a, b) = (root.join("a.dat"), root.join("b.dat"));
        fs::write(&a, z(&servers_nbt(&[s.clone()]))).unwrap();
        fs::write(&b, z(&servers_nbt(&[Server { ip: "y".into(), ..s }]))).unwrap();
        let (mine, theirs) = (fs::read(&a).unwrap(), fs::read(&b).unwrap());
        fs::write(&a, nbt_merge(&mine, &theirs, &[], &[], &[("servers".into(), vec![(0, 0), (1, 0)])]).unwrap()).unwrap();
        let (packed, raw) = nbt_bytes(&a).unwrap();
        assert_eq!(packed, Packed::Zlib);
        assert_eq!(nbt_root(&raw).unwrap()["servers"].as_array().unwrap().len(), 2);
        let _ = fs::remove_dir_all(&root);
    }

    // throwaway temp folder, never the real minecraft dir
    #[test]
    fn nbt_list_keeps_picked_items() {
        let srv = |ip: &str| Server { name: ip.into(), ip: ip.into(), icon: None, accept_textures: None, hidden: false, original_nbt: None };
        let root = std::env::temp_dir().join(format!("mim-join-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let (a, b) = (root.join("a.dat"), root.join("b.dat"));
        fs::write(&a, servers_nbt(&[srv("x"), srv("y")])).unwrap();
        fs::write(&b, servers_nbt(&[srv("y"), srv("z")])).unwrap();
        // keep x, drop y, add their z
        let lists = [("servers".to_string(), vec![(0, 0), (1, 1)])];
        let (mine, theirs) = (fs::read(&a).unwrap(), fs::read(&b).unwrap());
        fs::write(&a, nbt_merge(&mine, &theirs, &[], &[], &lists).unwrap()).unwrap();
        let ips: Vec<String> = read_servers(&a).into_iter().map(|s| s.ip).collect();
        assert_eq!(ips, ["x", "z"]);
        let _ = fs::remove_dir_all(&root);
    }

    // throwaway temp folder, never the real minecraft dir
    #[test]
    fn nbt_merge_takes_and_drops_tags_losslessly() {
        use std::io::Write;
        // {Data: {GameType: int, Seed: long, a.b: string}}, gzipped like level.dat
        let level = |game: i32, seed: i64, name: &str| {
            let mut b = vec![10, 0, 0, 10];
            nbt_put_str(&mut b, "Data");
            b.push(3);
            nbt_put_str(&mut b, "GameType");
            b.extend(game.to_be_bytes());
            b.push(4);
            nbt_put_str(&mut b, "Seed");
            b.extend(seed.to_be_bytes());
            b.push(8);
            nbt_put_str(&mut b, "a.b");
            nbt_put_str(&mut b, name);
            b.extend([0, 0]);
            let mut e = flate2::write::GzEncoder::new(vec![], flate2::Compression::default());
            e.write_all(&b).unwrap();
            e.finish().unwrap()
        };
        let root = std::env::temp_dir().join(format!("mim-nbt-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let (a, b) = (root.join("a.dat"), root.join("b.dat"));
        fs::write(&a, level(0, 1, "mine")).unwrap();
        fs::write(&b, level(1, 2, "theirs")).unwrap();
        let (mine, theirs) = (fs::read(&a).unwrap(), fs::read(&b).unwrap());
        let out = nbt_merge(&mine, &theirs, &["Data.GameType".into(), "Data.a\\.b".into()], &["Data.Seed".into()], &[]).unwrap();
        fs::write(&a, &out).unwrap();
        let (gz, raw) = nbt_bytes(&a).unwrap();
        let d = &nbt_root(&raw).unwrap()["Data"];
        assert_eq!(gz, Packed::Gzip);
        assert_eq!((d["GameType"].as_i64(), d["a.b"].as_str(), d.get("Seed")), (Some(1), Some("theirs"), None));
        // nothing picked: byte-for-byte the same NBT
        let before = nbt_bytes(&b).unwrap().1;
        fs::write(&b, nbt_merge(&theirs, &fs::read(&a).unwrap(), &[], &[], &[]).unwrap()).unwrap();
        assert_eq!(nbt_bytes(&b).unwrap().1, before);
        let _ = fs::remove_dir_all(&root);
    }

    // throwaway temp folder, never the real minecraft dir
    #[test]
    fn link_warns_then_detach_copies_back() {
        let root = std::env::temp_dir().join(format!("mim-std-{}", uuid::Uuid::new_v4()));
        let (std, inst) = (root.join("standards/PvP"), root.join("inst"));
        TEST_MC_DIR.with(|d| *d.borrow_mut() = Some(root.clone()));
        fs::create_dir_all(std.join("1.21.10")).unwrap();
        fs::create_dir_all(&inst).unwrap();
        fs::write(std.join("options.txt"), "fov:90").unwrap();
        fs::write(std.join("1.21.10/servers.dat"), "x").unwrap();
        fs::write(inst.join("options.txt"), "mine").unwrap();
        let pairs = vec![
            (std.join("options.txt"), "options.txt".to_string()),
            (std.join("1.21.10/servers.dat"), "servers.dat".to_string()),
        ];

        // something in the way: reported, nothing touched
        assert_eq!(link_entries(&inst, &pairs, false).unwrap(), ["options.txt"]);
        assert_eq!(fs::read_to_string(inst.join("options.txt")).unwrap(), "mine");
        assert!(!inst.join("servers.dat").exists());

        // clear the way (a symlink, so replace just removes it — no Trash in tests)
        fs::remove_file(inst.join("options.txt")).unwrap();
        symlink("missing-options.txt", inst.join("options.txt")).unwrap();
        link_entries(&inst, &pairs, true).unwrap();
        fs::write(std.join("options.txt"), "fov:70").unwrap(); // live edit
        assert_eq!(fs::read_to_string(inst.join("options.txt")).unwrap(), "fov:70");
        assert!(points_into(&inst.join("servers.dat"), &std));
        assert!(link_entries(&inst, &pairs, false).unwrap().is_empty()); // idempotent

        // a relative link (how Essential writes them) still counts as linked
        fs::remove_file(inst.join("servers.dat")).unwrap();
        symlink("../standards/PvP/1.21.10/servers.dat", inst.join("servers.dat"))
            .unwrap();
        assert!(link_entries(&inst, &pairs, false).unwrap().is_empty());

        // per-item state: linked, someone else's link, the install's own, nothing yet
        let st = |src: &Path, n: &str| link_state(&inst, src, n).0.state;
        assert_eq!(st(&std.join("1.21.10/servers.dat"), "servers.dat"), "linked");
        fs::write(std.join("other.txt"), "").unwrap();
        assert_eq!(st(&std.join("other.txt"), "options.txt"), "other");
        assert_eq!(st(&std.join("other.txt"), "other.txt"), "free");
        fs::write(inst.join("own.txt"), "").unwrap();
        assert_eq!(st(&std.join("other.txt"), "own.txt"), "own");
        let cfg = root.join("standards/PvP/config");
        fs::create_dir_all(&cfg).unwrap();
        fs::write(cfg.join("a.json"), "").unwrap();
        symlink(&cfg, inst.join("config")).unwrap(); // the old whole-folder link
        let (s, link) = link_state(&inst, &cfg.join("a.json"), "config/a.json");
        assert_eq!((s.state, link), ("linked", inst.join("config")));
        remove_link(&inst.join("config")).unwrap();

        // keep: real copy; remove: gone. Originals untouched either way.
        detach(&[inst.join("options.txt")], true).unwrap();
        assert!(!inst.join("options.txt").is_symlink());
        assert_eq!(fs::read_to_string(inst.join("options.txt")).unwrap(), "fov:70");
        detach(&[inst.join("servers.dat")], false).unwrap();
        assert!(inst.join("servers.dat").symlink_metadata().is_err());
        assert!(std.join("1.21.10/servers.dat").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    // throwaway temp folder, never the real minecraft dir
    #[test]
    fn scan_compares_copies_and_adopt_keeps_one() {
        let root = std::env::temp_dir().join(format!("mim-scan-{}", uuid::Uuid::new_v4()));
        TEST_MC_DIR.with(|d| *d.borrow_mut() = Some(root.clone()));
        let (a, b, std) = (root.join("a"), root.join("b"), root.join("standards/Linked"));
        for d in [a.join("config/fabric"), b.join("config"), a.join("saves/W1"), root.join("saves/W0"), std.clone()] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(a.join("options.txt"), "fov:90").unwrap();
        fs::write(b.join("options.txt"), "fov:70").unwrap();
        fs::write(a.join("config/fabric/x.toml"), "k=1").unwrap();
        fs::write(b.join("config/sodium.json"), "{}").unwrap();
        let insts = vec![("a".to_string(), a.clone()), ("b".to_string(), b.clone())];
        let scan = scan_in(&insts, &root);
        let get = |d: &str| scan.iter().find(|l| l.dest == d).unwrap();

        let opts = get("options.txt");
        assert_eq!(opts.copies.len(), 2);
        assert_ne!(opts.copies[0].hash, opts.copies[1].hash); // two versions to pick from
        assert_eq!(get("config/fabric/x.toml").copies.len(), 1);
        assert_eq!(get("config/sodium.json").copies[0].installation, "b");
        let saves = get("saves");
        assert_eq!((saves.copies.len(), saves.copies[0].names.clone(), saves.shared.clone()), (1, vec!["W1".into()], vec!["W0".into()]));
        assert!(!scan.iter().any(|l| l.dest == "servers.dat")); // nobody has one

        // the kept copy lands in the standard; same content again is a no-op
        adopt_in(&std, &a.join("options.txt"), "options.txt").unwrap();
        adopt_in(&std, &a.join("config/fabric/x.toml"), "config/fabric/x.toml").unwrap();
        assert_eq!(fs::read_to_string(std.join("options.txt")).unwrap(), "fov:90");
        assert_eq!(fs::read_to_string(std.join("config/fabric/x.toml")).unwrap(), "k=1");
        adopt_in(&std, &a.join("options.txt"), "options.txt").unwrap();
        // linked already: copying onto itself changes nothing
        fs::remove_file(a.join("options.txt")).unwrap();
        symlink(std.join("options.txt"), a.join("options.txt")).unwrap();
        adopt_in(&std, &a.join("options.txt"), "options.txt").unwrap();
        assert_eq!(fs::read_to_string(std.join("options.txt")).unwrap(), "fov:90");
        assert!(scan_in(&insts, &root).iter().find(|l| l.dest == "options.txt").unwrap().copies[0].link.is_some());
        assert!(adopt_in(&std, &b.join("options.txt"), "../x").is_err());

        // a link loop under config/ ends instead of overflowing the stack
        symlink("..", b.join("config/loop")).unwrap();
        // files inside an old whole-folder config link count as linked
        let c = root.join("c");
        fs::create_dir_all(&c).unwrap();
        symlink(std.join("config"), c.join("config")).unwrap();
        let insts = vec![("b".to_string(), b.clone()), ("c".to_string(), c.clone())];
        let scan = scan_in(&insts, &root);
        let x = scan.iter().find(|l| l.dest == "config/fabric/x.toml").unwrap();
        assert!(x.copies[0].link.is_some());
        fs::remove_dir_all(&root).unwrap();
    }

    /// share_in with names relative to config/, like the Config page sends them
    fn share_config_in(inst: &Path, std: &Path, names: &[String], replace: bool) -> CmdResult<Vec<String>> {
        let names: Vec<_> = names.iter().map(|n| format!("{MERGED}/{n}")).collect();
        let blocked = share_in(inst, std, &names, replace)?;
        Ok(blocked.iter().map(|n| n[MERGED.len() + 1..].to_string()).collect())
    }

    // throwaway temp folder, never the real minecraft dir
    #[test]
    fn share_item_moves_whole_folders() {
        let root = std::env::temp_dir().join(format!("mim-item-{}", uuid::Uuid::new_v4()));
        let (std, a) = (root.join("standards/Maps"), root.join("a"));
        fs::create_dir_all(a.join("journeymap/data")).unwrap();
        fs::create_dir_all(&std).unwrap();
        fs::write(a.join("journeymap/data/w.dat"), "map").unwrap();
        let jm = vec!["journeymap".to_string()];
        assert!(share_in(&a, &std, &jm, false).unwrap().is_empty());
        assert!(links_to(&a.join("journeymap"), &std.join("journeymap")));
        assert_eq!(fs::read_to_string(a.join("journeymap/data/w.dat")).unwrap(), "map");
        assert!(share_in(&a, &std, &["nothing".into()], false).is_err());
        // removing it from the standard leaves the installation a real copy
        free_entries(&[a.clone()], &[(std.join("journeymap"), "journeymap".into())], true).unwrap();
        assert!(!a.join("journeymap").is_symlink());
        assert_eq!(fs::read_to_string(a.join("journeymap/data/w.dat")).unwrap(), "map");
        fs::remove_dir_all(a.join("journeymap")).unwrap();
        symlink(&std.join("journeymap"), &a.join("journeymap")).unwrap();
        // launcher folders never count as shareable
        assert!(shareable("journeymap") && shareable("options.txt") && shareable("mods"));
        assert!(!shareable("versions") && !shareable("installations") && !shareable("launcher_profiles.json"));
        assert!(shareable("logs") && !shareable("launcher") && !shareable("servers.dat_old"));
        assert!(!shareable("clientId_v2.txt") && !shareable("nativeUpdaterLog3.txt") && !shareable("options.txt.bak"));
        // Shared starts with just the short list, and remembers what's added
        let list = root.join("list");
        assert_eq!(read_shared_in(&list), SHARED_DEFAULT);
        write_shared_in(&list, &["logs".into()]).unwrap();
        assert_eq!(read_shared_in(&list), ["logs"]);

        // from an installation: moved in, linked back; a clash can merge, keeping both
        let (b, maps) = (root.join("b"), root.join("standards/Maps"));
        fs::create_dir_all(b.join("journeymap/data")).unwrap();
        fs::write(b.join("journeymap/data/w.dat"), "other").unwrap();
        let jm2 = vec!["journeymap".to_string()];
        assert_eq!(add_linked(&b, &maps, &jm2, false, false, "b").unwrap(), jm2);
        assert!(!b.join("journeymap").is_symlink());
        assert!(add_linked(&b, &maps, &jm2, false, true, "b").unwrap().is_empty());
        assert!(links_to(&b.join("journeymap"), &maps.join("journeymap")));
        assert!(maps.join("journeymap/data").is_dir() && maps.join("journeymap/data (b)/w.dat").is_file());

        // a link can become the installation's own copy, the original untouched
        copy_entry(&a, &std.join("journeymap"), "journeymap").unwrap();
        assert!(!a.join("journeymap").is_symlink());
        assert_eq!(fs::read_to_string(a.join("journeymap/data/w.dat")).unwrap(), "map");
        assert!(std.join("journeymap/data/w.dat").is_file());
        let c = root.join("c");
        fs::create_dir_all(&c).unwrap();
        fs::write(std.join("options.txt"), "fov:0.0").unwrap();
        copy_entry(&c, &std.join("options.txt"), "options.txt").unwrap();
        assert!(!c.join("options.txt").is_symlink() && c.join("options.txt").is_file());

        assert_eq!(parse_options("a:1\r\nb:x:y\n"), [("a".into(), "1".into()), ("b".into(), "x:y".into())]);
        fs::remove_dir_all(&root).unwrap();
    }

    // throwaway temp folder, never the real minecraft dir
        // sets the Minecraft folder: cargo test one_shared_world -- --ignored
    #[test]
    fn one_shared_world_links_on_its_own() {
        let root = std::env::temp_dir().join(format!("mim-world-{}", uuid::Uuid::new_v4()));
        let inst = root.join("installations/A");
        fs::create_dir_all(root.join("saves/World/region")).unwrap();
        fs::create_dir_all(root.join("saves/Other")).unwrap();
        fs::create_dir_all(inst.join("saves/Mine")).unwrap();
        TEST_MC_DIR.with(|d| *d.borrow_mut() = Some(root.clone()));
        let rel = format!("{SHARED}/saves");

        // the folder lists its worlds, and one of them links alone
        let kids = entry_children(SHARED.into(), rel.clone()).unwrap();
        assert_eq!(kids, [("Other".to_string(), true), ("World".to_string(), true)]);
        link_standard(SHARED.into(), "A".into(), vec![format!("{rel}/World")], false).unwrap();
        assert!(links_to(&inst.join("saves/World"), &root.join("saves/World")));
        assert!(inst.join("saves/Mine").is_dir() && !inst.join("saves").is_symlink());

        // saves/ is partly linked, and Shared knows the installation uses it
        let st = link_states(SHARED.into(), "A".into(), vec![rel.clone()]).unwrap().remove(0);
        assert_eq!((st.state, st.parts), ("partial", vec!["World".to_string()]));
        assert_eq!(links_of(&inst, SHARED), [inst.join("saves/World")]);

        // unlinking it leaves the installation's own world alone
        unlink_standard(SHARED.into(), "A".into(), false, Some(vec![format!("{rel}/World")])).unwrap();
        assert!(!inst.join("saves/World").exists() && inst.join("saves/Mine").is_dir());
        assert!(root.join("saves/World/region").is_dir());
        fs::remove_dir_all(&root).unwrap();
    }

    // sets the Minecraft folder: cargo test shared_config -- --ignored
    #[test]
    fn shared_config_can_be_one_folder_link() {
        let root = std::env::temp_dir().join(format!("mim-shcfg-{}", uuid::Uuid::new_v4()));
        let inst = root.join("installations/A");
        fs::create_dir_all(root.join("config")).unwrap();
        fs::create_dir_all(&inst).unwrap();
        fs::write(root.join("config/sodium.json"), "mc").unwrap();
        TEST_MC_DIR.with(|d| *d.borrow_mut() = Some(root.clone()));
        let rels = vec![format!("{SHARED}/config/sodium.json")];
        let src = folder_src(SHARED, "config", &rels).unwrap();
        assert!(link_folder_in(&inst, &src, "config", false).unwrap().is_empty());
        assert!(links_to(&inst.join("config"), &root.join("config")));
        assert_eq!(links_of(&inst, SHARED), [inst.join("config")]);
        detach(&links_of(&inst, SHARED), true).unwrap();
        assert!(!inst.join("config").is_symlink() && inst.join("config/sodium.json").is_file());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_folder_with_some_links_inside_is_partial() {
        let root = std::env::temp_dir().join(format!("mim-part-{}", uuid::Uuid::new_v4()));
        let (src, inst) = (root.join("std/config"), root.join("inst"));
        fs::create_dir_all(src.join("jade")).unwrap();
        fs::write(src.join("a.json"), "std").unwrap();
        fs::write(src.join("jade/j.json"), "std").unwrap();
        fs::create_dir_all(inst.join("config/jade")).unwrap();
        fs::write(inst.join("config/mine.json"), "mine").unwrap();
        assert_eq!(link_state(&inst, &src, "config").0.state, "own");

        // one file and one nested file linked: the folder is partly linked
        let pairs = vec![(src.join("a.json"), "config/a.json".to_string()), (src.join("jade/j.json"), "config/jade/j.json".to_string())];
        link_entries(&inst, &pairs, false).unwrap();
        let st = link_state(&inst, &src, "config").0;
        assert_eq!((st.state, st.parts), ("partial", vec!["a.json".to_string(), "jade/j.json".to_string()]));
        assert_eq!(link_state(&inst, &src.join("a.json"), "config/a.json").0.state, "linked");

        // dropping the entry drops the links inside, keeping copies and the installation's own file
        free_entries(&[inst.clone()], &[(src.clone(), "config".to_string())], true).unwrap();
        assert!(!inst.join("config/a.json").is_symlink() && inst.join("config/a.json").is_file());
        assert_eq!(fs::read_to_string(inst.join("config/mine.json")).unwrap(), "mine");
        assert_eq!(link_state(&inst, &src, "config").0.state, "own");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn config_can_be_one_folder_link() {
        let root = std::env::temp_dir().join(format!("mim-whole-{}", uuid::Uuid::new_v4()));
        let (src, a, b) = (root.join("standards/PvP/config"), root.join("a"), root.join("b"));
        fs::create_dir_all(src.join("jade")).unwrap();
        fs::write(src.join("sodium.json"), "std").unwrap();
        fs::write(src.join("jade/jade.json"), "std").unwrap();

        // per-file links aren't in the way, and become one link
        let pairs = vec![(src.join("sodium.json"), "config/sodium.json".to_string())];
        link_entries(&a, &pairs, false).unwrap();
        assert!(link_folder_in(&a, &src, "config", false).unwrap().is_empty());
        assert!(links_to(&a.join("config"), &src));
        assert_eq!(link_state(&a, &src.join("jade/jade.json"), "config/jade/jade.json").0.state, "linked");

        // a new file made through the link lands in the standard
        fs::write(a.join("config/new.json"), "mod").unwrap();
        assert!(src.join("new.json").is_file());

        // the installation's own file is reported, and nothing changes
        fs::create_dir_all(b.join("config")).unwrap();
        fs::write(b.join("config/mine.json"), "mine").unwrap();
        assert_eq!(link_folder_in(&b, &src, "config", false).unwrap(), ["config/mine.json"]);
        assert!(!b.join("config").is_symlink());
        assert_eq!(fs::read_to_string(b.join("config/mine.json")).unwrap(), "mine");

        // copying all of a linked config/ leaves real files and the standard intact
        let c = root.join("c");
        link_folder_in(&c, &src, "config", true).unwrap();
        copy_entry(&c, &src.join("sodium.json"), "config/sodium.json").unwrap();
        copy_entry(&c, &src.join("jade/jade.json"), "config/jade/jade.json").unwrap();
        assert!(!c.join("config").is_symlink() && !c.join("config/sodium.json").is_symlink());
        assert_eq!(fs::read_to_string(c.join("config/jade/jade.json")).unwrap(), "std");
        fs::write(c.join("config/sodium.json"), "changed").unwrap();
        assert_eq!(fs::read_to_string(src.join("sodium.json")).unwrap(), "std");

        // a folder inside a linked folder can't be linked on its own
        assert!(link_folder_in(&a, &src.join("jade"), "config/jade", true).is_err());

        // back to per-file links, with the standard untouched
        let all = vec![
            (src.join("sodium.json"), "config/sodium.json".to_string()),
            (src.join("jade/jade.json"), "config/jade/jade.json".to_string()),
        ];
        link_entries(&a, &all, true).unwrap();
        assert!(!a.join("config").is_symlink() && a.join("config/sodium.json").is_symlink());
        assert_eq!(fs::read_to_string(src.join("sodium.json")).unwrap(), "std");
        fs::remove_dir_all(&root).unwrap();
    }

    // throwaway temp folder, never the real minecraft dir
    #[test]
    fn share_config_links_single_mods() {
        let root = std::env::temp_dir().join(format!("mim-cfg-{}", uuid::Uuid::new_v4()));
        let (std, a, b) = (root.join("standards/PvP"), root.join("a"), root.join("b"));
        for (inst, v) in [(&a, "a"), (&b, "b")] {
            fs::create_dir_all(inst.join("config/fabric")).unwrap();
            fs::write(inst.join("config/sodium.json"), v).unwrap();
            fs::write(inst.join("config/fabric/x.toml"), v).unwrap();
        }
        let sodium = vec!["sodium.json".to_string()];

        // a shares sodium: moved into the standard, linked back, the rest untouched
        assert!(share_config_in(&a, &std, &sodium, false).unwrap().is_empty());
        assert!(links_to(&a.join("config/sodium.json"), &std.join("config/sodium.json")));
        assert_eq!(fs::read_to_string(a.join("config/sodium.json")).unwrap(), "a");
        assert!(!a.join("config/fabric").is_symlink());
        assert!(share_config_in(&a, &std, &sodium, false).unwrap().is_empty()); // idempotent

        // b has its own: reported, nothing touched
        assert_eq!(share_config_in(&b, &std, &sodium, false).unwrap(), ["sodium.json"]);
        assert_eq!(fs::read_to_string(b.join("config/sodium.json")).unwrap(), "b");
        assert_eq!(fs::read_to_string(std.join("config/sodium.json")).unwrap(), "a");

        // linking the standard into a fresh install makes config/ and links one file
        let c = root.join("c");
        fs::create_dir_all(&c).unwrap();
        let pairs = vec![(std.join("config/sodium.json"), "config/sodium.json".to_string())];
        link_entries(&c, &pairs, false).unwrap();
        assert!(!c.join("config").is_symlink() && c.join("config/sodium.json").is_symlink());

        // the old way, all of config/ linked: quietly becomes per-file links
        let d = root.join("d");
        fs::create_dir_all(&d).unwrap();
        symlink(std.join("config"), d.join("config")).unwrap();
        assert!(link_entries(&d, &pairs, false).unwrap().is_empty());
        assert!(!d.join("config").is_symlink() && d.join("config/sodium.json").is_symlink());
        assert!(std.join("config/sodium.json").is_file());

        // one file deep in a folder: only that file is linked, its siblings stay put
        fs::write(a.join("config/fabric/y.toml"), "own").unwrap();
        assert!(share_config_in(&a, &std, &["fabric/x.toml".into()], false).unwrap().is_empty());
        assert!(!a.join("config/fabric").is_symlink());
        assert!(links_to(&a.join("config/fabric/x.toml"), &std.join("config/fabric/x.toml")));
        assert!(a.join("config/fabric/y.toml").is_file() && !std.join("config/fabric/y.toml").exists());
        let mut found = vec![];
        links_under(&a.join("config"), &mut found);
        assert_eq!(found.len(), 2);
        let deep = vec![(std.join("config/fabric/x.toml"), "config/fabric/x.toml".to_string())];
        assert!(link_entries(&c, &deep, false).unwrap().is_empty());
        assert!(c.join("config/fabric/x.toml").is_symlink());

        assert!(share_config_in(&a, &std, &["../x".into()], false).is_err());
        assert!(valid_dest("config/a/b.json") && !valid_dest("config/../b") && valid_dest("mods/x"));
        fs::remove_dir_all(&root).unwrap();
    }

    // throwaway temp folder, never the real minecraft dir
    #[test]
    fn merge_keeps_both_on_clash() {
        let root = std::env::temp_dir().join(format!("mim-merge-{}", uuid::Uuid::new_v4()));
        let (own, shared) = (root.join("inst/saves"), root.join("saves"));
        fs::create_dir_all(own.join("World")).unwrap();
        fs::create_dir_all(shared.join("World")).unwrap();
        fs::write(own.join("World/level.dat"), "mine").unwrap();
        fs::write(own.join("pack.zip"), "a").unwrap();
        fs::write(shared.join("pack.zip"), "b").unwrap();
        fs::write(shared.join("pack (PvP).zip"), "c").unwrap();
        fs::write(own.join("Solo.txt"), "s").unwrap();

        let mut renamed = merge_into(&own, &shared, "PvP").unwrap();
        renamed.sort();
        assert_eq!(renamed, ["World (PvP)", "pack (PvP 2).zip"]);
        assert!(!own.exists());
        assert_eq!(fs::read_to_string(shared.join("World (PvP)/level.dat")).unwrap(), "mine");
        assert_eq!(fs::read_to_string(shared.join("pack (PvP 2).zip")).unwrap(), "a");
        assert_eq!(fs::read_to_string(shared.join("pack.zip")).unwrap(), "b");
        assert!(shared.join("Solo.txt").is_file());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn thumbnails_shrink_and_cache() {
        let root = std::env::temp_dir().join(format!("mim-thumb-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let src = root.join("2026-11-18_21.04.11.png");
        image::RgbImage::from_pixel(1920, 1080, image::Rgb([90, 160, 80])).save(&src).unwrap();
        let cache = root.join("thumbs");
        let a = make_thumb(&src, &cache).unwrap();
        let img = image::load_from_memory(&a).unwrap();
        assert_eq!((img.width(), img.height()), (720, 405));
        assert_eq!(fs::read_dir(&cache).unwrap().count(), 1);
        assert_eq!(make_thumb(&src, &cache).unwrap(), a); // served from cache
        assert_eq!(image::image_dimensions(&src).unwrap(), (1920, 1080));
        fs::remove_dir_all(&root).unwrap();
    }

    // runs against a throwaway sample folder, never the real minecraft dir
    #[test]
    fn cleanup_on_sample_folder() {
        let root = std::env::temp_dir().join(format!("mim-test-{}", uuid::Uuid::new_v4()));
        let touch = |rel: &str| {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, rel).unwrap();
        };
        for f in [
            "hs_err_pid42452.log",
            "launcher_log.txt",
            "launcher_cef_log.txt",
            "nativeUpdaterLog3.txt",
            "launcher_profiles.json",
            "options.txt",
            "logs/latest.log",
            "logs/launcher/launcher_log.txt", // forces a rename on collision
            "crash-reports/crash-1.txt",
            "debug/disconnect-client.txt",
            "downloads/log.json",
            "webcache2/blob",
            "usercache.json",
        ] {
            touch(f);
        }

        assert_eq!(list_logs_in(&root).iter().filter(|l| !l.sorted).count(), 4);
        assert_eq!(sort_logs_in(&root).unwrap(), 4);
        for f in [
            "logs/old/hs_err_pid42452.log",
            "logs/launcher/launcher_log-1.txt",
            "logs/launcher/launcher_cef_log.txt",
            "logs/updater/nativeUpdaterLog3.txt",
            "launcher_profiles.json",
            "options.txt",
        ] {
            assert!(root.join(f).exists(), "{f} missing");
        }
        assert!(!root.join("launcher_log.txt").exists());

        let logs = list_logs_in(&root);
        assert!(logs.iter().all(|l| l.sorted));
        let kind = |n: &str| logs.iter().find(|l| l.name == n).unwrap().kind;
        assert_eq!(kind("hs_err_pid42452.log"), "crash");
        assert_eq!(kind("crash-1.txt"), "crash");
        assert_eq!(kind("launcher_cef_log.txt"), "launcher");
        assert_eq!(kind("nativeUpdaterLog3.txt"), "updater");
        assert_eq!(kind("latest.log"), "game");
        assert_eq!(kind("disconnect-client.txt"), "debug");

        let names = |cat| -> Vec<String> {
            root_entries(&root, cat)
                .iter()
                .map(|p| p.file_name().unwrap().to_string_lossy().into())
                .collect()
        };
        assert_eq!(names("logs"), ["crash-reports", "debug", "logs"]);
        assert_eq!(names("cache"), ["downloads", "usercache.json", "webcache2"]);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("downloads"), root.join(".fabric")).unwrap();
            assert_eq!(names("cache"), ["downloads", "usercache.json", "webcache2"]);
        }
        assert_eq!(names("launcher"), ["launcher_profiles.json"]);
        assert_eq!(names("yours"), ["options.txt"]);

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn reads_level_dat() {
        use std::io::Write;
        let s = |b: &mut Vec<u8>, t: &str| {
            b.extend((t.len() as u16).to_be_bytes());
            b.extend(t.as_bytes());
        };
        // {"": {Data: {LevelName: "Test", LastPlayed: 1700000000000L,
        //   Version: {Name: "1.21.10"}, WorldGenSettings: {seed: -42L}, ids: [I; 1, 2]}}}
        let mut b = vec![10];
        s(&mut b, "");
        b.push(10);
        s(&mut b, "Data");
        b.push(8);
        s(&mut b, "LevelName");
        s(&mut b, "Test");
        b.push(4);
        s(&mut b, "LastPlayed");
        b.extend(1_700_000_000_000i64.to_be_bytes());
        b.push(11);
        s(&mut b, "ids");
        b.extend(2i32.to_be_bytes());
        b.extend([0, 0, 0, 1, 0, 0, 0, 2]);
        b.push(10);
        s(&mut b, "Version");
        b.push(8);
        s(&mut b, "Name");
        s(&mut b, "1.21.10");
        b.push(0);
        b.push(10);
        s(&mut b, "WorldGenSettings");
        b.push(4);
        s(&mut b, "seed");
        b.extend((-42i64).to_be_bytes());
        b.extend([0, 0, 0]);

        let dir = std::env::temp_dir().join(format!("mim-world-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let mut gz = flate2::write::GzEncoder::new(
            fs::File::create(dir.join("level.dat")).unwrap(),
            flate2::Compression::default(),
        );
        gz.write_all(&b).unwrap();
        gz.finish().unwrap();

        let w = read_world(&dir, "Shared");
        assert_eq!(w.name, "Test");
        assert_eq!(w.last_played, Some(1_700_000_000_000));
        assert_eq!(w.version.as_deref(), Some("1.21.10"));
        assert_eq!(w.seed.as_deref(), Some("-42"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn instance_dirs_lists_each_real_folder_once() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("mim-instances-{}", uuid::Uuid::new_v4()));
        let insts = root.join("installations");
        for d in ["saves", "standards/Pack/saves", "installations/Own/saves"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        for n in ["A", "B", "Root"] {
            fs::create_dir_all(insts.join(n)).unwrap();
        }
        symlink(root.join("standards/Pack/saves"), insts.join("A/saves")).unwrap();
        symlink(root.join("standards/Pack/saves"), insts.join("B/saves")).unwrap();
        symlink(root.join("saves"), insts.join("Root/saves")).unwrap();

        let names: Vec<_> = instance_dirs(&root, "saves").into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, ["Shared", "standards/Pack", "Own"]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn config_of_only_links_has_no_own_file() {
        let root = std::env::temp_dir().join(format!("mim-own-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join("config/sub")).unwrap();
        fs::write(root.join("real.json"), "{}").unwrap();
        std::os::unix::fs::symlink(root.join("real.json"), root.join("config/sub/linked.json")).unwrap();
        assert!(!has_own_file(&root.join("config")));
        fs::write(root.join("config/sub/own.json"), "{}").unwrap();
        assert!(has_own_file(&root.join("config")));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn purging_logs_keeps_the_log_folder() {
        let root = std::env::temp_dir().join(format!("mim-purge-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join("logs")).unwrap();
        fs::write(root.join("logs/latest.log"), "x").unwrap();
        fs::write(root.join("hs_err_pid1.log"), "x").unwrap();
        let mut items = log_items(&root);
        items.sort();
        assert_eq!(items, [root.join("hs_err_pid1.log"), root.join("logs/latest.log")]);
        fs::remove_dir_all(&root).unwrap();
    }

    /// `python3 scripts/seed_sample.py && cargo test -- --ignored`
    #[test]
    #[ignore]
    fn reads_seeded_sample() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../sample-minecraft");
        let mut names: Vec<_> = world_dirs(&root)
            .iter()
            .map(|(loc, p)| format!("{loc}: {}", read_world(p, loc).name))
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "Shared: Build Plot",
                "Shared: HARDCORE ATTEMPT 3",
                "Shared: Survival Base",
                "Survival 1.21.4: Old Survival",
            ]
        );
        assert_eq!(names_in(&root.join("installations")).len(), 3);

        let servers = read_servers(&root.join("servers.dat"));
        assert_eq!(servers.len(), 4);
        assert!(servers[0].icon.is_some());
        assert_eq!(read_servers(&root.join("servers.dat_old")).len(), 3);

        let mods = root.join("installations/Create Modpack/mods");
        let jei = read_mod(&mods.join("jei-1.21.1-forge-19.21.jar"));
        assert_eq!((jei.name.as_str(), jei.loader), ("Just Enough Items", Some("forge")));
        assert!(jei.icon.is_some());
        let z = read_mod(&root.join("installations/Hypixel 1.21.10/mods/zoomify-2.14.jar.disabled"));
        assert_eq!((z.name.as_str(), z.enabled), ("Zoomify", false));

        let hy = root.join("installations/Hypixel 1.21.10");
        assert!(read_mod(&hy.join("mods/fabric-api-0.130.0.jar")).library);
        assert!(!read_mod(&hy.join("mods/sodium-fabric-0.6.0.jar")).library);
        let faithful = read_pack(&root.join("resourcepacks/Faithful 32x.zip"));
        assert_eq!(faithful.description.as_deref(), Some("The classic look, doubled."));
        assert!(faithful.icon.is_some() && faithful.format == Some(64));
        assert_eq!(pack_order(&hy), ["vanilla", "fabric", "file/Low Fire.zip", "file/Faithful 32x.zip"]);
    }

    #[test]
    fn servers_round_trip() {
        let servers = vec![
            Server {
                name: "Hypixel".into(),
                ip: "mc.hypixel.net".into(),
                icon: Some("aWNvbg==".into()),
                accept_textures: Some(1),
                hidden: false,
                original_nbt: None,
            },
            Server {
                name: "Local".into(),
                ip: "localhost:25566".into(),
                icon: None,
                accept_textures: None,
                hidden: true,
                original_nbt: None,
            },
        ];
        let p = std::env::temp_dir().join(format!("mim-servers-{}.dat", uuid::Uuid::new_v4()));
        fs::write(&p, servers_nbt(&servers)).unwrap();
        assert_eq!(read_servers(&p), servers);
        fs::write(&p, servers_nbt(&[])).unwrap();
        assert_eq!(read_servers(&p), vec![]);
        fs::remove_file(&p).unwrap();
    }

    #[test]
    fn archives_servers_and_reorders_without_losing_the_backup() {
        let dir = std::env::temp_dir().join(format!("mim-archive-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let srv = |n: &str| Server { name: n.into(), ip: format!("{n}.net"), icon: None, accept_textures: None, hidden: false, original_nbt: None };
        let (a, b, c) = (srv("a"), srv("b"), srv("c"));
        fs::write(dir.join("servers.dat"), servers_nbt(&[a.clone(), b.clone(), c.clone()])).unwrap();

        set_server_archived_in(&dir, &b, true).unwrap();
        assert_eq!(read_servers(&dir.join("servers.dat")), [a.clone(), c.clone()]);
        assert_eq!(read_archived(&dir).unwrap(), [b.clone()]);
        assert_eq!(read_servers(&dir.join("servers.dat_old")).len(), 3);

        // a reorder keeps the backup that still holds the full list
        store_servers(&dir, &[c.clone(), a.clone()]).unwrap();
        assert_eq!(read_servers(&dir.join("servers.dat")), [c.clone(), a.clone()]);
        assert_eq!(read_servers(&dir.join("servers.dat_old")).len(), 3);

        set_server_archived_in(&dir, &b, false).unwrap();
        assert_eq!(read_servers(&dir.join("servers.dat")), [c.clone(), a.clone(), b.clone()]);
        assert!(read_archived(&dir).unwrap().is_empty());
        assert!(set_server_archived_in(&dir, &b, false).is_err());

        // a damaged archive is refused rather than overwritten
        fs::write(archive_file(&dir), "not json").unwrap();
        assert!(set_server_archived_in(&dir, &a, true).is_err());
        assert_eq!(fs::read_to_string(archive_file(&dir)).unwrap(), "not json");
        assert_eq!(read_servers(&dir.join("servers.dat")).len(), 3);

        // batch archive preserves pre-batch backup and moves all selected servers
        fs::remove_file(archive_file(&dir)).unwrap();
        set_servers_archived_in(&dir, &[c.clone(), a.clone()], true).unwrap();
        assert_eq!(read_servers(&dir.join("servers.dat")), [b.clone()]);
        assert_eq!(read_archived(&dir).unwrap(), [c.clone(), a.clone()]);
        assert_eq!(read_servers(&dir.join("servers.dat_old")).len(), 3);

        set_servers_archived_in(&dir, &[c.clone(), a.clone()], false).unwrap();
        assert_eq!(read_servers(&dir.join("servers.dat")), [b, c, a]);
        assert!(read_archived(&dir).unwrap().is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn zips_and_unzips_a_world() {
        let root = std::env::temp_dir().join(format!("mim-zip-{}", uuid::Uuid::new_v4()));
        let world = root.join("My World");
        fs::create_dir_all(world.join("region")).unwrap();
        fs::write(world.join("level.dat"), b"lvl").unwrap();
        fs::write(world.join("region/r.0.0.mca"), "x".repeat(5000)).unwrap();
        zip_dir(&world, &root.join("w.zip")).unwrap();
        extract_world(&root.join("w.zip"), &root.join("out")).unwrap();
        assert_eq!(find_world(&root.join("out")), Some(root.join("out/My World")));
        assert_eq!(fs::read(root.join("out/My World/region/r.0.0.mca")).unwrap().len(), 5000);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn reads_mod_metadata_from_jar() {
        let dir = std::env::temp_dir().join(format!("mim-mod-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(dir.join("assets")).unwrap();
        fs::write(
            dir.join("fabric.mod.json"),
            r#"{"id":"sodium","name":"Sodium","version":"0.6.0","authors":["jellysquid",{"name":"IMS"}],"icon":{"16":"assets/s.png","128":"assets/b.png"}}"#,
        )
        .unwrap();
        fs::write(dir.join("assets/b.png"), b"big").unwrap();
        fs::write(dir.join("big.txt"), "x".repeat(5000)).unwrap(); // deflated entry
        let jar = dir.join("sodium.jar");
        let mut zw = zip::ZipWriter::new(fs::File::create(&jar).unwrap());
        for f in ["fabric.mod.json", "assets/b.png", "big.txt"] {
            zw.start_file(f, zip::write::SimpleFileOptions::default()).unwrap();
            std::io::Write::write_all(&mut zw, &fs::read(dir.join(f)).unwrap()).unwrap();
        }
        zw.finish().unwrap();
        let m = read_mod(&jar);
        assert_eq!(m.name, "Sodium");
        assert_eq!(m.version.as_deref(), Some("0.6.0"));
        assert_eq!(m.authors, ["jellysquid", "IMS"]);
        assert_eq!(m.loader, Some("fabric"));
        assert_eq!(m.icon.as_deref(), Some(data_url_from_png(b"big").as_str()));
        let big = zip_read(&jar, &|n| n == "big.txt");
        assert_eq!(big[0].1.len(), 5000);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parses_mod_links() {
        let p = |l: &str| parse_link(l).map(|(k, id)| format!("{k}:{id}"));
        assert_eq!(p("https://modrinth.com/mod/sodium").unwrap(), "project:sodium");
        assert_eq!(p("modrinth.com/modpack/fabulously-optimized/versions?l=fabric").unwrap(), "project:fabulously-optimized");
        assert_eq!(p("https://modrinth.com/collection/AbCd1234/").unwrap(), "collection:AbCd1234");
        assert_eq!(p("https://www.curseforge.com/minecraft/mc-mods/jei").unwrap(), "curseforge:jei");
        assert_eq!(p("sodium").unwrap(), "project:sodium");
        assert!(p("https://example.com/mod/x").is_err());
        assert_eq!(p("https://legacy.curseforge.com/minecraft/mc-mods/mod.name").unwrap(), "curseforge:mod.name");
        for link in ["..", ".", "https://modrinth.com/mod/", "https://modrinth.com/mod//sodium",
            "https://modrinth.com/mod/..", "https://modrinth.com/mod/%2f", "https://fakecurseforge.com/minecraft/mods/jei",
            "https://modrinth.com/collection/some:id", r"https://evil.com\legacy.curseforge.com/minecraft/mods/jei"] {
            assert!(p(link).is_err(), "{link}");
        }
        assert!(safe_join(Path::new("/i"), "../x").is_err());
        assert!(safe_join(Path::new("/i"), "/etc/x").is_err());
        assert!(safe_join(Path::new("/i"), "mods/a.jar").is_ok());
        assert!(allowed_host("https://cdn.modrinth.com/data/x.jar"));
        assert!(!allowed_host("https://cdn.modrinth.com.evil.io/x.jar"));
    }

    // hits the real Modrinth API in a temp folder: cargo test modrinth_packs -- --ignored
    #[test]
    #[ignore]
    fn modrinth_packs_only() {
        let root = std::env::temp_dir().join(format!("mim-mr-{}", uuid::Uuid::new_v4()));
        let inst = root.join("installations/Test");
        fs::create_dir_all(&inst).unwrap();
        let profile = json!({"profiles": {"t": {"gameDir": inst.to_string_lossy(), "lastVersionId": "1.21.1"}}});
        fs::write(root.join("launcher_profiles.json"), profile.to_string()).unwrap();
        TEST_MC_DIR.with(|d| *d.borrow_mut() = Some(root.clone()));
        let links = ["https://modrinth.com/resourcepack/faithful-32x".to_string(), "https://modrinth.com/mod/sodium".to_string()];
        let r = tauri::async_runtime::block_on(import_in(&links, "Test", Some("resourcepack"), &Progress::new(None))).unwrap();
        assert_eq!(r.added.len(), 1, "{r:?}");
        assert!(r.skipped.iter().any(|s| s.contains("not a resource pack")), "{r:?}");
        assert_eq!(fs::read_dir(inst.join("resourcepacks")).unwrap().count(), 1);
        assert!(!inst.join("mods").exists());
        let _ = fs::remove_dir_all(&root);
    }

    // hits the real Modrinth API in a temp folder: cargo test modrinth_e2e -- --ignored
    #[test]
    #[ignore]
    fn modrinth_e2e() {
        let root = std::env::temp_dir().join(format!("mim-mr-{}", uuid::Uuid::new_v4()));
        let inst = root.join("installations/Test");
        fs::create_dir_all(&inst).unwrap();
        let profile = json!({"profiles": {"t": {"gameDir": inst.to_string_lossy(), "lastVersionId": "fabric-loader-0.16.14-1.21.1"}}});
        fs::write(root.join("launcher_profiles.json"), profile.to_string()).unwrap();
        TEST_MC_DIR.with(|d| *d.borrow_mut() = Some(root.clone()));

        // Mod Menu requires Fabric API and Placeholder API, which should come along
        let r = tauri::async_runtime::block_on(import_in(&["https://modrinth.com/mod/modmenu".into()], "Test", None, &Progress::new(None))).unwrap();
        assert!(r.added.iter().any(|t| t == "Fabric API"), "{:?}", r.added);
        let again = tauri::async_runtime::block_on(import_in(&["modmenu".into()], "Test", None, &Progress::new(None))).unwrap();
        assert!(again.added.is_empty() && again.skipped[0].contains("already"), "{:?}", again.skipped);
        // already newest, so nothing to update
        let u = tauri::async_runtime::block_on(update_in("Test", &Progress::new(None))).unwrap();
        assert!(u.added.is_empty() && u.skipped.is_empty(), "{:?}", u.added);
        // a CurseForge link to a mod that's on Modrinth too
        let cf = tauri::async_runtime::block_on(import_in(&["https://www.curseforge.com/minecraft/mc-mods/sodium".into()], "Test", None, &Progress::new(None))).unwrap();
        assert_eq!(cf.added, ["Sodium"]);
        let files: Vec<_> = fs::read_dir(inst.join("mods")).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(files.len(), 4, "{files:?}");

        // an old Sodium gets swapped for the newest one, the old jar goes to the Trash
        for f in &files {
            if f.to_string_lossy().starts_with("sodium") {
                fs::remove_file(inst.join("mods").join(f)).unwrap();
            }
        }
        let old = "https://cdn.modrinth.com/data/AANobbMI/versions/RncWhTxD/sodium-fabric-0.5.11%2Bmc1.21.jar";
        tauri::async_runtime::block_on(download(old, None, &inst.join("mods/sodium-old.jar"))).unwrap();
        let u = tauri::async_runtime::block_on(update_in("Test", &Progress::new(None))).unwrap();
        assert!(u.added.iter().any(|n| n.starts_with("sodium")) && !inst.join("mods/sodium-old.jar").exists(), "{u:?}");

        // A modpack gets a private installation, so its own versions do not
        // conflict with the mods already installed above.
        let pack = root.join("installations/Pack");
        fs::create_dir_all(&pack).unwrap();
        let mut profiles = read_profiles().unwrap();
        profiles["profiles"]["pack"] = json!({"gameDir": pack, "lastVersionId": "fabric-loader-0.16.14-1.21.1"});
        write_profiles(&profiles).unwrap();
        let r = tauri::async_runtime::block_on(import_in(&["https://modrinth.com/modpack/fabulously-optimized".into()], "Pack", None, &Progress::new(None))).unwrap();
        assert!(r.added.len() > 10 && pack.join("config").is_dir(), "{:?}", r.skipped);
        fs::remove_dir_all(&root).unwrap();
    }

    // hits Modrinth and Fabric in a temp folder: cargo test upgrade_e2e -- --ignored
    #[test]
    #[ignore]
    fn upgrade_e2e() {
        let root = std::env::temp_dir().join(format!("mim-up-{}", uuid::Uuid::new_v4()));
        let inst = root.join("installations/Old");
        fs::create_dir_all(inst.join("mods")).unwrap();
        let profile = json!({"profiles": {"t": {"gameDir": inst.to_string_lossy(), "lastVersionId": "fabric-loader-0.16.14-1.20.1"}}});
        fs::write(root.join("launcher_profiles.json"), profile.to_string()).unwrap();
        TEST_MC_DIR.with(|d| *d.borrow_mut() = Some(root.clone()));
        tauri::async_runtime::block_on(import_in(&["sodium".into()], "Old", None, &Progress::new(None))).unwrap();
        fs::write(inst.join("mods/homemade.jar"), b"not on modrinth").unwrap();

        let scan = tauri::async_runtime::block_on(scan_upgrade_in("Old", &Progress::new(None))).unwrap();
        assert_eq!(scan.game, "1.20.1");
        assert!(scan.mods.iter().any(|m| m.file == "homemade.jar" && !m.known));
        let t = scan.targets.iter().find(|t| t.game == "1.21.1").expect("1.21.1 offered");
        assert!(t.loader_ok && t.missing.is_empty(), "{:?}", t.missing);

        let r = tauri::async_runtime::block_on(upgrade_in("Old", "1.21.1", &["homemade.jar".into()], &[], &scan.revision, &Progress::new(None))).unwrap();
        assert!(r.added.iter().any(|n| n.starts_with("sodium")) && r.skipped == ["homemade.jar"], "{r:?}");
        let files: Vec<_> = fs::read_dir(inst.join("mods")).unwrap().flatten().map(|e| file_name(&e.path())).filter(|n| n.ends_with(".jar")).collect();
        assert!(files.len() == 1 && files[0].contains("1.21"), "{files:?}");
        let (_, game, loader) = inst_target("Old").unwrap();
        assert_eq!((game.as_str(), loader.as_str()), ("1.21.1", "fabric"));
        assert!(!inst.join(".mim/upgrade").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    // hits Fabric in a temp folder: cargo test loader_switch_e2e -- --ignored
    #[test]
    #[ignore]
    fn loader_switch_e2e() {
        let root = std::env::temp_dir().join(format!("mim-loader-{}", uuid::Uuid::new_v4()));
        let inst = root.join("installations/Old");
        fs::create_dir_all(&inst).unwrap();
        let profile = json!({"profiles": {"t": {"gameDir": inst.to_string_lossy(), "lastVersionId": "fabric-loader-0.16.14-1.20.1"}}});
        fs::write(root.join("launcher_profiles.json"), profile.to_string()).unwrap();
        TEST_MC_DIR.with(|d| *d.borrow_mut() = Some(root.clone()));
        let id = tauri::async_runtime::block_on(set_loader_in("Old", "0.16.10".into(), &Progress::new(None))).unwrap();
        assert_eq!(id, "fabric-loader-0.16.10-1.20.1");
        assert!(root.join("versions").join(&id).join(format!("{id}.json")).is_file());
        assert_eq!(read_profiles().unwrap()["profiles"]["t"]["lastVersionId"], id);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rename_follows_everywhere() {
        let root = std::env::temp_dir().join(format!("mim-rn-{}", uuid::Uuid::new_v4()));
        let inst = root.join("installations").join("Old");
        let std = root.join("standards").join("Base");
        fs::create_dir_all(inst.join(".mim")).unwrap();
        fs::create_dir_all(&std).unwrap();
        fs::write(std.join("options.txt"), "fov:1").unwrap();
        symlink(std.join("options.txt"), inst.join("options.txt")).unwrap();
        fs::write(std.join(LINKS_FILE), r#"{"installations":["Old","Other"]}"#).unwrap();
        let profile = json!({"profiles": {"t": {"name": "Old", "gameDir": inst.to_string_lossy(), "lastVersionId": "1.21.1"}}});
        fs::write(root.join("launcher_profiles.json"), profile.to_string()).unwrap();
        TEST_MC_DIR.with(|d| *d.borrow_mut() = Some(root.clone()));

        assert!(rename_installation("Old".into(), "Shared".into()).is_err());
        fs::write(root.join("standards/banner.png"), "png").unwrap();
        rename_installation("Old".into(), " New ".into()).unwrap();
        assert!(root.join("standards/banner.png").is_file());
        let moved = root.join("installations").join("New");
        assert!(!inst.exists() && fs::read_to_string(moved.join("options.txt")).unwrap() == "fov:1");
        let p = read_profiles().unwrap();
        assert_eq!(p["profiles"]["t"]["name"], "New");
        assert_eq!(p["profiles"]["t"]["gameDir"], json!(moved.to_string_lossy()));
        let links: Value = serde_json::from_str(&fs::read_to_string(std.join(LINKS_FILE)).unwrap()).unwrap();
        assert_eq!(links["installations"], json!(["New", "Other"]));

        // duplicate: links stay links, own profile, same standards
        fs::write(moved.join(".mim/own.txt"), "x").unwrap();
        assert!(duplicate_installation("New".into(), "New".into()).is_err());
        duplicate_installation("New".into(), "Copy".into()).unwrap();
        let copy = root.join("installations").join("Copy");
        assert!(copy.join("options.txt").symlink_metadata().unwrap().file_type().is_symlink());
        assert!(copy.join(".mim/own.txt").exists() && moved.join(".mim/own.txt").exists());
        let p = read_profiles().unwrap();
        let names: Vec<_> = p["profiles"].as_object().unwrap().values().map(|v| v["name"].as_str().unwrap()).collect();
        assert!(names.len() == 2 && names.contains(&"Copy"), "{names:?}");
        assert!(read_links(&std).contains(&"Copy".to_string()));

        // renaming a standard repoints links, nested and relative ones too
        fs::create_dir_all(std.join("config/fabric")).unwrap();
        fs::write(std.join("config/fabric/a.json"), "{}").unwrap();
        fs::create_dir_all(moved.join("config/fabric")).unwrap();
        symlink(std.join("config/fabric/a.json"), moved.join("config/fabric/a.json")).unwrap();
        remove_link(&copy.join("options.txt")).unwrap();
        symlink("../../standards/Base/options.txt", copy.join("options.txt")).unwrap();
        fs::create_dir_all(root.join("standards/Taken")).unwrap();
        for bad in ["Shared", "shared", "a/b", ".x", "Taken"] {
            assert!(rename_standard("Base".into(), bad.into()).is_err(), "{bad}");
        }
        assert!(rename_standard("Shared".into(), "Nope".into()).is_err());
        rename_standard("Base".into(), " PvP ".into()).unwrap();
        let pvp = root.join("standards/PvP");
        assert!(!std.exists() && read_links(&pvp).contains(&"Copy".to_string()));
        assert!(links_to(&moved.join("options.txt"), &pvp.join("options.txt")));
        assert!(links_to(&copy.join("options.txt"), &pvp.join("options.txt")));
        assert!(links_to(&moved.join("config/fabric/a.json"), &pvp.join("config/fabric/a.json")));
        // only the case changes
        rename_standard("PvP".into(), "pvp".into()).unwrap();
        assert_eq!(fs::read_to_string(moved.join("options.txt")).unwrap(), "fov:1");
        assert!(visible_children(&root.join("standards")).iter().any(|(n, _)| n == "pvp"));
        let metadata = root.join("standards/pvp").join(LINKS_FILE);
        let previous_links = fs::read(&metadata).unwrap();
        let previous_profiles = fs::read(root.join("launcher_profiles.json")).unwrap();
        let backups = root.join(".mim/profile-backups");
        fs::rename(&backups, root.join("saved-backups")).unwrap();
        fs::write(&backups, b"block launcher backup").unwrap();
        assert!(rename_installation("New".into(), "RolledBack".into()).is_err());
        assert!(moved.is_dir());
        assert!(!root.join("installations/RolledBack").exists());
        assert_eq!(fs::read(metadata).unwrap(), previous_links);
        assert_eq!(fs::read(root.join("launcher_profiles.json")).unwrap(), previous_profiles);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn pack_order_round_trip() {
        let game = std::env::temp_dir().join(format!("mim-packs-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&game).unwrap();
        fs::write(
            game.join("options.txt"),
            "fov:0.5\nresourcePacks:[\"vanilla\",\"fabric\",\"file/Old.zip\"]\nincompatibleResourcePacks:[\"file/B.zip\"]\n",
        )
        .unwrap();
        // UI order is top first; Minecraft stores bottom first, built-ins underneath
        set_packs_in(&game, &["A.zip".into(), "B.zip".into()]).unwrap();
        assert_eq!(pack_order(&game), ["vanilla", "fabric", "file/B.zip", "file/A.zip"]);
        let text = fs::read_to_string(game.join("options.txt")).unwrap();
        assert!(text.contains("fov:0.5") && text.contains("incompatibleResourcePacks:[\"file/B.zip\"]"), "{text}");
        let bad = b"resourcePacks:\xff\n";
        fs::write(game.join("options.txt"), bad).unwrap();
        assert!(set_packs_in(&game, &["C.zip".into()]).is_err());
        assert_eq!(fs::read(game.join("options.txt")).unwrap(), bad);
        fs::remove_dir_all(&game).unwrap();
    }

    #[test]
    fn neoforge_versions_map_to_game() {
        assert_eq!(neoforge_game("21.1.77"), "1.21.1");
        assert_eq!(neoforge_game("21.0.167"), "1.21");
        assert_eq!(neoforge_game("20.4.80-beta"), "1.20.4");
        assert_eq!(neoforge_game("26.1.0.12"), "26.1");
        assert_eq!(neoforge_game("26.1.2.3"), "26.1.2");
        assert_eq!(neoforge_prefix("1.21.1"), "21.1.");
        assert_eq!(neoforge_prefix("1.21"), "21.0.");
        assert_eq!(neoforge_prefix("26.1"), "26.1.0.");
        assert_eq!(parse_version_id("neoforge-21.1.77"), ("neoforge".into(), "1.21.1".into()));
    }

    #[test]
    fn forge_versions_from_maven() {
        let xml = "<version>1.20.1-47.4.5</version><version>1.20.1-47.4.29</version><version>1.20-46.0.1</version><version>1.7.10-10.13.4.1614-1.7.10</version>";
        assert_eq!(forge_list(xml, "1.20.1"), ["47.4.5", "47.4.29"]);
        assert_eq!(forge_list(xml, "1.20"), ["46.0.1"]);
        assert!(forge_list(xml, "1.7.10").is_empty());
    }

    // real Forge installer into a temp folder: cargo test forge_e2e -- --ignored
    #[test]
    #[ignore]
    fn forge_e2e() {
        for (loader, game) in [("forge", "1.20.1"), ("neoforge", "1.21.1")] {
            forge_e2e_one(loader, game);
        }
    }

    fn forge_e2e_one(loader: &str, game: &str) {
        let root = std::env::temp_dir().join(format!("mim-forge-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join("installations")).unwrap();
        fs::write(root.join("launcher_profiles.json"), r#"{"profiles":{}}"#).unwrap();
        TEST_MC_DIR.with(|d| *d.borrow_mut() = Some(root.clone()));
        let spec = InstallSpec {
            name: "Forgey".into(),
            game_version: game.into(),
            loader: loader.into(),
            loader_version: None,
            standards: vec![],
            copies: vec![],
        };
        tauri::async_runtime::block_on(create_in(spec, &Progress::new(None))).unwrap();
        let profiles = read_profiles().unwrap();
        let all = profiles["profiles"].as_object().unwrap();
        assert_eq!(all.len(), 1, "installer's own profile should be gone: {all:?}");
        let vid = all.values().next().unwrap()["lastVersionId"].as_str().unwrap().to_string();
        assert!(vid.contains("forge-") && root.join("versions").join(&vid).is_dir(), "{vid}");
        let (_, g, l) = inst_target("Forgey").unwrap();
        assert_eq!((g.as_str(), l.as_str()), (game, loader));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn mods_toml_fields() {
        let t = "modLoader=\"javafml\"\n[[mods]]\nmodId=\"create\"\nversion=\"${file.jarVersion}\"\ndisplayName=\"Create\"\n";
        assert_eq!(toml_field(t, "modId").as_deref(), Some("create"));
        assert_eq!(toml_field(t, "version"), None);
        assert_eq!(toml_field(t, "displayName").as_deref(), Some("Create"));
    }

    #[test]
    fn parses_ipv6_server_addresses() {
        assert_eq!(ping_address("[::1]:25566").unwrap(), ("::1", 25566));
        assert_eq!(ping_address("[::1]").unwrap(), ("::1", 25565));
        assert_eq!(ping_address("::1").unwrap(), ("::1", 25565));
        assert_eq!(ping_address("localhost:25566").unwrap(), ("localhost", 25566));
        for address in ["[::1", "[::1]:", "[::1]:65536", "host:port", ""] {
            assert!(ping_address(address).is_err(), "{address}");
        }
    }

    #[test]
    fn validates_fabric_profile_id_and_encodes_loader_segments() {
        assert_eq!(fabric_profile_id(&json!({"id": "fabric-loader-0.18.1-1.21.10"})).unwrap(), "fabric-loader-0.18.1-1.21.10");
        for id in ["", ".", "..", "../escape", "x/y", "x\\y"] {
            assert!(fabric_profile_id(&json!({"id": id})).is_err(), "{id}");
        }
        assert!(fabric_profile_id(&json!({"id": 123})).is_err());
        assert!(url_segment("..").is_err());
        assert_eq!(url_segment("1.2/x?y#z%").unwrap().to_string(), "1.2%2Fx%3Fy%23z%25");
    }

    #[test]
    fn mod_toml_keeps_quoted_hashes_and_stays_in_the_first_mod() {
        let metadata = [
            "displayName = 'Root name'",
            "[[mods]] # main mod",
            "displayName = \"Cool # Mod\" # comment",
            "modId = sample # comment",
            "description = '''",
            "[[other_table]]",
            "version = 'fake'",
            "A description # with hashes",
            "''' # trailing description comment",
            "authors = \"\"\"Two",
            "authors\"\"\" # trailing authors comment",
            "[[mods]]",
            "version = 'unrelated'",
        ].join("\n");
        assert_eq!(toml_field(&metadata, "modId").as_deref(), Some("sample"));
        assert_eq!(toml_field(&metadata, "displayName").as_deref(), Some("Cool # Mod"));
        assert_eq!(toml_field(&metadata, "description").as_deref(), Some("[[other_table]]\nversion = 'fake'\nA description # with hashes"));
        assert_eq!(toml_field(&metadata, "authors").as_deref(), Some("Two\nauthors"));
        assert_eq!(toml_field(&metadata, "version"), None);
    }

    #[test]
    fn log_tail_skips_partial_utf8_for_plain_and_gzip_logs() {
        use std::io::Write;
        let root = std::env::temp_dir().join(format!("mim-log-tail-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        TEST_MC_DIR.with(|d| *d.borrow_mut() = Some(root.clone()));
        let rest = "x".repeat((2 << 20) - 1);
        let contents = format!("é{rest}");
        let plain = root.join("latest.log");
        let gzip = root.join("older.log.gz");
        fs::write(&plain, &contents).unwrap();
        let mut encoder = flate2::write::GzEncoder::new(fs::File::create(&gzip).unwrap(), flate2::Compression::fast());
        encoder.write_all(contents.as_bytes()).unwrap();
        encoder.finish().unwrap();
        for log in [plain, gzip] {
            assert_eq!(read_log(log.to_string_lossy().into()).unwrap(), rest);
        }
        TEST_MC_DIR.with(|d| *d.borrow_mut() = None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn archive_entry_limits_check_actual_bytes_and_remaining_budget() {
        let root = std::env::temp_dir().join(format!("mim-cap-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let mut remaining = 5;
        assert!(copy_archive_entry(&b"abc"[..], &root.join("first"), 3, 3, &mut remaining).is_ok());
        assert_eq!(remaining, 2);
        assert!(copy_archive_entry(&b"abc"[..], &root.join("second"), 3, 5, &mut remaining).is_err());
        assert!(copy_archive_entry(&b"abc"[..], &root.join("third"), 1, 5, &mut remaining).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn mod_swap_accepts_a_case_only_filename_change() {
        let root = std::env::temp_dir().join(format!("mim-case-{}", uuid::Uuid::new_v4()));
        let mods = root.join("mods");
        fs::create_dir_all(&mods).unwrap();
        let old = mods.join("Mod.jar");
        let staged = root.join("download");
        fs::write(&old, b"previous").unwrap();
        fs::write(&staged, b"new").unwrap();
        swap_mods_and_remove(&mods, &root.join("replaced"), &[(old, staged, "mod.jar".into())], &[]).unwrap();
        assert_eq!(fs::read(mods.join("mod.jar")).unwrap(), b"new");
        assert_eq!(fs::read(root.join("replaced/Mod.jar")).unwrap(), b"previous");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn detects_and_removes_a_junction_without_removing_its_target() {
        let root = std::env::temp_dir().join(format!("mim-junction-{}", uuid::Uuid::new_v4()));
        let target = root.join("target");
        let link = root.join("link");
        fs::create_dir_all(&target).unwrap();
        junction::create(&target, &link).unwrap();
        assert!(is_link(&link));
        remove_entry(&link).unwrap();
        assert!(target.is_dir());
        junction::create(&target, &link).unwrap();
        fs::remove_dir(&target).unwrap();
        assert!(is_link(&link));
        remove_entry(&link).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn linked_options_back_up_the_target_and_reject_invalid_entries() {
        let root = std::env::temp_dir().join(format!("mim-options-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let target = root.join("original.txt");
        let link = root.join("options.txt");
        fs::write(&target, "fov:80\n").unwrap();
        symlink(&target, &link).unwrap();
        assert!(write_options_at(&link, &[("fov".into(), "90\rattack:1".into())]).is_err());
        write_options_at(&link, &[("fov".into(), "90".into())]).unwrap();
        assert!(is_link(&link));
        assert_eq!(fs::read_to_string(&target).unwrap(), "fov:90\n");
        assert_eq!(fs::read_to_string(target.with_extension("txt.bak")).unwrap(), "fov:80\n");
        assert!(!root.join("options.txt.bak").exists());
        fs::remove_file(&target).unwrap();
        assert!(read_option_entries(&link).is_err());
        assert!(write_options_at(&link, &[]).is_err());
        assert!(is_link(&link));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pings_a_fake_server() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut c, _) = listener.accept().unwrap();
            let len = read_varint(&mut c).unwrap(); // handshake
            let mut hs = vec![0; len as usize];
            c.read_exact(&mut hs).unwrap();
            let mut req = [0u8; 2]; // status request
            c.read_exact(&mut req).unwrap();
            assert_eq!(req, [1, 0]);
            let json = br#"{"version":{"name":"1.21.10"},"players":{"online":3,"max":20},"description":"\u00a7bHi"}"#;
            let mut body = vec![0x00];
            put_varint(json.len() as u32, &mut body);
            body.extend(json);
            let mut pkt = vec![];
            put_varint(body.len() as u32, &mut pkt);
            pkt.extend(body);
            c.write_all(&pkt).unwrap();
        });
        let p = ping(&format!("127.0.0.1:{port}")).unwrap();
        assert_eq!((p.online, p.max), (3, 20));
        assert_eq!(p.version, "1.21.10");
        assert_eq!(p.motd, "Hi");
    }

    #[test]
    fn motd_plain_text() {
        let v: Value = serde_json::from_str(r#"{"text":"§aHypixel ","extra":[{"text":"Network"},"!"]}"#).unwrap();
        assert_eq!(plain_text(&v), "Hypixel Network!");
    }

    // throwaway temp folder, never the real minecraft dir
    #[test]
    fn profiles_flag_move_archive_restore() {
        let mc = canon(&std::env::temp_dir()).join(format!("mim-prof-{}", uuid::Uuid::new_v4()));
        let ext = mc.join("elsewhere/Old Pack");
        for d in ["installations/Kept", "versions/1.21.10", "versions/hop-1.0", "elsewhere/Old Pack"] {
            fs::create_dir_all(mc.join(d)).unwrap();
        }
        fs::write(mc.join("versions/hop-1.0/hop-1.0.json"), r#"{"inheritsFrom":"1.21.10"}"#).unwrap();
        fs::write(ext.join("options.txt"), "fov:1").unwrap();
        let file = json!({"version": 3, "profiles": {
            "hop": {"name": "Hoplite", "lastVersionId": "hop-1.0", "type": "custom"},
            "kept": {"name": "Kept", "gameDir": mc.join("installations/Kept"), "lastVersionId": "1.21.10"},
            "old": {"name": "Old Pack", "gameDir": ext, "lastVersionId": "1.21.10"},
            "gone": {"name": "Gone", "gameDir": mc.join("nope")}
        }});
        fs::write(mc.join("launcher_profiles.json"), file.to_string()).unwrap();

        let o = list_profiles_in(&mc).unwrap();
        let get = |o: &ProfilesOverview, id: &str| {
            let p = o.profiles.iter().find(|p| p.id == id).unwrap();
            (p.shares_root, p.outside, p.missing)
        };
        assert_eq!(get(&o, "hop"), (true, false, false));
        assert_eq!(get(&o, "kept"), (false, false, false));
        assert_eq!(get(&o, "old"), (false, true, false));
        assert_eq!(get(&o, "gone"), (false, true, true));
        assert!(move_profile_in(&mc, "hop").is_err()); // root-sharing can't move

        // root-sharing archive: exports profile + its unused version, root untouched
        archive_profile_in(&mc, "hop").unwrap();
        assert!(mc.join("installations").is_dir());
        assert!(!mc.join("versions/hop-1.0").exists());
        assert!(mc.join("versions/1.21.10").exists()); // others still use it
        let o = list_profiles_in(&mc).unwrap();
        assert!(o.profiles.iter().all(|p| p.id != "hop"));
        assert_eq!(o.archived[0].versions, ["hop-1.0"]);
        assert!(!o.archived[0].moved_dir);
        restore_profile_in(&mc, "hop").unwrap();
        assert!(mc.join("versions/hop-1.0/hop-1.0.json").exists());
        assert!(!mc.join(".mim/archive/hop").exists());
        assert_eq!(read_profiles_in(&mc).unwrap()["profiles"]["hop"]["name"], "Hoplite");

        // moving into installations/, then archiving takes the folder along
        let dest = move_profile_in(&mc, "old").unwrap();
        assert_eq!(dest, mc.join("installations/Old Pack").to_string_lossy());
        assert!(!ext.exists());
        archive_profile_in(&mc, "old").unwrap();
        assert!(!Path::new(&dest).exists());
        assert!(mc.join(".mim/archive/old/game/options.txt").exists());
        restore_profile_in(&mc, "old").unwrap();
        assert_eq!(fs::read_to_string(Path::new(&dest).join("options.txt")).unwrap(), "fov:1");

        relink_profile_in(&mc, "gone", &mc.join("installations/Kept")).unwrap();
        assert!(!list_profiles_in(&mc).unwrap().profiles.iter().any(|p| p.missing));
        assert!(relink_profile_in(&mc, "gone", &mc.join("nope")).is_err());
        // every write left a backup
        assert_eq!(fs::read_dir(mc.join(".mim/profile-backups")).unwrap().count(), 6);
        fs::remove_dir_all(&mc).unwrap();
    }

    #[test]
    fn presets_use_block_textures_from_a_jar() {
        let mc = temp_root("preset-icons");
        fs::create_dir_all(mc.join("versions/1.21.10")).unwrap();
        fs::create_dir_all(mc.join("versions/fabric")).unwrap(); // no jar, skipped
        let png = |w, h, c| {
            let mut b = vec![];
            image::RgbaImage::from_pixel(w, h, image::Rgba([c, c, c, 255]))
                .write_to(&mut Cursor::new(&mut b), image::ImageFormat::Png)
                .unwrap();
            b
        };
        let jar = mc.join("versions/1.21.10/1.21.10.jar");
        let mut z = zip::ZipWriter::new(fs::File::create(&jar).unwrap());
        for (tex, data) in [("stone", png(16, 16, 120)), ("oak_leaves", png(16, 16, 255)), ("furnace_front_on", png(16, 48, 80))] {
            z.start_file(format!("assets/minecraft/textures/block/{tex}.png"), zip::write::SimpleFileOptions::default()).unwrap();
            std::io::Write::write_all(&mut z, &data).unwrap();
        }
        z.finish().unwrap();

        let names = ["Stone", "Leaves_Oak", "Furnace_On", "Chest", "../../evil", "data:image/png;base64,x"].map(String::from);
        let icons = preset_icons_in(&mc, &names);
        assert_eq!(icons.len(), 3);
        let decode = |tex: &str| image::open(mc.join(format!(".mim/preset-icons/{tex}.png"))).unwrap().to_rgba8();
        assert_eq!(decode("oak_leaves").get_pixel(0, 0).0, [0x48, 0xB5, 0x18, 255]); // tinted
        assert_eq!(decode("furnace_front_on").dimensions(), (16, 16)); // one animation frame

        // served from the cache once the jar is gone
        fs::remove_file(&jar).unwrap();
        assert_eq!(preset_icons_in(&mc, &names).len(), 3);
        fs::remove_dir_all(&mc).unwrap();
    }

    #[test]
    fn profile_icon_and_delete_guard() {
        let mc = temp_root("profile-icon");
        let inst = mc.join("installations/Pack");
        fs::create_dir_all(&inst).unwrap();
        let file = json!({"profiles": {"p": {"name": "Pack", "gameDir": inst, "icon": "Grass"}}});
        fs::write(mc.join("launcher_profiles.json"), file.to_string()).unwrap();
        let src = mc.join("art.png");
        image::RgbImage::from_pixel(300, 200, image::Rgb([90, 160, 80])).save(&src).unwrap();

        set_profile_icon_in(&mc, "p", Some(&src)).unwrap();
        let icon = list_profiles_in(&mc).unwrap().profiles[0].icon.clone().unwrap();
        assert!(icon.starts_with("data:image/png;base64,"));
        assert_eq!(image::image_dimensions(inst.join(".mim/icon.png")).unwrap(), (128, 128));
        // reusing another installation's picture passes its data URL, not a file
        assert_eq!(icon_png(Path::new(&icon)).unwrap(), fs::read(inst.join(".mim/icon.png")).unwrap());
        set_profile_icon_in(&mc, "p", None).unwrap();
        assert!(list_profiles_in(&mc).unwrap().profiles[0].icon.is_none());
        assert!(!inst.join(".mim/icon.png").exists());
        assert!(set_profile_icon_in(&mc, "nope", Some(&src)).is_err());

        // a live profile can't be deleted, nor can a path escape the archive
        assert!(delete_archived_profile_in(&mc, "p").is_err());
        assert!(delete_archived_profile_in(&mc, "..").is_err());
        assert!(delete_archived_profile_in(&mc, "a\\..\\..").is_err());
        assert!(inst.is_dir());
        fs::remove_dir_all(&mc).unwrap();
    }

    #[test]
    fn removing_entries_keeps_or_drops_links() {
        let root = temp_root("remove-entries");
        let (std, a) = (root.join("std"), root.join("a"));
        fs::create_dir_all(std.join("config")).unwrap();
        fs::create_dir_all(&a).unwrap();
        fs::write(std.join("config/x.json"), "x").unwrap();
        fs::write(std.join("options.txt"), "o").unwrap();
        symlink(std.join("options.txt"), a.join("options.txt")).unwrap();
        symlink(std.join("config"), a.join("config")).unwrap();
        let opt = (std.join("options.txt"), "options.txt".to_string());
        let inner = (std.join("config/x.json"), "config/x.json".to_string());

        // a file seen through a whole linked folder just follows that folder
        free_entries(&[a.clone()], &[inner.clone()], false).unwrap();
        assert!(a.join("config").is_symlink());
        // leaving a copy of it: that file turns real, the rest stay linked
        fs::write(std.join("config/y.json"), "y").unwrap();
        free_entries(&[a.clone()], &[inner], true).unwrap();
        assert!(!a.join("config").is_symlink() && !a.join("config/x.json").is_symlink());
        assert_eq!(fs::read_to_string(a.join("config/x.json")).unwrap(), "x");
        assert!(links_to(&a.join("config/y.json"), &std.join("config/y.json")));
        assert!(!a.join(".config.mim-expand").exists());

        free_entries(&[a.clone()], &[opt.clone()], false).unwrap();
        assert!(a.join("options.txt").symlink_metadata().is_err());
        assert!(std.join("options.txt").exists());
        symlink(std.join("options.txt"), a.join("options.txt")).unwrap();
        free_entries(&[a.clone()], &[opt], true).unwrap();
        assert!(!a.join("options.txt").is_symlink());
        assert_eq!(fs::read_to_string(a.join("options.txt")).unwrap(), "o");

        let v = |x: &[&str]| x.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            shared_without(&v(&["saves", "config"]), &v(&["config/a"]), &v(&["saves", "config/a", "config/b"])),
            v(&["saves", "config/b"])
        );
        assert_eq!(shared_without(&v(&["saves", "logs"]), &v(&["logs"]), &[]), v(&["saves"]));
        fs::remove_dir_all(&root).unwrap();
    }

    fn temp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("mim-{tag}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        fs::canonicalize(root).unwrap()
    }

    #[test]
    fn linked_files_change_only_the_link() {
        let root = temp_root("link-entry");
        let (std, a, b) = (root.join("standards/Base/mods"), root.join("installations/A/mods"), root.join("installations/B/mods"));
        for d in [&std, &a, &b] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(std.join("x.jar"), "jar").unwrap();
        symlink(std.join("x.jar"), a.join("x.jar")).unwrap();
        symlink(std.join("x.jar"), b.join("x.jar")).unwrap();

        let link = a.join("x.jar").to_string_lossy().to_string();
        assert_eq!(entry_inside(&root, &link).unwrap(), a.join("x.jar"));
        assert!(shared_with_in(&root, &[link.clone()], false).is_empty());
        assert_eq!(shared_with_in(&root, &[link.clone()], true), vec!["B".to_string()]);

        // on/off is shared: the original and every link move together
        let off = toggle_entry(&root, entry_inside(&root, &link).unwrap()).unwrap();
        assert!(Path::new(&off).ends_with("A/mods/x.jar.disabled"));
        assert!(std.join("x.jar.disabled").is_file() && !std.join("x.jar").exists());
        for d in [&a, &b] {
            assert!(d.join("x.jar.disabled").exists() && d.join("x.jar").symlink_metadata().is_err());
        }
        toggle_entry(&root, entry_inside(&root, &off).unwrap()).unwrap();
        assert!(std.join("x.jar").is_file() && a.join("x.jar").exists() && b.join("x.jar").exists());

        // Toggling the Standard's original reaches the same linked consumers.
        toggle_entry(&root, std.join("x.jar")).unwrap();
        assert!(a.join("x.jar.disabled").exists() && b.join("x.jar.disabled").exists());
        toggle_entry(&root, std.join("x.jar.disabled")).unwrap();

        // a link 0.1.3 turned off alone comes back without touching the original
        fs::rename(a.join("x.jar"), a.join("x.jar.disabled")).unwrap();
        let alone = a.join("x.jar.disabled");
        toggle_entry(&root, alone).unwrap();
        assert!(a.join("x.jar").exists() && std.join("x.jar").is_file() && b.join("x.jar").exists());
        assert!(entry_inside(&root, "/etc/hosts").is_err());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn shared_mods_follow_the_newest_version() {
        let v = |g: &str, l: &str| (g.to_string(), l.to_string());
        let newest = |own: (String, String), all: &[(String, String)]| newest_version(own.0, own.1, all.to_vec());
        // numbers, not text: 1.21.10 is newer than 1.21.4
        let group = [v("1.21.4", "fabric"), v("1.21.10", "fabric")];
        assert_eq!(newest(v("1.21.4", "fabric"), &group), v("1.21.10", "fabric"));
        // vanilla never loads mods, even on a newer version
        assert_eq!(newest(v("1.21.11", "vanilla"), &[v("1.21.11", "vanilla"), v("1.21.4", "fabric")]), v("1.21.4", "fabric"));
        assert_eq!(newest(v("1.21.4", "vanilla"), &[v("1.21.4", "vanilla")]), v("1.21.4", "vanilla"));
        // same version on two loaders: this installation's loader wins
        assert_eq!(newest(v("1.21.4", "quilt"), &[v("1.21.4", "fabric"), v("1.21.4", "quilt")]), v("1.21.4", "quilt"));
    }

    #[test]
    fn removal_in_a_shared_folder_hits_the_shared_item() {
        let root = temp_root("release-item");
        let saves = root.join("saves");
        fs::create_dir_all(saves.join("W")).unwrap();
        fs::create_dir_all(saves.join("Solo")).unwrap();
        for i in ["A", "B"] {
            fs::create_dir_all(root.join("installations").join(i)).unwrap();
            symlink(&saves, root.join("installations").join(i).join("saves")).unwrap();
        }
        let (a, b) = (root.join("installations/A/saves"), root.join("installations/B/saves"));
        let at = |p: PathBuf| p.to_string_lossy().to_string();
        assert_eq!(shared_with_in(&root, &[at(saves.join("W"))], false), vec!["A".to_string(), "B".to_string()]);

        // through either side it's the one shared world, and the folder links stay
        assert_eq!(release_item(&root, &at(a.join("W"))).unwrap(), saves.join("W"));
        assert_eq!(release_item(&root, &at(saves.join("W"))).unwrap(), saves.join("W"));
        assert!(a.is_symlink() && b.is_symlink());

        // a link to just one item: removing the original takes the link with it
        let own = root.join("installations/C/saves");
        fs::create_dir_all(&own).unwrap();
        symlink(saves.join("Solo"), own.join("Solo")).unwrap();
        release_item(&root, &at(saves.join("Solo"))).unwrap();
        assert!(own.join("Solo").symlink_metadata().is_err() && saves.join("Solo").is_dir());

        // removing that link on its own leaves the original
        symlink(saves.join("Solo"), own.join("Solo")).unwrap();
        assert_eq!(release_item(&root, &at(own.join("Solo"))).unwrap(), canon(&own).join("Solo"));
        assert!(saves.join("Solo").is_dir());
        assert!(shared_with_in(&root, &[at(own.join("Solo"))], false).is_empty());

        // a link inside the shared folder is one entry for everyone sharing it
        symlink(saves.join("Solo"), saves.join("Alias")).unwrap();
        assert_eq!(shared_with_in(&root, &[at(a.join("Alias"))], false), vec!["B".to_string(), "the Minecraft folder".to_string()]);
        assert_eq!(release_item(&root, &at(a.join("Alias"))).unwrap(), saves.join("Alias"));
        assert!(saves.join("Solo").is_dir());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn shared_folders_name_who_else_is_affected() {
        let root = temp_root("shared-with");
        let std = root.join("standards/Base/mods");
        fs::create_dir_all(&std).unwrap();
        fs::write(std.join("x.jar"), "jar").unwrap();
        for i in ["A", "B"] {
            fs::create_dir_all(root.join("installations").join(i)).unwrap();
            symlink(&std, root.join("installations").join(i).join("mods")).unwrap();
        }
        let via = |i: &str| root.join("installations").join(i).join("mods/x.jar").to_string_lossy().to_string();
        assert_eq!(shared_with_in(&root, &[via("A")], false), vec!["B".to_string()]);
        remove_link(&root.join("installations/B/mods")).unwrap();
        assert_eq!(shared_with_in(&root, &[via("A")], false), vec!["the linked standard".to_string()]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn server_round_trip_preserves_opaque_tags_and_refuses_damaged_lists() {
        let root = temp_root("server-extra");
        let cur = root.join("servers.dat");
        let old = root.join("servers.dat_old");
        let metadata = Tag::Compound(vec![(b"acceptedCodeOfConduct".to_vec(), Tag::Raw(3, 42i32.to_be_bytes().to_vec()))]);
        let mut raw = vec![];
        nbt_write(&mut raw, &metadata);
        let s = Server {
            name: "Old".into(), ip: "local".into(), icon: None, accept_textures: None, hidden: true,
            original_nbt: Some(base64::engine::general_purpose::STANDARD.encode(raw)),
        };
        let original = servers_nbt(&[s]);
        fs::write(&cur, &original).unwrap();
        let mut servers = read_servers(&cur);
        servers[0].name = "New".into();
        store_servers(&root, &servers).unwrap();
        let raw = fs::read(&cur).unwrap();
        let parsed = nbt_root(&raw).unwrap();
        assert_eq!(parsed["servers"][0]["acceptedCodeOfConduct"], 42);
        assert_eq!(parsed["servers"][0]["hidden"], 1);

        fs::write(&cur, b"damaged").unwrap();
        assert!(store_servers(&root, &servers).is_err());
        assert_eq!(fs::read(&old).unwrap(), original);
        restore_servers_in(&root).unwrap();
        assert_eq!(fs::read(&cur).unwrap(), original);
        assert_eq!(fs::read(&old).unwrap(), original);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn server_backup_replaces_a_link_without_touching_its_target() {
        let root = temp_root("server-backup-link");
        let shared = root.join("shared.dat");
        let old = root.join("servers.dat_old");
        let cur = root.join("servers.dat");
        let s = |name: &str| Server {
            name: name.into(), ip: "local".into(), icon: None, accept_textures: None, hidden: false, original_nbt: None,
        };
        let original = servers_nbt(&[s("Shared")]);
        fs::write(&shared, &original).unwrap();
        symlink(&shared, &old).unwrap();
        let private = servers_nbt(&[s("Private")]);
        fs::write(&cur, &private).unwrap();
        store_servers(&root, &[s("Edited")]).unwrap();
        assert_eq!(fs::read(&shared).unwrap(), original);
        assert_eq!(fs::read(&old).unwrap(), private);
        assert!(!old.is_symlink());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn modpack_layers_and_existing_data_are_preserved() {
        use std::io::Write;
        let root = temp_root("pack-transaction");
        let pack = root.join("pack.zip");
        let mut writer = zip::ZipWriter::new(fs::File::create(&pack).unwrap());
        for (name, data) in [
            ("modrinth.index.json", r#"{"files":[]}"#),
            ("client-overrides/config/a.txt", "client"),
            ("overrides/config/a.txt", "general"),
            ("overrides/config/b.txt", "other"),
        ] {
            writer.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            writer.write_all(data.as_bytes()).unwrap();
        }
        writer.finish().unwrap();
        let game = root.join("instance");
        fs::create_dir(&game).unwrap();
        let (_, layers) = read_pack_layers(&pack, &root).unwrap();
        let inputs = layers.into_values().flatten().collect();
        fs::create_dir(game.join("config")).unwrap();
        fs::write(game.join("config/b.txt"), "keep").unwrap();
        assert!(publish_pack(&game, &inputs).is_err());
        assert!(!game.join("config/a.txt").exists());
        assert_eq!(fs::read_to_string(game.join("config/b.txt")).unwrap(), "keep");
        fs::remove_file(game.join("config/b.txt")).unwrap();
        publish_pack(&game, &inputs).unwrap();
        assert_eq!(fs::read_to_string(game.join("config/a.txt")).unwrap(), "client");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn snapshot_upgrade_excludes_older_releases() {
        let manifest = || [("future", "release"), ("snapshot", "snapshot"), ("old", "release")]
            .into_iter().map(|(id, kind)| GameVersion { id: id.into(), kind: kind.into() }).collect();
        assert_eq!(newer_releases(manifest(), "snapshot").unwrap(), ["future"]);
        assert!(newer_releases(manifest(), "unknown").is_err());
    }

    #[test]
    fn server_restore_keeps_the_link() {
        let root = temp_root("servers");
        let (inst, std) = (root.join("inst"), root.join("std"));
        fs::create_dir_all(&inst).unwrap();
        fs::create_dir_all(&std).unwrap();
        let make_list = |name: &str| servers_nbt(&[Server {
            name: name.into(), ip: "local".into(), icon: None, accept_textures: None,
            hidden: false, original_nbt: None,
        }]);
        let now = make_list("now");
        let before = make_list("before");
        fs::write(std.join("servers.dat"), &now).unwrap();
        symlink(std.join("servers.dat"), inst.join("servers.dat")).unwrap();
        fs::write(inst.join("servers.dat_old"), &before).unwrap();
        restore_servers_in(&inst).unwrap();
        assert!(inst.join("servers.dat").is_symlink());
        assert_eq!(fs::read(std.join("servers.dat")).unwrap(), before);
        assert_eq!(fs::read(inst.join("servers.dat_old")).unwrap(), now);
        assert!(!inst.join("servers.dat_mim_swap").exists() && !std.join("servers.dat_mim_swap").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn failed_import_and_backup_leave_nothing_broken() {
        let root = temp_root("failed-copy");
        let (world, saves) = (root.join("src/W"), root.join("saves"));
        fs::create_dir_all(&world).unwrap();
        fs::write(world.join("level.dat"), "x").unwrap();
        symlink(root.join("missing"), world.join("broken")).unwrap();
        assert!(import_world_into(&saves, &world.to_string_lossy()).is_err());
        assert_eq!(fs::read_dir(&saves).unwrap().count(), 0);

        let dest = root.join("backup.zip");
        fs::write(&dest, "older backup").unwrap();
        assert!(zip_dir(&world, &dest).is_err());
        assert_eq!(fs::read_to_string(&dest).unwrap(), "older backup");
        assert!(!root.join("backup.zip.part").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn mod_swap_is_all_or_nothing() {
        let root = temp_root("swap");
        let (mods, staging, replaced) = (root.join("mods"), root.join("staging"), root.join("replaced"));
        fs::create_dir_all(&mods).unwrap();
        fs::create_dir_all(&staging).unwrap();
        for (n, v) in [("a-1.jar", "a1"), ("b-1.jar", "b1"), ("taken.jar", "keep")] {
            fs::write(mods.join(n), v).unwrap();
        }
        fs::write(staging.join("a-2.jar"), "a2").unwrap();
        fs::write(staging.join("taken.jar"), "new").unwrap();
        let clash = vec![
            (mods.join("a-1.jar"), staging.join("a-2.jar"), "a-2.jar".to_string()),
            (mods.join("b-1.jar"), staging.join("taken.jar"), "taken.jar".to_string()),
        ];
        assert!(swap_mods(&mods, &replaced, &clash).is_err());
        assert_eq!(fs::read_to_string(mods.join("taken.jar")).unwrap(), "keep");
        assert!(mods.join("a-1.jar").exists() && !mods.join("a-2.jar").exists());

        // a staged jar went missing: the first swap has to come back
        fs::remove_file(staging.join("taken.jar")).unwrap();
        let gone = vec![clash[0].clone(), (mods.join("b-1.jar"), staging.join("gone.jar"), "b-2.jar".to_string())];
        assert!(swap_mods(&mods, &replaced, &gone).is_err());
        assert!(mods.join("a-1.jar").exists() && mods.join("b-1.jar").exists());
        assert!(staging.join("a-2.jar").exists() && !mods.join("a-2.jar").exists());

        let ok = vec![clash[0].clone()];
        let moves = swap_mods(&mods, &replaced, &ok).unwrap();
        assert!(mods.join("a-2.jar").exists() && replaced.join("a-1.jar").exists());
        assert!(undo_moves(&moves));
        assert!(mods.join("a-1.jar").exists() && staging.join("a-2.jar").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn failed_archive_puts_everything_back() {
        let mc = temp_root("archive-fail");
        let game = mc.join("installations/Solo");
        fs::create_dir_all(&game).unwrap();
        fs::write(game.join("options.txt"), "fov:1").unwrap();
        fs::create_dir_all(mc.join("versions/solo-1")).unwrap();
        let file = json!({"profiles": {"p1": {"name": "Solo", "gameDir": game.to_string_lossy(), "lastVersionId": "solo-1"}}});
        fs::write(mc.join("launcher_profiles.json"), file.to_string()).unwrap();
        // a file where the backups folder goes makes the final write fail
        fs::create_dir_all(mc.join(".mim")).unwrap();
        fs::write(mc.join(".mim/profile-backups"), "").unwrap();

        assert!(archive_profile_in(&mc, "p1").is_err());
        assert!(game.join("options.txt").is_file() && mc.join("versions/solo-1").is_dir());
        assert!(!archive_dir(&mc, "p1").unwrap().exists());
        fs::remove_dir_all(&mc).unwrap();
    }

    #[test]
    fn options_keep_colons_in_values() {
        let o = parse_options("fov:0.5\nresourcePacks:[\"file/a:b.zip\"]\n\n");
        assert_eq!(o[1], ("resourcePacks".into(), "[\"file/a:b.zip\"]".into()));
        assert_eq!(o.len(), 2);
    }

    #[test]
    fn merge_partial_shared_folder_keeps_existing_links() {
        let root = temp_root("merge-partial");
        let (own, shared) = (root.join("inst/saves"), root.join("saves"));
        fs::create_dir_all(shared.join("World")).unwrap();
        fs::write(shared.join("World/level.dat"), "shared").unwrap();
        fs::create_dir_all(own.join("Mine")).unwrap();
        fs::write(own.join("Mine/level.dat"), "mine").unwrap();
        symlink(shared.join("World"), own.join("World")).unwrap();

        let mut moves = vec![];
        let renamed = merge_children(&own, &shared, "A", &mut moves).unwrap();
        assert!(renamed.is_empty(), "{renamed:?}");
        assert!(!shared.join("World (A)").exists());
        assert_eq!(fs::read_to_string(shared.join("World/level.dat")).unwrap(), "shared");
        assert_eq!(fs::read_to_string(shared.join("Mine/level.dat")).unwrap(), "mine");
        assert_eq!(moves.len(), 1);
        assert!(is_link(&own.join("World")));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn copy_entry_expands_other_linked_folder() {
        let root = temp_root("copy-other-folder");
        TEST_MC_DIR.with(|d| *d.borrow_mut() = Some(root.clone()));
        let (std_a, std_b, inst) = (root.join("std_a/config"), root.join("std_b/config"), root.join("inst"));
        fs::create_dir_all(&std_a).unwrap();
        fs::create_dir_all(&std_b).unwrap();
        fs::create_dir_all(&inst).unwrap();
        fs::write(std_a.join("a.json"), "a").unwrap();
        fs::write(std_a.join("b.json"), "b").unwrap();
        fs::write(std_b.join("a.json"), "a").unwrap();
        symlink(&std_a, inst.join("config")).unwrap();

        copy_entry(&inst, &std_b.join("a.json"), "config/a.json").unwrap();
        assert!(!is_link(&inst.join("config")));
        assert!(!is_link(&inst.join("config/a.json")));
        assert_eq!(fs::read_to_string(inst.join("config/a.json")).unwrap(), "a");
        assert!(links_to(&inst.join("config/b.json"), &std_a.join("b.json")));
        TEST_MC_DIR.with(|d| *d.borrow_mut() = None);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn import_world_keeps_dots_in_folder_names_and_sanitizes_hidden_names() {
        let root = temp_root("import-dots");
        let saves = root.join("saves");
        let dot_world = root.join("src/Survival 1.21.4");
        fs::create_dir_all(&dot_world).unwrap();
        fs::write(dot_world.join("level.dat"), "lvl").unwrap();
        assert_eq!(
            import_world_into(&saves, &dot_world.to_string_lossy()).unwrap(),
            "Survival 1.21.4"
        );
        assert!(saves.join("Survival 1.21.4/level.dat").is_file());

        let hidden_world = root.join("src/.secret");
        fs::create_dir_all(&hidden_world).unwrap();
        fs::write(hidden_world.join("level.dat"), "lvl").unwrap();
        let imported = import_world_into(&saves, &hidden_world.to_string_lossy()).unwrap();
        assert!(!imported.starts_with('.'));
        assert_eq!(imported, "secret");
        assert!(saves.join("secret/level.dat").is_file());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn add_to_standard_merge_rejects_nested_and_linked_folders() {
        let root = temp_root("add-linked-guards");
        let inst = root.join("installations/Alpha");
        let std = root.join("standards/Pack");
        fs::create_dir_all(std.join("saves/World1")).unwrap();
        fs::write(std.join("saves/World1/level.dat"), "keep").unwrap();
        fs::create_dir_all(&inst).unwrap();
        symlink(std.join("saves"), inst.join("saves")).unwrap();
        TEST_MC_DIR.with(|d| *d.borrow_mut() = Some(root.clone()));

        let err = add_to_standard("Pack".into(), Some("Alpha".into()), vec!["saves/World1".into()], false, true);
        assert!(err.is_err());
        assert!(!std.join("saves/World1").is_symlink());
        assert_eq!(fs::read_to_string(std.join("saves/World1/level.dat")).unwrap(), "keep");

        // Linked destination folder in the standard cannot be merged into either.
        let other = root.join("other_saves");
        fs::create_dir_all(&other).unwrap();
        symlink(&other, std.join("other")).unwrap();
        fs::create_dir_all(inst.join("other")).unwrap();
        fs::write(inst.join("other/data.txt"), "own").unwrap();
        assert!(add_to_standard("Pack".into(), Some("Alpha".into()), vec!["other".into()], false, true).is_err());
        assert_eq!(fs::read_to_string(inst.join("other/data.txt")).unwrap(), "own");

        fs::create_dir_all(inst.join("config")).unwrap();
        fs::create_dir_all(std.join("config")).unwrap();
        fs::write(inst.join("config/mod.json"), "{}").unwrap();
        assert!(add_to_standard("Pack".into(), Some("Alpha".into()), vec!["config".into(), "config/mod.json".into()], true, true).is_err());
        assert_eq!(fs::read_to_string(inst.join("config/mod.json")).unwrap(), "{}");
        assert!(!std.join("config/mod.json").exists());

        TEST_MC_DIR.with(|d| *d.borrow_mut() = None);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn set_shader_follows_symlinked_config_and_backs_up_target() {
        let root = temp_root("shader-link");
        let (std, inst) = (root.join("standards/Pack"), root.join("installations/Alpha"));
        fs::create_dir_all(std.join("config")).unwrap();
        fs::create_dir_all(inst.join("config")).unwrap();
        fs::write(std.join("config/iris.properties"), "enableShaders=false\n").unwrap();
        symlink(std.join("config/iris.properties"), inst.join("config/iris.properties")).unwrap();

        set_shader_in(&inst, Some("Complementary.zip")).unwrap();
        assert!(inst.join("config/iris.properties").is_symlink());
        assert!(!inst.join("config/iris.properties.bak").exists());
        assert!(std.join("config/iris.properties.bak").is_file());
        assert_eq!(active_shader(&std).as_deref(), Some("Complementary.zip"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn move_profile_rejects_minecraft_ancestor() {
        let root = temp_root("move-ancestor");
        let mc = root.join("mc");
        fs::create_dir_all(&mc).unwrap();
        fs::write(
            mc.join("launcher_profiles.json"),
            json!({"profiles": {"p1": {"name": "RootParent", "gameDir": root.to_string_lossy()}}}).to_string(),
        )
        .unwrap();
        assert!(move_profile_in(&mc, "p1").is_err());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn unlink_standard_detaches_partial_folder_links() {
        let root = temp_root("unlink-partial");
        let inst = root.join("installations/Alpha");
        fs::create_dir_all(root.join("saves/World1")).unwrap();
        fs::write(root.join("saves/World1/level.dat"), "lvl").unwrap();
        fs::create_dir_all(inst.join("saves")).unwrap();
        symlink(root.join("saves/World1"), inst.join("saves/World1")).unwrap();
        TEST_MC_DIR.with(|d| *d.borrow_mut() = Some(root.clone()));

        unlink_standard(SHARED.into(), "Alpha".into(), true, Some(vec!["Shared/saves".into()])).unwrap();
        assert!(!is_link(&inst.join("saves/World1")));
        assert_eq!(fs::read_to_string(inst.join("saves/World1/level.dat")).unwrap(), "lvl");

        TEST_MC_DIR.with(|d| *d.borrow_mut() = None);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn remove_from_standard_preserves_archived_installation_copies() {
        let root = temp_root("remove-archived");
        let std = root.join("standards/Pack");
        let arch = root.join(".mim/archive/p1/game");
        fs::create_dir_all(&std).unwrap();
        fs::create_dir_all(&arch).unwrap();
        fs::write(std.join("options.txt"), "fov:0.5\n").unwrap();
        symlink(std.join("options.txt"), arch.join("options.txt")).unwrap();
        TEST_MC_DIR.with(|d| *d.borrow_mut() = Some(root.clone()));

        remove_from_standard("Pack".into(), vec!["Pack/options.txt".into()], true).unwrap();
        assert!(!std.join("options.txt").exists());
        assert!(!is_link(&arch.join("options.txt")));
        assert_eq!(fs::read_to_string(arch.join("options.txt")).unwrap(), "fov:0.5\n");

        TEST_MC_DIR.with(|d| *d.borrow_mut() = None);
        fs::remove_dir_all(&root).unwrap();
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .register_asynchronous_uri_scheme_protocol("thumb", |_ctx, req, responder| {
            let path = req.uri().path().to_string();
            tauri::async_runtime::spawn_blocking(move || {
                let res = tauri::http::Response::builder()
                    .header("Access-Control-Allow-Origin", "*") // lets the viewer read pixels for its palette
                    .header("Cache-Control", "max-age=31536000");
                responder.respond(match screenshot_thumb(&path) {
                    Ok(bytes) => res.header("Content-Type", "image/jpeg").body(bytes),
                    Err(e) => res.status(404).body(e.into_bytes()),
                }
                .unwrap());
            });
        })
        .setup(|app| {
            // screenshots load straight from disk, but only from the minecraft folder
            use tauri::Manager;
            let _ = app.asset_protocol_scope().allow_directory(mc_dir(), true);
            // the page shows the hidden window once it has painted; if it never
            // does (a script error), show it anyway rather than run invisibly
            if let Some(w) = app.get_webview_window("main") {
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(3));
                    let _ = w.show();
                });
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            list_installations,
            list_game_versions,
            list_loader_versions,
            create_installation,
            merge_shared,
            list_standards,
            ensure_standards_dir,
            create_standard,
            delete_standard,
            rename_standard,
            link_standard,
            unlink_standard,
            link_states,
            entry_children,
            standard_has,
            link_folder,
            share_config,
            add_to_standard,
            remove_from_standard,
            copy_standard,
            list_items,
            adopt_text,
            scan_linkables,
            link_target_revision,
            adopt_file,
            set_custom_icon,
            delete_installation,
            rename_installation,
            duplicate_installation,
            reveal_path,
            open_launcher,
            minecraft_dir,
            list_logs,
            sort_logs,
            read_log,
            purge_logs,
            folder_overview,
            list_saves,
            world_details,
            options_sources,
            read_options,
            write_options,
            list_servers,
            write_servers,
            set_server_archived,
            set_servers_archived,
            delete_archived_server,
            restore_servers_backup,
            ping_server,
            import_world,
            backup_world,
            trash_item,
            shared_with,
            list_mods,
            toggle_mod,
            add_mods,
            resolve_link,
            import_links,
            update_mods,
            scan_upgrade,
            upgrade_installation,
            set_loader_version,
            list_config,
            read_config,
            write_config,
            write_merged,
            diff_sources,
            list_packs,
            set_packs,
            add_packs,
            list_screenshots,
            list_shaders,
            set_shader,
            add_shaders,
            shader_gallery,
            purge_cache,
            list_profiles,
            relink_profile,
            move_profile,
            archive_profile,
            restore_profile,
            set_profile_icon,
            delete_archived_profile
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
