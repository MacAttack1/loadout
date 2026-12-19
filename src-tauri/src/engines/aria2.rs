//! aria2c engine (same approach as Fit-Launcher): spawns an aria2c RPC daemon
//! and drives it over JSON-RPC. Handles HTTP and BitTorrent/magnets.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::config::{FileAllocation, Settings};

pub struct Aria2 {
    child: Mutex<Option<std::process::Child>>,
}

#[derive(Debug, Clone, Default)]
pub struct Aria2Status {
    pub status: String,
    pub total: u64,
    pub completed: u64,
    pub speed: u64,
    pub upload_speed: u64,
    pub connections: u32,
    pub seeder: bool,
    pub files: Vec<PathBuf>,
    pub followed_by: Option<String>,
    pub error: Option<String>,
    pub name: Option<String>,
}

fn rpc_url(s: &Settings) -> String {
    format!("http://127.0.0.1:{}/jsonrpc", s.rpc.port)
}

fn token(s: &Settings) -> Value {
    json!(format!("token:{}", s.rpc.token.clone().unwrap_or_default()))
}

pub fn find_binary(s: &Settings) -> Option<PathBuf> {
    if !s.rpc.binary_path.trim().is_empty() {
        return Some(PathBuf::from(s.rpc.binary_path.trim()));
    }
    let exe = if cfg!(windows) { "aria2c.exe" } else { "aria2c" };
    // Bundled with the app: Tauri resource dir (set at startup), then next to the exe.
    if let Some(res) = std::env::var_os("LOADOUT_RESOURCE_DIR") {
        let p = PathBuf::from(res).join(exe);
        if p.exists() {
            return Some(p);
        }
    }
    if let Ok(me) = std::env::current_exe() {
        if let Some(dir) = me.parent() {
            for cand in [dir.join(exe), dir.join(format!("aria2c-{}{}", target_triple(), if cfg!(windows) { ".exe" } else { "" }))] {
                if cand.exists() {
                    return Some(cand);
                }
            }
        }
    }
    std::env::var_os("PATH").and_then(|paths| std::env::split_paths(&paths).map(|p| p.join(exe)).find(|p| p.exists()))
}

fn target_triple() -> &'static str {
    if cfg!(all(windows, target_arch = "x86_64")) {
        "x86_64-pc-windows-msvc"
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        "x86_64-unknown-linux-gnu"
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "aarch64-unknown-linux-gnu"
    } else {
        "unknown"
    }
}

impl Aria2 {
    pub fn new() -> Self {
        Self { child: Mutex::new(None) }
    }

    async fn call(&self, http: &reqwest::Client, s: &Settings, method: &str, mut params: Vec<Value>) -> Result<Value> {
        params.insert(0, token(s));
        let body = json!({"jsonrpc": "2.0", "id": "loadout", "method": method, "params": params});
        let r: Value = http.post(rpc_url(s)).json(&body).send().await?.json().await?;
        if let Some(e) = r.get("error") {
            bail!("aria2 {method}: {}", e.get("message").and_then(|m| m.as_str()).unwrap_or("error"));
        }
        Ok(r.get("result").cloned().unwrap_or(Value::Null))
    }

    pub async fn is_running(&self, http: &reqwest::Client, s: &Settings) -> bool {
        self.call(http, s, "aria2.getVersion", vec![]).await.is_ok()
    }

