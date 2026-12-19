//! Steam library import: writes non-Steam game shortcuts into every (or the
//! chosen) Steam account's `userdata/<id>/config/shortcuts.vdf`, adds grid
//! artwork, and restarts Steam so the changes show up.

use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{bail, Context, Result};
use serde::Serialize;

use crate::config::Settings;

// ------------------------------------------------------------------ binary VDF

#[derive(Debug, Clone, PartialEq)]
pub enum Vdf {
    Map(Vec<(String, Vdf)>),
    Str(String),
    Int(i32),
}

impl Vdf {
    fn get(&self, k: &str) -> Option<&Vdf> {
        match self {
            Vdf::Map(m) => m.iter().find(|(key, _)| key.eq_ignore_ascii_case(k)).map(|(_, v)| v),
            _ => None,
        }
    }
    fn str(&self, k: &str) -> Option<&str> {
        match self.get(k)? {
            Vdf::Str(s) => Some(s),
            _ => None,
        }
    }
    fn int(&self, k: &str) -> Option<i32> {
        match self.get(k)? {
            Vdf::Int(i) => Some(*i),
            _ => None,
        }
    }
}

fn read_cstr(b: &[u8], i: &mut usize) -> Result<String> {
    let end = b[*i..].iter().position(|&c| c == 0).context("unterminated string in shortcuts.vdf")?;
    let s = String::from_utf8_lossy(&b[*i..*i + end]).to_string();
    *i += end + 1;
    Ok(s)
}

fn parse_map(b: &[u8], i: &mut usize) -> Result<Vec<(String, Vdf)>> {
    let mut out = vec![];
    loop {
        let t = *b.get(*i).context("truncated shortcuts.vdf")?;
        *i += 1;
        match t {
            0x08 => return Ok(out),
            0x00 => {
                let k = read_cstr(b, i)?;
                out.push((k, Vdf::Map(parse_map(b, i)?)));
            }
            0x01 => {
                let k = read_cstr(b, i)?;
                out.push((k, Vdf::Str(read_cstr(b, i)?)));
            }
            0x02 => {
                let k = read_cstr(b, i)?;
                let v = i32::from_le_bytes(b.get(*i..*i + 4).context("truncated int")?.try_into()?);
                *i += 4;
                out.push((k, Vdf::Int(v)));
            }
            0x07 => {
                // 64-bit int: keep as two halves is lossy; Steam does not use it here.
                let k = read_cstr(b, i)?;
                let v = i64::from_le_bytes(b.get(*i..*i + 8).context("truncated int64")?.try_into()?);
                *i += 8;
                out.push((k, Vdf::Int(v as i32)));
            }
            other => bail!("unknown VDF type 0x{other:02x}"),
        }
    }
}

pub fn parse(b: &[u8]) -> Result<Vdf> {
    if b.is_empty() {
        return Ok(Vdf::Map(vec![("shortcuts".into(), Vdf::Map(vec![]))]));
    }
    let mut i = 0;
    Ok(Vdf::Map(parse_map(b, &mut i)?))
}

fn write_map(m: &[(String, Vdf)], out: &mut Vec<u8>) {
    for (k, v) in m {
        match v {
            Vdf::Map(inner) => {
                out.push(0x00);
                out.extend(k.as_bytes());
                out.push(0);
                write_map(inner, out);
            }
            Vdf::Str(s) => {
                out.push(0x01);
                out.extend(k.as_bytes());
                out.push(0);
                out.extend(s.as_bytes());
                out.push(0);
            }
            Vdf::Int(n) => {
                out.push(0x02);
                out.extend(k.as_bytes());
                out.push(0);
                out.extend(n.to_le_bytes());
            }
        }
    }
    out.push(0x08);
}

pub fn write(v: &Vdf) -> Vec<u8> {
    let mut out = vec![];
    if let Vdf::Map(m) = v {
        write_map(m, &mut out);
    }
    out
}

// ------------------------------------------------------------------ Steam paths

pub fn steam_root(s: &Settings) -> Option<PathBuf> {
    if !s.steam.steam_path.trim().is_empty() {
        return Some(PathBuf::from(s.steam.steam_path.trim()));
    }
    detect_steam_root()
}

#[cfg(windows)]
fn detect_steam_root() -> Option<PathBuf> {
    use winreg::{enums::HKEY_CURRENT_USER, RegKey};
    if let Ok(k) = RegKey::predef(HKEY_CURRENT_USER).open_subkey(r"Software\Valve\Steam") {
        if let Ok(p) = k.get_value::<String, _>("SteamPath") {
            let p = PathBuf::from(p.replace('/', "\\"));
            if p.exists() {
                return Some(p);
            }
        }
    }
    [r"C:\Program Files (x86)\Steam", r"C:\Program Files\Steam"].iter().map(PathBuf::from).find(|p| p.exists())
}

