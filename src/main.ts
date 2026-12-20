import { listen } from "@tauri-apps/api/event";
import { convertFileSrc } from "@tauri-apps/api/core";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { openUrl } from "@tauri-apps/plugin-opener";
import { api, CatalogEntry, IndexProgress, Job, LibraryItem, ProviderInfo, Route, Settings, imageSrc, fmtBytes, fmtEta, platformName } from "./api";
import { h, clear, toast, errText, modal, confirmBox } from "./ui";
import { renderSettings } from "./settings";

type View = "library" | "browse" | "downloads" | "settings";

export const store = {
  view: "browse" as View,
  settings: null as Settings | null,
  catalog: [] as CatalogEntry[],
  jobs: new Map<string, Job>(),
  library: [] as LibraryItem[],
  search: "",
  platform: "all",
  refreshing: false,
  progress: null as IndexProgress | null,
  /** Ranked ids from the backend search index for the current query (null = no query). */
  ranked: null as string[] | null,
  providers: [] as ProviderInfo[],
  /** Last "Download via" choice, reused as the default. */
  lastRoute: { kind: "auto" } as Route,
};

// ------------------------------------------------------------------ download route picker

const routeKey = (r: Route) => (r.kind === "debrid" ? `debrid:${r.provider}` : r.kind);
function parseRoute(v: string): Route {
  if (v.startsWith("debrid:")) return { kind: "debrid", provider: v.slice(7) as ProviderInfo["id"] };
  return v === "direct" ? { kind: "direct" } : { kind: "auto" };
}
export function routeLabel(r: Route) {
  if (r.kind === "auto") return "Automatic";
  if (r.kind === "direct") return "Direct";
  return store.providers.find((p) => p.id === r.provider)?.name ?? r.provider;
}

/** <select> of Automatic / Direct / each debrid service. Services without a key are shown but disabled. */
function routePicker(initial: Route, onChange?: (r: Route) => void) {
  const sel = h(
    "select",
    { class: "route-select", onchange: () => onChange?.(parseRoute(sel.value)) },
    h("option", { value: "auto" }, "Automatic (your settings)"),
    h("option", { value: "direct" }, "Direct (no debrid)"),
    h(
      "optgroup",
      { label: "Debrid" },
      store.providers.map((p) => h("option", { value: `debrid:${p.id}`, disabled: !p.has_key }, p.has_key ? p.name : `${p.name} (no key, add in Settings)`)),
    ),
  );
  const want = routeKey(initial);
  sel.value = [...sel.options].some((o) => o.value === want && !o.disabled) ? want : "auto";
  return { el: sel, get: () => parseRoute(sel.value) };
}

async function loadProviders() {
  try {
    store.providers = await api.providers();
  } catch {
    store.providers = [];
  }
}

const app = document.getElementById("app")!;

// ------------------------------------------------------------------ theme

export function applyDisplay(s: Settings) {
  document.documentElement.dataset.theme = s.display.theme || "midnight";
  const bg = document.getElementById("bg")!;
  const img = s.display.background_image;
  if (img) {
    bg.style.backgroundImage = `url("${/^https?:/.test(img) ? img : convertFileSrc(img)}")`;
    bg.style.filter = `blur(${s.display.background_blur}px) brightness(0.45)`;
    bg.classList.add("on");
  } else {
    bg.classList.remove("on");
    bg.style.backgroundImage = "";
  }
}

// ------------------------------------------------------------------ shell

function nav() {
  const active = [...store.jobs.values()].filter((j) => ["Queued", "Resolving", "Downloading", "Verifying", "Installing", "Importing"].includes(j.state)).length;
  const item = (v: View, label: string, icon: string, badge?: number) =>
    h("button", { class: `nav-item ${store.view === v ? "active" : ""}`, onclick: () => go(v) }, h("span", { class: "nav-icon" }, icon), h("span", null, label), badge ? h("span", { class: "badge" }, badge) : null);
  return h(
    "nav",
    { class: "sidebar" },
    h("div", { class: "brand" }, h("div", { class: "brand-mark" }), h("div", null, h("div", { class: "brand-name" }, "Loadout"), h("div", { class: "brand-sub" }, "your library, anywhere"))),
    item("browse", "Browse", "▦"),
    item("library", "Library", "▶"),
    item("downloads", "Downloads", "⇩", active),
    h("div", { class: "spacer" }),
    h("button", { class: "nav-item", onclick: addLinkDialog }, h("span", { class: "nav-icon" }, "+"), h("span", null, "Add link / magnet")),
    item("settings", "Settings", "⚙"),
  );
}

