//! API keys and passwords live in the OS keyring (Windows Credential Manager,
//! Secret Service on Linux, Keychain on macOS), never in settings.json.
//! If no keyring service is available (e.g. Steam Deck Gaming Mode, minimal
//! Linux sessions) they fall back to `secrets.json` in the app data folder,
//! readable only by the current user.

use std::{collections::BTreeMap, path::PathBuf, sync::OnceLock};

use keyring::Entry;
use parking_lot::Mutex;

const SERVICE: &str = "loadout";

static FALLBACK_PATH: OnceLock<PathBuf> = OnceLock::new();
static LOCK: Mutex<()> = Mutex::new(());

pub fn init(data_dir: &std::path::Path) {
    let _ = FALLBACK_PATH.set(data_dir.join("secrets.json"));
}

fn fallback_read() -> BTreeMap<String, String> {
    FALLBACK_PATH
        .get()
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn fallback_write(map: &BTreeMap<String, String>) -> anyhow::Result<()> {
    let p = FALLBACK_PATH.get().ok_or_else(|| anyhow::anyhow!("no keyring available and secrets file not initialised"))?;
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(p, serde_json::to_vec_pretty(map)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn entry(key: &str) -> Option<Entry> {
    Entry::new(SERVICE, key).ok()
}

pub fn set(key: &str, value: &str) -> anyhow::Result<()> {
    if value.is_empty() {
        return remove(key);
    }
    let _g = LOCK.lock();
    if let Some(e) = entry(key) {
        if e.set_password(value).is_ok() && e.get_password().ok().as_deref() == Some(value) {
            // keep the fallback file free of this key
            let mut m = fallback_read();
            if m.remove(key).is_some() {
                let _ = fallback_write(&m);
            }
            return Ok(());
        }
    }
    tracing::warn!("OS keyring unavailable; storing {key} in the app's private secrets file");
    let mut m = fallback_read();
    m.insert(key.to_string(), value.to_string());
    fallback_write(&m)
}

pub fn get(key: &str) -> Option<String> {
    if let Some(v) = entry(key).and_then(|e| e.get_password().ok()).filter(|s| !s.is_empty()) {
        return Some(v);
    }
    fallback_read().get(key).cloned().filter(|s| !s.is_empty())
}

pub fn has(key: &str) -> bool {
    get(key).is_some()
}

pub fn remove(key: &str) -> anyhow::Result<()> {
    let _g = LOCK.lock();
    if let Some(e) = entry(key) {
        let _ = e.delete_credential();
    }
    let mut m = fallback_read();
    if m.remove(key).is_some() {
        fallback_write(&m)?;
    }
    Ok(())
}

/// Well-known secret slots.
pub mod keys {
    pub fn debrid(p: crate::debrid::Provider) -> String {
        format!("debrid-{}", p.slug())
    }
    pub fn source(id: &str) -> String {
        format!("source-{id}")
    }
    pub const STEAMGRIDDB: &str = "steamgriddb";
    pub const QBITTORRENT: &str = "qbittorrent";
    pub const TRANSMISSION: &str = "transmission";
}
