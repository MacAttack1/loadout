//! Catalog sources: your own site(s). A source is either a JSON catalog
//! (see tools/catalog-spec.md) or any web page / directory listing that gets
//! scraped for downloadable files, magnets and .torrent links.

use std::collections::{BTreeMap, HashSet, VecDeque};

use anyhow::{bail, Context, Result};
use reqwest::RequestBuilder;
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::config::{Source, SourceAuth, SourceKind};
use crate::secrets;

#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum InstallKind {
    #[default]
    Auto,
    Archive,
    Installer,
    Portable,
    Rom,
}

#[derive(Clone, Serialize, Deserialize, Debug, Default)]
#[serde(default)]
pub struct InstallSpec {
    pub kind: InstallKind,
    /// Relative path of the game executable inside the install folder.
    pub exe: Option<String>,
    /// Launch arguments.
    pub args: Option<String>,
    /// Name of the setup file when kind = installer (default: first setup*.exe / *.msi).
    pub setup: Option<String>,
    pub setup_args: Option<String>,
}

#[derive(Clone, Serialize, Deserialize, Debug, Default)]
#[serde(default)]
pub struct RemoteFile {
    pub url: String,
    pub name: String,
    pub size: Option<u64>,
    pub sha256: Option<String>,
}

#[derive(Clone, Serialize, Deserialize, Debug, Default)]
#[serde(default)]
pub struct CatalogEntry {
    pub id: String,
    pub source_id: String,
    pub title: String,
    /// "pc" for PC games, otherwise an emulator platform key (snes, gba, psx, ...).
    pub platform: String,
    pub version: Option<String>,
    pub cover: Option<String>,
    pub background: Option<String>,
    pub description: Option<String>,
    pub tags: Vec<String>,
    pub nsfw: bool,
    pub size: Option<u64>,
    pub files: Vec<RemoteFile>,
    pub magnet: Option<String>,
    pub torrent_url: Option<String>,
    pub install: InstallSpec,
}

impl CatalogEntry {
    pub fn total_size(&self) -> Option<u64> {
        self.size.or_else(|| {
            let s: Option<u64> = self.files.iter().map(|f| f.size).sum();
            s
        })
    }
}

pub fn apply_auth(src: &Source, rb: RequestBuilder) -> RequestBuilder {
    let secret = secrets::get(&secrets::keys::source(&src.id));
    match (src.auth, secret) {
        (SourceAuth::Basic, pw) => rb.basic_auth(&src.auth_user, pw),
        (SourceAuth::Bearer, Some(t)) => rb.bearer_auth(t),
        (SourceAuth::Header, Some(v)) if !src.auth_header.is_empty() => rb.header(src.auth_header.as_str(), v),
        _ => rb,
    }
}

/// Should a download URL carry this source's credentials? Only for the same origin.
pub fn same_origin(src: &Source, url: &str) -> bool {
    match (Url::parse(&src.url), Url::parse(url)) {
        (Ok(a), Ok(b)) => a.origin() == b.origin(),
        _ => false,
    }
}

/// How a source was read, for the UI.
#[derive(Clone, Serialize, Debug, Default)]
pub struct FetchInfo {
    pub mode: String,
    pub stats: Option<crate::sitemap::Stats>,
}

pub type ProgressFn = std::sync::Arc<dyn Fn(crate::sitemap::Progress) + Send + Sync>;

/// Simple fetch (tests / "Test" button): incremental sitemap cache in the temp dir.
pub async fn fetch(client: &reqwest::Client, src: &Source) -> Result<Vec<CatalogEntry>> {
    let dir = std::env::temp_dir().join("loadout-test-cache");
    Ok(fetch_source(client, src, &dir, false, std::sync::Arc::new(|_| {})).await?.0)
}