    /// Start the daemon if configured to and not already listening.
    pub async fn ensure(&self, http: &reqwest::Client, s: &Settings) -> Result<()> {
        if self.is_running(http, s).await {
            return Ok(());
        }
        if !s.rpc.start_daemon {
            bail!("aria2 RPC is not reachable on port {} and \"Start Daemon\" is off", s.rpc.port);
        }
        let bin = find_binary(s).context("aria2c was not found. Install it, or set its path in Settings > Downloads > Aria2 RPC.")?;
        let alloc = match s.rpc.file_allocation {
            FileAllocation::Auto => if cfg!(windows) { "falloc" } else { "prealloc" },
            FileAllocation::Falloc => "falloc",
            FileAllocation::Prealloc => "prealloc",
            FileAllocation::None => "none",
        };
        let mut args = vec![
            "--enable-rpc".to_string(),
            "--rpc-listen-all=false".into(),
            format!("--rpc-listen-port={}", s.rpc.port),
            format!("--rpc-secret={}", s.rpc.token.clone().unwrap_or_default()),
            format!("--dir={}", s.general.download_dir.display()),
            format!("--file-allocation={alloc}"),
            format!("--max-concurrent-downloads={}", s.general.concurrent_downloads.max(1)),
            format!("--max-connection-per-server={}", s.network.max_connection_per_server.clamp(1, 16)),
            format!("--split={}", s.network.split.max(1)),
            format!("--min-split-size={}", s.network.min_split_size.max(1 << 20)),
            format!("--connect-timeout={}", s.network.connect_timeout_secs),
            format!("--timeout={}", s.network.rw_timeout_secs),
            format!("--max-tries={}", s.network.max_retries),
            "--retry-wait=3".into(),
            "--continue=true".into(),
            "--auto-file-renaming=false".into(),
            format!("--enable-dht={}", s.bittorrent.enable_dht),
            format!("--listen-port={}", s.bittorrent.listen_port),
            format!("--dht-listen-port={}", s.bittorrent.listen_port),
            format!("--bt-max-peers={}", s.bittorrent.max_peers),
            format!("--seed-ratio={}", s.bittorrent.seed_ratio.unwrap_or(0.0)),
            format!("--max-overall-download-limit={}", s.limits.max_overall_download.unwrap_or(0)),
            format!("--max-overall-upload-limit={}", s.limits.max_overall_upload.unwrap_or(0)),
            format!("--max-download-limit={}", s.limits.max_download.unwrap_or(0)),
            format!("--max-upload-limit={}", s.limits.max_upload.unwrap_or(0)),
            format!("--user-agent={}", s.network.user_agent),
            "--follow-torrent=mem".into(),
            "--bt-save-metadata=false".into(),
            "--check-integrity=true".into(),
        ];
        if let Some(t) = s.bittorrent.seed_time {
            args.push(format!("--seed-time={t}"));
        }
        if !s.dns.use_system {
            args.push(format!("--async-dns-server={},{}", s.dns.primary, s.dns.secondary));
        }
        let mut cmd = std::process::Command::new(bin);
        cmd.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
        }
        let child = cmd.spawn().context("starting aria2c")?;
        *self.child.lock() = Some(child);
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(150)).await;
            if self.is_running(http, s).await {
                return Ok(());
            }
        }
        bail!("aria2c started but its RPC port {} never answered", s.rpc.port)
    }

    pub fn shutdown(&self) {
        if let Some(mut c) = self.child.lock().take() {
            let _ = c.kill();
        }
    }

    pub async fn add_uri(&self, http: &reqwest::Client, s: &Settings, uri: &str, dir: &Path, out: Option<&str>, headers: Vec<String>) -> Result<String> {
        let mut opts = json!({"dir": dir.to_string_lossy()});
        if let Some(o) = out {
            opts["out"] = json!(o);
        }
        if !headers.is_empty() {
            opts["header"] = json!(headers);
        }
        let r = self.call(http, s, "aria2.addUri", vec![json!([uri]), opts]).await?;
        r.as_str().map(String::from).ok_or_else(|| anyhow!("aria2 returned no gid"))
    }

    pub async fn add_torrent(&self, http: &reqwest::Client, s: &Settings, bytes: &[u8], dir: &Path) -> Result<String> {
        let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
        let r = self.call(http, s, "aria2.addTorrent", vec![json!(b64), json!([]), json!({"dir": dir.to_string_lossy()})]).await?;
        r.as_str().map(String::from).ok_or_else(|| anyhow!("aria2 returned no gid"))
    }

    pub async fn status(&self, http: &reqwest::Client, s: &Settings, gid: &str) -> Result<Aria2Status> {
        let v = self.call(http, s, "aria2.tellStatus", vec![json!(gid)]).await?;
        let n = |k: &str| v.get(k).and_then(|x| x.as_str()).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
        Ok(Aria2Status {
            status: v.get("status").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            total: n("totalLength"),
            completed: n("completedLength"),
            speed: n("downloadSpeed"),
            upload_speed: n("uploadSpeed"),
            connections: n("connections") as u32,
            seeder: v.get("seeder").and_then(|x| x.as_str()) == Some("true"),
            files: v
                .get("files")
                .and_then(|f| f.as_array())
                .map(|a| a.iter().filter_map(|f| f.get("path").and_then(|p| p.as_str())).filter(|p| !p.is_empty() && !p.starts_with("[METADATA]")).map(PathBuf::from).collect())
                .unwrap_or_default(),
            followed_by: v.get("followedBy").and_then(|f| f.get(0)).and_then(|g| g.as_str()).map(String::from),
            error: v.get("errorMessage").and_then(|x| x.as_str()).filter(|m| !m.is_empty()).map(String::from),
            name: v.get("bittorrent").and_then(|b| b.get("info")).and_then(|i| i.get("name")).and_then(|n| n.as_str()).map(String::from),
        })
    }

    pub async fn remove(&self, http: &reqwest::Client, s: &Settings, gid: &str) {
        let _ = self.call(http, s, "aria2.forceRemove", vec![json!(gid)]).await;
        let _ = self.call(http, s, "aria2.removeDownloadResult", vec![json!(gid)]).await;
    }

    /// Run a download to completion. For torrents, follows the magnet->metadata
    /// gid chain and stops once data is complete (seeding is left to the seed limits).
    pub async fn wait(
        &self,
        http: &reqwest::Client,
        s: &Settings,
        mut gid: String,
        cancel: &CancellationToken,
        mut on_progress: impl FnMut(&Aria2Status),
    ) -> Result<Aria2Status> {
        loop {
            if cancel.is_cancelled() {
                self.remove(http, s, &gid).await;
                bail!("cancelled");
            }
            let st = self.status(http, s, &gid).await?;
            on_progress(&st);
            if let Some(next) = &st.followed_by {
                if st.status == "complete" {
                    gid = next.clone();
                    continue;
                }
            }
            match st.status.as_str() {
                "complete" => return Ok(st),
                "error" => bail!("aria2: {}", st.error.clone().unwrap_or_else(|| "download failed".into())),
                "removed" => bail!("cancelled"),
                _ => {}
            }
            // Torrent finished downloading and is now seeding.
            if st.seeder && st.total > 0 && st.completed >= st.total {
                let seeding_wanted = s.bittorrent.seed_ratio.unwrap_or(0.0) > 0.0 || s.bittorrent.seed_time.unwrap_or(0) > 0;
                if !seeding_wanted {
                    self.remove(http, s, &gid).await;
                }
                return Ok(st);
            }
            tokio::time::sleep(Duration::from_millis(700)).await;
        }
    }
}

impl Drop for Aria2 {
    fn drop(&mut self) {
        self.shutdown();
    }
}
