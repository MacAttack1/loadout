mod config;
mod debrid;
#[cfg(windows)]
mod defender;
mod engines;
mod install;
mod jobs;
mod library;
mod net;
mod sandbox;
mod search;
mod secrets;
mod sitemap;
mod sources;
mod steam;
mod updater;
#[cfg(test)]
mod e2e_test;

use std::{
    path::PathBuf,
    sync::{Arc, OnceLock},
};

use parking_lot::RwLock;
use serde::Serialize;
use tauri::{
    menu::{Menu, MenuItem},
    tray::TrayIconBuilder,
    AppHandle, Emitter, Manager, WindowEvent,
};
use tauri_plugin_notification::NotificationExt;

use config::{ConfigStore, Settings};
use debrid::{Debrid, Provider};
use jobs::{Ctx, Job, Jobs};
use library::{Library, LibraryItem};
use sources::CatalogEntry;

pub struct AppState {
    pub settings: Arc<ConfigStore>,
    pub library: Arc<Library>,
    pub jobs: Arc<Jobs>,
    pub catalog: RwLock<Vec<CatalogEntry>>,
    pub search: RwLock<search::SearchIndex>,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub log_dir: PathBuf,
}

static STATE: OnceLock<Arc<AppState>> = OnceLock::new();

pub fn state() -> &'static Arc<AppState> {
    STATE.get().expect("state not initialised")
}

fn ctx() -> Arc<Ctx> {
    let s = state();
    Arc::new(Ctx { settings: s.settings.clone(), library: s.library.clone(), jobs: s.jobs.clone() })
}

pub fn notify(app: &AppHandle, title: &str, body: &str) {
    let _ = app.notification().builder().title(title).body(body).show();
}

type CmdResult<T> = Result<T, String>;
fn e<E: std::fmt::Display>(err: E) -> String {
    format!("{err:#}")
}
fn ea(err: anyhow::Error) -> String {
    format!("{err:#}")
}

// ------------------------------------------------------------------ settings

#[tauri::command]
fn get_settings() -> Settings {
    state().settings.get()
}

#[tauri::command]
fn save_settings(settings: Settings) -> CmdResult<()> {
    for d in [&settings.general.download_dir, &settings.general.install_dir, &settings.general.rom_dir] {
        std::fs::create_dir_all(d).map_err(|err| format!("Can't use folder {}: {err}", d.display()))?;
    }
    state().jobs.apply_settings(&settings);
    state().settings.set(settings).map_err(ea)
}

#[tauri::command]
fn default_emulators() -> Vec<config::Emulator> {
    config::default_emulators()
}

// ------------------------------------------------------------------ secrets / debrid

#[derive(Serialize)]
struct SecretStatus {
    set: bool,
}

/// kind: "source" (with id) | "steamgriddb" | "qbittorrent" | "transmission"
#[tauri::command]
fn set_secret(kind: String, id: Option<String>, value: String) -> CmdResult<()> {
    let key = match kind.as_str() {
        "source" => secrets::keys::source(&id.ok_or("missing source id")?),
        "steamgriddb" => secrets::keys::STEAMGRIDDB.into(),
        "qbittorrent" => secrets::keys::QBITTORRENT.into(),
        "transmission" => secrets::keys::TRANSMISSION.into(),
        other => return Err(format!("unknown secret {other}")),
    };
    secrets::set(&key, value.trim()).map_err(ea)
}

#[tauri::command]
fn has_secret(kind: String, id: Option<String>) -> SecretStatus {
    let key = match kind.as_str() {
        "source" => secrets::keys::source(&id.unwrap_or_default()),
        "steamgriddb" => secrets::keys::STEAMGRIDDB.into(),
        "qbittorrent" => secrets::keys::QBITTORRENT.into(),
        "transmission" => secrets::keys::TRANSMISSION.into(),
        _ => String::new(),
    };
    SecretStatus { set: secrets::has(&key) }
}

#[tauri::command]
fn debrid_providers() -> Vec<debrid::ProviderInfo> {
    Provider::all().iter().map(|p| p.info()).collect()
}