#[cfg(not(windows))]
fn detect_steam_root() -> Option<PathBuf> {
    let home = directories::BaseDirs::new()?.home_dir().to_path_buf();
    [
        home.join(".steam/steam"),
        home.join(".local/share/Steam"),
        home.join(".var/app/com.valvesoftware.Steam/.local/share/Steam"),
        home.join(".var/app/com.valvesoftware.Steam/data/Steam"),
    ]
    .into_iter()
    .find(|p| p.join("userdata").exists())
}

#[derive(Serialize, Clone, Debug)]
pub struct SteamUser {
    pub id: String,
    pub name: Option<String>,
}

pub fn users(s: &Settings) -> Vec<SteamUser> {
    let Some(root) = steam_root(s) else { return vec![] };
    let mut out = vec![];
    if let Ok(rd) = fs::read_dir(root.join("userdata")) {
        for e in rd.flatten() {
            let id = e.file_name().to_string_lossy().to_string();
            if id == "0" || id == "ac" || !id.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            // persona name from localconfig.vdf (text VDF): "PersonaName"  "x"
            let name = fs::read_to_string(e.path().join("config/localconfig.vdf"))
                .ok()
                .and_then(|t| regex::Regex::new(r#""PersonaName"\s+"([^"]*)""#).ok()?.captures(&t).map(|c| c[1].to_string()));
            out.push(SteamUser { id, name });
        }
    }
    out
}

fn target_users(s: &Settings) -> Vec<String> {
    if !s.steam.user_ids.is_empty() {
        return s.steam.user_ids.clone();
    }
    users(s).into_iter().map(|u| u.id).collect()
}

// ------------------------------------------------------------------ process control

fn steam_process_running() -> bool {
    // Inside a Flatpak the sandbox can't see host processes: ask the host.
    if let Some(r) = crate::sandbox::host_process_running(&["steam"]) {
        return r;
    }
    let mut sys = sysinfo::System::new();
    sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
    sys.processes().values().any(|p| {
        let n = p.name().to_string_lossy().to_lowercase();
        n == "steam.exe" || n == "steam"
    })
}

/// Command that runs Steam with `arg`: steam.exe on Windows, the Flatpak Steam
/// when that's the install we write to, otherwise `steam` on the host.
fn steam_command(root: &Path, arg: &str) -> std::process::Command {
    if cfg!(windows) {
        let mut c = std::process::Command::new(root.join("steam.exe"));
        c.arg(arg);
        return c;
    }
    let mut c = if root.to_string_lossy().contains("com.valvesoftware.Steam") {
        let mut c = crate::sandbox::host("flatpak");
        c.args(["run", "com.valvesoftware.Steam"]);
        c
    } else {
        crate::sandbox::host("steam")
    };
    c.arg(arg);
    c
}

/// Returns true if Steam was running (and has been closed).
async fn close_steam(root: &Path) -> Result<bool> {
    if !steam_process_running() {
        return Ok(false);
    }
    let _ = steam_command(root, "-shutdown").spawn();
    for _ in 0..60 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if !steam_process_running() {
            tokio::time::sleep(Duration::from_secs(1)).await;
            return Ok(true);
        }
    }
    bail!("Steam did not close within 30 seconds; close it manually and retry the import")
}

fn start_steam(root: &Path) {
    let _ = steam_command(root, "-silent").spawn();
}

// ------------------------------------------------------------------ shortcuts

pub fn shortcut_app_id(exe_quoted: &str, name: &str) -> u32 {
    let mut h = crc32fast::Hasher::new();
    h.update(exe_quoted.as_bytes());
    h.update(name.as_bytes());
    h.finalize() | 0x8000_0000
}

#[derive(Clone, Debug)]
pub struct Shortcut {
    pub name: String,
    pub exe: PathBuf,
    pub start_dir: PathBuf,
    pub launch_options: String,
    pub icon: Option<PathBuf>,
    pub tags: Vec<String>,
}

fn quote(p: &Path) -> String {
    format!("\"{}\"", p.display())
}

fn shortcut_node(sc: &Shortcut, app_id: u32) -> Vdf {
    let tags = Vdf::Map(sc.tags.iter().enumerate().map(|(i, t)| (i.to_string(), Vdf::Str(t.clone()))).collect());
    Vdf::Map(vec![
        ("appid".into(), Vdf::Int(app_id as i32)),
        ("AppName".into(), Vdf::Str(sc.name.clone())),
        ("Exe".into(), Vdf::Str(quote(&sc.exe))),
        ("StartDir".into(), Vdf::Str(quote(&sc.start_dir))),
        ("icon".into(), Vdf::Str(sc.icon.as_ref().map(|p| p.display().to_string()).unwrap_or_default())),
        ("ShortcutPath".into(), Vdf::Str(String::new())),
        ("LaunchOptions".into(), Vdf::Str(sc.launch_options.clone())),
        ("IsHidden".into(), Vdf::Int(0)),
        ("AllowDesktopConfig".into(), Vdf::Int(1)),
        ("AllowOverlay".into(), Vdf::Int(1)),
        ("OpenVR".into(), Vdf::Int(0)),
        ("Devkit".into(), Vdf::Int(0)),
        ("DevkitGameID".into(), Vdf::Str(String::new())),
        ("DevkitOverrideAppID".into(), Vdf::Int(0)),
        ("LastPlayTime".into(), Vdf::Int(0)),
        ("FlatpakAppID".into(), Vdf::Str(String::new())),
        ("tags".into(), tags),
    ])
}

/// Insert or update (matched by app name + exe) a shortcut in a parsed file.
pub fn upsert(root: &mut Vdf, sc: &Shortcut) -> u32 {
    let app_id = shortcut_app_id(&quote(&sc.exe), &sc.name);
    let Vdf::Map(top) = root else { unreachable!() };
    if !top.iter().any(|(k, _)| k.eq_ignore_ascii_case("shortcuts")) {
        top.push(("shortcuts".into(), Vdf::Map(vec![])));
    }
    let list = top.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case("shortcuts")).map(|(_, v)| v).unwrap();
    let Vdf::Map(items) = list else { unreachable!() };
    let node = shortcut_node(sc, app_id);
    if let Some((_, existing)) = items.iter_mut().find(|(_, v)| v.str("AppName") == Some(&sc.name) || v.int("appid").map(|a| a as u32) == Some(app_id)) {
        *existing = node;
    } else {
        let idx = items.iter().filter_map(|(k, _)| k.parse::<usize>().ok()).max().map(|m| m + 1).unwrap_or(0);
        items.push((idx.to_string(), node));
    }
    app_id
}

