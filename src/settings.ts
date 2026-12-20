import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { openUrl } from "@tauri-apps/plugin-opener";
import { api, Provider, ProviderInfo, Settings, Source, fmtBytes, platformName } from "./api";
import { h, clear, toast, errText } from "./ui";
import { store, applyDisplay, refreshCatalog, runUpdate } from "./main";

let saveTimer: number | undefined;
function scheduleSave() {
  clearTimeout(saveTimer);
  saveTimer = window.setTimeout(async () => {
    try {
      await api.saveSettings(store.settings!);
      applyDisplay(store.settings!);
      flash("Saved");
    } catch (e) {
      toast(errText(e), "err", 6000);
    }
  }, 400);
}

function flash(text: string) {
  const el = document.getElementById("save-state");
  if (!el) return;
  el.textContent = text;
  el.classList.add("show");
  setTimeout(() => el.classList.remove("show"), 1200);
}

// ------------------------------------------------------------------ field helpers

type Obj = Record<string, any>;

function row(label: string, control: Node, help?: string) {
  return h("div", { class: "set-row" }, h("div", { class: "set-label" }, h("div", null, label), help ? h("div", { class: "help" }, help) : null), h("div", { class: "set-control" }, control));
}

function check(o: Obj, k: string, label: string, help?: string, after?: () => void) {
  return row(
    label,
    h("label", { class: "switch" }, h("input", { type: "checkbox", checked: !!o[k], onchange: (e: Event) => { o[k] = (e.target as HTMLInputElement).checked; scheduleSave(); after?.(); } }), h("span", { class: "slider" })),
    help,
  );
}

function text(o: Obj, k: string, label: string, help?: string, placeholder = "", type = "text") {
  return row(label, h("input", { type, value: o[k] ?? "", placeholder, oninput: (e: Event) => { o[k] = (e.target as HTMLInputElement).value; scheduleSave(); } }), help);
}

/** Number with a display scale (e.g. MiB) and optional "empty = null". */
function num(o: Obj, k: string, label: string, opts: { help?: string; unit?: string; scale?: number; nullable?: boolean; min?: number; max?: number; step?: number } = {}) {
  const scale = opts.scale ?? 1;
  const v = o[k];
  const input = h("input", {
    type: "number",
    min: opts.min ?? 0,
    max: opts.max,
    step: opts.step ?? 1,
    value: v == null ? "" : String(+(v / scale).toFixed(2)),
    placeholder: opts.nullable ? "Unlimited" : "",
    oninput: (e: Event) => {
      const raw = (e.target as HTMLInputElement).value;
      if (raw === "" || (opts.nullable && Number(raw) === 0)) o[k] = opts.nullable ? null : 0;
      else o[k] = Math.round(Number(raw) * scale * 1000) / 1000;
      if (Number.isInteger(scale) && o[k] != null && scale !== 1) o[k] = Math.round(o[k]);
      scheduleSave();
    },
  });
  return row(label, h("div", { class: "with-unit" }, input, opts.unit ? h("span", { class: "unit" }, opts.unit) : null), opts.help);
}

function select(o: Obj, k: string, label: string, options: [string, string][], help?: string, after?: () => void) {
  return row(
    label,
    h("select", { onchange: (e: Event) => { o[k] = (e.target as HTMLSelectElement).value; scheduleSave(); after?.(); } }, options.map(([v, l]) => h("option", { value: v, selected: o[k] === v }, l))),
    help,
  );
}

function path(o: Obj, k: string, label: string, help?: string, file = false) {
  const input = h("input", { value: o[k] ?? "", oninput: (e: Event) => { o[k] = (e.target as HTMLInputElement).value; scheduleSave(); } });
  return row(
    label,
    h(
      "div",
      { class: "path-input" },
      input,
      h("button", {
        class: "btn small",
        onclick: async () => {
          const p = await openDialog({ directory: !file, multiple: false, defaultPath: o[k] || undefined });
          if (typeof p === "string") {
            input.value = p;
            o[k] = p;
            scheduleSave();
          }
        },
      }, "Browse"),
    ),
    help,
  );
}

