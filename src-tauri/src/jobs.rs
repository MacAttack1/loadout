//! Download/install queue. Each job runs: resolve links (direct / debrid /
//! torrent engine) -> download -> verify -> install -> add to library -> Steam.
//! Jobs persist to disk; unfinished ones come back paused after a restart.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use anyhow::{anyhow, bail, Context, Result};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::{
    config::{DebridUse, HttpEngine, Settings, TorrentEngine},
    debrid::{Debrid, DirectLink},
    engines::{aria2::Aria2, http as httpdl, remote},
    install,
    library::{Library, LibraryItem},
    net::RateLimiter,
    sources::{self, CatalogEntry},
    steam,
};

#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub enum JobState {
    Queued,
    Resolving,
    Downloading,
    Verifying,
    Downloaded,
    Installing,
    Importing,
    Done,
    Paused,
    Failed,
    Cancelled,
}

impl JobState {
    fn active(self) -> bool {
        matches!(self, JobState::Queued | JobState::Resolving | JobState::Downloading | JobState::Verifying | JobState::Installing | JobState::Importing)
    }
}

/// How a job gets its files: settings-driven, straight from the link, or through one chosen debrid service.
#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq, Eq, Default)]
#[serde(tag = "kind", content = "provider", rename_all = "lowercase")]
pub enum Route {
    #[default]
    Auto,
    Direct,
    Debrid(crate::debrid::Provider),
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Job {
    pub id: String,
    pub entry: CatalogEntry,
    pub state: JobState,
    pub progress: f64,
    pub downloaded: u64,
    pub total: u64,
    pub speed: u64,
    pub eta_secs: Option<u64>,
    pub peers: Option<u32>,
    pub message: String,
    pub error: Option<String>,
    pub via: String,
    pub files: Vec<PathBuf>,
    pub created: String,
    /// Install after download even if auto-install is off (set by "Install now").
    pub install_requested: bool,
    #[serde(default)]
    pub route: Route,
    /// Timestamped history of what happened (shown under "Details").
    #[serde(default)]
    pub log: Vec<String>,
}

pub struct Jobs {
    app: AppHandle,
    path: PathBuf,
    jobs: RwLock<Vec<Job>>,
    tokens: Mutex<HashMap<String, CancellationToken>>,
    sem: RwLock<Arc<Semaphore>>,
    pub global_limit: Arc<RateLimiter>,
    pub aria2: Arc<Aria2>,
}

pub struct Ctx {
    pub settings: Arc<crate::config::ConfigStore>,
    pub library: Arc<Library>,
    pub jobs: Arc<Jobs>,
}

impl Jobs {
    pub fn load(app: AppHandle, dir: &Path, s: &Settings) -> Arc<Self> {
        let path = dir.join("jobs.json");
        let mut jobs: Vec<Job> = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        for j in &mut jobs {
            if j.state.active() {
                j.state = JobState::Paused;
                j.message = "Paused (app was closed)".into();
                j.speed = 0;
            }
        }
        Arc::new(Self {
            app,
            path,
            jobs: RwLock::new(jobs),
            tokens: Mutex::new(HashMap::new()),
            sem: RwLock::new(Arc::new(Semaphore::new(s.general.concurrent_downloads.max(1) as usize))),
            global_limit: RateLimiter::new(s.limits.max_overall_download),
            aria2: Arc::new(Aria2::new()),
        })
    }

    pub fn apply_settings(&self, s: &Settings) {
        self.global_limit.set_rate(s.limits.max_overall_download);
        *self.sem.write() = Arc::new(Semaphore::new(s.general.concurrent_downloads.max(1) as usize));
    }

    fn save(&self) {
        let tmp = self.path.with_extension("json.tmp");
        if std::fs::write(&tmp, serde_json::to_vec(&*self.jobs.read()).unwrap_or_default()).is_ok() {
            let _ = std::fs::rename(tmp, &self.path);
        }
    }

    pub fn all(&self) -> Vec<Job> {
        self.jobs.read().clone()
    }

    fn get(&self, id: &str) -> Option<Job> {
        self.jobs.read().iter().find(|j| j.id == id).cloned()
    }

    fn update(&self, id: &str, f: impl FnOnce(&mut Job)) {
        let snapshot = {
            let mut jobs = self.jobs.write();
            let Some(j) = jobs.iter_mut().find(|j| j.id == id) else { return };
            f(j);
            j.clone()
        };
        let _ = self.app.emit("job-update", &snapshot);
        if !snapshot.state.active() || snapshot.state == JobState::Queued {
            self.save();
        }
    }