#[tauri::command]
async fn debrid_save_key(provider: Provider, key: String) -> CmdResult<debrid::Account> {
    let http = net::build_client(&state().settings.get()).map_err(ea)?;
    // Validate before storing so a typo doesn't silently break downloads.
    let acct = Debrid::with_key(provider, key.trim().to_string(), http).account().await.map_err(ea)?;
    secrets::set(&secrets::keys::debrid(provider), key.trim()).map_err(ea)?;
    Ok(acct)
}

#[tauri::command]
fn debrid_remove_key(provider: Provider) -> CmdResult<()> {
    secrets::remove(&secrets::keys::debrid(provider)).map_err(ea)
}

#[tauri::command]
async fn debrid_account(provider: Provider) -> CmdResult<debrid::Account> {
    let http = net::build_client(&state().settings.get()).map_err(ea)?;
    let d = Debrid::new(provider, http).ok_or("No API key saved")?;
    d.account().await.map_err(ea)
}

// ------------------------------------------------------------------ catalog

fn catalog_cache_path() -> PathBuf {
    state().cache_dir.join("catalog.json")
}

fn set_catalog(entries: Vec<CatalogEntry>) {
    let st = state();
    let idx = search::SearchIndex::build(&entries);
    idx.save(&st.cache_dir);
    *st.search.write() = idx;
    *st.catalog.write() = entries;
}

#[tauri::command]
fn get_catalog() -> Vec<CatalogEntry> {
    let st = state();
    let cur = st.catalog.read().clone();
    if !cur.is_empty() {
        return cur;
    }
    let cached: Vec<CatalogEntry> = std::fs::read(catalog_cache_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    set_catalog(cached.clone());
    cached
}

#[derive(Serialize)]
struct SourceReport {
    source: String,
    mode: String,
    count: usize,
    stats: Option<sitemap::Stats>,
}

#[derive(Serialize)]
struct RefreshResult {
    entries: Vec<CatalogEntry>,
    errors: Vec<String>,
    reports: Vec<SourceReport>,
}

static REFRESHING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Re-index every enabled source. `full` ignores the incremental sitemap cache.
#[tauri::command]
async fn refresh_catalog(app: AppHandle, full: Option<bool>) -> CmdResult<RefreshResult> {
    use std::sync::atomic::Ordering;
    if REFRESHING.swap(true, Ordering::SeqCst) {
        return Err("A refresh is already running".into());
    }
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            REFRESHING.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let _reset = Reset;

    let s = state().settings.get();
    let http = net::build_client(&s).map_err(ea)?;
    let mut entries = vec![];
    let mut errors = vec![];
    let mut reports = vec![];
    let previous = get_catalog();
    let cache_dir = state().cache_dir.join("sitemaps");
    for src in s.sources.iter().filter(|x| x.enabled && !x.url.trim().is_empty()) {
        let app2 = app.clone();
        let progress: sources::ProgressFn = Arc::new(move |p| {
            let _ = app2.emit("index-progress", &p);
        });
        match sources::fetch_source(&http, src, &cache_dir, full.unwrap_or(false), progress).await {
            Ok((mut v, info)) => {
                reports.push(SourceReport { source: src.name.clone(), mode: info.mode, count: v.len(), stats: info.stats });
                entries.append(&mut v)
            }
            Err(err) => {
                errors.push(format!("{}: {err:#}", src.name));
                // keep the last good copy of that source
                entries.extend(previous.iter().filter(|p| p.source_id == src.id).cloned());
            }
        }
    }
    let _ = app.emit("index-progress", &sitemap::Progress { source: String::new(), phase: "done".into(), done: 0, total: 0 });
    let _ = std::fs::write(catalog_cache_path(), serde_json::to_vec(&entries).unwrap_or_default());
    set_catalog(entries.clone());
    let _ = app.emit("search-index-ready", state().search.read().len());
    Ok(RefreshResult { entries, errors, reports })
}

/// Ranked fuzzy search over the index. Returns catalog ids, best first.
#[tauri::command]
fn search_catalog(query: String, platform: Option<String>, limit: Option<usize>) -> Vec<String> {
    state().search.read().query(&query, platform.as_deref(), limit.unwrap_or(600))
}

#[tauri::command]
async fn test_source(source: config::Source) -> CmdResult<usize> {
    let http = net::build_client(&state().settings.get()).map_err(ea)?;
    sources::fetch(&http, &source).await.map(|v| v.len()).map_err(ea)
}

/// Cover images: fetched once (with the source's login if needed) and cached on disk.
#[tauri::command]
async fn cached_image(url: String, source_id: Option<String>) -> CmdResult<String> {
    use sha2::Digest;
    let st = state();
    let dir = st.cache_dir.join("images");
    std::fs::create_dir_all(&dir).map_err(e)?;
    let name = hex::encode(sha2::Sha256::digest(url.as_bytes()));
    let path = dir.join(&name);
    if path.exists() {
        let _ = filetime_touch(&path);
        return Ok(path.to_string_lossy().to_string());
    }
    let s = st.settings.get();
    let http = net::build_client(&s).map_err(ea)?;
    let mut rb = http.get(&url);
    if let Some(src) = source_id.and_then(|id| s.sources.iter().find(|x| x.id == id).cloned()) {
        if sources::same_origin(&src, &url) {
            rb = sources::apply_auth(&src, rb);
        }
    }
    let bytes = rb.send().await.map_err(e)?.error_for_status().map_err(e)?.bytes().await.map_err(e)?;
    std::fs::write(&path, &bytes).map_err(e)?;
    enforce_cache_limit(&dir, s.cache.cache_size);
    Ok(path.to_string_lossy().to_string())
}

fn filetime_touch(p: &std::path::Path) -> std::io::Result<()> {
    let f = std::fs::OpenOptions::new().append(true).open(p)?;
    f.set_modified(std::time::SystemTime::now())
}

fn enforce_cache_limit(dir: &std::path::Path, max: u64) {
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            Some((m.modified().ok()?, m.len(), e.path()))
        })
        .collect();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    files.sort_by_key(|f| f.0);
    for (_, len, p) in files {
        if total <= max {
            break;
        }
        if std::fs::remove_file(&p).is_ok() {
            total -= len;
        }
    }
}

