//! Sitemap-based indexing (the approach Fit-Launcher uses for its site, and the
//! way WordPress/Yoast/Rank Math/most CMS sites expose their pages):
//!
//! 1. Find the sitemap(s): the source's explicit sitemap URL, else `Sitemap:`
//!    lines in robots.txt, else /sitemap_index.xml, /sitemap.xml, /wp-sitemap.xml.
//! 2. Walk sitemap indexes (optionally filtered, e.g. only `post-sitemap*.xml`),
//!    collecting every page URL with its `<lastmod>` and `<image:loc>`.
//! 3. Fetch only pages that are new or whose lastmod changed (incremental),
//!    a few at a time, and turn each game page into a catalog entry.
//! 4. Pages that disappeared from the sitemap drop out of the catalog.
//!
//! The per-page results are cached on disk so refreshes are cheap.

use std::{
    collections::{HashMap, HashSet},
    io::Read,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::config::Source;
use crate::sources::{self, apply_auth, CatalogEntry, InstallKind, InstallSpec, Link, RemoteFile};

/// Re-fetch pages without a `<lastmod>` after this long.
const STALE_HOURS: i64 = 24;
const MAX_SITEMAPS: usize = 500;

#[derive(Clone, Debug, PartialEq)]
pub struct PageRef {
    pub loc: String,
    pub lastmod: Option<String>,
    pub images: Vec<String>,
}

#[derive(Debug, PartialEq)]
pub enum Sitemap {
    Index(Vec<(String, Option<String>)>),
    Urls(Vec<PageRef>),
}

// ------------------------------------------------------------------ XML

fn unescape(s: &str) -> String {
    let s = s.trim();
    let s = s.strip_prefix("<![CDATA[").and_then(|x| x.strip_suffix("]]>")).unwrap_or(s);
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&#39;", "'").replace("&amp;", "&").trim().to_string()
}

fn tag_values(block: &str, tag: &str) -> Vec<String> {
    // matches <tag>…</tag> and <prefix:tag>…</prefix:tag>
    let re = regex::Regex::new(&format!(r"(?is)<(?:[a-z0-9]+:)?{tag}\b[^>]*>(.*?)</(?:[a-z0-9]+:)?{tag}>")).unwrap();
    re.captures_iter(block).map(|c| unescape(&c[1])).filter(|v| !v.is_empty()).collect()
}

fn blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let re = regex::Regex::new(&format!(r"(?is)<(?:[a-z0-9]+:)?{tag}\b[^>]*>(.*?)</(?:[a-z0-9]+:)?{tag}>")).unwrap();
    re.captures_iter(xml).filter_map(|c| c.get(1).map(|m| m.as_str())).collect()
}

pub fn parse(xml: &str) -> Result<Sitemap> {
    let head = &xml[..xml.len().min(4096)].to_lowercase();
    if head.contains("<sitemapindex") {
        let list = blocks(xml, "sitemap")
            .into_iter()
            .filter_map(|b| tag_values(b, "loc").into_iter().next().map(|loc| (loc, tag_values(b, "lastmod").into_iter().next())))
            .collect();
        return Ok(Sitemap::Index(list));
    }
    if head.contains("<urlset") {
        let list = blocks(xml, "url")
            .into_iter()
            .filter_map(|b| {
                // image:loc lives inside <image:image>; plain <loc> is the page.
                let images: Vec<String> = blocks(b, "image").into_iter().flat_map(|ib| tag_values(ib, "loc")).collect();
                let without_images = regex::Regex::new(r"(?is)<(?:[a-z0-9]+:)?image\b[^>]*>.*?</(?:[a-z0-9]+:)?image>").unwrap().replace_all(b, "");
                let loc = tag_values(&without_images, "loc").into_iter().next()?;
                Some(PageRef { loc, lastmod: tag_values(b, "lastmod").into_iter().next(), images })
            })
            .collect();
        return Ok(Sitemap::Urls(list));
    }
    // Plain-text sitemaps: one URL per line.
    let lines: Vec<PageRef> = xml
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("http://") || l.starts_with("https://"))
        .map(|l| PageRef { loc: l.to_string(), lastmod: None, images: vec![] })
        .collect();
    if !lines.is_empty() {
        return Ok(Sitemap::Urls(lines));
    }
    bail!("not a sitemap")
}