    /// Add a line to a job's log and show it as the current status.
    pub fn log(&self, id: &str, msg: impl Into<String>) {
        let msg = msg.into();
        tracing::info!("job {id}: {msg}");
        let stamp = chrono::Local::now().format("%H:%M:%S");
        self.update(id, |j| {
            j.log.push(format!("[{stamp}] {msg}"));
            if j.log.len() > 500 {
                j.log.drain(..j.log.len() - 500);
            }
            j.message = msg;
        });
    }

    pub fn enqueue(self: &Arc<Self>, ctx: Arc<Ctx>, entry: CatalogEntry, install_now: bool, route: Route) -> Job {
        // One job per catalog entry: re-queue an existing failed/paused one instead of duplicating.
        if let Some(existing) = self.jobs.read().iter().find(|j| j.entry.id == entry.id && j.state != JobState::Done && j.state != JobState::Cancelled).cloned() {
            if existing.state.active() {
                return existing;
            }
            self.update(&existing.id, |j| j.install_requested |= install_now);
            self.resume(ctx, &existing.id, Some(route));
            return self.get(&existing.id).unwrap();
        }
        let job = Job {
            id: uuid::Uuid::new_v4().to_string(),
            entry,
            state: JobState::Queued,
            progress: 0.0,
            downloaded: 0,
            total: 0,
            speed: 0,
            eta_secs: None,
            peers: None,
            message: "Waiting for a free slot".into(),
            error: None,
            via: String::new(),
            files: vec![],
            created: chrono::Utc::now().to_rfc3339(),
            install_requested: install_now,
            route,
            log: vec![],
        };
        self.jobs.write().push(job.clone());
        self.save();
        let _ = self.app.emit("job-update", &job);
        self.spawn(ctx, job.id.clone());
        job
    }

    fn spawn(self: &Arc<Self>, ctx: Arc<Ctx>, id: String) {
        let token = CancellationToken::new();
        self.tokens.lock().insert(id.clone(), token.clone());
        let me = self.clone();
        tauri::async_runtime::spawn(async move {
            let sem = me.sem.read().clone();
            let permit = tokio::select! {
                p = sem.acquire_owned() => p.ok(),
                _ = token.cancelled() => None,
            };
            if permit.is_none() {
                return;
            }
            let result = run(&ctx, &id, &token).await;
            drop(permit);
            me.tokens.lock().remove(&id);
            match result {
                Ok(()) => {}
                Err(e) => {
                    let paused = me.get(&id).map(|j| j.state == JobState::Paused || j.state == JobState::Cancelled).unwrap_or(false);
                    if !paused {
                        tracing::error!("job {id} failed: {e:#}");
                        me.log(&id, format!("Failed: {e:#}"));
                        me.update(&id, |j| {
                            j.state = JobState::Failed;
                            j.speed = 0;
                            j.error = Some(format!("{e:#}"));
                            j.message = "Failed".into();
                        });
                        crate::notify(&me.app, "Download failed", &format!("{e:#}"));
                    }
                }
            }
        });
    }

    pub fn pause(&self, id: &str) {
        self.update(id, |j| {
            if j.state.active() {
                j.state = JobState::Paused;
                j.speed = 0;
                j.message = "Paused".into();
            }
        });
        self.log(id, "Paused");
        if let Some(t) = self.tokens.lock().get(id) {
            t.cancel();
        }
    }

    /// Start a paused/failed job again, optionally through a different route.
    pub fn resume(self: &Arc<Self>, ctx: Arc<Ctx>, id: &str, route: Option<Route>) {
        let Some(j) = self.get(id) else { return };
        if j.state.active() {
            return;
        }
        let route_changed = route.map(|r| r != j.route).unwrap_or(false);
        self.update(id, |j| {
            if let Some(r) = route {
                j.route = r;
            }
            if route_changed {
                // New route = new links; don't reuse files fetched the old way.
                j.files.clear();
                j.via.clear();
            }
            j.state = JobState::Queued;
            j.error = None;
            j.message = "Waiting for a free slot".into();
        });
        self.spawn(ctx, id.to_string());
    }