#[derive(Serialize)]
struct CacheInfo {
    used: u64,
    log_dir: String,
}

#[tauri::command]
fn cache_info() -> CacheInfo {
    let dir = state().cache_dir.join("images");
    let used = walkdir::WalkDir::new(&dir).into_iter().flatten().filter_map(|e| e.metadata().ok()).map(|m| m.len()).sum();
    CacheInfo { used, log_dir: state().log_dir.to_string_lossy().to_string() }
}

#[tauri::command]
fn clear_cache() -> CmdResult<()> {
    let dir = state().cache_dir.join("images");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(e)
}

// ------------------------------------------------------------------ jobs

#[tauri::command]
fn enqueue(entry: CatalogEntry, install_now: Option<bool>, route: Option<jobs::Route>) -> Job {
    state().jobs.enqueue(ctx(), entry, install_now.unwrap_or(false), route.unwrap_or_default())
}

/// Paste any link / magnet / .torrent URL and give it a title.
#[tauri::command]
fn enqueue_link(link: String, title: String, platform: Option<String>, route: Option<jobs::Route>) -> CmdResult<Job> {
    let link = link.trim().to_string();
    if link.is_empty() {
        return Err("Paste a link or magnet first".into());
    }
    let platform = platform.filter(|p| !p.is_empty()).unwrap_or_else(|| sources::platform_from_ext(&link).unwrap_or_else(|| "pc".into()));
    let title = if title.trim().is_empty() { sources::magnet_name(&link).unwrap_or_else(|| debrid::file_name_from_url(&link)) } else { title.trim().to_string() };
    let mut entry = CatalogEntry { id: format!("manual:{}", sources::slug(&title)), title, platform: platform.clone(), ..Default::default() };
    if link.starts_with("magnet:") {
        entry.magnet = Some(link);
    } else if link.to_lowercase().split('?').next().unwrap_or("").ends_with(".torrent") {
        entry.torrent_url = Some(link);
    } else {
        entry.files.push(sources::RemoteFile { name: debrid::file_name_from_url(&link), url: link, ..Default::default() });
    }
    if platform != "pc" {
        entry.install.kind = sources::InstallKind::Rom;
    }
    Ok(state().jobs.enqueue(ctx(), entry, false, route.unwrap_or_default()))
}