// ------------------------------------------------------------------ discovery

async fn get_text(client: &reqwest::Client, src: &Source, url: &Url) -> Result<String> {
    let r = apply_auth(src, client.get(url.clone())).send().await?;
    let status = r.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        bail!("{url} refused access ({status}). Check the source's login settings.");
    }
    let r = r.error_for_status()?;
    let gz = url.path().ends_with(".gz")
        || r.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).map(|c| c.contains("gzip")).unwrap_or(false);
    let bytes = r.bytes().await?;
    if gz && bytes.starts_with(&[0x1f, 0x8b]) {
        let mut s = String::new();
        flate2::read::GzDecoder::new(&bytes[..]).read_to_string(&mut s)?;
        return Ok(s);
    }
    Ok(String::from_utf8_lossy(&bytes).to_string())
}

/// Sitemap roots for a source. Empty if the site has none.
pub async fn discover(client: &reqwest::Client, src: &Source) -> Vec<Url> {
    if !src.sitemap_url.trim().is_empty() {
        return Url::parse(src.sitemap_url.trim()).into_iter().collect();
    }
    let Ok(base) = Url::parse(src.url.trim()) else { return vec![] };
    if base.path().ends_with(".xml") || base.path().ends_with(".xml.gz") {
        return vec![base];
    }
    let mut out = vec![];
    if let Ok(robots) = base.join("/robots.txt") {
        if let Ok(t) = get_text(client, src, &robots).await {
            for line in t.lines() {
                if let Some(v) = line.trim().strip_prefix("Sitemap:").or_else(|| line.trim().strip_prefix("sitemap:")) {
                    if let Ok(u) = Url::parse(v.trim()) {
                        out.push(u);
                    }
                }
            }
        }
    }
    if out.is_empty() {
        for p in ["sitemap_index.xml", "sitemap.xml", "wp-sitemap.xml"] {
            // try next to the source URL first, then at the site root
            for u in [base.join(p), base.join(&format!("/{p}"))].into_iter().flatten() {
                if out.contains(&u) {
                    continue;
                }
                if let Ok(t) = get_text(client, src, &u).await {
                    if parse(&t).is_ok() {
                        out.push(u);
                        return out;
                    }
                }
            }
        }
    }
    out
}

fn matches_filter(url: &str, filter: &str) -> bool {
    let pats: Vec<&str> = filter.split(',').map(str::trim).filter(|p| !p.is_empty()).collect();
    pats.is_empty() || pats.iter().any(|p| url.to_lowercase().contains(&p.to_lowercase()))
}

/// Walk all sitemaps (following indexes) and return every page.
pub async fn collect_pages(client: &reqwest::Client, src: &Source, roots: Vec<Url>) -> Result<Vec<PageRef>> {
    let mut queue: Vec<(Url, u32)> = roots.into_iter().map(|u| (u, 0)).collect();
    let mut seen = HashSet::new();
    let mut pages: HashMap<String, PageRef> = HashMap::new();
    let mut errors = vec![];
    while let Some((u, depth)) = queue.pop() {
        if !seen.insert(u.to_string()) || seen.len() > MAX_SITEMAPS {
            continue;
        }
        let text = match get_text(client, src, &u).await {
            Ok(t) => t,
            Err(e) => {
                errors.push(format!("{u}: {e:#}"));
                continue;
            }
        };
        match parse(&text) {
            Ok(Sitemap::Index(children)) => {
                for (loc, _) in children {
                    if depth < 4 && matches_filter(&loc, &src.sitemap_filter) {
                        if let Ok(c) = u.join(&loc) {
                            queue.push((c, depth + 1));
                        }
                    }
                }
            }
            Ok(Sitemap::Urls(list)) => {
                for p in list {
                    if matches_filter(&p.loc, &src.page_filter) {
                        pages.insert(p.loc.clone(), p);
                    }
                }
            }
            Err(e) => errors.push(format!("{u}: {e:#}")),
        }
    }
    if pages.is_empty() {
        if errors.is_empty() {
            bail!("The sitemap has no pages (check the sitemap/page filters)");
        }
        bail!("Could not read the sitemap: {}", errors.join("; "));
    }
    let mut v: Vec<PageRef> = pages.into_values().collect();
    v.sort_by(|a, b| a.loc.cmp(&b.loc));
    Ok(v)
}

