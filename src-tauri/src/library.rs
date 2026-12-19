//! Installed games/ROMs, launching and uninstalling.

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{bail, Context, Result};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

use crate::config::Settings;
use crate::install::split_args;

#[derive(Clone, Serialize, Deserialize, Debug, Default)]
#[serde(default)]
pub struct LibraryItem {
    pub id: String,
    pub source_id: String,
    pub title: String,
    pub platform: String,
    pub version: Option<String>,
    pub cover: Option<String>,
    pub install_dir: PathBuf,
    pub target: Option<PathBuf>,
    pub args: Option<String>,
    pub is_rom: bool,
    pub installed_at: String,
    pub steam_app_id: Option<u32>,
    pub last_played: Option<String>,
}

pub struct Library {
    path: PathBuf,
    items: RwLock<Vec<LibraryItem>>,
}

impl Library {
    pub fn load(dir: &Path) -> Self {
        let path = dir.join("library.json");
        let items = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        Self { path, items: RwLock::new(items) }
    }

    fn save(&self) {
        let tmp = self.path.with_extension("json.tmp");
        if std::fs::write(&tmp, serde_json::to_vec_pretty(&*self.items.read()).unwrap_or_default()).is_ok() {
            let _ = std::fs::rename(tmp, &self.path);
        }
    }

    pub fn all(&self) -> Vec<LibraryItem> {
        self.items.read().clone()
    }

    pub fn get(&self, id: &str) -> Option<LibraryItem> {
        self.items.read().iter().find(|i| i.id == id).cloned()
    }

    pub fn upsert(&self, item: LibraryItem) {
        {
            let mut items = self.items.write();
            items.retain(|i| i.id != item.id);
            items.push(item);
            items.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));
        }
        self.save();
    }

    pub fn update(&self, id: &str, f: impl FnOnce(&mut LibraryItem)) {
        if let Some(i) = self.items.write().iter_mut().find(|i| i.id == id) {
            f(i);
        }
        self.save();
    }

    pub fn remove(&self, id: &str) -> Option<LibraryItem> {
        let removed = {
            let mut items = self.items.write();
            let pos = items.iter().position(|i| i.id == id)?;
            Some(items.remove(pos))
        };
        self.save();
        removed
    }
}

/// The command used to start a game: (program, args, working dir).
pub fn launch_command(item: &LibraryItem, s: &Settings) -> Result<(PathBuf, Vec<String>, PathBuf)> {
    let target = item.target.clone().context("No executable is set for this game. Pick one with \"Set executable\".")?;
    if item.is_rom {
        let emu = s
            .emulators
            .iter()
            .find(|e| e.platform.eq_ignore_ascii_case(&item.platform))
            .with_context(|| format!("No emulator is configured for \"{}\". Add one in Settings > Emulators.", item.platform))?;
        let rom = target.to_string_lossy().to_string();
        let args = split_args(&emu.args.replace("{rom}", &format!("\"{rom}\"")))
            .into_iter()
            .map(|a| expand_home(&a))
            .collect();
        let exe = PathBuf::from(expand_home(&emu.exe));
        let wd = exe.parent().map(|p| p.to_path_buf()).filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| item.install_dir.clone());
        return Ok((exe, args, wd));
    }
    let args = item.args.as_deref().map(split_args).unwrap_or_default();
    let wd = target.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| item.install_dir.clone());
    let is_win_exe = target.extension().map(|e| e.eq_ignore_ascii_case("exe")).unwrap_or(false);
    if !cfg!(windows) && is_win_exe {
        let runner = split_args(&s.install.windows_runner);
        let (bin, rest) = runner.split_first().context("Set a Windows runner (wine/Proton) in Settings > Install")?;
        let mut a: Vec<String> = rest.to_vec();
        a.push(target.to_string_lossy().to_string());
        a.extend(args);
        return Ok((PathBuf::from(bin), a, wd));
    }
    Ok((target, args, wd))
}

fn expand_home(s: &str) -> String {
    if let Some(rest) = s.strip_prefix("~/") {
        if let Some(b) = directories::BaseDirs::new() {
            return b.home_dir().join(rest).to_string_lossy().to_string();
        }
    }
    s.to_string()
}

pub fn launch(item: &LibraryItem, s: &Settings) -> Result<()> {
    let (prog, args, wd) = launch_command(item, s)?;
    // Inside a Flatpak, host programs (/usr/bin/retroarch, wine, ...) aren't visible to the sandbox, so skip the check.
    if !crate::sandbox::in_flatpak() && !prog.exists() && prog.components().count() > 1 {
        bail!("{} does not exist", prog.display());
    }
    let mut cmd = if cfg!(windows) {
        let mut c = Command::new(&prog);
        c.current_dir(&wd);
        c
    } else {
        crate::sandbox::host_in(&prog, &wd)
    };
    cmd.args(&args).spawn().with_context(|| format!("starting {}", prog.display()))?;
    Ok(())
}