#[tauri::command]
fn list_jobs() -> Vec<Job> {
    state().jobs.all()
}
#[tauri::command]
fn pause_job(id: String) {
    state().jobs.pause(&id)
}
#[tauri::command]
fn resume_job(id: String, route: Option<jobs::Route>) {
    state().jobs.resume(ctx(), &id, route)
}
#[tauri::command]
fn cancel_job(id: String, delete_files: bool) {
    state().jobs.cancel(&id, delete_files)
}
#[tauri::command]
fn install_job(id: String) {
    state().jobs.install_now(ctx(), &id)
}
#[tauri::command]
fn clear_finished_jobs() {
    state().jobs.clear_finished()
}

// ------------------------------------------------------------------ library

#[tauri::command]
fn library_list() -> Vec<LibraryItem> {
    state().library.all()
}

#[tauri::command]
fn launch_game(app: AppHandle, id: String) -> CmdResult<()> {
    let st = state();
    let item = st.library.get(&id).ok_or("Not in library")?;
    library::launch(&item, &st.settings.get()).map_err(ea)?;
    st.library.update(&id, |i| i.last_played = Some(chrono::Utc::now().to_rfc3339()));
    let _ = app.emit("library-changed", ());
    Ok(())
}

#[tauri::command]
fn set_game_target(id: String, path: String, args: Option<String>) -> CmdResult<()> {
    let p = PathBuf::from(&path);
    if !p.exists() {
        return Err(format!("{path} does not exist"));
    }
    state().library.update(&id, |i| {
        i.target = Some(p);
        if args.is_some() {
            i.args = args.filter(|a| !a.trim().is_empty());
        }
    });
    Ok(())
}

#[tauri::command]
async fn add_to_steam(id: String) -> CmdResult<u32> {
    let st = state();
    let s = st.settings.get();
    let item = st.library.get(&id).ok_or("Not in library")?;
    let http = net::build_client(&s).map_err(ea)?;
    let src = s.sources.iter().find(|x| x.id == item.source_id).cloned();
    let app_id = jobs::import_to_steam(&s, &http, &item, src.as_ref()).await.map_err(ea)?;
    st.library.update(&id, |i| i.steam_app_id = Some(app_id));
    Ok(app_id)
}

#[tauri::command]
async fn remove_from_steam(id: String) -> CmdResult<()> {
    let st = state();
    let s = st.settings.get();
    let item = st.library.get(&id).ok_or("Not in library")?;
    let name = if item.is_rom { format!("{} ({})", item.title, item.platform.to_uppercase()) } else { item.title.clone() };
    steam::remove(&s, &name).await.map_err(ea)?;
    st.library.update(&id, |i| i.steam_app_id = None);
    Ok(())
}

#[tauri::command]
async fn uninstall_game(id: String, delete_files: bool) -> CmdResult<()> {
    let st = state();
    let s = st.settings.get();
    let item = st.library.get(&id).ok_or("Not in library")?;
    if s.steam.remove_on_uninstall && item.steam_app_id.is_some() {
        let name = if item.is_rom { format!("{} ({})", item.title, item.platform.to_uppercase()) } else { item.title.clone() };
        if let Err(err) = steam::remove(&s, &name).await {
            tracing::warn!("could not remove Steam shortcut: {err:#}");
        }
    }
    if delete_files {
        if item.is_rom {
            if let Some(t) = &item.target {
                // single-file ROM lives directly in the platform folder; multi-file ROMs have their own folder
                if item.install_dir.ends_with(&item.platform) {
                    let _ = std::fs::remove_file(t);
                } else {
                    let _ = std::fs::remove_dir_all(&item.install_dir);
                }
            }
        } else if item.install_dir.starts_with(&s.general.install_dir) && item.install_dir != s.general.install_dir {
            // Run the game's own uninstaller if it was installed by a setup, else remove the folder.
            std::fs::remove_dir_all(&item.install_dir).map_err(|err| format!("Could not delete {}: {err}", item.install_dir.display()))?;
        }
    }
    st.library.remove(&id);
    Ok(())
}

#[tauri::command]
fn steam_info() -> serde_json::Value {
    let s = state().settings.get();
    serde_json::json!({
        "root": steam::steam_root(&s).map(|p| p.to_string_lossy().to_string()),
        "users": steam::users(&s),
    })
}