// ------------------------------------------------------------------ page -> entry

fn sel(s: &str) -> Selector {
    Selector::parse(s).unwrap()
}

fn meta(doc: &Html, names: &[&str]) -> Option<String> {
    for n in names {
        let s = sel(&format!(r#"meta[property="{n}"], meta[name="{n}"]"#));
        if let Some(v) = doc.select(&s).next().and_then(|m| m.value().attr("content")) {
            let v = v.trim();
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

fn text_of(doc: &Html, selector: &str) -> Option<String> {
    doc.select(&sel(selector)).next().map(|e| e.text().collect::<Vec<_>>().join(" ").split_whitespace().collect::<Vec<_>>().join(" ")).filter(|t| !t.is_empty())
}

/// Remove a trailing " – Site Name" / " | Site Name" from page titles.
fn clean_title(t: &str, site: Option<&str>) -> String {
    let mut t = t.trim().to_string();
    if let Some(site) = site {
        for sep in [" – ", " — ", " | ", " - ", " · "] {
            if let Some(rest) = t.strip_suffix(&format!("{sep}{site}")) {
                t = rest.trim().to_string();
            }
        }
    }
    t
}

fn page_slug(u: &Url) -> String {
    u.path_segments()
        .and_then(|s| s.filter(|x| !x.is_empty()).last().map(String::from))
        .map(|s| s.trim_end_matches(".html").trim_end_matches(".htm").trim_end_matches(".php").to_string())
        .unwrap_or_else(|| sources::slug(u.as_str()))
}

const PLATFORM_WORDS: &[&str] = &[
    "nes", "snes", "n64", "gb", "gbc", "gba", "nds", "3ds", "genesis", "megadrive", "mega-drive", "psx", "ps1", "ps2", "psp", "gamecube", "wii",
    "switch", "dreamcast", "saturn", "mastersystem", "gamegear", "pcengine", "super-nintendo", "nintendo-64", "game-boy-advance", "playstation",
];

/// Build a catalog entry from one HTML page. `None` if the page has nothing to download.
pub fn entry_from_page(html: &str, page: &Url, root: &Url, sitemap_images: &[String]) -> Option<CatalogEntry> {
    let doc = Html::parse_document(html);
    let site = meta(&doc, &["og:site_name"]);

    let mut files: Vec<RemoteFile> = vec![];
    let mut magnets = vec![];
    let mut torrents = vec![];
    let mut seen = HashSet::new();
    for a in doc.select(&sel("a[href]")) {
        match sources::classify_link(a.value().attr("href").unwrap_or(""), page, root) {
            Link::Magnet(m) => magnets.push(m),
            Link::Torrent(u) => torrents.push(u.to_string()),
            Link::File(u) | Link::Hoster(u) => {
                if seen.insert(u.to_string()) {
                    files.push(RemoteFile { name: sources::file_name(u.as_str()), url: u.to_string(), ..Default::default() });
                }
            }
            _ => {}
        }
    }
    if files.is_empty() && magnets.is_empty() && torrents.is_empty() {
        return None;
    }

    let title = meta(&doc, &["og:title", "twitter:title"])
        .or_else(|| text_of(&doc, "h1"))
        .or_else(|| text_of(&doc, "title"))
        .map(|t| clean_title(&t, site.as_deref()))
        .unwrap_or_else(|| page_slug(page).replace(['-', '_'], " "));

    let cover = meta(&doc, &["og:image", "og:image:url", "twitter:image"])
        .or_else(|| sitemap_images.first().cloned())
        .or_else(|| doc.select(&sel("article img[src], main img[src], .entry-content img[src], img[src]")).next().and_then(|i| i.value().attr("src")).map(String::from))
        .and_then(|c| page.join(&c).ok().map(|u| u.to_string()));

    let description = meta(&doc, &["og:description", "description", "twitter:description"]);

    let tags: Vec<String> = doc
        .select(&sel(r#"a[rel~="tag"], a[rel~="category"], meta[property="article:tag"], meta[property="article:section"]"#))
        .filter_map(|e| {
            let v = e.value().attr("content").map(String::from).unwrap_or_else(|| e.text().collect::<String>());
            let v = v.trim().to_string();
            (!v.is_empty() && v.len() < 40).then_some(v)
        })
        .collect::<Vec<_>>()
        .into_iter()
        .fold(vec![], |mut acc, t| {
            if !acc.contains(&t) {
                acc.push(t);
            }
            acc
        });

    // Platform: ROM file extension, else a platform word in the URL path or tags.
    let platform = files
        .iter()
        .find_map(|f| sources::platform_from_ext(&f.name))
        .or_else(|| {
            let path = page.path().to_lowercase();
            let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
            segs.iter().find(|s| PLATFORM_WORDS.contains(s)).map(|s| sources::normalize_platform(s))
        })
        .or_else(|| tags.iter().map(|t| sources::normalize_platform(t)).find(|p| PLATFORM_WORDS.contains(&p.as_str()) || p == "pc"))
        .unwrap_or_else(|| "pc".into());

    // "Size: 1.2 GB" / "Repack Size: 700 MB" in the page text
    let body_text: String = doc.root_element().text().collect::<Vec<_>>().join(" ");
    let size = regex::Regex::new(r"(?i)(?:original\s+)?(?:repack\s+)?size\s*[:\-]?\s*(?:from\s+)?([\d.,]+\s*[KMGT]i?B)\b")
        .unwrap()
        .captures(&body_text)
        .and_then(|c| sources::parse_size(&c[1]));
    let title_texts = format!("{} {} {}", title, text_of(&doc, "title").unwrap_or_default(), meta(&doc, &["og:title"]).unwrap_or_default());
    let version = regex::Regex::new(r"(?i)\bv(?:ersion)?\s?(\d+(?:\.\d+){1,3}[a-z]?)\b").unwrap().captures(&title_texts).map(|c| c[1].to_string());

    let nsfw = tags.iter().any(|t| matches!(t.to_lowercase().as_str(), "nsfw" | "adult" | "18+" | "hentai"));
    let is_rom = platform != "pc";
    Some(CatalogEntry {
        id: page_slug(page),
        source_id: String::new(),
        title,
        platform,
        version,
        cover,
        background: None,
        description,
        tags,
        nsfw,
        size,
        files,
        magnet: magnets.into_iter().next(),
        torrent_url: torrents.into_iter().next(),
        install: InstallSpec { kind: if is_rom { InstallKind::Rom } else { InstallKind::Auto }, ..Default::default() },
    })
}

// ------------------------------------------------------------------ incremental index

#[derive(Serialize, Deserialize, Default)]
struct Cache {
    pages: HashMap<String, CachedPage>,
}

#[derive(Serialize, Deserialize, Clone)]
struct CachedPage {
    lastmod: Option<String>,
    fetched_at: i64,
    entry: Option<CatalogEntry>,
}

fn cache_path(dir: &Path, src: &Source) -> PathBuf {
    dir.join(format!("sitemap-{}.json", src.id))
}

#[derive(Clone, Serialize, Debug)]
pub struct Progress {
    pub source: String,
    pub phase: String,
    pub done: usize,
    pub total: usize,
}

#[derive(Debug, Default, Serialize, Clone)]
pub struct Stats {
    pub pages: usize,
    pub fetched: usize,
    pub reused: usize,
    pub failed: usize,
    pub entries: usize,
}

/// Full sitemap index for one source. `full` ignores the cache.
pub async fn index(
    client: &reqwest::Client,
    src: &Source,
    roots: Vec<Url>,
    cache_dir: &Path,
    full: bool,
    progress: Arc<dyn Fn(Progress) + Send + Sync>,
) -> Result<(Vec<CatalogEntry>, Stats)> {
    let root = Url::parse(src.url.trim()).context("Source URL is not a valid URL")?;
    progress(Progress { source: src.name.clone(), phase: "Reading sitemaps".into(), done: 0, total: 0 });
    let pages = collect_pages(client, src, roots).await?;

    let path = cache_path(cache_dir, src);
    let mut cache: Cache = if full { Cache::default() } else { std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default() };
    let now = chrono::Utc::now().timestamp();

    let (todo, keep): (Vec<PageRef>, Vec<PageRef>) = pages.iter().cloned().partition(|p| match cache.pages.get(&p.loc) {
        None => true,
        Some(c) => match (&p.lastmod, &c.lastmod) {
            (Some(new), Some(old)) => new != old,
            (Some(_), None) => true,
            (None, _) => now - c.fetched_at > STALE_HOURS * 3600,
        },
    });

    let mut stats = Stats { pages: pages.len(), reused: keep.len(), ..Default::default() };
    let total = todo.len();
    let done = Arc::new(AtomicUsize::new(0));
    let concurrency = src.concurrency.clamp(1, 32) as usize;

    let results: Vec<(PageRef, Result<Option<CatalogEntry>>)> = futures_util::stream::iter(todo.into_iter())
        .map(|p| {
            let (client, src, root, done, progress) = (client.clone(), src.clone(), root.clone(), done.clone(), progress.clone());
            async move {
                let r: Result<Option<CatalogEntry>> = async {
                    let u = Url::parse(&p.loc)?;
                    let resp = apply_auth(&src, client.get(u.clone())).send().await?.error_for_status()?;
                    let is_html = resp.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).map(|c| c.contains("html")).unwrap_or(true);
                    if !is_html {
                        return Ok(None);
                    }
                    let body = resp.text().await?;
                    Ok(entry_from_page(&body, &u, &root, &p.images))
                }
                .await;
                let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                if n % 5 == 0 || n == total {
                    progress(Progress { source: src.name.clone(), phase: "Indexing pages".into(), done: n, total });
                }
                (p, r)
            }
        })
        .buffer_unordered(concurrency)
        .collect()
        .await;

    for (p, r) in results {
        match r {
            Ok(entry) => {
                stats.fetched += 1;
                cache.pages.insert(p.loc.clone(), CachedPage { lastmod: p.lastmod.clone(), fetched_at: now, entry });
            }
            Err(e) => {
                stats.failed += 1;
                tracing::warn!("indexing {} failed: {e:#}", p.loc);
                // keep the previous version of the page if we had one
            }
        }
    }

    // Drop pages no longer in the sitemap.
    let live: HashSet<&str> = pages.iter().map(|p| p.loc.as_str()).collect();
    cache.pages.retain(|k, _| live.contains(k.as_str()));
    let _ = std::fs::create_dir_all(cache_dir);
    let _ = std::fs::write(&path, serde_json::to_vec(&cache).unwrap_or_default());

    let mut entries: Vec<CatalogEntry> = cache.pages.values().filter_map(|c| c.entry.clone()).collect();
    // de-duplicate ids (two pages with the same slug)
    let mut ids = HashSet::new();
    for e in &mut entries {
        let mut id = e.id.clone();
        let mut n = 2;
        while !ids.insert(id.clone()) {
            id = format!("{}-{n}", e.id);
            n += 1;
        }
        e.id = id;
    }
    stats.entries = entries.len();
    if stats.pages > 0 && stats.failed == stats.pages {
        bail!("Every page in the sitemap failed to load ({} pages). Check the source URL and login.", stats.pages);
    }
    Ok((entries, stats))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_index_and_urlset() {
        let idx = r#"<?xml version="1.0"?><sitemapindex xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
            <sitemap><loc>https://x.test/post-sitemap.xml</loc><lastmod>2026-12-01</lastmod></sitemap>
            <sitemap><loc>https://x.test/page-sitemap.xml</loc></sitemap></sitemapindex>"#;
        match parse(idx).unwrap() {
            Sitemap::Index(v) => {
                assert_eq!(v.len(), 2);
                assert_eq!(v[0], ("https://x.test/post-sitemap.xml".into(), Some("2026-12-01".into())));
            }
            _ => panic!(),
        }
        let urls = r#"<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9" xmlns:image="http://www.google.com/schemas/sitemap-image/1.1">
            <url><loc>https://x.test/games/space-shooter/</loc><lastmod>2026-12-02T10:00:00+00:00</lastmod>
              <image:image><image:loc><![CDATA[https://x.test/img/ss.jpg]]></image:loc></image:image></url>
            <url><loc>https://x.test/a?b=1&amp;c=2</loc></url></urlset>"#;
        match parse(urls).unwrap() {
            Sitemap::Urls(v) => {
                assert_eq!(v[0].loc, "https://x.test/games/space-shooter/");
                assert_eq!(v[0].images, vec!["https://x.test/img/ss.jpg"]);
                assert_eq!(v[1].loc, "https://x.test/a?b=1&c=2");
                assert_eq!(v[1].lastmod, None);
            }
            _ => panic!(),
        }
        assert!(matches_filter("https://x.test/post-sitemap2.xml", "post-sitemap, game"));
        assert!(!matches_filter("https://x.test/page-sitemap.xml", "post-sitemap"));
    }

    #[test]
    fn game_page() {
        let html = r#"<html><head><title>Space Shooter v1.2.3 – My Vault</title>
            <meta property="og:site_name" content="My Vault"><meta property="og:image" content="/img/ss.jpg">
            <meta property="og:description" content="Blast asteroids."></head>
            <body><h1>Space Shooter</h1><p>Repack Size: 1.5 GB</p>
            <a rel="tag" href="/tag/shooter">Shooter</a>
            <a href="/files/space-shooter.part1.rar">Part 1</a><a href="/files/space-shooter.part2.rar">Part 2</a>
            <a href="https://mega.nz/file/abc">Mirror</a><a href="magnet:?xt=urn:btih:abc&dn=x">Magnet</a>
            <a href="/about">About</a></body></html>"#;
        let page = Url::parse("https://x.test/games/space-shooter/").unwrap();
        let root = Url::parse("https://x.test/").unwrap();
        let e = entry_from_page(html, &page, &root, &[]).unwrap();
        assert_eq!(e.title, "Space Shooter");
        assert_eq!(e.id, "space-shooter");
        assert_eq!(e.version.as_deref(), Some("1.2.3"));
        assert_eq!(e.cover.as_deref(), Some("https://x.test/img/ss.jpg"));
        assert_eq!(e.size, Some(1610612736));
        assert_eq!(e.files.len(), 3);
        assert_eq!(e.platform, "pc");
        assert!(e.magnet.is_some());
        assert_eq!(e.tags, vec!["Shooter"]);

        let rom = r#"<html><head><title>Cool Game</title></head><body><a href="/dl/cool.sfc">Download</a></body></html>"#;
        let e = entry_from_page(rom, &Url::parse("https://x.test/snes/cool-game").unwrap(), &root, &["https://x.test/c.png".into()]).unwrap();
        assert_eq!(e.platform, "snes");
        assert_eq!(e.install.kind, InstallKind::Rom);
        assert_eq!(e.cover.as_deref(), Some("https://x.test/c.png"));

        let none = r#"<html><body><a href="/contact">Contact</a></body></html>"#;
        assert!(entry_from_page(none, &page, &root, &[]).is_none());
    }
}
