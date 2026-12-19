//! Windows Defender folder exclusions (same option Fit-Launcher offers). Real-time
//! scanning of freshly extracted game files can slow installs to a crawl.
//! Requires admin, so Windows shows one UAC prompt.

#![cfg(windows)]

use std::{os::windows::process::CommandExt, path::PathBuf, process::Command};

fn ps_list(paths: &[PathBuf]) -> String {
    paths.iter().map(|p| format!("'{}'", p.display().to_string().replace('\'', "''"))).collect::<Vec<_>>().join(",")
}

fn elevated(script: &str) {
    let inner = script.replace('"', "\\\"");
    let command = format!("Start-Process powershell -Verb RunAs -WindowStyle Hidden -ArgumentList '-NoProfile','-Command',\"{inner}\"");
    let mut cmd = Command::new("powershell");
    cmd.arg("-NoProfile").arg("-WindowStyle").arg("Hidden").arg("-Command").arg(command);
    cmd.creation_flags(0x08000000);
    let _ = cmd.spawn();
}

pub fn add(paths: &[PathBuf]) {
    for p in paths {
        let _ = std::fs::create_dir_all(p);
    }
    elevated(&format!("Add-MpPreference -ExclusionPath {}", ps_list(paths)));
}

pub fn remove(paths: &[PathBuf]) {
    elevated(&format!("Remove-MpPreference -ExclusionPath {}", ps_list(paths)));
}