#[tauri::command]
fn engine_info() -> serde_json::Value {
    let s = state().settings.get();
    serde_json::json!({
        "aria2": engines::aria2::find_binary(&s).map(|p| p.to_string_lossy().to_string()),
        "platform": std::env::consts::OS,
        "version": env!("CARGO_PKG_VERSION"),
    })
}

#[derive(Serialize)]
struct UpdateInfo {
    current: String,
    latest: Option<String>,
    url: Option<String>,
    newer: bool,
    /// How this copy was installed (nsis, msi, appimage, flatpak, deb, rpm, manual).
    install_kind: updater::InstallKind,
    install_label: String,
    /// The release has a file for this install type and this copy can replace itself.
    can_install: bool,
    notes: Option<String>,
}

#[tauri::command]
async fn check_updates() -> CmdResult<UpdateInfo> {
    let s = state().settings.get();
    let current = env!("CARGO_PKG_VERSION").to_string();
    let kind = updater::install_kind();
    if s.updates.repo.trim().is_empty() {
        return Ok(UpdateInfo { current, latest: None, url: None, newer: false, install_kind: kind, install_label: kind.label().into(), can_install: false, notes: None });
    }
    let http = net::build_client(&s).map_err(ea)?;
    let rel = updater::latest(&http, &s.updates.repo, kind).await.map_err(ea)?;
    let newer = updater::version_gt(&rel.version, &current);
    Ok(UpdateInfo {
        current,
        newer,
        can_install: newer && kind != updater::InstallKind::Manual && rel.asset_url.is_some(),
        install_kind: kind,
        install_label: kind.label().into(),
        url: Some(rel.url.clone()),
        notes: rel.notes.clone(),
        latest: Some(rel.version),
    })
}

fn resume_marker() -> PathBuf {
    state().data_dir.join("resume-after-update.json")
}

/// Download, verify and install the newest release, then restart Loadout.
/// Downloads that were running are resumed automatically after the restart.
#[tauri::command]
async fn install_update(app: AppHandle) -> CmdResult<()> {
    let s = state().settings.get();
    let kind = updater::install_kind();
    if kind == updater::InstallKind::Manual {
        return Err("This copy of Loadout can't update itself (development build or unknown install). Download the new version from the release page.".into());
    }
    let http = net::build_client(&s).map_err(ea)?;
    let rel = updater::latest(&http, &s.updates.repo, kind).await.map_err(ea)?;
    if !updater::version_gt(&rel.version, env!("CARGO_PKG_VERSION")) {
        return Err("You're already on the newest version.".into());
    }
    let app2 = app.clone();
    let version = rel.version.clone();
    let file = updater::download(&http, &rel, move |done, total| {
        let _ = app2.emit("update-progress", serde_json::json!({"version": version, "done": done, "total": total, "phase": "downloading"}));
    })
    .await
    .map_err(ea)?;
    let _ = app.emit("update-progress", serde_json::json!({"version": rel.version, "done": 0, "total": 0, "phase": "installing"}));

    // Remember running downloads so they pick up again after the restart.
    let active: Vec<String> = state()
        .jobs
        .all()
        .into_iter()
        .filter(|j| matches!(j.state, jobs::JobState::Queued | jobs::JobState::Resolving | jobs::JobState::Downloading | jobs::JobState::Verifying))
        .map(|j| j.id)
        .collect();
    let _ = std::fs::write(resume_marker(), serde_json::to_vec(&active).unwrap_or_default());

    let install = tokio::task::spawn_blocking(move || updater::install_and_restart(kind, &file)).await.map_err(e)?;
    if let Err(err) = install {
        let _ = std::fs::remove_file(resume_marker());
        return Err(format!("{err:#}"));
    }
    for id in &active {
        state().jobs.pause(id);
    }
    state().jobs.aria2.shutdown();
    tracing::info!("updating to v{} via {}; exiting", rel.version, kind.label());
    let app3 = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        app3.exit(0);
    });
    Ok(())
}

#[tauri::command]
fn open_path(path: String) -> CmdResult<()> {
    let p = PathBuf::from(&path);
    let _ = std::fs::create_dir_all(if p.extension().is_some() { p.parent().unwrap_or(&p) } else { &p });
    tauri_plugin_opener::open_path(&path, None::<&str>).map_err(e)
}

