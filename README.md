# Loadout

A launcher for **your own** game and ROM library. Point it at your site, and every device you install it on can browse, download, install and play — with everything added to Steam automatically.

Built with Tauri 2 (Rust backend + TypeScript UI), using [Fit-Launcher](https://github.com/CarrotRub/Fit-Launcher) as the reference for structure and settings.

## Features

- **Sources** — any number of URLs. Reads a `catalog.json` if you host one, else indexes every page in the site's **sitemap** (found via robots.txt, `/sitemap_index.xml` or `/sitemap.xml`; sitemap indexes, `.xml.gz` and image sitemaps supported), else scrapes the page or folder listing (nginx/Apache/Caddy autoindex) for archives, installers, disc images, ROMs, magnets, `.torrent` files and hoster links. Optional login: HTTP Basic, Bearer token or custom header. Credentials are only ever sent to that site.
- **Sitemap indexing** — the approach Fit-Launcher uses, made incremental: only pages that are new or whose `<lastmod>` changed are fetched again (pages without lastmod are rechecked after 24 h), several at a time, and pages removed from the sitemap drop out. Each game page becomes an entry from its title/`og:title`, `og:image` or sitemap image, description, tags, "Size:" line, version in the title, and its download links (files on your site, hoster links, magnets, .torrent). Optional filters for which sitemaps (e.g. `post-sitemap`) and which page URLs (e.g. `/games/`) to index. **Rebuild index** re-reads everything.
- **Search index** — `search-index.json` (id, slug, title, href, platform, tags) is rebuilt after every refresh. Search is ranked and typo-tolerant: exact title, then title prefix, then word prefixes, then substring, then fuzzy word matches (1 typo for 4+ letters, 2 for 8+, swapped letters count as one), accents ignored, 150 ms debounce.
- **One-click install** — download → verify sha256 → extract (zip, 7z, split `.7z.001`, tar.gz/xz; RAR via 7-Zip/UnRAR) → run setup silently (Inno Setup / NSIS / MSI auto-detected) → DirectX / VC++ redistributables → detect the game exe → add to library → add to Steam.
- **ROMs** — go to `ROMs/<platform>/`, launch through the emulator you set per platform (RetroArch defaults included). Steam shortcuts launch the emulator with the ROM.
- **Steam import** — writes non-Steam shortcuts into every Steam account (or chosen ones), adds grid/hero/logo art (SteamGridDB key optional, else your site's cover), closes and reopens Steam when needed, backs up `shortcuts.vdf` first, removes the shortcut on uninstall.
- **Download via** — on each game's page (and the Add link dialog) pick Automatic (your settings), Direct, or one specific debrid service. Failed downloads can be retried through a different one from the Downloads page.
- **Web-page check** — if a link hands back a web page instead of the file (typical of file-host download pages), or an archive's first bytes don't match its type, Loadout stops before installing, deletes the bad file, and says which link it was; earlier bad downloads are re-checked before install too.
- **Debrid** — TorBox, Real-Debrid, AllDebrid, Premiumize, Debrid-Link and **Deepbrid**. Order them; the first with a key is used and the next is tried if it fails. Keys are validated on save and stored in the OS keyring.
- **Download engines** — built-in multi-connection downloader (resume after crash/restart, retries, rate limits) or aria2. **Torrent engines**: aria2, qBittorrent (WebUI), Transmission (RPC), or debrid-only.
- **All Fit-Launcher settings** — download path, concurrent downloads, Defender exclusions + cleanup; connections per server, splits, min split size, timeouts; per-download and overall transfer limits; DHT, listen port, max peers, seed ratio/time; aria2 RPC port/token/daemon/file allocation; auto-install, auto-clean, 2GB limit, DirectX, VC++; custom DNS; hide NSFW, close to tray, splashscreen, themes, background image + blur; cache size, clear cache, logs, update check.

## Setting up your site

Any static file server works. Example nginx with a password:

```nginx
location /library/ {
    alias /srv/library/;
    autoindex on;
    auth_basic "Library";
    auth_basic_user_file /etc/nginx/library.htpasswd;   # htpasswd -c /etc/nginx/library.htpasswd me
}
```

For the best result (exact titles, covers, checksums, custom exe/args), generate a catalog:

```sh
python3 tools/make_catalog.py /srv/library
```

Then in Loadout: **Settings → Sources → Add source**, URL `https://your.site/library/`, login *Username + password*. Press **Test**.

### catalog.json format

```json
{
  "games": [
    {
      "title": "Space Shooter",
      "platform": "pc",
      "cover": "pc/Space Shooter/cover.jpg",
      "files": [{ "url": "pc/Space Shooter/space-shooter.zip", "size": 7002760, "sha256": "…" }],
      "install": { "kind": "archive", "exe": "SpaceShooter.exe", "args": "-windowed" }
    },
    { "title": "Cool Game (USA)", "platform": "snes", "url": "snes/Cool Game (USA).sfc" },
    { "title": "Big Torrent", "platform": "pc", "magnet": "magnet:?xt=urn:btih:…" }
  ]
}
```

URLs may be relative to the catalog. `install.kind`: `auto` (default), `archive`, `installer` (+ `setup`, `setup_args`), `portable`, `rom`. Optional fields: `version`, `description`, `tags`, `nsfw`, `background`, `torrent`.

## Updates

Loadout checks `MacAttack1/loadout` releases on start and every 6 hours. With **Install updates automatically** on (the default), it downloads the file that matches how you installed it, checks it against the SHA-256 GitHub publishes for the release file, installs it and restarts:

| Installed as | How it updates |
|---|---|
| Windows setup `.exe` | runs the new setup silently (`/S`), then reopens Loadout |
| Windows `.msi` | `msiexec /passive` (one UAC prompt) |
| AppImage | replaces the `.AppImage` file in place |
| Flatpak | `flatpak install --user --bundle` on the host |
| `.deb` / `.rpm` | `pkexec dpkg -i` / `rpm -U` (password prompt) |

It waits for a game install in progress to finish; downloads that were running continue after the restart. Turn auto-install off to get a notice and an **Update & restart** button in Settings › Cache & Updates instead.

## Building

Every push to `main` runs the included workflow, which publishes a release named after the version in `src-tauri/tauri.conf.json` and (`.github/workflows/build.yml`) builds:

- Windows: NSIS installer (`Loadout_x.y.z_x64-setup.exe`), MSI, and a portable `loadout.exe`, with aria2c bundled
- Linux: AppImage, .deb and .rpm (aria2 is a package dependency), and **`Loadout.flatpak`** (aria2 bundled)

Locally:

```sh
npm install
npm run tauri dev     # run
npm run tauri build   # installers in src-tauri/target/release/bundle/
```

Linux needs `libwebkit2gtk-4.1-dev libgtk-3-dev librsvg2-dev libayatana-appindicator3-dev`.

## Flatpak

Install the bundle from the release (works on Steam Deck desktop mode, Bazzite, Fedora Atomic, etc.):

```sh
flatpak install --user ./Loadout.flatpak     # pulls the GNOME runtime from Flathub if needed
flatpak run com.loadout.launcher
```

Inside the sandbox Loadout starts host programs (Steam, wine/Proton, emulators, 7-Zip/UnRAR) with `flatpak-spawn --host`, and it can write to both native and Flatpak Steam. Your home folder is accessible, so games, ROMs and downloads go where they would otherwise. Building it yourself: `flatpak/com.loadout.launcher.yml` (copy a Loadout `.deb` next to it as `loadout.deb`).

## Tests

```sh
cd src-tauri
cargo test --lib                                  # unit tests
python3 ../tools/test-server.py /path/to/site 8765 &   # Basic auth me:secret, ranges
LOADOUT_E2E_URL=http://127.0.0.1:8765/library/ cargo test --lib e2e -- --nocapture
```

## Notes

- On Linux, PC games point Steam at the `.exe`; enable Proton for it in the game's Steam properties. Outside Steam they run through the *Windows runner* setting (wine by default).
- Where no OS keyring is available (e.g. Steam Deck Gaming Mode) secrets fall back to `secrets.json` in the app data folder with owner-only permissions.
- Steam has to be closed to write shortcuts; with *Restart Steam automatically* on, Loadout does that for you.
