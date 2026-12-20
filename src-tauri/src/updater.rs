//! Self-updater. Finds the newest GitHub release, picks the asset that matches
//! how Loadout was installed, downloads it, checks it against the SHA-256 that
//! GitHub publishes for every release asset, installs it, and restarts.
//!
//! | installed as          | update with                     | needs                         |
//! |-----------------------|---------------------------------|-------------------------------|
//! | Windows setup (.exe)  | `*-setup.exe /S`                | nothing (per-user install)    |
//! | Windows .msi          | `msiexec /i … /passive`         | UAC prompt                    |
//! | AppImage              | replace the .AppImage in place  | write access to its folder    |
//! | Flatpak               | `flatpak install --user` bundle | nothing                       |
//! | .deb / .rpm           | `pkexec dpkg -i` / `rpm -U`     | password prompt (polkit)      |

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum InstallKind {
    Nsis,
    Msi,
    AppImage,
    Flatpak,
    Deb,
    Rpm,
    /// Dev build or unknown layout: open the release page instead.
    Manual,
}

impl InstallKind {
    pub fn label(self) -> &'static str {
        match self {
            InstallKind::Nsis => "Windows installer",
            InstallKind::Msi => "Windows MSI",
            InstallKind::AppImage => "AppImage",
            InstallKind::Flatpak => "Flatpak",
            InstallKind::Deb => ".deb package",
            InstallKind::Rpm => ".rpm package",
            InstallKind::Manual => "manual",
        }
    }

    fn matches(self, name: &str) -> bool {
        let n = name.to_lowercase();
        match self {
            InstallKind::Nsis => n.ends_with("-setup.exe"),
            InstallKind::Msi => n.ends_with(".msi"),
            InstallKind::AppImage => n.ends_with(".appimage"),
            InstallKind::Flatpak => n.ends_with(".flatpak"),
            InstallKind::Deb => n.ends_with(".deb"),
            InstallKind::Rpm => n.ends_with(".rpm"),
            InstallKind::Manual => false,
        }
    }
}