function secret(kind: string, label: string, help?: string, id?: string) {
  const status = h("span", { class: "muted small" }, "…");
  api.hasSecret(kind, id).then((r) => (status.textContent = r.set ? "saved in system keyring" : "not set"));
  const input = h("input", { type: "password", placeholder: "Paste to replace", autocomplete: "off" });
  return row(
    label,
    h(
      "div",
      { class: "path-input" },
      input,
      h("button", {
        class: "btn small",
        onclick: async () => {
          try {
            await api.setSecret(kind, input.value, id);
            status.textContent = input.value ? "saved in system keyring" : "not set";
            input.value = "";
            flash("Saved");
          } catch (e) {
            toast(errText(e), "err");
          }
        },
      }, "Save"),
      status,
    ),
    help,
  );
}

function section(id: string, title: string, ...children: (Node | null)[]) {
  return h("section", { class: "set-section", id: `sec-${id}` }, h("h2", null, title), ...children.filter(Boolean) as Node[]);
}

function sub(title: string) {
  return h("h3", { class: "set-sub" }, title);
}

// ------------------------------------------------------------------ sources

function sourceCard(s: Settings, src: Source, rerender: () => void) {
  const result = h("span", { class: "muted small" });
  const authFields = h("div");
  const drawAuth = () => {
    clear(authFields);
    if (src.auth === "Basic") authFields.append(text(src, "auth_user", "Username"), secret("source", "Password", undefined, src.id));
    if (src.auth === "Bearer") authFields.append(secret("source", "Token", "Sent as Authorization: Bearer <token>", src.id));
    if (src.auth === "Header") authFields.append(text(src, "auth_header", "Header name", undefined, "X-Api-Key"), secret("source", "Header value", undefined, src.id));
  };
  drawAuth();
  return h(
    "div",
    { class: "source-card" },
    h(
      "div",
      { class: "source-head" },
      h("input", { class: "source-name", value: src.name, oninput: (e: Event) => { src.name = (e.target as HTMLInputElement).value; scheduleSave(); } }),
      h("label", { class: "switch" }, h("input", { type: "checkbox", checked: src.enabled, onchange: (e: Event) => { src.enabled = (e.target as HTMLInputElement).checked; scheduleSave(); } }), h("span", { class: "slider" })),
      h("button", { class: "icon-btn", title: "Remove source", onclick: () => { s.sources = s.sources.filter((x) => x.id !== src.id); scheduleSave(); rerender(); } }, "🗑"),
    ),
    text(src, "url", "URL to scrape", "Your site's home page, sitemap, catalog.json, or a folder listing (nginx/Apache/Caddy). Works over the internet from any device.", "https://games.example.com/library/"),
    select(src, "kind", "Read as", [["Auto", "Auto (catalog.json, else sitemap, else scrape)"], ["Sitemap", "Sitemap (index every page)"], ["Json", "JSON catalog"], ["Html", "Scrape page / folder listing"]]),
    text(src, "sitemap_url", "Sitemap URL", "Leave empty to find it automatically (robots.txt, /sitemap_index.xml, /sitemap.xml)", "https://games.example.com/sitemap_index.xml"),
    text(src, "sitemap_filter", "Only these sitemaps", "Comma-separated parts of sitemap file names to follow, e.g. post-sitemap. Empty = all.", "post-sitemap"),
    text(src, "page_filter", "Only these pages", "Comma-separated parts of page URLs to index, e.g. /games/. Empty = all.", "/games/"),
    num(src, "concurrency", "Pages at a time", { help: "How many pages are read at once while indexing", min: 1, max: 32 }),
    num(src, "scrape_depth", "Scrape depth", { help: "Folder/page scraping only: how many levels to follow", min: 0, max: 8 }),
    num(src, "refresh_minutes", "Auto-refresh every", { unit: "min", help: "0 = only when you press Refresh" }),
    select(src, "auth", "Login", [["None", "None"], ["Basic", "Username + password (HTTP Basic)"], ["Bearer", "Bearer token"], ["Header", "Custom header (API key)"]], "Credentials are only sent to this site, never to debrid or other hosts.", drawAuth),
    authFields,
    h(
      "div",
      { class: "btn-row" },
      h("button", {
        class: "btn",
        onclick: async () => {
          result.textContent = "Testing…";
          try {
            await api.saveSettings(s);
            const n = await api.testSource(src);
            result.textContent = `✓ Found ${n} titles`;
          } catch (e) {
            result.textContent = `✗ ${errText(e)}`;
          }
        },
      }, "Test"),
      result,
    ),
  );
}