    pub fn cancel(&self, id: &str, delete_files: bool) {
        if let Some(t) = self.tokens.lock().get(id) {
            t.cancel();
        }
        let job = self.get(id);
        self.update(id, |j| {
            j.state = JobState::Cancelled;
            j.speed = 0;
            j.message = "Cancelled".into();
        });
        if delete_files {
            if let Some(j) = job {
                let s = &crate::state().settings.get();
                let _ = std::fs::remove_dir_all(job_dir(s, &j.entry));
            }
        }
    }

    pub fn clear_finished(&self) {
        self.jobs.write().retain(|j| !matches!(j.state, JobState::Done | JobState::Cancelled));
        self.save();
    }

    /// Install a job that stopped at "Downloaded".
    pub fn install_now(self: &Arc<Self>, ctx: Arc<Ctx>, id: &str) {
        self.update(id, |j| j.install_requested = true);
        if let Some(j) = self.get(id) {
            if j.state == JobState::Downloaded || j.state == JobState::Failed {
                self.update(id, |j| j.state = JobState::Paused);
                self.resume(ctx, id, None);
            }
        }
    }
}

fn job_dir(s: &Settings, e: &CatalogEntry) -> PathBuf {
    s.general.download_dir.join(install::safe_dir_name(&e.title))
}

// ---------------------------------------------------------------------- pipeline

enum Plan {
    /// Direct HTTP links; `auth` = carry the source's credentials.
    Direct(Vec<(DirectLink, bool, Option<String>)>),
    Torrent { magnet: Option<String>, bytes: Option<Vec<u8>> },
}

fn debrid_chain(s: &Settings, http: &reqwest::Client) -> Vec<Debrid> {
    s.debrid.order.iter().filter_map(|p| Debrid::new(*p, http.clone())).collect()
}

async fn run(ctx: &Ctx, id: &str, cancel: &CancellationToken) -> Result<()> {
    let jobs = &ctx.jobs;
    let s = ctx.settings.get();
    let http = crate::net::build_client(&s)?;
    let job = jobs.get(id).context("job vanished")?;
    let entry = job.entry.clone();
    let src = s.sources.iter().find(|x| x.id == entry.source_id).cloned();
    let dir = job_dir(&s, &entry);
    std::fs::create_dir_all(&dir)?;

    #[cfg(windows)]
    if s.general.folder_exclusion {
        crate::defender::add(&[s.general.download_dir.clone(), s.general.install_dir.clone()]);
    }

    // Skip straight to install if the download already completed earlier.
    let mut files = job.files.clone();
    // `files` is only recorded once every file finished downloading.
    let mut already_downloaded = !files.is_empty() && files.iter().all(|f| f.exists());
    if already_downloaded {
        let mut bad = None;
        for f in &files {
            if let Err(e) = install::check_payload(f, &f.to_string_lossy()) {
                bad = Some(e);
            }
        }
        if let Some(e) = bad {
            jobs.update(id, |j| j.files.clear());
            already_downloaded = false;
            files.clear();
            jobs.log(id, format!("Earlier download was bad and was discarded: {e:#}"));
        }
    }

    let route = jobs.get(id).map(|j| j.route).unwrap_or_default();
    jobs.log(id, format!(
        "Starting \"{}\" ({}), route: {}",
        entry.title,
        entry.platform,
        match route {
            Route::Auto => "Automatic".to_string(),
            Route::Direct => "Direct".to_string(),
            Route::Debrid(p) => p.info().name.to_string(),
        }
    ));
    if already_downloaded {
        jobs.log(id, format!("Reusing {} file(s) downloaded earlier", files.len()));
    }
    if !already_downloaded {
        jobs.update(id, |j| j.state = JobState::Resolving);
        jobs.log(id, "Resolving download links");
        let plan = resolve(ctx, &s, &http, &entry, src.as_ref(), id, cancel).await?;
        files = match plan {
            Plan::Direct(links) => download_direct(ctx, &s, &http, &links, &dir, src.as_ref(), id, cancel).await?,
            Plan::Torrent { magnet, bytes } => download_torrent(ctx, &s, &http, magnet, bytes, &dir, id, cancel).await?,
        };
        if cancel.is_cancelled() {
            bail!("cancelled");
        }
        jobs.update(id, |j| j.files = files.clone());

        // Verify checksums the catalog provided.
        if s.install.verify_checksums && entry.files.iter().any(|f| f.sha256.is_some()) {
            jobs.update(id, |j| {
                j.state = JobState::Verifying;
                j.message = "Verifying checksums".into();
                j.speed = 0;
            });
            for rf in entry.files.iter().filter(|f| f.sha256.is_some()) {
                let Some(local) = files.iter().find(|p| p.file_name().map(|n| n.to_string_lossy() == rf.name).unwrap_or(false)) else { continue };
                let want = rf.sha256.clone().unwrap();
                let path = local.clone();
                let got = tokio::task::spawn_blocking(move || sha256_file(&path)).await??;
                if got != want {
                    let _ = std::fs::remove_file(local);
                    bail!("Checksum mismatch for {} (the file was deleted, retry to download it again)", rf.name);
                }
                jobs.log(id, format!("Checksum OK: {}", rf.name));
            }
        }
    }

    if !(s.install.auto_install || jobs.get(id).map(|j| j.install_requested).unwrap_or(false)) {
        jobs.update(id, |j| {
            j.state = JobState::Downloaded;
            j.progress = 100.0;
            j.speed = 0;
            j.message = "Downloaded. Click Install when ready.".into();
        });
        crate::notify(&jobs.app, "Download finished", &entry.title);
        return Ok(());
    }

    // Install
    jobs.log(id, "Download complete, installing");
    jobs.update(id, |j| {
        j.state = JobState::Installing;
        j.speed = 0;
        j.progress = 100.0;
        j.message = "Installing".into();
    });
    let s2 = s.clone();
    let entry2 = entry.clone();
    let files2 = files.clone();
    let jobs2 = jobs.clone();
    let id2 = id.to_string();
    let installed = tokio::task::spawn_blocking(move || {
        let mut sink = |line: bool, m: &str| {
            if line {
                jobs2.log(&id2, m);
            } else {
                let m = m.to_string();
                jobs2.update(&id2, |j| j.message = m);
            }
        };
        install::install(&entry2, &files2, &s2, &mut install::Reporter::new(&mut sink))
    })
    .await?
    .map_err(|e| {
        jobs.update(id, |j| j.message = "Install failed".into());
        e
    })?;

    let mut item = LibraryItem {
        id: entry.id.clone(),
        source_id: entry.source_id.clone(),
        title: entry.title.clone(),
        platform: entry.platform.clone(),
        version: entry.version.clone(),
        cover: entry.cover.clone(),
        install_dir: installed.install_dir.clone(),
        target: installed.target.clone(),
        args: installed.args.clone(),
        is_rom: installed.is_rom,
        installed_at: chrono::Utc::now().to_rfc3339(),
        steam_app_id: None,
        last_played: None,
    };
    ctx.library.upsert(item.clone());

    // Steam
    if s.steam.auto_import && item.target.is_some() {
        jobs.update(id, |j| {
            j.state = JobState::Importing;
            j.message = "Adding to Steam".into();
        });
        jobs.log(id, "Adding to Steam");
        match import_to_steam(&s, &http, &item, src.as_ref()).await {
            Ok(app_id) => {
                jobs.log(id, format!("Added to Steam (shortcut id {app_id})"));
                item.steam_app_id = Some(app_id);
                ctx.library.update(&item.id, |i| i.steam_app_id = Some(app_id));
            }
            Err(e) => {
                jobs.log(id, format!("Steam import failed: {e:#}"));
                jobs.update(id, |j| j.error = Some(format!("Installed, but Steam import failed: {e:#}")));
            }
        }
    }

    #[cfg(windows)]
    if s.general.folder_exclusion && s.general.folder_exclusion_cleanup {
        crate::defender::remove(&[s.general.download_dir.clone()]);
    }
    if s.install.auto_clean {
        let _ = std::fs::remove_dir(&dir); // only if empty
    }

    let note = if item.target.is_none() { " (pick its executable in the Library)" } else { "" };
    jobs.log(id, format!("Done: installed to {}{note}", item.install_dir.display()));
    jobs.update(id, |j| {
        j.state = JobState::Done;
        j.message = format!("Installed{note}");
        j.progress = 100.0;
    });
    crate::notify(&jobs.app, "Ready to play", &entry.title);
    let _ = jobs.app.emit("library-changed", ());
    Ok(())
}

pub async fn import_to_steam(s: &Settings, http: &reqwest::Client, item: &LibraryItem, src: Option<&crate::config::Source>) -> Result<u32> {
    let (prog, args, wd) = crate::library::launch_command(item, s)?;
    // On Linux, point Steam at the Windows .exe itself so Proton can be enabled per game.
    let (exe, args) = if !cfg!(windows) && !item.is_rom && item.target.as_ref().map(|t| t.extension().map(|e| e.eq_ignore_ascii_case("exe")).unwrap_or(false)).unwrap_or(false) {
        (item.target.clone().unwrap(), item.args.as_deref().map(install::split_args).unwrap_or_default())
    } else {
        (prog, args)
    };
    let launch = args.iter().map(|a| if a.contains(' ') { format!("\"{a}\"") } else { a.clone() }).collect::<Vec<_>>().join(" ");
    let mut tags = vec![];
    if !s.steam.tag.trim().is_empty() {
        tags.push(s.steam.tag.trim().to_string());
    }
    if item.is_rom {
        tags.push(item.platform.to_uppercase());
    }
    let name = if item.is_rom { format!("{} ({})", item.title, item.platform.to_uppercase()) } else { item.title.clone() };
    let sc = steam::Shortcut { name, icon: if item.is_rom { None } else { item.target.clone() }, exe, start_dir: wd, launch_options: launch, tags };
    let art = if s.steam.add_artwork {
        let auth: Option<httpdl::AuthFn> = match (src, item.cover.as_deref()) {
            (Some(src), Some(c)) if sources::same_origin(src, c) => {
                let src = src.clone();
                Some(Arc::new(move |rb| sources::apply_auth(&src, rb)))
            }
            _ => None,
        };
        Some(steam::fetch_artwork(http, &item.title, item.cover.as_deref(), auth.as_ref()).await)
    } else {
        None
    };
    Ok(steam::import(s, &sc, art).await?.app_id)
}

fn sha256_file(p: &Path) -> Result<String> {
    let mut f = std::fs::File::open(p)?;
    let mut h = Sha256::new();
    std::io::copy(&mut f, &mut h)?;
    Ok(hex::encode(h.finalize()))
}

fn debrid_wanted_for_hoster(s: &Settings) -> bool {
    matches!(s.debrid.use_for, DebridUse::HostersAndTorrents | DebridUse::Always)
}
fn debrid_wanted_for_torrent(s: &Settings) -> bool {
    !matches!(s.debrid.use_for, DebridUse::Never)
}

#[allow(clippy::too_many_arguments)]
async fn resolve(
    ctx: &Ctx,
    s: &Settings,
    http: &reqwest::Client,
    entry: &CatalogEntry,
    src: Option<&crate::config::Source>,
    id: &str,
    cancel: &CancellationToken,
) -> Result<Plan> {
    let route = ctx.jobs.get(id).map(|j| j.route).unwrap_or_default();
    let forced = matches!(route, Route::Debrid(_));
    let chain = match route {
        Route::Auto => debrid_chain(s, http),
        Route::Direct => vec![],
        Route::Debrid(p) => vec![Debrid::new(p, http.clone()).with_context(|| format!("No API key is saved for {}. Add it in Settings > Debrid.", p.info().name))?],
    };

    if !entry.files.is_empty() {
        let mut out = vec![];
        for f in &entry.files {
            let own = src.map(|x| sources::same_origin(x, &f.url)).unwrap_or(false);
            // Automatic: your own site is fetched directly. A debrid service picked by hand is tried
            // for every file (falling back to direct for your own site, which it may not be able to reach).
            let use_debrid = !chain.is_empty() && (forced || (!own && debrid_wanted_for_hoster(s)));
            if use_debrid {
                let mut last_err = None;
                let mut got = None;
                for d in &chain {
                    match d.unlock(&f.url).await {
                        Ok(l) => {
                            got = Some((l, d.provider.info().name));
                            break;
                        }
                        Err(e) => last_err = Some(e),
                    }
                }
                match got {
                    Some((links, via)) => {
                        ctx.jobs.log(id, format!("{via} unlocked {} -> {} link(s)", f.name, links.len()));
                        ctx.jobs.update(id, |j| j.via = via.to_string());
                        for l in links {
                            out.push((l, false, f.sha256.clone()));
                        }
                        continue;
                    }
                    None if forced && !own => {
                        let e = last_err.map(|e| format!("{e:#}")).unwrap_or_default();
                        bail!("{} could not unlock {}: {e}", chain[0].provider.info().name, f.name);
                    }
                    // File hosts only ever return a web page to a plain download, so a direct fallback is pointless.
                    None if !own && url::Url::parse(&f.url).map(|u| sources::is_hoster(&u)).unwrap_or(false) => {
                        let tried: Vec<&str> = chain.iter().map(|d| d.provider.info().name).collect();
                        let e = last_err.map(|e| format!("{e:#}")).unwrap_or_default();
                        bail!("{} couldn't unlock {} ({e}). Try a different service under \"Retry via\", or check that it supports this file host.", tried.join(", "), f.name);
                    }
                    None if !own => {
                        tracing::warn!("debrid unlock failed for {}: {:?}; trying direct", f.url, last_err);
                    }
                    None => {}
                }
            }
            if chain.is_empty() && !own && !matches!(route, Route::Direct) && url::Url::parse(&f.url).map(|u| sources::is_hoster(&u)).unwrap_or(false) {
                let host = url::Url::parse(&f.url).ok().and_then(|u| u.host_str().map(String::from)).unwrap_or_default();
                bail!("{} is on {host}, a file host that needs a debrid service. Add a debrid API key in Settings > Debrid, then Retry.", f.name);
            }
            let host = url::Url::parse(&f.url).ok().and_then(|u| u.host_str().map(String::from)).unwrap_or_default();
            ctx.jobs.log(id, format!("{}: direct from {host}{}", f.name, if own { " (your source)" } else { "" }));
            out.push((DirectLink { url: f.url.clone(), filename: f.name.clone(), size: f.size }, own, f.sha256.clone()));
        }
        if ctx.jobs.get(id).map(|j| j.via.is_empty()).unwrap_or(true) {
            ctx.jobs.update(id, |j| j.via = "Direct".into());
        }
        return Ok(Plan::Direct(out));
    }

    // Torrent
    let mut bytes = None;
    if let Some(t) = &entry.torrent_url {
        let mut rb = http.get(t);
        if let Some(src) = src.filter(|x| sources::same_origin(x, t)) {
            rb = sources::apply_auth(src, rb);
        }
        bytes = Some(rb.send().await?.error_for_status()?.bytes().await?.to_vec());
    }
    let magnet = entry.magnet.clone();
    if magnet.is_none() && bytes.is_none() {
        bail!("This entry has no files, magnet or torrent to download");
    }

    if (forced || debrid_wanted_for_torrent(s)) && !chain.is_empty() {
        let hash = magnet.as_deref().and_then(sources::magnet_hash).or_else(|| bytes.as_deref().and_then(remote::torrent_info_hash));
        let mut errors = vec![];
        for d in &chain {
            if s.debrid.cached_only {
                if let (Some(h), Some(false)) = (&hash, match &hash { Some(h) => d.is_cached(h).await, None => None }) {
                    errors.push(format!("{}: not cached ({h})", d.provider.info().name));
                    continue;
                }
            }
            let name = d.provider.info().name;
            ctx.jobs.update(id, |j| j.via = name.to_string());
            ctx.jobs.log(id, format!("Sending torrent to {name}"));
            let jobs = ctx.jobs.clone();
            let idc = id.to_string();
            match d
                .resolve_torrent(magnet.as_deref(), bytes.clone(), cancel, |st| {
                    let msg = format!("{name}: {} {:.0}%", st.status, st.progress);
                    jobs.update(&idc, |j| {
                        j.message = msg;
                        j.progress = st.progress.min(99.0);
                        j.peers = st.seeders;
                    })
                })
                .await
            {
                Ok((remote_id, links)) => {
                    if s.debrid.cleanup_remote {
                        let d2 = d.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_secs(3600 * 6)).await; // keep links valid while downloading
                            let _ = d2.delete(&remote_id).await;
                        });
                    }
                    return Ok(Plan::Direct(links.into_iter().map(|l| (l, false, None)).collect()));
                }
                Err(e) if cancel.is_cancelled() => return Err(e),
                Err(e) => errors.push(format!("{name}: {e:#}")),
            }
        }
        if s.engines.torrent == TorrentEngine::DebridOnly || forced {
            bail!("No debrid service could resolve this torrent:\n{}", errors.join("\n"));
        }
        tracing::warn!("debrid failed, falling back to torrent engine: {}", errors.join("; "));
    } else if s.engines.torrent == TorrentEngine::DebridOnly {
        bail!("Torrent engine is set to \"Debrid only\" but no debrid API key is saved");
    }
    Ok(Plan::Torrent { magnet, bytes })
}

