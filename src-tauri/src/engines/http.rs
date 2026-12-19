//! Built-in HTTP downloader: multi-connection (split) downloads, resume after
//! crashes/restarts via a `.part.json` state file, retries with backoff,
//! global + per-download rate limits.

use std::{
    io::SeekFrom,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use parking_lot::Mutex;
use reqwest::{header, RequestBuilder, StatusCode};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use crate::net::RateLimiter;

pub type AuthFn = Arc<dyn Fn(RequestBuilder) -> RequestBuilder + Send + Sync>;

#[derive(Clone)]
pub struct HttpOptions {
    pub split: u32,
    pub min_split_size: u64,
    pub max_retries: u32,
    pub global_limit: Arc<RateLimiter>,
    pub job_limit: Arc<RateLimiter>,
    pub auth: Option<AuthFn>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Segment {
    start: u64,
    end: u64, // inclusive
    done: u64,
}

#[derive(Serialize, Deserialize, Debug)]
struct State {
    url: String,
    total: u64,
    segments: Vec<Segment>,
}

pub struct Progress {
    pub downloaded: AtomicU64,
    pub total: AtomicU64,
}

impl Progress {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { downloaded: AtomicU64::new(0), total: AtomicU64::new(0) })
    }
}

fn part_path(dest: &Path) -> PathBuf {
    let mut p = dest.as_os_str().to_owned();
    p.push(".part");
    PathBuf::from(p)
}
fn state_path(dest: &Path) -> PathBuf {
    let mut p = dest.as_os_str().to_owned();
    p.push(".part.json");
    PathBuf::from(p)
}

fn req(client: &reqwest::Client, url: &str, opts: &HttpOptions) -> RequestBuilder {
    let rb = client.get(url);
    match &opts.auth {
        Some(f) => f(rb),
        None => rb,
    }
}

/// Probe size and range support.
async fn probe(client: &reqwest::Client, url: &str, opts: &HttpOptions) -> Result<(Option<u64>, bool, Option<String>)> {
    let r = req(client, url, opts).header(header::RANGE, "bytes=0-0").send().await?;
    let status = r.status();
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        bail!("{url} refused the download ({status}). Check the source's login settings.");
    }
    if !status.is_success() {
        bail!("{url} returned {status}");
    }
    let name = r
        .headers()
        .get(header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .and_then(|cd| {
            let re = regex::Regex::new(r#"(?i)filename\*?=(?:UTF-8'')?"?([^";]+)"?"#).ok()?;
            re.captures(cd).map(|c| percent_encoding::percent_decode_str(&c[1]).decode_utf8_lossy().to_string())
        });
    let is_html = r.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).map(|c| c.to_lowercase().starts_with("text/html")).unwrap_or(false);
    let path_l = url.split(['?', '#']).next().unwrap_or(url).to_lowercase();
    let wants_html = path_l.ends_with(".html") || path_l.ends_with(".htm") || path_l.ends_with('/');
    if is_html && !wants_html && name.as_deref().map(|n| !n.to_lowercase().ends_with(".html")).unwrap_or(true) {
        let host = url::Url::parse(url).ok().and_then(|u| u.host_str().map(String::from)).unwrap_or_default();
        bail!(
            "{host} answered with a web page instead of the file. This is usually a file host's download page. \
             Pick a debrid service under \"Download via\" on the game page (or Retry via one in Downloads) so it can unlock the link."
        );
    }
    if status == StatusCode::PARTIAL_CONTENT {
        let total = r
            .headers()
            .get(header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.rsplit('/').next())
            .and_then(|s| s.parse().ok());
        return Ok((total, total.is_some(), name));
    }
    Ok((r.content_length(), false, name))
}