fn command_ok(prog: &str, args: &[&str]) -> bool {
    std::process::Command::new(prog).args(args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().map(|s| s.success()).unwrap_or(false)
}

/// Windows paths compared case-insensitively, without the `\\?\` prefix canonicalize() adds.
fn win_norm(p: &Path) -> String {
    let s = p.to_string_lossy().replace('/', "\\").to_lowercase();
    s.strip_prefix(r"\\?\").map(String::from).unwrap_or(s)
}

fn windows_kind(exe: &Path) -> InstallKind {
    let e = win_norm(exe);
    let under = |var: &str| std::env::var(var).ok().map(|v| win_norm(Path::new(&v))).filter(|v| !v.is_empty()).map(|v| e.starts_with(&format!("{}\\", v.trim_end_matches('\\')))).unwrap_or(false);
    if under("ProgramFiles") || under("ProgramFiles(x86)") || under("ProgramW6432") {
        return InstallKind::Msi;
    }
    // The setup .exe installs per-user (normally %LOCALAPPDATA%\Loadout) next to uninstall.exe.
    // Anything else (custom folder, portable copy) also updates through the setup, which keeps its folder.
    InstallKind::Nsis
}

pub fn install_kind() -> InstallKind {
    if cfg!(debug_assertions) {
        return InstallKind::Manual;
    }
    if crate::sandbox::in_flatpak() {
        return InstallKind::Flatpak;
    }
    if std::env::var_os("APPIMAGE").is_some() {
        return InstallKind::AppImage;
    }
    let exe = std::env::current_exe().unwrap_or_default();
    if cfg!(windows) {
        return windows_kind(&exe);
    }
    let exe = exe.canonicalize().unwrap_or(exe);
    if exe.starts_with("/usr") {
        let e = exe.to_string_lossy().to_string();
        if command_ok("dpkg", &["-S", &e]) {
            return InstallKind::Deb;
        }
        if command_ok("rpm", &["-qf", &e]) {
            return InstallKind::Rpm;
        }
    }
    InstallKind::Manual
}

#[derive(Clone, Serialize, Debug)]
pub struct Release {
    pub version: String,
    pub url: String,
    pub notes: Option<String>,
    pub asset_name: Option<String>,
    pub asset_url: Option<String>,
    pub asset_size: Option<u64>,
    /// "sha256:…" as published by GitHub.
    pub digest: Option<String>,
}

pub async fn latest(http: &reqwest::Client, repo: &str, kind: InstallKind) -> Result<Release> {
    let v: serde_json::Value = http
        .get(format!("https://api.github.com/repos/{}/releases/latest", repo.trim()))
        .header("Accept", "application/vnd.github+json")
        .send()
        .await?
        .error_for_status()
        .context("could not read the latest release")?
        .json()
        .await?;
    let version = v.get("tag_name").and_then(|t| t.as_str()).unwrap_or("").trim_start_matches('v').to_string();
    let asset = v
        .get("assets")
        .and_then(|a| a.as_array())
        .and_then(|a| a.iter().find(|x| x.get("name").and_then(|n| n.as_str()).map(|n| kind.matches(n)).unwrap_or(false)))
        .cloned();
    let s = |o: &Option<serde_json::Value>, k: &str| o.as_ref().and_then(|x| x.get(k)).and_then(|x| x.as_str()).map(String::from);
    Ok(Release {
        version,
        url: v.get("html_url").and_then(|u| u.as_str()).unwrap_or("").to_string(),
        notes: v.get("body").and_then(|b| b.as_str()).map(String::from),
        asset_name: s(&asset, "name"),
        asset_url: s(&asset, "browser_download_url"),
        asset_size: asset.as_ref().and_then(|a| a.get("size")).and_then(|x| x.as_u64()),
        digest: s(&asset, "digest"),
    })
}

pub fn version_gt(a: &str, b: &str) -> bool {
    let p = |v: &str| v.split(['.', '-']).map(|x| x.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    p(a) > p(b)
}

/// Where downloads go: visible to the host (Flatpak) and kept off the user's Downloads folder.
fn update_dir() -> PathBuf {
    let base = directories::BaseDirs::new().map(|b| b.cache_dir().to_path_buf()).unwrap_or_else(std::env::temp_dir);
    base.join("com.loadout.launcher").join("updates")
}

/// Download and verify the release asset. Reports (done, total) bytes.
pub async fn download(http: &reqwest::Client, rel: &Release, mut progress: impl FnMut(u64, u64)) -> Result<PathBuf> {
    let url = rel.asset_url.as_deref().context("this release has no file for this install type")?;
    let name = rel.asset_name.clone().unwrap_or_else(|| "loadout-update".into());
    let dir = update_dir();
    tokio::fs::create_dir_all(&dir).await?;
    let dest = dir.join(&name);
    let part = dir.join(format!("{name}.part"));
    let resp = http.get(url).send().await?.error_for_status()?;
    let total = resp.content_length().or(rel.asset_size).unwrap_or(0);
    let mut f = tokio::fs::File::create(&part).await?;
    let mut hasher = Sha256::new();
    let mut done = 0u64;
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        hasher.update(&chunk);
        f.write_all(&chunk).await?;
        done += chunk.len() as u64;
        progress(done, total);
    }
    f.flush().await?;
    drop(f);
    let got = hex::encode(hasher.finalize());
    if let Some(want) = rel.digest.as_deref().and_then(|d| d.strip_prefix("sha256:")) {
        if !want.eq_ignore_ascii_case(&got) {
            let _ = tokio::fs::remove_file(&part).await;
            bail!("The downloaded update doesn't match GitHub's checksum (expected {want}, got {got}). Nothing was installed.");
        }
    } else if let Some(size) = rel.asset_size {
        if size != done {
            let _ = tokio::fs::remove_file(&part).await;
            bail!("The downloaded update is incomplete ({done} of {size} bytes). Nothing was installed.");
        }
    }
    tokio::fs::rename(&part, &dest).await?;
    Ok(dest)
}

fn quote_ps(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Install the downloaded file and arrange for Loadout to start again.
/// Returns once the hand-off is set up; the caller must then exit the app.
pub fn install_and_restart(kind: InstallKind, file: &Path) -> Result<()> {
    let exe = std::env::current_exe().context("can't find Loadout's own executable")?;
    let pid = std::process::id();
    match kind {
        InstallKind::Nsis | InstallKind::Msi => {
            // A hidden PowerShell waits for Loadout to exit, installs, then starts it again.
            let install = if kind == InstallKind::Nsis {
                format!("Start-Process -Wait -FilePath {} -ArgumentList '/S'", quote_ps(&file.to_string_lossy()))
            } else {
                format!(
                    "Start-Process -Wait -Verb RunAs -FilePath msiexec -ArgumentList '/i',{},'/passive','/norestart'",
                    quote_ps(&format!("\"{}\"", file.display()))
                )
            };
            let script = format!(
                "try {{ Wait-Process -Id {pid} -Timeout 60 -ErrorAction SilentlyContinue }} catch {{}}; {install}; Start-Process -FilePath {}",
                quote_ps(&exe.to_string_lossy())
            );
            let mut cmd = std::process::Command::new("powershell");
            cmd.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-WindowStyle", "Hidden", "-Command", &script]);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x08000000 | 0x00000008); // CREATE_NO_WINDOW | DETACHED_PROCESS
            }
            cmd.spawn().context("starting the Windows installer")?;
        }
        InstallKind::AppImage => {
            let target = PathBuf::from(std::env::var_os("APPIMAGE").context("APPIMAGE is not set")?);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o755))?;
            }
            // Same folder first so the swap is an atomic rename; the running copy stays mounted until exit.
            let staged = target.with_extension("AppImage.new");
            std::fs::copy(file, &staged).with_context(|| format!("can't write next to {} (is the folder read-only?)", target.display()))?;
            std::fs::rename(&staged, &target)?;
            let _ = std::fs::remove_file(file);
            spawn_after_exit(pid, &format!("{}", sh_quote(&target.to_string_lossy())))?;
        }
        InstallKind::Flatpak => {
            let status = crate::sandbox::host("flatpak")
                .args(["install", "--user", "--noninteractive", "-y", "--reinstall", "--bundle"])
                .arg(file)
                .status()
                .context("running flatpak install on the host")?;
            if !status.success() {
                bail!("flatpak install failed ({status})");
            }
            // The host relaunches the app once this instance is gone.
            crate::sandbox::host("sh")
                .args(["-c", &format!("while kill -0 {pid} 2>/dev/null; do sleep 0.3; done; sleep 1; flatpak run com.loadout.launcher >/dev/null 2>&1 &")])
                .spawn()?;
        }
        InstallKind::Deb | InstallKind::Rpm => {
            let (tool, args): (&str, Vec<&str>) = if kind == InstallKind::Deb { ("dpkg", vec!["-i"]) } else { ("rpm", vec!["-U", "--replacepkgs"]) };
            let status = std::process::Command::new("pkexec")
                .arg(tool)
                .args(&args)
                .arg(file)
                .status()
                .context("pkexec is needed to install system packages")?;
            if !status.success() {
                bail!("The package install was cancelled or failed ({status}).");
            }
            spawn_after_exit(pid, &sh_quote(&exe.to_string_lossy()))?;
        }
        InstallKind::Manual => bail!("This copy of Loadout can't update itself; download the new version from the release page."),
    }
    Ok(())
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Start `cmd` (a shell word) once process `pid` has exited.
fn spawn_after_exit(pid: u32, cmd: &str) -> Result<()> {
    std::process::Command::new("sh")
        .args(["-c", &format!("while kill -0 {pid} 2>/dev/null; do sleep 0.3; done; sleep 0.5; nohup {cmd} >/dev/null 2>&1 &")])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("scheduling the restart")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_assets_and_versions() {
        assert!(InstallKind::Nsis.matches("Loadout_0.4.1_x64-setup.exe"));
        assert!(!InstallKind::Nsis.matches("Loadout_0.4.1_x64_en-US.msi"));
        assert!(InstallKind::Msi.matches("Loadout_0.4.1_x64_en-US.msi"));
        assert!(InstallKind::AppImage.matches("Loadout_0.4.1_amd64.AppImage"));
        assert!(InstallKind::Flatpak.matches("Loadout.flatpak"));
        assert!(InstallKind::Deb.matches("Loadout_0.4.1_amd64.deb"));
        assert!(InstallKind::Rpm.matches("Loadout-0.4.1-1.x86_64.rpm"));
        assert!(version_gt("0.4.10", "0.4.9"));
        assert!(version_gt("0.5.0", "0.4.1"));
        assert!(!version_gt("0.4.1", "0.4.1"));
        // canonicalize() on Windows adds \\?\ ; detection must not care about it or about case
        assert_eq!(win_norm(Path::new(r"\\?\C:\Users\Colby\AppData\Local\Loadout\loadout.exe")), r"c:\users\colby\appdata\local\loadout\loadout.exe");
    }
}

#[cfg(test)]
mod net_tests {
    /// LOADOUT_NET_TEST=1: the client must trust the system's certificate store (corporate/AV proxies).
    #[tokio::test]
    async fn reaches_github_with_system_roots() {
        if std::env::var("LOADOUT_NET_TEST").is_err() {
            return;
        }
        let http = crate::net::build_client(&crate::config::Settings::default()).unwrap();
        let rel = super::latest(&http, "MacAttack1/loadout", super::InstallKind::AppImage).await.unwrap();
        eprintln!("latest v{} asset={:?} digest={:?}", rel.version, rel.asset_name, rel.digest);
        assert!(rel.digest.unwrap().starts_with("sha256:"));
    }
}