export function go(v: View) {
  if (store.view === "settings" && v !== "settings") loadProviders().then(() => render());
  store.view = v;
  render();
}

export function render() {
  clear(app);
  const main = h("main", { class: "content" });
  app.append(nav(), main);
  switch (store.view) {
    case "browse": renderBrowse(main); break;
    case "library": renderLibrary(main); break;
    case "downloads": renderDownloads(main); break;
    case "settings": renderSettings(main); break;
  }
}

// ------------------------------------------------------------------ browse

function coverEl(url: string | null | undefined, sourceId: string | undefined, title: string, platform: string) {
  const el = h("div", { class: "cover" }, h("div", { class: "cover-fallback" }, h("span", null, title.slice(0, 2).toUpperCase()), h("small", null, platformName(platform))));
  imageSrc(url, sourceId).then((src) => {
    if (!src) return;
    const img = h("img", { src, alt: "", loading: "lazy" });
    img.onerror = () => img.remove();
    el.appendChild(img);
  });
  return el;
}

function filteredCatalog() {
  const s = store.settings!;
  const visible = (e: CatalogEntry) => (!s.display.hide_nsfw || !e.nsfw) && (store.platform === "all" || e.platform === store.platform);
  if (store.search.trim() && store.ranked) {
    const byId = new Map(store.catalog.map((e) => [e.id, e]));
    return store.ranked.map((id) => byId.get(id)).filter((e): e is CatalogEntry => !!e && visible(e));
  }
  return store.catalog.filter(visible);
}

let searchTimer: number | undefined;
let searchSeq = 0;
/** Debounced (150 ms) ranked fuzzy search in the backend index. */
function runSearch(onDone: () => void) {
  clearTimeout(searchTimer);
  if (!store.search.trim()) {
    store.ranked = null;
    onDone();
    return;
  }
  searchTimer = window.setTimeout(async () => {
    const seq = ++searchSeq;
    try {
      const ids = await api.search(store.search, store.platform);
      if (seq !== searchSeq) return; // a newer keystroke won
      store.ranked = ids;
    } catch {
      store.ranked = null;
    }
    onDone();
  }, 150);
}

async function refreshCatalog(quiet = false, full = false) {
  if (store.refreshing) return;
  if (!store.settings!.sources.some((s) => s.enabled && s.url.trim())) {
    if (!quiet) toast("Add your site's URL in Settings > Sources first", "info", 5000);
    return;
  }
  store.refreshing = true;
  if (store.view === "browse") render();
  try {
    const r = await api.refreshCatalog(full);
    store.catalog = r.entries;
    if (store.search.trim()) store.ranked = await api.search(store.search, store.platform);
    for (const e of r.errors) toast(e, "err", 8000);
    if (!quiet && !r.errors.length) {
      const lines = r.reports.map((x) => {
        const st = x.stats;
        const how = x.mode === "sitemap" && st ? `sitemap: ${st.pages} pages, ${st.fetched} fetched, ${st.reused} unchanged${st.failed ? `, ${st.failed} failed` : ""}` : x.mode;
        return `${x.source}: ${x.count} titles (${how})`;
      });
      toast(lines.join("\n") || `Found ${r.entries.length} titles`, "ok", 6000);
    }
  } catch (e) {
    toast(errText(e), "err", 8000);
  } finally {
    store.refreshing = false;
    store.progress = null;
    if (store.view === "browse") render();
  }
}

function progressText() {
  const p = store.progress;
  if (!p || p.phase === "done") return "Refreshing…";
  return p.total ? `${p.phase} ${p.done}/${p.total}` : `${p.phase}…`;
}

function jobFor(entryId: string) {
  return [...store.jobs.values()].reverse().find((j) => j.entry.id === entryId && j.state !== "Cancelled");
}