// ------------------------------------------------------------------ debrid

function debridSection(s: Settings) {
  const wrap = h("div", { class: "debrid-list" });
  const draw = async () => {
    const providers = await api.providers();
    const order = s.debrid.order.filter((p) => providers.some((x) => x.id === p));
    for (const p of providers) if (!order.includes(p.id)) order.push(p.id);
    s.debrid.order = order;
    clear(wrap);
    order.forEach((id, idx) => wrap.append(providerCard(providers.find((p) => p.id === id)!, idx, order.length, draw)));
  };
  const move = (id: Provider, delta: number) => {
    const o = s.debrid.order;
    const i = o.indexOf(id);
    const j = i + delta;
    if (j < 0 || j >= o.length) return;
    [o[i], o[j]] = [o[j], o[i]];
    scheduleSave();
  };
  function providerCard(p: ProviderInfo, idx: number, count: number, redraw: () => void) {
    const input = h("input", { type: "password", placeholder: p.has_key ? "Key saved. Paste to replace" : "Paste your API key here...", autocomplete: "off" });
    const status = h("div", { class: "muted small" }, p.has_key ? "API key saved" : "Not configured");
    if (p.has_key) {
      api.debridAccount(p.id).then((a) => (status.textContent = `${a.username || "Account"} · ${a.premium ? "Premium" : "Free"}${a.expires ? " until " + a.expires.slice(0, 10) : ""}${a.detail ? " · " + a.detail : ""}`)).catch((e) => (status.textContent = `⚠ ${errText(e)}`));
    }
    return h(
      "div",
      { class: `provider ${p.has_key ? "on" : ""}` },
      h(
        "div",
        { class: "provider-head" },
        h("div", { class: "prio" }, h("button", { class: "icon-btn", disabled: idx === 0, title: "Try earlier", onclick: () => { move(p.id, -1); redraw(); } }, "▲"), h("span", null, `#${idx + 1}`), h("button", { class: "icon-btn", disabled: idx === count - 1, title: "Try later", onclick: () => { move(p.id, 1); redraw(); } }, "▼")),
        h("div", { class: "provider-info" }, h("div", { class: "provider-name" }, p.name, p.supports_cache_check ? h("span", { class: "chip ghost" }, "cache check") : null), h("div", { class: "muted small" }, p.description), status),
        h("button", { class: "btn small ghost", onclick: () => openUrl(p.key_url) }, `Get API key`),
      ),
      h(
        "div",
        { class: "path-input" },
        input,
        h("button", {
          class: "btn small primary",
          onclick: async (ev: Event) => {
            const b = ev.currentTarget as HTMLButtonElement;
            b.disabled = true;
            status.textContent = "Checking key…";
            try {
              const a = await api.debridSaveKey(p.id, input.value);
              toast(`${p.name}: signed in as ${a.username || "account"}`, "ok");
              redraw();
            } catch (e) {
              status.textContent = `✗ ${errText(e)}`;
            } finally {
              b.disabled = false;
            }
          },
        }, "Save key"),
        p.has_key ? h("button", { class: "btn small ghost", onclick: async () => { await api.debridRemoveKey(p.id); redraw(); } }, "Remove") : null,
      ),
    );
  }
  draw();
  return section(
    "debrid",
    "Debrid",
    h("p", { class: "muted" }, "Premium debrid services turn hoster links and torrents into fast direct downloads. Providers with a saved key are tried top to bottom; if one fails the next is used. Keys are stored in your OS keyring."),
    select(s.debrid, "use_for", "Use debrid for", [
      ["HostersAndTorrents", "Hoster links + torrents (your site stays direct)"],
      ["TorrentsOnly", "Torrents / magnets only"],
      ["Always", "Everything not on your own site"],
      ["Never", "Never"],
    ]),
    check(s.debrid, "cached_only", "Instant (cached) torrents only", "Skip providers that would have to download the torrent first (TorBox, Premiumize)."),
    check(s.debrid, "cleanup_remote", "Remove torrents from the provider afterwards"),
    wrap,
  );
}

