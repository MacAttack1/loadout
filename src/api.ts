import { invoke, convertFileSrc } from "@tauri-apps/api/core";

export type Provider = "torbox" | "realdebrid" | "alldebrid" | "premiumize" | "debridlink" | "deepbrid";

export interface RemoteFile { url: string; name: string; size?: number | null; sha256?: string | null }
export interface InstallSpec { kind: "auto" | "archive" | "installer" | "portable" | "rom"; exe?: string | null; args?: string | null; setup?: string | null; setup_args?: string | null }
export interface CatalogEntry {
  id: string; source_id: string; title: string; platform: string; version?: string | null;
  cover?: string | null; background?: string | null; description?: string | null; tags: string[]; nsfw: boolean;
  size?: number | null; files: RemoteFile[]; magnet?: string | null; torrent_url?: string | null; install: InstallSpec;
}
export type Route = { kind: "auto" } | { kind: "direct" } | { kind: "debrid"; provider: Provider };
export type JobState = "Queued" | "Resolving" | "Downloading" | "Verifying" | "Downloaded" | "Installing" | "Importing" | "Done" | "Paused" | "Failed" | "Cancelled";
export interface Job {
  id: string; entry: CatalogEntry; state: JobState; progress: number; downloaded: number; total: number; speed: number;
  eta_secs?: number | null; peers?: number | null; message: string; error?: string | null; via: string; files: string[]; created: string;
  route: Route;
  log: string[];
}
export interface LibraryItem {
  id: string; source_id: string; title: string; platform: string; version?: string | null; cover?: string | null;
  install_dir: string; target?: string | null; args?: string | null; is_rom: boolean; installed_at: string; steam_app_id?: number | null; last_played?: string | null;
}
export interface ProviderInfo {
  id: Provider; name: string; description: string; website: string; key_url: string;
  supports_torrents: boolean; supports_hosters: boolean; supports_cache_check: boolean; has_key: boolean;
}
export interface Account { username: string; premium: boolean; expires?: string | null; detail?: string | null }

export interface Source {
  id: string; name: string; url: string; enabled: boolean; kind: "Auto" | "Json" | "Html" | "Sitemap";
  auth: "None" | "Basic" | "Bearer" | "Header"; auth_user: string; auth_header: string; scrape_depth: number; refresh_minutes: number;
  sitemap_url: string; sitemap_filter: string; page_filter: string; concurrency: number;
}
export interface UpdateInfo {
  current: string; latest?: string | null; url?: string | null; newer: boolean;
  install_kind: "nsis" | "msi" | "appimage" | "flatpak" | "deb" | "rpm" | "manual"; install_label: string; can_install: boolean; notes?: string | null;
}
export interface IndexStats { pages: number; fetched: number; reused: number; failed: number; entries: number }
export interface SourceReport { source: string; mode: string; count: number; stats?: IndexStats | null }
export interface IndexProgress { source: string; phase: string; done: number; total: number }
export interface Emulator { platform: string; name: string; exe: string; args: string }
export interface Settings {
  general: { download_dir: string; install_dir: string; rom_dir: string; concurrent_downloads: number; folder_exclusion: boolean; folder_exclusion_cleanup: boolean };
  cache: { cache_size: number };
  limits: { max_overall_download: number | null; max_overall_upload: number | null; max_download: number | null; max_upload: number | null };
  network: { max_connection_per_server: number; split: number; min_split_size: number; connect_timeout_secs: number; rw_timeout_secs: number; max_retries: number; user_agent: string };
  bittorrent: { enable_dht: boolean; listen_port: number; max_peers: number; seed_ratio: number | null; seed_time: number | null };
  rpc: { port: number; token: string | null; start_daemon: boolean; file_allocation: "Auto" | "Falloc" | "Prealloc" | "None"; binary_path: string };
  engines: {
    http: "Builtin" | "Aria2"; torrent: "Aria2" | "QBittorrent" | "Transmission" | "DebridOnly";
    qbittorrent: { url: string; username: string; save_path: string }; transmission: { url: string; username: string; save_path: string };
  };
  install: { auto_install: boolean; auto_clean: boolean; limit_2gb: boolean; install_directx: boolean; install_vcredist: boolean; installer_args: string; windows_runner: string; verify_checksums: boolean };
  dns: { use_system: boolean; primary: string; secondary: string };
  display: { hide_nsfw: boolean; show_descriptions: boolean; close_to_tray: boolean; hide_splashscreen: boolean; theme: string; background_image: string | null; background_blur: number };
  debrid: { order: Provider[]; use_for: "Never" | "HostersAndTorrents" | "TorrentsOnly" | "Always"; cached_only: boolean; cleanup_remote: boolean };
  sources: Source[];
  steam: { auto_import: boolean; steam_path: string; user_ids: string[]; restart_steam: boolean; add_artwork: boolean; tag: string; remove_on_uninstall: boolean };
  emulators: Emulator[];
  updates: { check_on_start: boolean; auto_install: boolean; repo: string };
}