pub async fn fetch_source(client: &reqwest::Client, src: &Source, cache_dir: &std::path::Path, full: bool, progress: ProgressFn) -> Result<(Vec<CatalogEntry>, FetchInfo)> {
    let base = Url::parse(src.url.trim()).context("Source URL is not a valid URL")?;
    let mut info = FetchInfo::default();

    let mut entries = if src.kind == SourceKind::Sitemap {
        let roots = crate::sitemap::discover(client, src).await;
        if roots.is_empty() {
            bail!("No sitemap found for {base}. Set the sitemap URL in the source settings (usually /sitemap_index.xml or /sitemap.xml).");
        }
        let (e, stats) = crate::sitemap::index(client, src, roots, cache_dir, full, progress).await?;
        info = FetchInfo { mode: "sitemap".into(), stats: Some(stats) };
        e
    } else {
        let resp = apply_auth(src, client.get(base.clone())).send().await?;
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED || resp.status() == reqwest::StatusCode::FORBIDDEN {
            bail!("{} refused access ({}). Check the source's login settings.", base, resp.status());
        }
        let resp = resp.error_for_status()?;
        let final_url = resp.url().clone();
        let ctype = resp.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_lowercase();
        let body = resp.text().await?;
        let looks_json = ctype.contains("json") || body.trim_start().starts_with('{') || body.trim_start().starts_with('[');
        let looks_sitemap = body.trim_start().starts_with("<?xml") && (body.contains("<urlset") || body.contains("<sitemapindex"));
        match src.kind {
            SourceKind::Json => {
                info.mode = "catalog.json".into();
                parse_json(&body, &final_url)?
            }
            SourceKind::Html => {
                info.mode = "scrape".into();
                scrape(client, src, &final_url, body).await?
            }
            _ if looks_json => {
                info.mode = "catalog.json".into();
                parse_json(&body, &final_url)?
            }
            _ if looks_sitemap => {
                let (e, stats) = crate::sitemap::index(client, src, vec![final_url.clone()], cache_dir, full, progress).await?;
                info = FetchInfo { mode: "sitemap".into(), stats: Some(stats) };
                e
            }
            _ => {
                // Auto: catalog.json > sitemap > scraping the page/folder listing.
                if let Some(cat) = discover_catalog(client, src, &final_url, &body).await {
                    info.mode = "catalog.json".into();
                    cat
                } else {
                    let roots = crate::sitemap::discover(client, src).await;
                    let via_sitemap = if roots.is_empty() {
                        None
                    } else {
                        match crate::sitemap::index(client, src, roots, cache_dir, full, progress).await {
                            Ok((e, stats)) if !e.is_empty() => Some((e, stats)),
                            Ok(_) => None,
                            Err(err) => {
                                tracing::warn!("sitemap indexing failed for {}, scraping instead: {err:#}", src.url);
                                None
                            }
                        }
                    };
                    match via_sitemap {
                        Some((e, stats)) => {
                            info = FetchInfo { mode: "sitemap".into(), stats: Some(stats) };
                            e
                        }
                        None => {
                            info.mode = "scrape".into();
                            scrape(client, src, &final_url, body).await?
                        }
                    }
                }
            }
        }
    };
    for e in &mut entries {
        e.source_id = src.id.clone();
        if e.id.is_empty() {
            e.id = slug(&format!("{}-{}", e.platform, e.title));
        }
        e.id = format!("{}:{}", &src.id[..8.min(src.id.len())], e.id);
    }
    entries.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));
    Ok((entries, info))
}