function entryButton(e: CatalogEntry) {
  const installed = store.library.find((l) => l.id === e.id);
  const job = jobFor(e.id);
  if (installed) return h("button", { class: "btn small primary", onclick: (ev: Event) => { ev.stopPropagation(); play(installed.id); } }, "Play");
  if (job && job.state !== "Done" && job.state !== "Failed")
    return h("button", { class: "btn small", onclick: (ev: Event) => { ev.stopPropagation(); go("downloads"); } }, `${job.state} ${job.progress ? Math.floor(job.progress) + "%" : ""}`);
  return h("button", { class: "btn small primary", onclick: (ev: Event) => { ev.stopPropagation(); install(e); } }, job?.state === "Failed" ? "Retry" : "Install");
}

async function install(e: CatalogEntry) {
  try {
    const j = await api.enqueue(e, true);
    store.jobs.set(j.id, j);
    toast(`Queued ${e.title}`, "ok");
    render();
  } catch (err) {
    toast(errText(err), "err");
  }
}

function renderBrowse(main: HTMLElement) {
  const s = store.settings!;
  const platforms = [...new Set(store.catalog.map((e) => e.platform))].sort();
  const list = filteredCatalog();
  const grid = h("div", { class: "grid" });
  const header = h(
    "div",
    { class: "toolbar" },
    h("h1", null, "Browse"),
    h("input", {
      class: "search",
      placeholder: "Search titles or tags…",
      value: store.search,
      oninput: (ev: Event) => {
        store.search = (ev.target as HTMLInputElement).value;
        runSearch(fill);
      },
    }),
    h(
      "select",
      { onchange: (ev: Event) => { store.platform = (ev.target as HTMLSelectElement).value; runSearch(fill); } },
      h("option", { value: "all" }, "All platforms"),
      platforms.map((p) => h("option", { value: p, selected: store.platform === p }, platformName(p))),
    ),
    h("button", { class: "btn", id: "refresh-btn", disabled: store.refreshing, onclick: () => refreshCatalog() }, store.refreshing ? progressText() : "↻ Refresh"),
    h("button", { class: "btn ghost", disabled: store.refreshing, title: "Re-read every page instead of only new or changed ones", onclick: () => refreshCatalog(false, true) }, "Rebuild index"),
  );
  main.append(header);

  if (!s.sources.some((x) => x.url.trim())) {
    main.append(
      h(
        "div",
        { class: "empty" },
        h("h2", null, "Connect your site"),
        h("p", null, "Add the URL of your own site in Settings > Sources. Loadout reads a catalog.json if you host one, or scrapes the page / folder listing for games, ROMs, archives, installers and magnets."),
        h("button", { class: "btn primary", onclick: () => { go("settings"); setTimeout(() => document.getElementById("sec-sources")?.scrollIntoView(), 50); } }, "Add a source"),
      ),
    );
    return;
  }
  if (!store.catalog.length) {
    main.append(h("div", { class: "empty" }, h("h2", null, store.refreshing ? "Reading your site…" : "Nothing here yet"), h("p", null, "Press Refresh to read your sources.")));
    return;
  }
  main.append(grid);
  function fill() {
    clear(grid);
    const items = filteredCatalog();
    for (const e of items.slice(0, 600)) {
      grid.append(
        h(
          "div",
          { class: "card", onclick: () => detail(e) },
          coverEl(e.cover, e.source_id, e.title, e.platform),
          h("div", { class: "card-body" }, h("div", { class: "card-title", title: e.title }, e.title), h("div", { class: "card-meta" }, h("span", { class: "chip" }, platformName(e.platform)), h("span", null, fmtBytes(e.size ?? e.files.reduce((a, f) => a + (f.size ?? 0), 0))))),
          h("div", { class: "card-actions" }, entryButton(e)),
        ),
      );
    }
    if (items.length > 600) grid.append(h("div", { class: "more" }, `Showing 600 of ${items.length}. Search to narrow it down.`));
    if (!items.length) grid.append(h("div", { class: "more" }, "No matches."));
  }
  fill();
  void list;
}

