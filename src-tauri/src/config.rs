//! All user settings. Mirrors every Fit-Launcher settings section
//! (general, cache, transfer limits, network, bittorrent, aria2 rpc, install,
//! dns, display, debrid) and adds sources, torrent engines, Steam and emulators.
//! Secrets (API keys, passwords) never live here; see `secrets.rs`.

use std::path::{Path, PathBuf};

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

use crate::debrid::Provider;

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct General {
    pub download_dir: PathBuf,
    pub install_dir: PathBuf,
    pub rom_dir: PathBuf,
    pub concurrent_downloads: u32,
    /// Windows only: add download/install folders to Windows Defender exclusions.
    pub folder_exclusion: bool,
    /// Windows only: remove those exclusions again when a job finishes.
    pub folder_exclusion_cleanup: bool,
}

impl Default for General {
    fn default() -> Self {
        let dirs = directories::UserDirs::new();
        let home = dirs.as_ref().map(|d| d.home_dir().to_path_buf()).unwrap_or_else(|| PathBuf::from("."));
        let dl = dirs
            .as_ref()
            .and_then(|d| d.download_dir().map(|p| p.to_path_buf()))
            .unwrap_or_else(|| home.join("Downloads"))
            .join("Loadout");
        Self {
            download_dir: dl,
            install_dir: home.join("Games"),
            rom_dir: home.join("ROMs"),
            concurrent_downloads: 3,
            folder_exclusion: false,
            folder_exclusion_cleanup: true,
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct CacheSettings {
    /// Max image cache size in bytes.
    pub cache_size: u64,
}
impl Default for CacheSettings {
    fn default() -> Self {
        Self { cache_size: 512 * 1024 * 1024 }
    }
}

/// Bytes/sec, `None` = unlimited.
#[derive(Clone, Serialize, Deserialize, Debug, Default)]
#[serde(default)]
pub struct TransferLimits {
    pub max_overall_download: Option<u64>,
    pub max_overall_upload: Option<u64>,
    pub max_download: Option<u64>,
    pub max_upload: Option<u64>,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Network {
    pub max_connection_per_server: u32,
    pub split: u32,
    pub min_split_size: u64,
    pub connect_timeout_secs: u64,
    pub rw_timeout_secs: u64,
    pub max_retries: u32,
    pub user_agent: String,
}
impl Default for Network {
    fn default() -> Self {
        Self {
            max_connection_per_server: 5,
            split: 8,
            min_split_size: 1 << 20,
            connect_timeout_secs: 15,
            rw_timeout_secs: 30,
            max_retries: 8,
            user_agent: format!("Loadout/{}", env!("CARGO_PKG_VERSION")),
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Bittorrent {
    pub enable_dht: bool,
    pub listen_port: u16,
    pub max_peers: u32,
    pub seed_ratio: Option<f32>,
    /// Minutes.
    pub seed_time: Option<u32>,
}
impl Default for Bittorrent {
    fn default() -> Self {
        Self { enable_dht: true, listen_port: 6881, max_peers: 60, seed_ratio: None, seed_time: Some(0) }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub enum FileAllocation {
    Auto,
    Falloc,
    Prealloc,
    None,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Aria2 {
    pub port: u16,
    pub token: Option<String>,
    pub start_daemon: bool,
    pub file_allocation: FileAllocation,
    /// Empty = bundled sidecar, then PATH.
    pub binary_path: String,
}
impl Default for Aria2 {
    fn default() -> Self {
        Self { port: 6899, token: None, start_daemon: true, file_allocation: FileAllocation::Auto, binary_path: String::new() }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub enum HttpEngine {
    /// Built-in segmented, resumable downloader.
    Builtin,
    Aria2,
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub enum TorrentEngine {
    Aria2,
    QBittorrent,
    Transmission,
    /// Only resolve torrents through the debrid service.
    DebridOnly,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct RemoteClient {
    pub url: String,
    pub username: String,
    /// Folder the remote client should save into (must be reachable by this machine).
    pub save_path: String,
}
impl Default for RemoteClient {
    fn default() -> Self {
        Self { url: String::new(), username: String::new(), save_path: String::new() }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Engines {
    pub http: HttpEngine,
    pub torrent: TorrentEngine,
    pub qbittorrent: RemoteClient,
    pub transmission: RemoteClient,
}
impl Default for Engines {
    fn default() -> Self {
        Self {
            http: HttpEngine::Builtin,
            torrent: TorrentEngine::Aria2,
            qbittorrent: RemoteClient { url: "http://127.0.0.1:8080".into(), ..Default::default() },
            transmission: RemoteClient { url: "http://127.0.0.1:9091/transmission/rpc".into(), ..Default::default() },
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Install {
    pub auto_install: bool,
    /// Delete downloaded archives/installers after a successful install.
    pub auto_clean: bool,
    /// Low-memory mode: single-threaded extraction and caps installer memory where supported.
    pub limit_2gb: bool,
    pub install_directx: bool,
    pub install_vcredist: bool,
    /// Extra args passed to setup executables. Empty = auto-detect Inno/NSIS/MSI.
    pub installer_args: String,
    /// Linux: command used to run Windows installers/games (e.g. "wine" or a Proton path).
    pub windows_runner: String,
    /// Verify sha256 checksums from the catalog before installing.
    pub verify_checksums: bool,
}
impl Default for Install {
    fn default() -> Self {
        Self {
            auto_install: true,
            auto_clean: true,
            limit_2gb: false,
            install_directx: true,
            install_vcredist: true,
            installer_args: String::new(),
            windows_runner: "wine".into(),
            verify_checksums: true,
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Dns {
    pub use_system: bool,
    pub primary: String,
    pub secondary: String,
}
impl Default for Dns {
    fn default() -> Self {
        Self { use_system: true, primary: "1.1.1.1".into(), secondary: "8.8.8.8".into() }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Display {
    pub hide_nsfw: bool,
    pub show_descriptions: bool,
    pub close_to_tray: bool,
    pub hide_splashscreen: bool,
    pub theme: String,
    pub background_image: Option<String>,
    pub background_blur: u32,
}
impl Default for Display {
    fn default() -> Self {
        Self {
            hide_nsfw: true,
            show_descriptions: true,
            close_to_tray: false,
            hide_splashscreen: false,
            theme: "midnight".into(),
            background_image: None,
            background_blur: 12,
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub enum DebridUse {
    Never,
    /// Hoster links (mega, 1fichier, ...) and torrents go through debrid; your own site is direct.
    HostersAndTorrents,
    /// Only torrents/magnets.
    TorrentsOnly,
    Always,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Debrid {
    /// Providers to try, in order. First one with a stored key wins; on failure the next is tried.
    pub order: Vec<Provider>,
    pub use_for: DebridUse,
    /// Skip torrents that are not already cached on the provider (instant only).
    pub cached_only: bool,
    /// Remove the torrent from the provider once downloaded.
    pub cleanup_remote: bool,
}
impl Default for Debrid {
    fn default() -> Self {
        Self {
            order: Provider::all(),
            use_for: DebridUse::HostersAndTorrents,
            cached_only: false,
            cleanup_remote: true,
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub enum SourceAuth {
    None,
    /// Username in `auth_user`, password in keyring.
    Basic,
    /// Token in keyring, sent as `Authorization: Bearer`.
    Bearer,
    /// Header name in `auth_header`, value in keyring.
    Header,
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub enum SourceKind {
    /// Try JSON catalog first, fall back to HTML scraping.
    Auto,
    Json,
    Html,
    /// Index every page listed in the site's sitemap(s).
    Sitemap,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Source {
    pub id: String,
    pub name: String,
    pub url: String,
    pub enabled: bool,
    pub kind: SourceKind,
    pub auth: SourceAuth,
    pub auth_user: String,
    pub auth_header: String,
    /// How many directory levels the HTML scraper follows.
    pub scrape_depth: u32,
    /// Refresh interval in minutes (0 = manual).
    pub refresh_minutes: u32,
    /// Sitemap or sitemap index URL. Empty = find it (robots.txt, /sitemap_index.xml, /sitemap.xml).
    pub sitemap_url: String,
    /// Only follow child sitemaps whose URL contains one of these (comma-separated), e.g. "post-sitemap".
    pub sitemap_filter: String,
    /// Only index pages whose URL contains one of these (comma-separated), e.g. "/games/".
    pub page_filter: String,
    /// Pages fetched at the same time while indexing.
    pub concurrency: u32,
}
impl Default for Source {
    fn default() -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            name: "My Library".into(),
            url: String::new(),
            enabled: true,
            kind: SourceKind::Auto,
            auth: SourceAuth::None,
            auth_user: String::new(),
            auth_header: "X-Api-Key".into(),
            scrape_depth: 3,
            refresh_minutes: 60,
            sitemap_url: String::new(),
            sitemap_filter: String::new(),
            page_filter: String::new(),
            concurrency: 6,
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Steam {
    pub auto_import: bool,
    /// Empty = auto-detect.
    pub steam_path: String,
    /// Steam3 account ids to import into. Empty = every account on this PC.
    pub user_ids: Vec<String>,
    /// Close and reopen Steam automatically so shortcuts.vdf can be written.
    pub restart_steam: bool,
    pub add_artwork: bool,
    /// Tag/collection added to every imported shortcut.
    pub tag: String,
    /// Remove the Steam shortcut when a game is uninstalled.
    pub remove_on_uninstall: bool,
}
impl Default for Steam {
    fn default() -> Self {
        Self {
            auto_import: true,
            steam_path: String::new(),
            user_ids: vec![],
            restart_steam: true,
            add_artwork: true,
            tag: "Loadout".into(),
            remove_on_uninstall: true,
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Emulator {
    /// Platform key as used by the catalog (snes, gba, psx, ...).
    pub platform: String,
    pub name: String,
    pub exe: String,
    /// `{rom}` is replaced by the quoted ROM path.
    pub args: String,
}
impl Default for Emulator {
    fn default() -> Self {
        Self { platform: String::new(), name: String::new(), exe: String::new(), args: "{rom}".into() }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Updates {
    pub check_on_start: bool,
    /// Download, install and restart into new versions without asking (waits for active downloads).
    pub auto_install: bool,
    /// GitHub "owner/repo" whose releases are checked.
    pub repo: String,
}
impl Default for Updates {
    fn default() -> Self {
        Self { check_on_start: true, auto_install: true, repo: "MacAttack1/loadout".into() }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug, Default)]
#[serde(default)]
pub struct Settings {
    pub general: General,
    pub cache: CacheSettings,
    pub limits: TransferLimits,
    pub network: Network,
    pub bittorrent: Bittorrent,
    pub rpc: Aria2,
    pub engines: Engines,
    pub install: Install,
    pub dns: Dns,
    pub display: Display,
    pub debrid: Debrid,
    pub sources: Vec<Source>,
    pub steam: Steam,
    pub emulators: Vec<Emulator>,
    pub updates: Updates,
}

pub fn default_emulators() -> Vec<Emulator> {
    let ra = if cfg!(windows) { r"C:\RetroArch-Win64\retroarch.exe" } else { "retroarch" };
    let core = |c: &str| {
        if cfg!(windows) {
            format!(r#"-L "C:\RetroArch-Win64\cores\{c}_libretro.dll" {{rom}}"#)
        } else {
            format!(r#"-L "~/.config/retroarch/cores/{c}_libretro.so" {{rom}}"#)
        }
    };
    [
        ("nes", "mesen"),
        ("snes", "snes9x"),
        ("n64", "mupen64plus_next"),
        ("gb", "gambatte"),
        ("gbc", "gambatte"),
        ("gba", "mgba"),
        ("nds", "melonds"),
        ("genesis", "genesis_plus_gx"),
        ("psx", "swanstation"),
        ("psp", "ppsspp"),
    ]
    .iter()
    .map(|(p, c)| Emulator { platform: p.to_string(), name: format!("RetroArch ({c})"), exe: ra.into(), args: core(c) })
    .collect()
}

pub struct ConfigStore {
    path: PathBuf,
    inner: RwLock<Settings>,
}

impl ConfigStore {
    pub fn load(dir: &Path) -> Self {
        let path = dir.join("settings.json");
        let mut s: Settings = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        if s.emulators.is_empty() {
            s.emulators = default_emulators();
        }
        // Versions before 0.4.0 saved an empty update repository; point those installs at the real one.
        if s.updates.repo.trim().is_empty() {
            s.updates.repo = Updates::default().repo;
        }
        let store = Self { path, inner: RwLock::new(s) };
        let _ = store.persist();
        store
    }

    pub fn get(&self) -> Settings {
        self.inner.read().clone()
    }

    pub fn set(&self, s: Settings) -> anyhow::Result<()> {
        *self.inner.write() = s;
        self.persist()
    }

    fn persist(&self) -> anyhow::Result<()> {
        if let Some(p) = self.path.parent() {
            std::fs::create_dir_all(p)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&*self.inner.read())?)?;
        std::fs::rename(tmp, &self.path)?;
        Ok(())
    }
}
