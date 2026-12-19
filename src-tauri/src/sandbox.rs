//! Flatpak support. Inside the sandbox, Loadout can't see host processes or run
//! host programs (Steam, wine/Proton, emulators, 7-Zip/UnRAR) directly, so those
//! go through `flatpak-spawn --host` (needs `--talk-name=org.freedesktop.Flatpak`).
//! Outside a Flatpak everything runs normally.

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Command,
};

pub fn in_flatpak() -> bool {
    std::env::var_os("FLATPAK_ID").is_some() || Path::new("/.flatpak-info").exists()
}

/// A command that runs `prog` on the host system.
pub fn host(prog: impl AsRef<OsStr>) -> Command {
    if in_flatpak() {
        let mut c = Command::new("flatpak-spawn");
        c.arg("--host").arg("--watch-bus").arg(prog);
        c
    } else {
        Command::new(prog)
    }
}

/// Like `host`, with a working directory (flatpak-spawn needs it passed as a flag).
pub fn host_in(prog: impl AsRef<OsStr>, dir: &Path) -> Command {
    if in_flatpak() {
        let mut c = Command::new("flatpak-spawn");
        c.arg("--host").arg(format!("--directory={}", dir.display())).arg(prog);
        c
    } else {
        let mut c = Command::new(prog);
        c.current_dir(dir);
        c
    }
}

/// Find a program on the host's PATH (inside a Flatpak, asks the host).
pub fn host_which(name: &str) -> Option<PathBuf> {
    if in_flatpak() {
        let out = Command::new("flatpak-spawn").args(["--host", "sh", "-c", &format!("command -v {name}")]).output().ok()?;
        let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return (out.status.success() && !p.is_empty()).then(|| PathBuf::from(p));
    }
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths).map(|p| p.join(name)).find(|p| p.exists())
}

/// Is a process with exactly this name running on the host?
pub fn host_process_running(names: &[&str]) -> Option<bool> {
    if !in_flatpak() {
        return None; // caller uses sysinfo
    }
    let pattern = names.join("|");
    let out = Command::new("flatpak-spawn").args(["--host", "pgrep", "-x", &format!("({pattern})")]).output().ok()?;
    Some(out.status.success())
}