// ------------------------------------------------------------------ main

const SECTIONS: [string, string][] = [
  ["sources", "Sources"],
  ["debrid", "Debrid"],
  ["downloads", "Downloads"],
  ["torrents", "Torrent engines"],
  ["install", "Installation"],
  ["steam", "Steam"],
  ["emulators", "Emulators"],
  ["dns", "DNS"],
  ["display", "Display"],
  ["cache", "Cache & Updates"],
];

export function renderSettings(main: HTMLElement) {
  const s = store.settings!;
  const rerender = () => { clear(main); renderSettings(main); };
  const body = h("div", { class: "settings-body" });
  main.append(
    h("div", { class: "toolbar" }, h("h1", null, "Settings"), h("span", { id: "save-state", class: "save-state" }, "Saved")),
    h(
      "div",
      { class: "settings" },
      h("aside", { class: "settings-nav" }, SECTIONS.map(([id, l]) => h("a", { href: "#", onclick: (e: Event) => { e.preventDefault(); document.getElementById(`sec-${id}`)?.scrollIntoView({ behavior: "smooth" }); } }, l))),
      body,
    ),
  );

  // Sources
  body.append(
    section(
      "sources",
      "Sources",
      h("p", { class: "muted" }, "Point Loadout at your own site. Everything it finds shows up in Browse with one-click install."),
      ...s.sources.map((src) => sourceCard(s, src, rerender)),
      h(
        "div",
        { class: "btn-row" },
        h("button", {
          class: "btn primary",
          onclick: () => {
            s.sources.push({ id: crypto.randomUUID(), name: `Source ${s.sources.length + 1}`, url: "", enabled: true, kind: "Auto", auth: "None", auth_user: "", auth_header: "X-Api-Key", scrape_depth: 3, refresh_minutes: 60, sitemap_url: "", sitemap_filter: "", page_filter: "", concurrency: 6 });
            scheduleSave();
            rerender();
          },
        }, "+ Add source"),
        h("button", { class: "btn", onclick: () => refreshCatalog() }, "Refresh catalog now"),
      ),
    ),
  );

  body.append(debridSection(s));

  // Downloads (Fit-Launcher: General, Network, Transfer limits, Aria2 RPC)
  const aria = h("span", { class: "muted small" });
  api.engineInfo().then((i) => (aria.textContent = i.aria2 ? `aria2c found: ${i.aria2}` : "aria2c not found. Install it or set its path."));
  body.append(
    section(
      "downloads",
      "Downloads",
      sub("Global configuration"),
      path(s.general, "download_dir", "Default download path"),
      num(s.general, "concurrent_downloads", "Maximum number of concurrent downloads", { min: 1, max: 20 }),
      check(s.general, "folder_exclusion", "Exclude app folders from Windows Defender", "Speeds up extraction of large games. Windows asks for admin once."),
      check(s.general, "folder_exclusion_cleanup", "Automatically clean up Windows Defender exclusions"),
      select(s.engines, "http", "HTTP download engine", [["Builtin", "Built-in (multi-connection, resumable)"], ["Aria2", "aria2"]]),
      sub("Network"),
      num(s.network, "max_connection_per_server", "Maximum number of connections per server", { min: 1, max: 16 }),
      num(s.network, "split", "Number of splits per download", { min: 1, max: 64 }),
      num(s.network, "min_split_size", "Minimum split size", { unit: "MiB", scale: 1024 * 1024, min: 1 }),
      num(s.network, "connect_timeout_secs", "Connect timeout", { unit: "s", min: 1 }),
      num(s.network, "rw_timeout_secs", "Read/write timeout", { unit: "s", min: 1 }),
      num(s.network, "max_retries", "Retries per file", { min: 0, max: 50 }),
      text(s.network, "user_agent", "User agent"),
      sub("Transfer limits"),
      num(s.limits, "max_download", "Maximum download rate per download", { unit: "KB/s", scale: 1024, nullable: true }),
      num(s.limits, "max_upload", "Maximum upload rate per upload", { unit: "KB/s", scale: 1024, nullable: true }),
      num(s.limits, "max_overall_download", "Maximum overall download rate", { unit: "KB/s", scale: 1024, nullable: true }),
      num(s.limits, "max_overall_upload", "Maximum overall upload rate", { unit: "KB/s", scale: 1024, nullable: true }),
      sub("Aria2 RPC settings"),
      num(s.rpc, "port", "Aria2C port number", { min: 1024, max: 65535 }),
      text(s.rpc, "token", "Token", "RPC secret", "optional"),
      check(s.rpc, "start_daemon", "Start daemon", "Start aria2c automatically when it's needed"),
      select(s.rpc, "file_allocation", "File allocation", [["Auto", "Auto"], ["Falloc", "falloc"], ["Prealloc", "prealloc"], ["None", "none"]]),
      path(s.rpc, "binary_path", "aria2c path", "Leave empty to use the bundled or system aria2c", true),
      row("", aria),
    ),
  );

  // Torrents (Fit-Launcher: Bittorrent) + engines
  const engineBox = h("div");
  const drawEngine = () => {
    clear(engineBox);
    if (s.engines.torrent === "QBittorrent")
      engineBox.append(
        text(s.engines.qbittorrent, "url", "WebUI URL", undefined, "http://127.0.0.1:8080"),
        text(s.engines.qbittorrent, "username", "Username"),
        secret("qbittorrent", "Password"),
        text(s.engines.qbittorrent, "save_path", "Save path", "Folder qBittorrent saves into. Must be reachable from this PC. Empty = Loadout's download path."),
      );
    if (s.engines.torrent === "Transmission")
      engineBox.append(
        text(s.engines.transmission, "url", "RPC URL", undefined, "http://127.0.0.1:9091/transmission/rpc"),
        text(s.engines.transmission, "username", "Username", "Leave empty if RPC authentication is off"),
        secret("transmission", "Password"),
        text(s.engines.transmission, "save_path", "Save path", "Empty = Loadout's download path"),
      );
  };
  drawEngine();
  body.append(
    section(
      "torrents",
      "Torrent engines",
      select(s.engines, "torrent", "Torrent engine", [["Aria2", "aria2 (built in)"], ["QBittorrent", "qBittorrent (WebUI)"], ["Transmission", "Transmission (RPC)"], ["DebridOnly", "Debrid only"]], "Used when no debrid service is set up or debrid fails.", drawEngine),
      engineBox,
      sub("BitTorrent"),
      check(s.bittorrent, "enable_dht", "Enable DHT"),
      num(s.bittorrent, "listen_port", "Listening port", { min: 1024, max: 65535 }),
      num(s.bittorrent, "max_peers", "Max peers", { min: 1, max: 1000 }),
      num(s.bittorrent, "seed_ratio", "Seed ratio", { nullable: true, step: 0.1, help: "Empty = no limit" }),
      num(s.bittorrent, "seed_time", "Seed time", { unit: "min", nullable: false, help: "0 = stop as soon as the download completes" }),
    ),
  );

  // Install
  body.append(
    section(
      "install",
      "Installation",
      path(s.general, "install_dir", "PC games folder"),
      path(s.general, "rom_dir", "ROMs folder", "ROMs go into a sub-folder per platform"),
      check(s.install, "auto_install", "Enable auto-install", "Install as soon as the download finishes"),
      check(s.install, "auto_clean", "Enable auto-clean", "Delete archives and installers after a successful install"),
      check(s.install, "limit_2gb", "Enable 2GB limit for installation", "Low-memory mode: extracts single-threaded so installs fit in about 2 GB of RAM"),
      check(s.install, "install_directx", "Enable installation of DirectX", "Runs DXSETUP shipped with the game (Windows)"),
      check(s.install, "install_vcredist", "Enable installation of Microsoft C++", "Runs vcredist installers shipped with the game (Windows)"),
      check(s.install, "verify_checksums", "Verify checksums", "Checks sha256 values from your catalog.json"),
      text(s.install, "installer_args", "Installer arguments", "Override silent-install flags. {dir} = install folder. Empty = auto-detect Inno Setup / NSIS / MSI.", "/VERYSILENT /DIR=\"{dir}\""),
      text(s.install, "windows_runner", "Windows runner (Linux)", "Runs Windows installers and games on Linux, e.g. wine or a Proton path", "wine"),
    ),
  );

  // Steam
  const steamInfo = h("div", { class: "muted small" }, "Looking for Steam…");
  const userBox = h("div", { class: "chips" });
  api.steamInfo().then((i) => {
    steamInfo.textContent = i.root ? `Steam found: ${i.root}` : "Steam not found. Set its folder below.";
    clear(userBox);
    if (!i.users.length) userBox.append(h("span", { class: "muted small" }, "No Steam accounts found yet"));
    for (const u of i.users) {
      const on = s.steam.user_ids.length === 0 || s.steam.user_ids.includes(u.id);
      userBox.append(
        h("label", { class: "chip-check" }, h("input", {
          type: "checkbox",
          checked: on,
          onchange: (e: Event) => {
            const all = i.users.map((x) => x.id);
            let sel = s.steam.user_ids.length ? [...s.steam.user_ids] : [...all];
            sel = (e.target as HTMLInputElement).checked ? [...new Set([...sel, u.id])] : sel.filter((x) => x !== u.id);
            s.steam.user_ids = sel.length === all.length ? [] : sel;
            scheduleSave();
          },
        }), `${u.name ?? "Account"} (${u.id})`),
      );
    }
  });
  body.append(
    section(
      "steam",
      "Steam",
      row("", steamInfo),
      check(s.steam, "auto_import", "Automatically add to Steam library", "Every installed game and ROM becomes a non-Steam shortcut"),
      check(s.steam, "restart_steam", "Restart Steam automatically", "Steam has to be closed to write shortcuts. Loadout closes and reopens it."),
      check(s.steam, "add_artwork", "Add artwork", "Grid, hero and logo from SteamGridDB, or the cover from your site"),
      secret("steamgriddb", "SteamGridDB API key", "Optional. Free at steamgriddb.com > Preferences > API."),
      text(s.steam, "tag", "Collection tag", "Shortcuts are tagged with this name"),
      check(s.steam, "remove_on_uninstall", "Remove from Steam on uninstall"),
      row("Steam accounts", userBox, "Which accounts get the shortcuts"),
      path(s.steam, "steam_path", "Steam folder", "Leave empty to detect automatically"),
    ),
  );

  // Emulators
  const emuList = h("div", { class: "emus" });
  const drawEmus = () => {
    clear(emuList);
    s.emulators.forEach((em, i) =>
      emuList.append(
        h(
          "div",
          { class: "emu" },
          h("input", { class: "emu-plat", value: em.platform, placeholder: "platform", title: em.platform ? platformName(em.platform) : "", oninput: (e: Event) => { em.platform = (e.target as HTMLInputElement).value.trim().toLowerCase(); scheduleSave(); } }),
          h("input", { value: em.exe, placeholder: "Emulator executable", oninput: (e: Event) => { em.exe = (e.target as HTMLInputElement).value; scheduleSave(); } }),
          h("button", { class: "btn small", onclick: async () => { const p = await openDialog({ multiple: false }); if (typeof p === "string") { em.exe = p; scheduleSave(); drawEmus(); } } }, "…"),
          h("input", { value: em.args, placeholder: "{rom}", oninput: (e: Event) => { em.args = (e.target as HTMLInputElement).value; scheduleSave(); } }),
          h("button", { class: "icon-btn", onclick: () => { s.emulators.splice(i, 1); scheduleSave(); drawEmus(); } }, "🗑"),
        ),
      ),
    );
  };
  drawEmus();
  body.append(
    section(
      "emulators",
      "Emulators",
      h("p", { class: "muted" }, "Which program opens each platform's ROMs, in Loadout and in Steam. {rom} is replaced by the ROM path."),
      h("div", { class: "emu head" }, h("span", null, "Platform"), h("span", null, "Executable"), h("span", null, ""), h("span", null, "Arguments"), h("span", null, "")),
      emuList,
      h(
        "div",
        { class: "btn-row" },
        h("button", { class: "btn", onclick: () => { s.emulators.push({ platform: "", name: "", exe: "", args: "{rom}" }); drawEmus(); } }, "+ Add emulator"),
        h("button", { class: "btn ghost", onclick: async () => { s.emulators = await api.defaultEmulators(); scheduleSave(); drawEmus(); } }, "Reset to RetroArch defaults"),
      ),
    ),
  );

  // DNS
  body.append(
    section(
      "dns",
      "DNS",
      check(s.dns, "use_system", "Use your system's default DNS settings"),
      text(s.dns, "primary", "Primary DNS address", undefined, "1.1.1.1"),
      text(s.dns, "secondary", "Secondary DNS address", undefined, "8.8.8.8"),
    ),
  );

  // Display
  body.append(
    section(
      "display",
      "Display",
      check(s.display, "hide_nsfw", "Hide NSFW content", "Hides catalog entries tagged nsfw/adult"),
      check(s.display, "show_descriptions", "Show descriptions on game pages"),
      check(s.display, "close_to_tray", "Close to tray", "Keep downloading in the background when the window is closed"),
      check(s.display, "hide_splashscreen", "Hide splashscreen"),
      select(s.display, "theme", "Theme", [["midnight", "Midnight"], ["carbon", "Carbon"], ["ocean", "Ocean"], ["sakura", "Sakura"], ["forest", "Forest"], ["light", "Light"]]),
      path(s.display, "background_image", "Background image", "Any image file. Empty = none.", true),
      row(
        "Background blur",
        h("input", { type: "range", min: 0, max: 40, value: s.display.background_blur, oninput: (e: Event) => { s.display.background_blur = Number((e.target as HTMLInputElement).value); applyDisplay(s); scheduleSave(); } }),
      ),
      row("", h("button", { class: "btn small ghost", onclick: () => { s.display.background_image = null; scheduleSave(); rerender(); } }, "Remove background")),
    ),
  );

  // Cache & updates
  const used = h("span", { class: "muted small" });
  let logDir = "";
  api.cacheInfo().then((c) => { used.textContent = `${fmtBytes(c.used)} used`; logDir = c.log_dir; });
  const upd = h("span", { class: "muted small" });
  const updAction = h("span");
  body.append(
    section(
      "cache",
      "Cache, Logs & Updates",
      num(s.cache, "cache_size", "Cache size", { unit: "MiB", scale: 1024 * 1024, min: 16 }),
      row("Image cache", h("div", { class: "btn-row" }, h("button", { class: "btn small", onclick: async () => { await api.clearCache(); used.textContent = "0 B used"; toast("Cache cleared", "ok"); } }, "Clear cache"), used)),
      row("Logs", h("button", { class: "btn small", onclick: () => api.openPath(logDir) }, "Go to logs")),
      text(s.updates, "repo", "Update repository", "GitHub owner/repo whose releases are checked", "you/loadout"),
      check(s.updates, "check_on_start", "Check for updates automatically", "On start and every 6 hours"),
      check(s.updates, "auto_install", "Install updates automatically", "Downloads, installs and restarts Loadout. Waits for game installs to finish; running downloads continue after the restart."),
      row(
        "Updates",
        h("div", { class: "btn-row" }, h("button", {
          class: "btn small",
          onclick: async () => {
            upd.textContent = "Checking…";
            clear(updAction);
            try {
              const u = await api.checkUpdates();
              if (!s.updates.repo) upd.textContent = "Set an update repository first";
              else if (u.newer && u.latest) {
                upd.textContent = `v${u.latest} available (you have v${u.current}, installed as ${u.install_label})`;
                if (u.can_install) updAction.append(h("button", { class: "btn small primary", onclick: () => runUpdate(u.latest!) }, `Update to v${u.latest} & restart`));
                else upd.textContent = `v${u.latest} is available, but this copy (${u.install_label}) can't replace itself. Install it once from the release, and later updates will install themselves.`;
              } else upd.textContent = `You're on the latest version (v${u.current}, ${u.install_label})`;
            } catch (e) { upd.textContent = errText(e); }
          },
        }, "Check for updates"), updAction, upd),
      ),
    ),
  );
}