async fn discover_catalog(client: &reqwest::Client, src: &Source, page: &Url, body: &str) -> Option<Vec<CatalogEntry>> {
    let mut candidates = vec![];
    {
        let doc = Html::parse_document(body);
        let sel = Selector::parse(r#"link[rel="loadout-catalog"], a[href$="catalog.json"]"#).ok()?;
        for el in doc.select(&sel) {
            if let Some(h) = el.value().attr("href") {
                if let Ok(u) = page.join(h) {
                    candidates.push(u);
                }
            }
        }
    }
    if let Ok(u) = page.join("catalog.json") {
        candidates.push(u);
    }
    for u in candidates {
        let Ok(r) = apply_auth(src, client.get(u.clone())).send().await else { continue };
        if !r.status().is_success() {
            continue;
        }
        let Ok(t) = r.text().await else { continue };
        if let Ok(v) = parse_json(&t, &u) {
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

// ---------------------------------------------------------------- JSON catalog

fn s(v: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|k| match v.get(*k) {
        Some(Value::String(x)) if !x.is_empty() => Some(x.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    })
}

fn u(v: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|k| match v.get(*k) {
        Some(Value::Number(n)) => n.as_u64(),
        Some(Value::String(x)) => parse_size(x),
        _ => None,
    })
}

pub fn parse_json(body: &str, base: &Url) -> Result<Vec<CatalogEntry>> {
    let root: Value = serde_json::from_str(body).context("Catalog is not valid JSON")?;
    let list = match &root {
        Value::Array(a) => a.clone(),
        Value::Object(o) => ["games", "items", "roms", "entries", "library"]
            .iter()
            .find_map(|k| o.get(*k).and_then(|v| v.as_array()).cloned())
            .context("JSON catalog has no `games` array")?,
        _ => bail!("Unexpected JSON catalog shape"),
    };
    let abs = |x: String| -> String {
        if x.starts_with("magnet:") {
            x
        } else {
            base.join(&x).map(|u| u.to_string()).unwrap_or(x)
        }
    };
    let mut out = vec![];
    for g in list {
        let Some(title) = s(&g, &["title", "name"]) else { continue };
        let mut files = vec![];
        let file_vals: Vec<Value> = match g.get("files").or_else(|| g.get("downloads")) {
            Some(Value::Array(a)) => a.clone(),
            _ => vec![],
        };
        for f in file_vals {
            match f {
                Value::String(url) => {
                    let url = abs(url);
                    files.push(RemoteFile { name: file_name(&url), url, ..Default::default() })
                }
                obj @ Value::Object(_) => {
                    if let Some(url) = s(&obj, &["url", "href", "link"]) {
                        let url = abs(url);
                        files.push(RemoteFile {
                            name: s(&obj, &["name", "filename"]).unwrap_or_else(|| file_name(&url)),
                            size: u(&obj, &["size", "bytes"]),
                            sha256: s(&obj, &["sha256", "hash"]).map(|h| h.to_lowercase()),
                            url,
                        })
                    }
                }
                _ => {}
            }
        }
        if let Some(url) = s(&g, &["url", "download", "rom"]) {
            let url = abs(url);
            if url.starts_with("magnet:") {
            } else {
                files.push(RemoteFile {
                    name: file_name(&url),
                    size: u(&g, &["size"]),
                    sha256: s(&g, &["sha256"]).map(|h| h.to_lowercase()),
                    url,
                });
            }
        }
        let install: InstallSpec = g.get("install").and_then(|i| serde_json::from_value(i.clone()).ok()).unwrap_or_default();
        let platform = s(&g, &["platform", "system", "console"])
            .map(|p| normalize_platform(&p))
            .or_else(|| files.first().and_then(|f| platform_from_ext(&f.name)))
            .unwrap_or_else(|| "pc".into());
        let tags: Vec<String> = g
            .get("tags")
            .or_else(|| g.get("genres"))
            .and_then(|t| t.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
            .unwrap_or_default();
        let magnet = s(&g, &["magnet"]).or_else(|| s(&g, &["url"]).filter(|x| x.starts_with("magnet:")));
        out.push(CatalogEntry {
            id: s(&g, &["id", "slug"]).unwrap_or_default(),
            source_id: String::new(),
            nsfw: g.get("nsfw").and_then(|v| v.as_bool()).unwrap_or(false)
                || tags.iter().any(|t| t.eq_ignore_ascii_case("nsfw") || t.eq_ignore_ascii_case("adult")),
            tags,
            title,
            platform,
            version: s(&g, &["version"]),
            cover: s(&g, &["cover", "image", "boxart", "thumbnail"]).map(abs),
            background: s(&g, &["background", "hero", "banner"]).map(abs),
            description: s(&g, &["description", "summary"]),
            size: u(&g, &["size", "total_size"]),
            files,
            magnet,
            torrent_url: s(&g, &["torrent", "torrent_url"]).map(abs),
            install,
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------- HTML scraper

const ARCHIVE_EXT: &[&str] = &["zip", "7z", "rar", "tar", "gz", "tgz", "xz", "bz2", "zst"];
const INSTALLER_EXT: &[&str] = &["exe", "msi"];
const DISC_EXT: &[&str] = &["iso", "chd", "cue", "bin", "cso", "rvz", "wbfs", "gcm", "pbp"];
const IMAGE_EXT: &[&str] = &["jpg", "jpeg", "png", "webp"];

fn ext(name: &str) -> String {
    name.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default()
}

pub fn platform_from_ext(name: &str) -> Option<String> {
    let p = match ext(name).as_str() {
        "nes" | "fds" | "unf" => "nes",
        "sfc" | "smc" => "snes",
        "n64" | "z64" | "v64" => "n64",
        "gb" => "gb",
        "gbc" => "gbc",
        "gba" => "gba",
        "nds" => "nds",
        "3ds" | "cia" => "3ds",
        "md" | "gen" | "smd" => "genesis",
        "sms" => "mastersystem",
        "gg" => "gamegear",
        "pce" => "pcengine",
        "nsp" | "xci" => "switch",
        "rvz" | "gcm" | "wbfs" => "gamecube",
        "cso" => "psp",
        "pbp" => "psp",
        "a26" => "atari2600",
        "ws" | "wsc" => "wonderswan",
        _ => return None,
    };
    Some(p.into())
}

pub fn normalize_platform(p: &str) -> String {
    let l = p.trim().to_lowercase().replace([' ', '_'], "-");
    let m = match l.as_str() {
        "windows" | "pc" | "win" | "win64" | "linux" | "steam" => "pc",
        "super-nintendo" | "super-nes" | "sfc" | "snes" => "snes",
        "nintendo" | "famicom" | "nes" => "nes",
        "nintendo-64" | "n64" => "n64",
        "game-boy" | "gameboy" | "gb" => "gb",
        "game-boy-color" | "gameboy-color" | "gbc" => "gbc",
        "game-boy-advance" | "gameboy-advance" | "gba" => "gba",
        "nintendo-ds" | "ds" | "nds" => "nds",
        "playstation" | "ps1" | "psx" | "psone" => "psx",
        "playstation-2" | "ps2" => "ps2",
        "playstation-portable" | "psp" => "psp",
        "mega-drive" | "megadrive" | "genesis" | "sega-genesis" => "genesis",
        "gamecube" | "gc" | "ngc" => "gamecube",
        "wii" => "wii",
        "switch" | "nintendo-switch" => "switch",
        "dreamcast" | "dc" => "dreamcast",
        "saturn" | "sega-saturn" => "saturn",
        other => other,
    };
    m.to_string()
}

pub(crate) fn file_name(url: &str) -> String {
    let raw = url.split(['?', '#']).next().unwrap_or(url).trim_end_matches('/');
    let last = raw.rsplit('/').next().unwrap_or(raw);
    percent_encoding::percent_decode_str(last).decode_utf8_lossy().to_string()
}

fn dir_name(url: &Url) -> String {
    let segs: Vec<String> = url
        .path_segments()
        .map(|s| s.filter(|x| !x.is_empty()).map(|x| percent_encoding::percent_decode_str(x).decode_utf8_lossy().to_string()).collect())
        .unwrap_or_default();
    segs.last().cloned().unwrap_or_default()
}

pub(crate) fn stem(name: &str) -> String {
    let mut n = name.to_string();
    // strip multi-part suffixes like .part01.rar / .7z.001 / .r00
    let re = regex::Regex::new(r"(?i)(\.part\d+)?\.(zip|7z|rar|tar|gz|tgz|xz|bz2|zst|exe|msi|iso|chd|\d{3}|r\d{2})$").unwrap();
    for _ in 0..3 {
        n = re.replace(&n, "").to_string();
    }
    let re2 = regex::Regex::new(r"\.[A-Za-z0-9]{1,4}$").unwrap();
    let n = re2.replace(&n, "").to_string();
    n.replace(['_', '.'], " ").trim().to_string()
}

pub fn parse_size(s: &str) -> Option<u64> {
    let re = regex::Regex::new(r"(?i)^\s*([\d.,]+)\s*([KMGT]?i?B?)\s*$").ok()?;
    let c = re.captures(s)?;
    let n: f64 = c[1].replace(',', "").parse().ok()?;
    let mul = match c[2].to_uppercase().chars().next() {
        Some('K') => 1024f64,
        Some('M') => 1024f64.powi(2),
        Some('G') => 1024f64.powi(3),
        Some('T') => 1024f64.powi(4),
        _ => 1.0,
    };
    Some((n * mul) as u64)
}

pub fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c)
        } else if !out.ends_with('-') {
            out.push('-')
        }
    }
    out.trim_matches('-').to_string()
}

pub(crate) enum Link {
    Magnet(String),
    /// External file host (mega, 1fichier, ...): debrid can unlock it.
    Hoster(Url),
    Torrent(Url),
    Image(Url),
    /// A downloadable game/ROM/archive/installer on the source's own site.
    File(Url),
    /// Directory listing entry (ends in /).
    Folder(Url),
    /// Another HTML page on the site.
    Page(Url),
    Ignore,
}

/// Sort one `<a href>` found on `page`. Links outside `root`'s folder are ignored
/// except hoster links.
pub(crate) fn classify_link(href: &str, page: &Url, root: &Url) -> Link {
    let href = href.trim();
    if href.is_empty() || href.starts_with('#') || href.starts_with("javascript:") || href.starts_with("mailto:") || href.starts_with('?') {
        return Link::Ignore;
    }
    if href.starts_with("magnet:") {
        return Link::Magnet(href.to_string());
    }
    let Ok(link) = page.join(href) else { return Link::Ignore };
    if link.origin() != root.origin() {
        return if is_hoster(&link) { Link::Hoster(link) } else { Link::Ignore };
    }
    let name = file_name(link.as_str());
    let e = ext(&name);
    if e == "torrent" {
        return Link::Torrent(link);
    }
    if IMAGE_EXT.contains(&e.as_str()) {
        return Link::Image(link);
    }
    if ARCHIVE_EXT.contains(&e.as_str())
        || INSTALLER_EXT.contains(&e.as_str())
        || DISC_EXT.contains(&e.as_str())
        || platform_from_ext(&name).is_some()
        || multipart_re().is_match(&name)
    {
        return Link::File(link);
    }
    // never walk up out of the source root
    if !link.path().starts_with(root.path().trim_end_matches(|c| c != '/')) {
        return Link::Ignore;
    }
    if link.path().ends_with('/') {
        return Link::Folder(link);
    }
    if e.is_empty() || e == "html" || e == "htm" || e == "php" {
        return Link::Page(link);
    }
    Link::Ignore
}

fn multipart_re() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"(?i)\.(\d{3}|r\d{2})$").unwrap())
}

#[derive(Default)]
struct Folder {
    files: Vec<RemoteFile>,
    images: Vec<String>,
    magnets: Vec<String>,
    torrents: Vec<String>,
    description: Option<String>,
}

async fn scrape(client: &reqwest::Client, src: &Source, start: &Url, first_body: String) -> Result<Vec<CatalogEntry>> {
    let mut seen = HashSet::new();
    let mut queue = VecDeque::from([(start.clone(), 0u32, Some(first_body))]);
    let mut folders: BTreeMap<String, (Url, Folder)> = BTreeMap::new();
    let a_sel = Selector::parse("a[href]").unwrap();
    let meta_sel = Selector::parse(r#"meta[name="description"]"#).unwrap();
    let mut pages = 0;

    while let Some((page, depth, body)) = queue.pop_front() {
        if !seen.insert(page.as_str().to_string()) || pages > 2000 {
            continue;
        }
        pages += 1;
        let body = match body {
            Some(b) => b,
            None => {
                let Ok(r) = apply_auth(src, client.get(page.clone())).send().await else { continue };
                if !r.status().is_success() {
                    continue;
                }
                let is_html = r
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .map(|c| c.contains("html"))
                    .unwrap_or(true);
                if !is_html {
                    continue;
                }
                r.text().await.unwrap_or_default()
            }
        };
        let doc = Html::parse_document(&body);
        let key = page.as_str().to_string();
        let mut entry = Folder::default();
        entry.description = doc.select(&meta_sel).next().and_then(|m| m.value().attr("content").map(String::from));

        for a in doc.select(&a_sel) {
            let href = a.value().attr("href").unwrap_or("");
            match classify_link(href, &page, start) {
                Link::Magnet(m) => entry.magnets.push(m),
                Link::Hoster(u) => entry.files.push(RemoteFile { name: file_name(u.as_str()), url: u.to_string(), ..Default::default() }),
                Link::Torrent(u) => entry.torrents.push(u.to_string()),
                Link::Image(u) => entry.images.push(u.to_string()),
                Link::File(u) => {
                    let size = a
                        .parent()
                        .and_then(|p| p.next_sibling())
                        .and_then(|n| n.value().as_text().map(|t| t.to_string()))
                        .and_then(|t| t.split_whitespace().last().and_then(parse_size));
                    entry.files.push(RemoteFile { name: file_name(u.as_str()), url: u.to_string(), size, sha256: None });
                }
                Link::Folder(u) => {
                    if depth < src.scrape_depth && file_name(u.as_str()) != ".." {
                        queue.push_back((u, depth + 1, None));
                    }
                }
                Link::Page(u) => {
                    if depth < src.scrape_depth {
                        queue.push_back((u, depth + 1, None));
                    }
                }
                Link::Ignore => {}
            }
        }
        folders.insert(key, (page, entry));
    }

    // Turn folders into catalog entries.
    let mut out = vec![];
    for (_, (url, f)) in folders {
        let folder_name = dir_name(&url);
        let folder_platform = normalize_platform(&folder_name);
        let is_platform_folder = folder_platform != slug(&folder_name) || platform_from_ext(&format!("x.{folder_platform}")).is_some();
        let cover = f
            .images
            .iter()
            .find(|i| {
                let n = file_name(i).to_lowercase();
                n.starts_with("cover") || n.starts_with("boxart") || n.starts_with("poster") || n.starts_with("folder")
            })
            .or(f.images.first())
            .cloned();

        let (roms, rest): (Vec<_>, Vec<_>) = f.files.into_iter().partition(|x| platform_from_ext(&x.name).is_some());
        // Each ROM file is its own game.
        for r in roms {
            let platform = if is_platform_folder { folder_platform.clone() } else { platform_from_ext(&r.name).unwrap() };
            let title = stem(&r.name);
            let img = f.images.iter().find(|i| stem(&file_name(i)).eq_ignore_ascii_case(&title)).cloned();
            out.push(CatalogEntry {
                title,
                platform,
                // A platform folder's cover.png is not this ROM's cover; only same-name images count there.
                cover: if is_platform_folder { img } else { img.or_else(|| cover.clone()) },
                size: r.size,
                install: InstallSpec { kind: InstallKind::Rom, ..Default::default() },
                files: vec![r],
                ..Default::default()
            });
        }
        if rest.is_empty() && f.magnets.is_empty() && f.torrents.is_empty() {
            continue;
        }
        let disc_platform_folder = is_platform_folder && folder_platform != "pc";
        if disc_platform_folder || folder_name.is_empty() {
            // Folder of loose games (e.g. /psx/ full of .chd, or the root): one entry per file stem.
            let mut by_stem: BTreeMap<String, Vec<RemoteFile>> = BTreeMap::new();
            for x in rest {
                by_stem.entry(stem(&x.name)).or_default().push(x);
            }
            for (title, files) in by_stem {
                let kind = if disc_platform_folder { InstallKind::Rom } else { InstallKind::Auto };
                out.push(CatalogEntry {
                    title,
                    platform: if disc_platform_folder { folder_platform.clone() } else { "pc".into() },
                    cover: cover.clone(),
                    install: InstallSpec { kind, ..Default::default() },
                    files,
                    ..Default::default()
                });
            }
            if folder_name.is_empty() {
                for (i, m) in f.magnets.iter().enumerate() {
                    out.push(CatalogEntry {
                        title: magnet_name(m).unwrap_or_else(|| format!("Torrent {}", i + 1)),
                        platform: "pc".into(),
                        magnet: Some(m.clone()),
                        ..Default::default()
                    });
                }
            }
        } else {
            // A folder = one game (all its parts together).
            out.push(CatalogEntry {
                title: folder_name.replace(['_', '.'], " "),
                platform: "pc".into(),
                cover,
                description: f.description,
                size: rest.iter().map(|x| x.size).sum(),
                files: rest,
                magnet: f.magnets.first().cloned(),
                torrent_url: f.torrents.first().cloned(),
                ..Default::default()
            });
        }
    }
    if out.is_empty() {
        bail!("No games, ROMs, archives, installers or magnets were found at {start}. Point the source at your catalog.json or the folder listing that holds the files.");
    }
    Ok(out)
}

pub(crate) fn is_hoster(u: &Url) -> bool {
    const HOSTS: &[&str] = &[
        "mega.nz", "1fichier.com", "gofile.io", "mediafire.com", "pixeldrain.com", "rapidgator.net", "uptobox.com",
        "ddownload.com", "katfile.com", "nitroflare.com", "turbobit.net", "drive.google.com", "buzzheavier.com",
        "datanodes.to", "qiwi.gg", "send.cm", "krakenfiles.com", "megaup.net", "filefactory.com", "uploaded.net",
    ];
    u.host_str().map(|h| HOSTS.iter().any(|x| h == *x || h.ends_with(&format!(".{x}")))).unwrap_or(false)
}

pub fn magnet_name(m: &str) -> Option<String> {
    let u = Url::parse(m).ok()?;
    u.query_pairs().find(|(k, _)| k == "dn").map(|(_, v)| v.to_string())
}

pub fn magnet_hash(m: &str) -> Option<String> {
    let u = Url::parse(m).ok()?;
    u.query_pairs()
        .find(|(k, v)| k == "xt" && v.starts_with("urn:btih:"))
        .map(|(_, v)| v.trim_start_matches("urn:btih:").to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stems_and_platforms() {
        assert_eq!(stem("Super_Game.part01.rar"), "Super Game");
        assert_eq!(stem("Cool Game (USA).sfc"), "Cool Game (USA)");
        assert_eq!(platform_from_ext("x.gba").as_deref(), Some("gba"));
        assert_eq!(normalize_platform("Game Boy Advance"), "gba");
        assert_eq!(parse_size("1.5 GiB"), Some(1610612736));
        assert_eq!(parse_size("700M"), Some(734003200));
    }

    #[test]
    fn json_catalog() {
        let base = Url::parse("https://example.test/lib/catalog.json").unwrap();
        let j = r#"{"games":[{"title":"Zelda","platform":"SNES","url":"roms/zelda.sfc","sha256":"AB"},
            {"title":"Big PC Game","files":[{"url":"pc/big.7z","size":100}],"install":{"kind":"archive","exe":"bin/game.exe"}}]}"#;
        let v = parse_json(j, &base).unwrap();
        assert_eq!(v[0].platform, "snes");
        assert_eq!(v[0].files[0].url, "https://example.test/lib/roms/zelda.sfc");
        assert_eq!(v[0].files[0].sha256.as_deref(), Some("ab"));
        assert_eq!(v[1].install.kind, InstallKind::Archive);
        assert_eq!(v[1].install.exe.as_deref(), Some("bin/game.exe"));
    }
}