pub async fn download(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    opts: &HttpOptions,
    progress: Arc<Progress>,
    cancel: CancellationToken,
) -> Result<()> {
    if let Some(p) = dest.parent() {
        tokio::fs::create_dir_all(p).await?;
    }
    let part = part_path(dest);
    let state_file = state_path(dest);

    let (total, ranges, _) = probe(client, url, opts).await?;
    if let Some(t) = total {
        progress.total.store(t, Ordering::Relaxed);
        // Already complete from an earlier run?
        if let Ok(m) = tokio::fs::metadata(dest).await {
            if m.len() == t {
                progress.downloaded.store(t, Ordering::Relaxed);
                return Ok(());
            }
        }
    }

    if !ranges || total.is_none() {
        return single_stream(client, url, dest, &part, opts, progress, cancel).await;
    }
    let total = total.unwrap();

    // Load or create segment plan.
    let mut state: Option<State> = tokio::fs::read(&state_file).await.ok().and_then(|b| serde_json::from_slice(&b).ok());
    if let Some(s) = &state {
        if s.total != total || tokio::fs::metadata(&part).await.map(|m| m.len() != total).unwrap_or(true) {
            state = None;
        }
    }
    let state = match state {
        Some(s) => s,
        None => {
            let n = ((total / opts.min_split_size.max(1)) as u32).clamp(1, opts.split.max(1)) as u64;
            let chunk = total / n;
            let segments = (0..n)
                .map(|i| Segment { start: i * chunk, end: if i == n - 1 { total - 1 } else { (i + 1) * chunk - 1 }, done: 0 })
                .collect();
            let f = tokio::fs::File::create(&part).await?;
            f.set_len(total).await?;
            State { url: url.to_string(), total, segments }
        }
    };
    let already: u64 = state.segments.iter().map(|s| s.done).sum();
    progress.downloaded.store(already, Ordering::Relaxed);

    let state = Arc::new(Mutex::new(state));
    let mut tasks = vec![];
    let seg_count = state.lock().segments.len();
    for i in 0..seg_count {
        let (client, url, part, opts, state, progress, cancel) =
            (client.clone(), url.to_string(), part.clone(), opts.clone(), state.clone(), progress.clone(), cancel.clone());
        tasks.push(tokio::spawn(async move { segment_worker(&client, &url, &part, &opts, state, i, progress, cancel).await }));
    }

    // Persist state periodically while workers run.
    let saver = {
        let (state, state_file, cancel) = (state.clone(), state_file.clone(), cancel.clone());
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                    _ = cancel.cancelled() => {}
                }
                let bytes = serde_json::to_vec(&*state.lock()).unwrap_or_default();
                let _ = tokio::fs::write(&state_file, bytes).await;
                if cancel.is_cancelled() {
                    break;
                }
            }
        })
    };

    let mut err = None;
    for t in tasks {
        match t.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                if err.is_none() {
                    err = Some(e);
                }
                cancel.cancel(); // stop siblings
            }
            Err(e) => err = Some(e.into()),
        }
    }
    let bytes = serde_json::to_vec(&*state.lock()).unwrap_or_default();
    let _ = tokio::fs::write(&state_file, bytes).await;
    saver.abort();
    if let Some(e) = err {
        return Err(e);
    }
    if cancel.is_cancelled() {
        bail!("cancelled");
    }
    tokio::fs::rename(&part, dest).await.context("finalising download")?;
    let _ = tokio::fs::remove_file(&state_file).await;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn segment_worker(
    client: &reqwest::Client,
    url: &str,
    part: &Path,
    opts: &HttpOptions,
    state: Arc<Mutex<State>>,
    idx: usize,
    progress: Arc<Progress>,
    cancel: CancellationToken,
) -> Result<()> {
    let mut attempt = 0;
    let mut file = tokio::fs::OpenOptions::new().write(true).open(part).await?;
    loop {
        let (start, end, done) = {
            let s = state.lock();
            let seg = &s.segments[idx];
            (seg.start, seg.end, seg.done)
        };
        if start + done > end {
            return Ok(());
        }
        if cancel.is_cancelled() {
            return Ok(());
        }
        let result: Result<()> = async {
            let r = req(client, url, opts).header(header::RANGE, format!("bytes={}-{}", start + done, end)).send().await?;
            if r.status() != StatusCode::PARTIAL_CONTENT {
                bail!("server stopped honouring ranges ({})", r.status());
            }
            file.seek(SeekFrom::Start(start + done)).await?;
            let mut stream = r.bytes_stream();
            loop {
                let chunk = tokio::select! {
                    c = stream.next() => c,
                    _ = cancel.cancelled() => return Ok(()),
                };
                let Some(chunk) = chunk else { break };
                let chunk = chunk?;
                opts.global_limit.acquire(chunk.len()).await;
                opts.job_limit.acquire(chunk.len()).await;
                file.write_all(&chunk).await?;
                state.lock().segments[idx].done += chunk.len() as u64;
                progress.downloaded.fetch_add(chunk.len() as u64, Ordering::Relaxed);
            }
            file.flush().await?;
            Ok(())
        }
        .await;
        match result {
            Ok(()) => {
                let s = state.lock();
                let seg = &s.segments[idx];
                if seg.start + seg.done > seg.end || cancel.is_cancelled() {
                    return Ok(());
                }
                // stream ended early: retry the rest
            }
            Err(e) => {
                attempt += 1;
                if attempt > opts.max_retries {
                    return Err(e.context(format!("segment {idx} failed after {} retries", opts.max_retries)));
                }
                tracing::warn!("segment {idx} error (attempt {attempt}): {e:#}");
                let backoff = Duration::from_millis(500 * 2u64.pow(attempt.min(6)));
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = cancel.cancelled() => return Ok(()),
                }
            }
        }
    }
}

async fn single_stream(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    part: &Path,
    opts: &HttpOptions,
    progress: Arc<Progress>,
    cancel: CancellationToken,
) -> Result<()> {
    let mut attempt = 0;
    loop {
        let result: Result<bool> = async {
            progress.downloaded.store(0, Ordering::Relaxed);
            let r = req(client, url, opts).send().await?.error_for_status()?;
            if let Some(l) = r.content_length() {
                progress.total.store(l, Ordering::Relaxed);
            }
            let mut f = tokio::fs::File::create(part).await?;
            let mut stream = r.bytes_stream();
            loop {
                let chunk = tokio::select! {
                    c = stream.next() => c,
                    _ = cancel.cancelled() => return Ok(false),
                };
                let Some(chunk) = chunk else { break };
                let chunk = chunk?;
                opts.global_limit.acquire(chunk.len()).await;
                opts.job_limit.acquire(chunk.len()).await;
                f.write_all(&chunk).await?;
                progress.downloaded.fetch_add(chunk.len() as u64, Ordering::Relaxed);
            }
            f.flush().await?;
            Ok(true)
        }
        .await;
        match result {
            Ok(true) => {
                tokio::fs::rename(part, dest).await?;
                return Ok(());
            }
            Ok(false) => bail!("cancelled"),
            Err(e) => {
                attempt += 1;
                if attempt > opts.max_retries {
                    return Err(e);
                }
                tokio::time::sleep(Duration::from_millis(500 * 2u64.pow(attempt.min(6)))).await;
            }
        }
    }
}