function detail(e: CatalogEntry) {
  const s = store.settings!;
  const files = e.files.length
    ? h("ul", { class: "file-list" }, e.files.map((f) => h("li", null, h("span", null, f.name), h("span", { class: "muted" }, fmtBytes(f.size)))))
    : h("p", { class: "muted" }, e.magnet ? "Magnet link" : "Torrent file");
  const picker = routePicker(store.lastRoute);
  const anyKey = store.providers.some((p) => p.has_key);
  const body = h(
    "div",
    { class: "detail" },
    coverEl(e.cover, e.source_id, e.title, e.platform),
    h(
      "div",
      null,
      h("div", { class: "card-meta" }, h("span", { class: "chip" }, platformName(e.platform)), e.version ? h("span", { class: "chip" }, `v${e.version}`) : null, e.tags.slice(0, 6).map((t) => h("span", { class: "chip ghost" }, t))),
      s.display.show_descriptions && e.description ? h("p", null, e.description) : null,
      h("h4", null, "Files"),
      files,
      h(
        "div",
        { class: "route-row" },
        h("label", null, "Download via", picker.el),
        h("div", { class: "muted small" }, anyKey ? "Pick a debrid service to unlock file-host links or torrents through it." : "Add a debrid API key in Settings > Debrid to unlock file-host links."),
      ),
      h("p", { class: "muted" }, e.platform === "pc" ? `Installs to ${s.general.install_dir}` : `Goes to ${s.general.rom_dir}/${e.platform}`),
    ),
  );
  const installed = store.library.find((l) => l.id === e.id);
  const go_ = async (installNow: boolean) => {
    const route = picker.get();
    store.lastRoute = route;
    const j = await api.enqueue(e, installNow, route);
    store.jobs.set(j.id, j);
    toast(`Queued ${e.title}${route.kind === "auto" ? "" : ` via ${routeLabel(route)}`}`, "ok");
    render();
  };
  modal(e.title, body, [
    { label: "Download only", onClick: () => go_(false) },
    installed ? { label: "Play", kind: "primary", onClick: () => play(installed.id) } : { label: "Install", kind: "primary", onClick: () => go_(true) },
  ]);
}

// ------------------------------------------------------------------ add link

function addLinkDialog() {
  const link = h("textarea", { rows: 3, placeholder: "https://your-site/game.7z, a hoster link (debrid unlocks it), a magnet:… or a .torrent URL" });
  const title = h("input", { placeholder: "Title (optional)" });
  const platform = h("select", null, Object.entries({ pc: "PC game", snes: "SNES", nes: "NES", n64: "N64", gb: "Game Boy", gbc: "GBC", gba: "GBA", nds: "DS", genesis: "Genesis", psx: "PlayStation", psp: "PSP", gamecube: "GameCube" }).map(([k, v]) => h("option", { value: k }, v)));
  const picker = routePicker(store.lastRoute);
  modal(
    "Add link or magnet",
    h("div", { class: "form" }, h("label", null, "Link", link), h("label", null, "Title", title), h("label", null, "Type", platform), h("label", null, "Download via", picker.el)),
    [
      { label: "Cancel", onClick: () => {} },
      {
        label: "Download & install",
        kind: "primary",
        onClick: async () => {
          const route = picker.get();
          store.lastRoute = route;
          const j = await api.enqueueLink(link.value, title.value, platform.value, route);
          store.jobs.set(j.id, j);
          toast(`Queued ${j.entry.title}`, "ok");
          go("downloads");
        },
      },
    ],
  );
}

// ------------------------------------------------------------------ downloads

/** Job ids whose Details panel is open (kept across re-renders). */
const openDetails = new Set<string>();

function logPanel(j: Job) {
  const pre = h("pre", { class: "job-log" }, (j.log ?? []).slice(-300).join("\n") || "No details yet.");
  // stick to the bottom like a terminal
  requestAnimationFrame(() => (pre.scrollTop = pre.scrollHeight));
  return pre;
}

const STATE_CLASS: Record<string, string> = { Done: "ok", Failed: "err", Cancelled: "muted", Paused: "warn", Downloaded: "ok" };