pub fn remove_by_name(root: &mut Vdf, name: &str) -> bool {
    let Vdf::Map(top) = root else { return false };
    let Some((_, Vdf::Map(items))) = top.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case("shortcuts")) else { return false };
    let before = items.len();
    items.retain(|(_, v)| v.str("AppName") != Some(name));
    // Steam expects contiguous indices.
    for (i, (k, _)) in items.iter_mut().enumerate() {
        *k = i.to_string();
    }
    items.len() != before
}

#[derive(Serialize, Clone, Debug)]
pub struct ImportResult {
    pub app_id: u32,
    pub users: Vec<String>,
    pub restarted: bool,
}

/// Write the shortcut for all target users, handling Steam being open.
pub async fn import(s: &Settings, sc: &Shortcut, art: Option<Artwork>) -> Result<ImportResult> {
    let root = steam_root(s).context("Steam was not found. Set its folder in Settings > Steam.")?;
    let users = target_users(s);
    if users.is_empty() {
        bail!("No Steam accounts found in {}. Sign in to Steam once, then retry.", root.join("userdata").display());
    }
    let was_running = if steam_process_running() {
        if !s.steam.restart_steam {
            bail!("Steam is running. Close Steam (or enable \"Restart Steam automatically\") so the shortcut can be written.");
        }
        close_steam(&root).await?
    } else {
        false
    };

    let mut app_id = 0;
    let mut done = vec![];
    for u in &users {
        let cfg = root.join("userdata").join(u).join("config");
        fs::create_dir_all(&cfg)?;
        let path = cfg.join("shortcuts.vdf");
        let bytes = fs::read(&path).unwrap_or_default();
        if !bytes.is_empty() {
            let _ = fs::write(cfg.join("shortcuts.vdf.loadout-backup"), &bytes);
        }
        let mut vdf = parse(&bytes).with_context(|| format!("reading {}", path.display()))?;
        app_id = upsert(&mut vdf, sc);
        let tmp = path.with_extension("vdf.tmp");
        fs::write(&tmp, write(&vdf))?;
        fs::rename(&tmp, &path)?;
        if let Some(a) = &art {
            let grid = cfg.join("grid");
            fs::create_dir_all(&grid)?;
            for (suffix, data) in [("p", &a.portrait), ("", &a.landscape), ("_hero", &a.hero), ("_logo", &a.logo)] {
                if let Some((bytes, ext)) = data {
                    let _ = fs::write(grid.join(format!("{app_id}{suffix}.{ext}")), bytes);
                }
            }
        }
        done.push(u.clone());
    }
    if was_running {
        start_steam(&root);
    }
    Ok(ImportResult { app_id, users: done, restarted: was_running })
}