export const api = {
  getSettings: () => invoke<Settings>("get_settings"),
  saveSettings: (settings: Settings) => invoke<void>("save_settings", { settings }),
  defaultEmulators: () => invoke<Emulator[]>("default_emulators"),
  setSecret: (kind: string, value: string, id?: string) => invoke<void>("set_secret", { kind, id, value }),
  hasSecret: (kind: string, id?: string) => invoke<{ set: boolean }>("has_secret", { kind, id }),
  providers: () => invoke<ProviderInfo[]>("debrid_providers"),
  debridSaveKey: (provider: Provider, key: string) => invoke<Account>("debrid_save_key", { provider, key }),
  debridRemoveKey: (provider: Provider) => invoke<void>("debrid_remove_key", { provider }),
  debridAccount: (provider: Provider) => invoke<Account>("debrid_account", { provider }),
  getCatalog: () => invoke<CatalogEntry[]>("get_catalog"),
  refreshCatalog: (full = false) => invoke<{ entries: CatalogEntry[]; errors: string[]; reports: SourceReport[] }>("refresh_catalog", { full }),
  search: (query: string, platform: string, limit = 600) => invoke<string[]>("search_catalog", { query, platform, limit }),
  testSource: (source: Source) => invoke<number>("test_source", { source }),
  cachedImage: (url: string, sourceId?: string) => invoke<string>("cached_image", { url, sourceId }),
  cacheInfo: () => invoke<{ used: number; log_dir: string }>("cache_info"),
  clearCache: () => invoke<void>("clear_cache"),
  enqueue: (entry: CatalogEntry, installNow = false, route: Route = { kind: "auto" }) => invoke<Job>("enqueue", { entry, installNow, route }),
  enqueueLink: (link: string, title: string, platform?: string, route: Route = { kind: "auto" }) => invoke<Job>("enqueue_link", { link, title, platform, route }),
  jobs: () => invoke<Job[]>("list_jobs"),
  pause: (id: string) => invoke<void>("pause_job", { id }),
  resume: (id: string, route?: Route) => invoke<void>("resume_job", { id, route }),
  cancel: (id: string, deleteFiles: boolean) => invoke<void>("cancel_job", { id, deleteFiles }),
  installJob: (id: string) => invoke<void>("install_job", { id }),
  clearFinished: () => invoke<void>("clear_finished_jobs"),
  library: () => invoke<LibraryItem[]>("library_list"),
  launch: (id: string) => invoke<void>("launch_game", { id }),
  setTarget: (id: string, path: string, args?: string) => invoke<void>("set_game_target", { id, path, args }),
  addToSteam: (id: string) => invoke<number>("add_to_steam", { id }),
  removeFromSteam: (id: string) => invoke<void>("remove_from_steam", { id }),
  uninstall: (id: string, deleteFiles: boolean) => invoke<void>("uninstall_game", { id, deleteFiles }),
  steamInfo: () => invoke<{ root: string | null; users: { id: string; name?: string | null }[] }>("steam_info"),
  engineInfo: () => invoke<{ aria2: string | null; platform: string; version: string }>("engine_info"),
  checkUpdates: () => invoke<UpdateInfo>("check_updates"),
  installUpdate: () => invoke<void>("install_update"),
  openPath: (path: string) => invoke<void>("open_path", { path }),
};

const imgCache = new Map<string, Promise<string>>();
export function imageSrc(url: string | null | undefined, sourceId?: string): Promise<string | null> {
  if (!url) return Promise.resolve(null);
  if (url.startsWith("data:")) return Promise.resolve(url);
  if (!imgCache.has(url)) {
    imgCache.set(url, api.cachedImage(url, sourceId).then((p) => convertFileSrc(p)).catch(() => url));
  }
  return imgCache.get(url)!;
}

export function fmtBytes(n?: number | null): string {
  if (!n) return "—";
  const u = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  let v = n;
  while (v >= 1024 && i < u.length - 1) { v /= 1024; i++; }
  return `${v.toFixed(v >= 100 || i === 0 ? 0 : 1)} ${u[i]}`;
}

export function fmtEta(s?: number | null): string {
  if (s == null) return "";
  if (s < 60) return `${s}s`;
  if (s < 3600) return `${Math.floor(s / 60)}m ${s % 60}s`;
  return `${Math.floor(s / 3600)}h ${Math.floor((s % 3600) / 60)}m`;
}

export const PLATFORM_NAMES: Record<string, string> = {
  pc: "PC", nes: "NES", snes: "SNES", n64: "N64", gb: "Game Boy", gbc: "Game Boy Color", gba: "GBA", nds: "DS", "3ds": "3DS",
  genesis: "Genesis", mastersystem: "Master System", gamegear: "Game Gear", psx: "PlayStation", ps2: "PS2", psp: "PSP",
  gamecube: "GameCube", wii: "Wii", switch: "Switch", dreamcast: "Dreamcast", saturn: "Saturn", pcengine: "PC Engine",
  atari2600: "Atari 2600", wonderswan: "WonderSwan",
};
export const platformName = (p: string) => PLATFORM_NAMES[p] ?? p.toUpperCase();