function jobRow(j: Job) {
  const active = ["Queued", "Resolving", "Downloading", "Verifying", "Installing", "Importing"].includes(j.state);
  const actions = h("div", { class: "row-actions" });
  if (active && j.state !== "Installing" && j.state !== "Importing") actions.append(h("button", { class: "btn small", onclick: () => api.pause(j.id) }, "Pause"));
  if (j.state === "Paused" || j.state === "Failed") {
    // A "web page instead of the file" failure needs debrid: preselect the first service with a key.
    const pageError = /web page/i.test(j.error ?? "");
    const firstKey = store.providers.find((p) => p.has_key);
    const start: Route = pageError && j.route.kind !== "debrid" && firstKey ? { kind: "debrid", provider: firstKey.id } : j.route;
    const picker = routePicker(start);
    actions.append(
      h("span", { class: "retry-via" }, h("span", { class: "muted small" }, "via"), picker.el),
      h("button", { class: "btn small primary", onclick: () => api.resume(j.id, picker.get()) }, j.state === "Failed" ? "Retry" : "Resume"),
    );
  }
  if (j.state === "Downloaded") actions.append(h("button", { class: "btn small primary", onclick: () => api.installJob(j.id) }, "Install"));
  if (j.state === "Done") {
    const lib = store.library.find((l) => l.id === j.entry.id);
    if (lib) actions.append(h("button", { class: "btn small primary", onclick: () => play(lib.id) }, "Play"));
  }
  actions.append(
    h("button", {
      class: `btn small ghost ${openDetails.has(j.id) ? "on" : ""}`,
      title: "Show what Loadout is doing step by step",
      onclick: () => {
        if (openDetails.has(j.id)) openDetails.delete(j.id);
        else openDetails.add(j.id);
        document.getElementById(`job-${j.id}`)?.replaceWith(jobRow(j));
      },
    }, openDetails.has(j.id) ? "Hide details" : "Details"),
  );
  if (j.state !== "Done" && j.state !== "Cancelled")
    actions.append(
      h("button", {
        class: "btn small ghost",
        onclick: async () => {
          const del = await confirmBox("Cancel download", `Cancel "${j.entry.title}" and delete the partly downloaded files?`, "Cancel & delete", true);
          if (del) api.cancel(j.id, true);
        },
      }, "✕"),
    );
  const stats = [
    j.total ? `${fmtBytes(j.downloaded)} / ${fmtBytes(j.total)}` : "",
    j.speed ? `${fmtBytes(j.speed)}/s` : "",
    j.eta_secs ? `ETA ${fmtEta(j.eta_secs)}` : "",
    j.peers != null && j.state === "Downloading" ? `${j.peers} peers` : "",
    j.via ? `via ${j.via}` : j.route.kind !== "auto" ? `via ${routeLabel(j.route)}` : "",
  ].filter(Boolean).join(" · ");
  return h(
    "div",
    { class: "job", id: `job-${j.id}` },
    h(
      "div",
      { class: "job-top" },
      h("div", { class: "job-title" }, j.entry.title, h("span", { class: "chip" }, platformName(j.entry.platform))),
      h("span", { class: `state ${STATE_CLASS[j.state] ?? "active"}` }, j.state),
      actions,
    ),
    h("div", { class: "bar" }, h("div", { class: `fill ${active ? "anim" : ""}`, style: `width:${Math.min(100, j.progress).toFixed(1)}%` })),
    h("div", { class: "job-meta" }, h("span", null, j.message), h("span", { class: "muted" }, stats)),
    j.error ? h("div", { class: "job-error" }, j.error) : null,
    openDetails.has(j.id) ? logPanel(j) : null,
  );
}

function renderDownloads(main: HTMLElement) {
  const jobs = [...store.jobs.values()].sort((a, b) => b.created.localeCompare(a.created));
  main.append(
    h("div", { class: "toolbar" }, h("h1", null, "Downloads"), h("div", { class: "spacer" }), h("button", { class: "btn", onclick: async () => { await api.clearFinished(); await loadJobs(); render(); } }, "Clear finished")),
  );
  if (!jobs.length) {
    main.append(h("div", { class: "empty" }, h("h2", null, "No downloads"), h("p", null, "Install something from Browse, or add a link.")));
    return;
  }
  main.append(h("div", { class: "jobs" }, jobs.map(jobRow)));
}

// ------------------------------------------------------------------ library