// ------------------------------------------------------------------ app

/// Where startup crashes are written, so a window that closes instantly still leaves a reason behind.
pub fn crash_log_path() -> PathBuf {
    directories::BaseDirs::new()
        .map(|b| b.data_dir().join("com.loadout.launcher"))
        .unwrap_or_else(std::env::temp_dir)
        .join("crash.log")
}

pub fn install_crash_log() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let p = crash_log_path();
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let msg = format!(
            "[{}] Loadout {} crashed on {}: {info}\n",
            chrono::Utc::now().to_rfc3339(),
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS
        );
        let _ = std::fs::OpenOptions::new().create(true).append(true).open(&p).and_then(|mut f| std::io::Write::write_all(&mut f, msg.as_bytes()));
        eprintln!("{msg}Details saved to {}", p.display());
        default(info);
    }));
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.show();
                let _ = w.set_focus();
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .setup(|app| {
            let data_dir = app.path().app_data_dir()?;
            let cache_dir = app.path().app_cache_dir()?;
            let log_dir = app.path().app_log_dir()?;
            for d in [&data_dir, &cache_dir, &log_dir] {
                std::fs::create_dir_all(d)?;
            }
            let appender = tracing_appender::rolling::daily(&log_dir, "loadout.log");
            let _ = tracing_subscriber::fmt()
                .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,loadout_lib=debug".into()))
                .with_writer(appender)
                .with_ansi(false)
                .try_init();

            secrets::init(&data_dir);
            if let Ok(res) = app.path().resource_dir() {
                std::env::set_var("LOADOUT_RESOURCE_DIR", res);
            }
            let settings = Arc::new(ConfigStore::load(&data_dir));
            let s = settings.get();
            let library = Arc::new(Library::load(&data_dir));
            let jobs = Jobs::load(app.handle().clone(), &data_dir, &s);
            let _ = STATE.set(Arc::new(AppState {
                settings,
                library,
                jobs,
                catalog: RwLock::new(vec![]),
                search: RwLock::new(search::SearchIndex::default()),
                data_dir,
                cache_dir,
                log_dir,
            }));

            // Downloads that were running when an update restarted the app carry on.
            if let Ok(b) = std::fs::read(resume_marker()) {
                let _ = std::fs::remove_file(resume_marker());
                let ids: Vec<String> = serde_json::from_slice(&b).unwrap_or_default();
                for id in ids {
                    state().jobs.resume(ctx(), &id, None);
                }
            }

            // Tray
            let show = MenuItem::with_id(app, "show", "Show Loadout", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show, &quit])?;
            let mut tray = TrayIconBuilder::with_id("main").menu(&menu).tooltip("Loadout").on_menu_event(|app, ev| match ev.id.as_ref() {
                "show" => {
                    if let Some(w) = app.get_webview_window("main") {
                        let _ = w.show();
                        let _ = w.set_focus();
                    }
                }
                "quit" => {
                    state().jobs.aria2.shutdown();
                    app.exit(0)
                }
                _ => {}
            });
            if let Some(icon) = app.default_window_icon() {
                tray = tray.icon(icon.clone());
            }
            tray.build(app)?;
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                if state().settings.get().display.close_to_tray {
                    api.prevent_close();
                    let _ = window.hide();
                } else {
                    state().jobs.aria2.shutdown();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_settings,
            save_settings,
            default_emulators,
            set_secret,
            has_secret,
            debrid_providers,
            debrid_save_key,
            debrid_remove_key,
            debrid_account,
            get_catalog,
            refresh_catalog,
            search_catalog,
            test_source,
            cached_image,
            cache_info,
            clear_cache,
            enqueue,
            enqueue_link,
            list_jobs,
            pause_job,
            resume_job,
            cancel_job,
            install_job,
            clear_finished_jobs,
            library_list,
            launch_game,
            set_game_target,
            add_to_steam,
            remove_from_steam,
            uninstall_game,
            steam_info,
            engine_info,
            check_updates,
            install_update,
            open_path,
        ])
        .run(tauri::generate_context!())
        .unwrap_or_else(|err| panic!("could not start the window: {err}"));
}
