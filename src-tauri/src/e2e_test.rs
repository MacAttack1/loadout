//! End-to-end pipeline test against a real HTTP server (run with
//! LOADOUT_E2E_URL=http://127.0.0.1:8765/library/ cargo test e2e -- --nocapture).
//! Server must require Basic auth me:secret (see tools/test-server.py).

use std::sync::Arc;

use crate::{config::*, engines::http as httpdl, install, net, secrets, sources, steam};

#[tokio::test]
async fn e2e_scrape_download_install_steam() {
    let Ok(url) = std::env::var("LOADOUT_E2E_URL") else {
        eprintln!("skipped: set LOADOUT_E2E_URL");
        return;
    };
    let tmp = std::env::temp_dir().join(format!("loadout-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    secrets::init(&tmp);
    let mut s = Settings::default();
    s.general.download_dir = tmp.join("dl");
    s.general.install_dir = tmp.join("games");
    s.general.rom_dir = tmp.join("roms");
    s.network.min_split_size = 1 << 20;
    s.network.split = 4;
    s.steam.steam_path = tmp.join("steam").to_string_lossy().to_string();
    std::fs::create_dir_all(tmp.join("steam/userdata/4242/config")).unwrap();
    s.emulators = default_emulators();

    let src = Source { url: url.clone(), auth: SourceAuth::Basic, auth_user: "me".into(), ..Default::default() };
    secrets::set(&secrets::keys::source(&src.id), "secret").expect("keyring");
    s.sources = vec![src.clone()];

    let http = net::build_client(&s).unwrap();

    // Wrong password is reported clearly.
    let bad = Source { id: "bad".into(), ..src.clone() };
    let err = sources::fetch(&http, &bad).await.unwrap_err().to_string();
    assert!(err.contains("refused access"), "{err}");

    let entries = sources::fetch(&http, &src).await.unwrap();
    for e in &entries {
        eprintln!("entry: {:<22} platform={:<5} kind={:?} files={:?} cover={:?}", e.title, e.platform, e.install.kind, e.files.iter().map(|f| &f.name).collect::<Vec<_>>(), e.cover.is_some());
    }
    let titles: Vec<&str> = entries.iter().map(|e| e.title.as_str()).collect();
    assert!(titles.contains(&"Cool Game (USA)") && titles.contains(&"Hero") && titles.contains(&"Space Shooter"), "{titles:?}");

    let auth: httpdl::AuthFn = {
        let src = src.clone();
        Arc::new(move |rb| sources::apply_auth(&src, rb))
    };
    let opts = httpdl::HttpOptions {
        split: s.network.split,
        min_split_size: s.network.min_split_size,
        max_retries: 3,
        global_limit: net::RateLimiter::new(None),
        job_limit: net::RateLimiter::new(None),
        auth: Some(auth),
    };

    for e in &entries {
        let dir = s.general.download_dir.join(install::safe_dir_name(&e.title));
        let mut files = vec![];
        for f in &e.files {
            let dest = dir.join(&f.name);
            let p = httpdl::Progress::new();
            httpdl::download(&http, &f.url, &dest, &opts, p.clone(), Default::default()).await.unwrap();
            eprintln!("downloaded {} ({} bytes)", f.name, std::fs::metadata(&dest).unwrap().len());
            files.push(dest);
        }
        let mut print = |line: bool, m: &str| {
            if line {
                eprintln!("  install: {m}")
            }
        };
        let inst = install::install(e, &files, &s, &mut install::Reporter::new(&mut print)).unwrap();
        eprintln!("  -> {:?} target={:?}", inst.install_dir, inst.target);
        assert!(inst.target.as_ref().map(|t| t.exists()).unwrap_or(false), "no target for {}", e.title);

        let item = crate::library::LibraryItem {
            id: e.id.clone(),
            title: e.title.clone(),
            platform: e.platform.clone(),
            install_dir: inst.install_dir.clone(),
            target: inst.target.clone(),
            is_rom: inst.is_rom,
            ..Default::default()
        };
        let (prog, args, _) = crate::library::launch_command(&item, &s).unwrap();
        eprintln!("  launch: {} {:?}", prog.display(), args);
        let sc = steam::Shortcut {
            name: e.title.clone(),
            exe: prog,
            start_dir: inst.install_dir.clone(),
            launch_options: args.join(" "),
            icon: None,
            tags: vec!["Loadout".into()],
        };
        let art = steam::fetch_artwork(&http, &e.title, e.cover.as_deref(), opts.auth.as_ref()).await;
        let r = steam::import(&s, &sc, Some(art)).await.unwrap();
        eprintln!("  steam appid {} for users {:?}", r.app_id, r.users);
    }

    // Exactly one shortcut per game, and the PC exe is the real game, not the uninstaller.
    let bytes = std::fs::read(tmp.join("steam/userdata/4242/config/shortcuts.vdf")).unwrap();
    let vdf = steam::parse(&bytes).unwrap();
    let steam::Vdf::Map(top) = &vdf else { panic!() };
    let steam::Vdf::Map(items) = &top[0].1 else { panic!() };
    assert_eq!(items.len(), 3);
    let dump = String::from_utf8_lossy(&bytes);
    assert!(dump.contains("SpaceShooter.exe") && !dump.contains("unins000"));
    let grid: Vec<_> = std::fs::read_dir(tmp.join("steam/userdata/4242/config/grid")).unwrap().flatten().map(|e| e.file_name()).collect();
    eprintln!("grid art: {grid:?}");
    assert!(!grid.is_empty(), "cover art should have been written");
    let _ = secrets::remove(&secrets::keys::source(&src.id));
}

/// Interrupt a throttled multi-connection download halfway, then resume it.
#[tokio::test]
async fn e2e_resume_after_interrupt() {
    let Ok(url) = std::env::var("LOADOUT_E2E_URL") else { return };
    let tmp = std::env::temp_dir().join(format!("loadout-resume-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    secrets::init(&tmp);
    let src = Source { url: url.clone(), auth: SourceAuth::Basic, auth_user: "me".into(), ..Default::default() };
    secrets::set(&secrets::keys::source(&src.id), "secret").unwrap();
    let s = Settings::default();
    let http = net::build_client(&s).unwrap();
    let file_url = format!("{url}pc/Space%20Shooter/space-shooter.zip");
    let dest = tmp.join("space-shooter.zip");
    let auth: httpdl::AuthFn = {
        let src = src.clone();
        Arc::new(move |rb| sources::apply_auth(&src, rb))
    };
    let mk = |limit: Option<u64>| httpdl::HttpOptions {
        split: 4,
        min_split_size: 1 << 20,
        max_retries: 3,
        global_limit: net::RateLimiter::new(limit),
        job_limit: net::RateLimiter::new(None),
        auth: Some(auth.clone()),
    };
    // 1) throttled to 2 MB/s, cancel after ~1.5s
    let cancel = tokio_util::sync::CancellationToken::new();
    let p1 = httpdl::Progress::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        c2.cancel();
    });
    let r = httpdl::download(&http, &file_url, &dest, &mk(Some(2 << 20)), p1.clone(), cancel).await;
    let first = p1.downloaded.load(std::sync::atomic::Ordering::Relaxed);
    eprintln!("first run: {:?}, {} of {} bytes", r.as_ref().err().map(|e| e.to_string()), first, p1.total.load(std::sync::atomic::Ordering::Relaxed));
    assert!(r.is_err() && first > 0 && first < 7_002_760);
    assert!(!dest.exists());
    // 2) resume unthrottled
    let p2 = httpdl::Progress::new();
    let t = std::time::Instant::now();
    httpdl::download(&http, &file_url, &dest, &mk(None), p2.clone(), Default::default()).await.unwrap();
    eprintln!("resumed in {:?}; progress started at {}", t.elapsed(), first);
    let a = std::fs::read(&dest).unwrap();
    let b = std::fs::read("/tmp/site/library/pc/Space Shooter/space-shooter.zip").unwrap_or_default();
    if !b.is_empty() {
        assert_eq!(a, b, "resumed file must be byte-identical");
    }
    assert_eq!(a.len(), 7_002_760);
}

/// WordPress-style site: robots.txt -> sitemap index -> post/page sitemaps -> game pages.
/// Run with LOADOUT_E2E_SITEMAP=http://127.0.0.1:8766/ (site files in /tmp/site2).
#[tokio::test]
async fn e2e_sitemap_incremental() {
    let Ok(url) = std::env::var("LOADOUT_E2E_SITEMAP") else { return };
    let tmp = std::env::temp_dir().join(format!("loadout-sm-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    secrets::init(&tmp);
    let cache = tmp.join("cache");
    let mut src = Source { url, auth: SourceAuth::Basic, auth_user: "me".into(), concurrency: 4, ..Default::default() };
    secrets::set(&secrets::keys::source(&src.id), "secret").unwrap();
    let http = net::build_client(&Settings::default()).unwrap();
    let noop: sources::ProgressFn = Arc::new(|p| eprintln!("  progress: {} {}/{}", p.phase, p.done, p.total));
    let post = "/tmp/site2/post-sitemap.xml";
    let page = "/tmp/site2/games/space-shooter/index.html";
    let orig_post = std::fs::read_to_string(post).unwrap();
    let orig_page = std::fs::read_to_string(page).unwrap();

    // 1) Auto mode discovers the sitemap via robots.txt; the About page has no downloads and is skipped.
    let (e, info) = sources::fetch_source(&http, &src, &cache, false, noop.clone()).await.unwrap();
    let st = info.stats.clone().unwrap();
    eprintln!("run1 mode={} stats={st:?}", info.mode);
    for x in &e {
        eprintln!("  {} [{}] v={:?} size={:?} cover={:?} files={:?}", x.title, x.platform, x.version, x.size, x.cover, x.files.iter().map(|f| &f.url).collect::<Vec<_>>());
    }
    assert_eq!(info.mode, "sitemap");
    assert_eq!((st.pages, st.fetched, st.entries), (3, 3, 2));
    let ss = e.iter().find(|x| x.title == "Space Shooter").unwrap();
    assert_eq!(ss.version.as_deref(), Some("1.0"));
    assert_eq!(ss.tags, vec!["Shooter"]);
    let cg = e.iter().find(|x| x.title == "Cool Game (USA)").unwrap();
    assert_eq!(cg.platform, "snes");
    assert!(cg.cover.as_deref().unwrap().ends_with("/img/cool.png"), "sitemap image used as cover");

    // 2) Nothing changed: nothing re-downloaded.
    let (_, info) = sources::fetch_source(&http, &src, &cache, false, noop.clone()).await.unwrap();
    let st = info.stats.unwrap();
    eprintln!("run2 stats={st:?}");
    assert_eq!((st.fetched, st.reused), (0, 3));

    // 3) One page updated (new lastmod): only that page is fetched again.
    std::fs::write(post, orig_post.replacen("2026-12-01T10:00:00+00:00", "2026-12-18T10:00:00+00:00", 1)).unwrap();
    std::fs::write(page, orig_page.replace("v1.0", "v1.1")).unwrap();
    let (e, info) = sources::fetch_source(&http, &src, &cache, false, noop.clone()).await.unwrap();
    let st = info.stats.unwrap();
    eprintln!("run3 stats={st:?}");
    assert_eq!(st.fetched, 1);
    assert_eq!(e.iter().find(|x| x.title == "Space Shooter").unwrap().version.as_deref(), Some("1.1"));

    // 4) Page removed from the sitemap: entry disappears.
    std::fs::write(post, orig_post.split("<url><loc>http://127.0.0.1:8766/games/cool-game/").next().unwrap().to_string() + "</urlset>").unwrap();
    let (e, _) = sources::fetch_source(&http, &src, &cache, false, noop.clone()).await.unwrap();
    assert_eq!(e.len(), 1);

    // 5) Sitemap filter: only post-sitemap*.xml is followed.
    std::fs::write(post, &orig_post).unwrap();
    src.kind = SourceKind::Sitemap;
    src.sitemap_filter = "post-sitemap".into();
    let (e, info) = sources::fetch_source(&http, &src, &cache, true, noop.clone()).await.unwrap();
    let st = info.stats.unwrap();
    eprintln!("run5 (filtered, full) stats={st:?}");
    assert_eq!((st.pages, st.fetched, e.len()), (2, 2, 2));

    // 6) Search index over the result.
    let idx = crate::search::SearchIndex::build(&e);
    let hits = idx.query("spcae shoter", None, 5);
    assert_eq!(e.iter().find(|x| x.id == hits[0]).unwrap().title, "Space Shooter");

    std::fs::write(page, &orig_page).unwrap();
    let _ = secrets::remove(&secrets::keys::source(&src.id));
}