async function play(id: string) {
  try {
    await api.launch(id);
    toast("Launching…", "ok", 2000);
  } catch (e) {
    toast(errText(e), "err", 7000);
  }
}

function renderLibrary(main: HTMLElement) {
  main.append(h("div", { class: "toolbar" }, h("h1", null, "Library"), h("span", { class: "muted" }, `${store.library.length} installed`)));
  if (!store.library.length) {
    main.append(h("div", { class: "empty" }, h("h2", null, "Nothing installed yet"), h("p", null, "Games and ROMs you install show up here, and in Steam if Steam import is on.")));
    return;
  }
  const grid = h("div", { class: "grid" });
  for (const g of store.library) {
    grid.append(
      h(
        "div",
        { class: "card", onclick: () => libraryDetail(g) },
        coverEl(g.cover, g.source_id, g.title, g.platform),
        h("div", { class: "card-body" }, h("div", { class: "card-title" }, g.title), h("div", { class: "card-meta" }, h("span", { class: "chip" }, platformName(g.platform)), g.steam_app_id ? h("span", { class: "chip steam" }, "In Steam") : null)),
        h("div", { class: "card-actions" }, h("button", { class: "btn small primary", onclick: (ev: Event) => { ev.stopPropagation(); play(g.id); } }, "Play")),
      ),
    );
  }
  main.append(grid);
}

function libraryDetail(g: LibraryItem) {
  const args = h("input", { value: g.args ?? "", placeholder: "Launch arguments" });
  const body = h(
    "div",
    { class: "form" },
    h("div", { class: "kv" }, h("span", null, "Folder"), h("code", null, g.install_dir)),
    h("div", { class: "kv" }, h("span", null, g.is_rom ? "ROM" : "Executable"), h("code", null, g.target ?? "not set")),
    h("label", null, "Launch arguments", args),
    h(
      "div",
      { class: "btn-row" },
      h("button", {
        class: "btn",
        onclick: async () => {
          const p = await openDialog({ defaultPath: g.install_dir, multiple: false });
          if (typeof p === "string") {
            await api.setTarget(g.id, p, args.value);
            toast("Saved", "ok");
            await loadLibrary();
          }
        },
      }, g.is_rom ? "Pick ROM file" : "Set executable"),
      h("button", { class: "btn", onclick: () => api.openPath(g.install_dir) }, "Open folder"),
      g.steam_app_id
        ? h("button", { class: "btn", onclick: async () => { try { await api.removeFromSteam(g.id); toast("Removed from Steam", "ok"); await loadLibrary(); } catch (e) { toast(errText(e), "err", 7000); } } }, "Remove from Steam")
        : h("button", { class: "btn", onclick: async () => { try { await api.addToSteam(g.id); toast("Added to Steam", "ok"); await loadLibrary(); } catch (e) { toast(errText(e), "err", 7000); } } }, "Add to Steam"),
    ),
  );
  modal(g.title, body, [
    {
      label: "Uninstall",
      kind: "danger",
      onClick: async () => {
        if (!(await confirmBox("Uninstall", `Remove "${g.title}" and delete its files from ${g.install_dir}?`, "Uninstall", true))) return false;
        await api.uninstall(g.id, true);
        toast("Uninstalled", "ok");
        await loadLibrary();
      },
    },
    { label: "Save", onClick: async () => { if (g.target) await api.setTarget(g.id, g.target, args.value); await loadLibrary(); } },
    { label: "Play", kind: "primary", onClick: () => play(g.id) },
  ]);
}

// ------------------------------------------------------------------ data

async function loadJobs() {
  store.jobs.clear();
  for (const j of await api.jobs()) store.jobs.set(j.id, j);
}
async function loadLibrary() {
  store.library = await api.library();
  if (store.view === "library" || store.view === "browse") render();
}

let renderQueued = false;
function onJobUpdate(j: Job) {
  const prev = store.jobs.get(j.id);
  store.jobs.set(j.id, j);
  if (store.view === "downloads") {
    const el = document.getElementById(`job-${j.id}`);
    if (el && prev?.state === j.state) el.replaceWith(jobRow(j));
    else if (!renderQueued) { renderQueued = true; requestAnimationFrame(() => { renderQueued = false; render(); }); }
  } else if (prev?.state !== j.state && !renderQueued) {
    renderQueued = true;
    requestAnimationFrame(() => { renderQueued = false; render(); });
  }
}