struct Ticker {
    last: Mutex<(Instant, u64, f64)>,
}
impl Ticker {
    fn new() -> Self {
        Self { last: Mutex::new((Instant::now(), 0, 0.0)) }
    }
    fn speed(&self, done: u64) -> u64 {
        let mut l = self.last.lock();
        let dt = l.0.elapsed().as_secs_f64();
        if dt >= 0.5 {
            let inst = (done.saturating_sub(l.1)) as f64 / dt;
            l.2 = if l.2 == 0.0 { inst } else { l.2 * 0.7 + inst * 0.3 };
            *l = (Instant::now(), done, l.2);
        }
        l.2 as u64
    }
}

#[allow(clippy::too_many_arguments)]
async fn download_direct(
    ctx: &Ctx,
    s: &Settings,
    http: &reqwest::Client,
    links: &[(DirectLink, bool, Option<String>)],
    dir: &Path,
    src: Option<&crate::config::Source>,
    id: &str,
    cancel: &CancellationToken,
) -> Result<Vec<PathBuf>> {
    let jobs = &ctx.jobs;
    let known_total: u64 = links.iter().filter_map(|l| l.0.size).sum();
    let done_before = Arc::new(AtomicU64::new(0));
    let ticker = Ticker::new();
    let mut out = vec![];
    jobs.update(id, |j| {
        j.state = JobState::Downloading;
        j.message = format!("Downloading {} file(s)", links.len());
        j.total = known_total;
    });

    for (i, (link, use_auth, _sha)) in links.iter().enumerate() {
        let auth: Option<httpdl::AuthFn> = match (use_auth, src) {
            (true, Some(src)) => {
                let src = src.clone();
                Some(Arc::new(move |rb| sources::apply_auth(&src, rb)))
            }
            _ => None,
        };
        let name = if link.filename.is_empty() { format!("file{i}") } else { install::safe_dir_name(&link.filename) };
        let dest = dir.join(&name);
        out.push(dest.clone());
        if let (Some(sz), Ok(m)) = (link.size, std::fs::metadata(&dest)) {
            if m.len() == sz {
                jobs.log(id, format!("{name}: already downloaded ({})", crate::install::fmt_bytes_pub(sz)));
                done_before.fetch_add(sz, Ordering::Relaxed);
                continue;
            }
        }
        let label = format!("Downloading {} ({}/{})", name, i + 1, links.len());
        jobs.log(id, format!("Downloading {name} ({}/{}){}", i + 1, links.len(), link.size.map(|s| format!(", {}", crate::install::fmt_bytes_pub(s))).unwrap_or_default()));
        let file_started = Instant::now();

        match s.engines.http {
            HttpEngine::Builtin => {
                let opts = httpdl::HttpOptions {
                    split: s.network.split,
                    min_split_size: s.network.min_split_size,
                    max_retries: s.network.max_retries,
                    global_limit: jobs.global_limit.clone(),
                    job_limit: RateLimiter::new(s.limits.max_download),
                    auth,
                };
                let progress = httpdl::Progress::new();
                let fut = httpdl::download(http, &link.url, &dest, &opts, progress.clone(), cancel.clone());
                tokio::pin!(fut);
                loop {
                    tokio::select! {
                        r = &mut fut => { r?; break; }
                        _ = tokio::time::sleep(Duration::from_millis(500)) => {
                            let cur = done_before.load(Ordering::Relaxed) + progress.downloaded.load(Ordering::Relaxed);
                            let total = known_total.max(done_before.load(Ordering::Relaxed) + progress.total.load(Ordering::Relaxed));
                            let speed = ticker.speed(cur);
                            let label = label.clone();
                            jobs.update(id, |j| {
                                j.downloaded = cur;
                                j.total = total;
                                j.speed = speed;
                                j.progress = if total > 0 { cur as f64 * 100.0 / total as f64 } else { 0.0 };
                                j.eta_secs = if speed > 0 && total > cur { Some((total - cur) / speed) } else { None };
                                j.message = label;
                            });
                        }
                    }
                }
                install::check_payload(&dest, &link.url)?;
                let got = std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
                let secs = file_started.elapsed().as_secs_f64().max(0.001);
                jobs.log(id, format!("{name}: done, {} in {:.0}s ({}/s)", crate::install::fmt_bytes_pub(got), secs, crate::install::fmt_bytes_pub((got as f64 / secs) as u64)));
                done_before.fetch_add(progress.total.load(Ordering::Relaxed).max(progress.downloaded.load(Ordering::Relaxed)), Ordering::Relaxed);
            }
            HttpEngine::Aria2 => {
                jobs.aria2.ensure(http, s).await?;
                let mut headers = vec![];
                if let Some(src) = src.filter(|_| *use_auth) {
                    // Build the header aria2 should send by applying auth to a dummy request.
                    if let Ok(req) = sources::apply_auth(src, http.get(&link.url)).build() {
                        for (k, v) in req.headers() {
                            headers.push(format!("{}: {}", k, v.to_str().unwrap_or("")));
                        }
                    }
                }
                let gid = jobs.aria2.add_uri(http, s, &link.url, dir, Some(&name), headers).await?;
                let base = done_before.load(Ordering::Relaxed);
                let st = jobs
                    .aria2
                    .wait(http, s, gid, cancel, |st| {
                        let cur = base + st.completed;
                        let total = known_total.max(base + st.total);
                        let label = label.clone();
                        jobs.update(id, |j| {
                            j.downloaded = cur;
                            j.total = total;
                            j.speed = st.speed;
                            j.progress = if total > 0 { cur as f64 * 100.0 / total as f64 } else { 0.0 };
                            j.eta_secs = if st.speed > 0 && total > cur { Some((total - cur) / st.speed) } else { None };
                            j.message = label;
                        });
                    })
                    .await?;
                install::check_payload(&dest, &link.url)?;
                jobs.log(id, format!("{name}: done via aria2, {} in {:.0}s", crate::install::fmt_bytes_pub(st.total), file_started.elapsed().as_secs_f64()));
                done_before.fetch_add(st.total, Ordering::Relaxed);
            }
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
async fn download_torrent(
    ctx: &Ctx,
    s: &Settings,
    http: &reqwest::Client,
    magnet: Option<String>,
    bytes: Option<Vec<u8>>,
    dir: &Path,
    id: &str,
    cancel: &CancellationToken,
) -> Result<Vec<PathBuf>> {
    let jobs = &ctx.jobs;
    jobs.update(id, |j| {
        j.state = JobState::Downloading;
        j.message = "Connecting to peers".into();
    });
    let report = |p: f64, speed: u64, peers: u32, total: u64, msg: String| {
        jobs.update(id, |j| {
            j.progress = p;
            j.speed = speed;
            j.peers = Some(peers);
            j.total = total;
            j.downloaded = (total as f64 * p / 100.0) as u64;
            j.eta_secs = if speed > 0 && total > j.downloaded { Some((total - j.downloaded) / speed) } else { None };
            j.message = msg;
        })
    };
    let root: PathBuf = match s.engines.torrent {
        TorrentEngine::Aria2 | TorrentEngine::DebridOnly => {
            jobs.update(id, |j| j.via = "aria2 (BitTorrent)".into());
            jobs.aria2.ensure(http, s).await?;
            let gid = match (&bytes, &magnet) {
                (Some(b), _) => jobs.aria2.add_torrent(http, s, b, dir).await?,
                (None, Some(m)) => jobs.aria2.add_uri(http, s, m, dir, None, vec![]).await?,
                _ => bail!("nothing to download"),
            };
            let st = jobs
                .aria2
                .wait(http, s, gid, cancel, |st| {
                    let p = if st.total > 0 { st.completed as f64 * 100.0 / st.total as f64 } else { 0.0 };
                    let msg = if st.total == 0 { "Fetching torrent metadata".to_string() } else { format!("Downloading {}", st.name.clone().unwrap_or_default()) };
                    report(p, st.speed, st.connections, st.total, msg);
                })
                .await?;
            return Ok(st.files);
        }
        TorrentEngine::QBittorrent => {
            jobs.update(id, |j| j.via = "qBittorrent".into());
            remote::qbittorrent(http, s, magnet.as_deref(), bytes, dir, cancel, |p| report(p.progress, p.speed, p.peers, p.total, format!("qBittorrent: {}", p.state))).await?
        }
        TorrentEngine::Transmission => {
            jobs.update(id, |j| j.via = "Transmission".into());
            remote::transmission(http, s, magnet.as_deref(), bytes, dir, cancel, |p| report(p.progress, p.speed, p.peers, p.total, "Transmission: downloading".into())).await?
        }
    };
    // Expand a folder result into its files.
    if root.is_dir() {
        Ok(walkdir::WalkDir::new(&root).into_iter().filter_map(|e| e.ok()).filter(|e| e.file_type().is_file()).map(|e| e.path().to_path_buf()).collect())
    } else if root.exists() {
        Ok(vec![root])
    } else {
        Err(anyhow!("The torrent client finished, but {} is not reachable from this PC. Set the client's save path to a folder this PC can access.", root.display()))
    }
}