pub async fn remove(s: &Settings, name: &str) -> Result<()> {
    let root = steam_root(s).context("Steam was not found")?;
    let was_running = if steam_process_running() && s.steam.restart_steam { close_steam(&root).await? } else { false };
    if steam_process_running() {
        bail!("Close Steam to remove the shortcut");
    }
    for u in target_users(s) {
        let path = root.join("userdata").join(&u).join("config/shortcuts.vdf");
        if let Ok(bytes) = fs::read(&path) {
            let mut vdf = parse(&bytes)?;
            if remove_by_name(&mut vdf, name) {
                fs::write(&path, write(&vdf))?;
            }
        }
    }
    if was_running {
        start_steam(&root);
    }
    Ok(())
}

// ------------------------------------------------------------------ artwork

#[derive(Default)]
pub struct Artwork {
    pub portrait: Option<(Vec<u8>, String)>,
    pub landscape: Option<(Vec<u8>, String)>,
    pub hero: Option<(Vec<u8>, String)>,
    pub logo: Option<(Vec<u8>, String)>,
}

async fn get_image(http: &reqwest::Client, url: &str) -> Option<(Vec<u8>, String)> {
    let r = http.get(url).send().await.ok()?.error_for_status().ok()?;
    let ct = r.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let bytes = r.bytes().await.ok()?.to_vec();
    let ext = if ct.contains("png") || url.ends_with(".png") { "png" } else if ct.contains("webp") { "webp" } else { "jpg" };
    Some((bytes, ext.into()))
}

/// SteamGridDB (if a key is set) with the catalog cover as fallback.
pub async fn fetch_artwork(http: &reqwest::Client, title: &str, cover: Option<&str>, cover_auth: Option<&crate::engines::http::AuthFn>) -> Artwork {
    let mut art = Artwork::default();
    if let Some(key) = crate::secrets::get(crate::secrets::keys::STEAMGRIDDB) {
        let api = "https://www.steamgriddb.com/api/v2";
        let term = percent_encoding::utf8_percent_encode(title, percent_encoding::NON_ALPHANUMERIC).to_string();
        let id = async {
            let v: serde_json::Value = http.get(format!("{api}/search/autocomplete/{term}")).bearer_auth(&key).send().await.ok()?.json().await.ok()?;
            v.get("data")?.get(0)?.get("id")?.as_u64()
        }
        .await;
        if let Some(id) = id {
            let first = |path: String| {
                let key = key.clone();
                async move {
                    let v: serde_json::Value = http.get(format!("{api}/{path}")).bearer_auth(&key).send().await.ok()?.json().await.ok()?;
                    v.get("data")?.get(0)?.get("url")?.as_str().map(String::from)
                }
            };
            if let Some(u) = first(format!("grids/game/{id}?dimensions=600x900")).await {
                art.portrait = get_image(http, &u).await;
            }
            if let Some(u) = first(format!("grids/game/{id}?dimensions=920x430,460x215")).await {
                art.landscape = get_image(http, &u).await;
            }
            if let Some(u) = first(format!("heroes/game/{id}")).await {
                art.hero = get_image(http, &u).await;
            }
            if let Some(u) = first(format!("logos/game/{id}")).await {
                art.logo = get_image(http, &u).await;
            }
        }
    }
    if art.portrait.is_none() {
        if let Some(c) = cover {
            let mut rb = http.get(c);
            if let Some(a) = cover_auth {
                rb = a(rb);
            }
            if let Ok(r) = rb.send().await {
                if let Ok(b) = r.bytes().await {
                    let ext = if c.to_lowercase().ends_with(".png") { "png" } else { "jpg" };
                    art.portrait = Some((b.to_vec(), ext.into()));
                }
            }
        }
    }
    art
}

#[allow(dead_code)]
fn read_all(p: &Path) -> Option<Vec<u8>> {
    let mut v = vec![];
    fs::File::open(p).ok()?.read_to_end(&mut v).ok()?;
    Some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_upsert() {
        let mut v = parse(&[]).unwrap();
        let sc = Shortcut {
            name: "Test Game".into(),
            exe: PathBuf::from("/games/test/game.exe"),
            start_dir: PathBuf::from("/games/test"),
            launch_options: "-windowed".into(),
            icon: None,
            tags: vec!["Loadout".into()],
        };
        let id = upsert(&mut v, &sc);
        assert!(id & 0x8000_0000 != 0);
        let bytes = write(&v);
        let back = parse(&bytes).unwrap();
        assert_eq!(back, v);
        // upsert again does not duplicate
        let mut back2 = back.clone();
        upsert(&mut back2, &sc);
        let Vdf::Map(top) = &back2 else { panic!() };
        let Vdf::Map(items) = &top[0].1 else { panic!() };
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].1.str("Exe"), Some("\"/games/test/game.exe\""));
        assert!(remove_by_name(&mut back2, "Test Game"));
    }
}