async function boot() {
  store.settings = await api.getSettings();
  applyDisplay(store.settings);
  const splash = document.getElementById("splash")!;
  setTimeout(() => splash.classList.add("gone"), store.settings.display.hide_splashscreen ? 0 : 900);
  await Promise.all([loadJobs(), loadLibrary().catch(() => {}), loadProviders()]);
  store.catalog = await api.getCatalog();
  store.view = store.catalog.length || store.settings.sources.length ? "browse" : "settings";
  render();
  await listen<Job>("job-update", (e) => onJobUpdate(e.payload));
  await listen("library-changed", () => loadLibrary());
  await listen<IndexProgress>("index-progress", (e) => {
    store.progress = e.payload;
    const b = document.getElementById("refresh-btn");
    if (b && store.refreshing) b.textContent = progressText();
  });
  refreshCatalog(true);
  // periodic refresh per the shortest source interval
  const mins = Math.min(...store.settings.sources.filter((s) => s.enabled && s.refresh_minutes > 0).map((s) => s.refresh_minutes), Infinity);
  if (isFinite(mins)) setInterval(() => refreshCatalog(true), mins * 60_000);
  if (store.settings.updates.check_on_start && store.settings.updates.repo) {
    autoUpdate();
    setInterval(autoUpdate, 6 * 60 * 60_000); // keep checking while the app stays open
  }
}

// ------------------------------------------------------------------ updates

const BUSY: Job["state"][] = ["Verifying", "Installing", "Importing"];
let updating = false;

/** Banner shown while an update downloads and installs. */
function updateBanner(text: string, pct?: number) {
  let el = document.getElementById("update-banner");
  if (!el) {
    el = h("div", { id: "update-banner" }, h("div", { class: "ub-text" }), h("div", { class: "bar" }, h("div", { class: "fill anim" })));
    document.body.appendChild(el);
  }
  (el.querySelector(".ub-text") as HTMLElement).textContent = text;
  (el.querySelector(".fill") as HTMLElement).style.width = pct == null ? "100%" : `${pct.toFixed(0)}%`;
}

/** Download + install + restart. Waits for installs in progress; running downloads resume after the restart. */
export async function runUpdate(version: string) {
  if (updating) return;
  updating = true;
  const busy = () => [...store.jobs.values()].some((j) => BUSY.includes(j.state));
  if (busy()) {
    updateBanner(`Loadout v${version} is ready. Installing once the current game install finishes…`);
    while (busy()) await new Promise((r) => setTimeout(r, 5000));
  }
  updateBanner(`Downloading Loadout v${version}…`, 0);
  const un = await listen<{ phase: string; done: number; total: number }>("update-progress", (e) => {
    const p = e.payload;
    if (p.phase === "installing") updateBanner(`Installing Loadout v${version}. Loadout will restart…`);
    else updateBanner(`Downloading Loadout v${version}… ${fmtBytes(p.done)}${p.total ? " / " + fmtBytes(p.total) : ""}`, p.total ? (p.done * 100) / p.total : undefined);
  });
  try {
    await api.installUpdate();
    updateBanner(`Restarting into Loadout v${version}…`);
  } catch (e) {
    document.getElementById("update-banner")?.remove();
    toast(`Update failed: ${errText(e)}`, "err", 10000);
    updating = false;
  } finally {
    un();
  }
}

async function autoUpdate() {
  const s = store.settings!;
  if (!s.updates.check_on_start || !s.updates.repo || updating) return;
  try {
    const u = await api.checkUpdates();
    if (!u.newer || !u.latest) return;
    if (s.updates.auto_install && u.can_install) runUpdate(u.latest);
    else if (u.can_install) toast(`Loadout v${u.latest} is available. Settings > Cache & Updates > Update & restart.`, "info", 10000);
  } catch {
    /* offline: try again next time */
  }
}

export { refreshCatalog, openUrl };
boot().catch((e) => {
  document.getElementById("splash")?.classList.add("gone");
  app.append(h("div", { class: "empty" }, h("h2", null, "Loadout failed to start"), h("pre", null, errText(e))));
});
