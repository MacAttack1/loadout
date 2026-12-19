//! Debrid providers behind one interface: TorBox, Real-Debrid, AllDebrid,
//! Premiumize, Debrid-Link and Deepbrid.

mod alldebrid;
mod debridlink;
mod deepbrid;
mod premiumize;
mod realdebrid;
mod torbox;

use std::time::Duration;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

use crate::secrets;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    TorBox,
    RealDebrid,
    AllDebrid,
    Premiumize,
    DebridLink,
    Deepbrid,
}

#[derive(Clone, Serialize, Debug)]
pub struct ProviderInfo {
    pub id: Provider,
    pub name: &'static str,
    pub description: &'static str,
    pub website: &'static str,
    pub key_url: &'static str,
    pub supports_torrents: bool,
    pub supports_hosters: bool,
    pub supports_cache_check: bool,
    pub has_key: bool,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct DirectLink {
    pub url: String,
    pub filename: String,
    pub size: Option<u64>,
}

#[derive(Clone, Serialize, Debug, Default)]
pub struct RemoteStatus {
    pub status: String,
    pub ready: bool,
    pub failed: bool,
    pub progress: f64,
    pub speed: Option<u64>,
    pub seeders: Option<u32>,
    pub name: Option<String>,
}

#[derive(Clone, Serialize, Debug, Default)]
pub struct Account {
    pub username: String,
    pub premium: bool,
    pub expires: Option<String>,
    pub detail: Option<String>,
}

impl Provider {
    pub fn all() -> Vec<Provider> {
        use Provider::*;
        vec![TorBox, RealDebrid, AllDebrid, Premiumize, DebridLink, Deepbrid]
    }

    pub fn slug(&self) -> &'static str {
        match self {
            Provider::TorBox => "torbox",
            Provider::RealDebrid => "realdebrid",
            Provider::AllDebrid => "alldebrid",
            Provider::Premiumize => "premiumize",
            Provider::DebridLink => "debridlink",
            Provider::Deepbrid => "deepbrid",
        }
    }

    pub fn info(&self) -> ProviderInfo {
        let (name, description, website, key_url, cache) = match self {
            Provider::TorBox => ("TorBox", "Premium debrid service with instant cached downloads", "https://torbox.app", "https://torbox.app/settings", true),
            Provider::RealDebrid => ("Real-Debrid", "Popular unrestricted downloader service", "https://real-debrid.com", "https://real-debrid.com/apitoken", false),
            Provider::AllDebrid => ("AllDebrid", "Multi-hoster and torrent caching service", "https://alldebrid.com", "https://alldebrid.com/apikeys/", false),
            Provider::Premiumize => ("Premiumize", "Cloud downloader with a large torrent cache", "https://www.premiumize.me", "https://www.premiumize.me/account", true),
            Provider::DebridLink => ("Debrid-Link", "European multi-hoster and seedbox", "https://debrid-link.com", "https://debrid-link.com/webapp/apikey", false),
            Provider::Deepbrid => ("Deepbrid", "Multi-hoster premium links and torrent downloads", "https://www.deepbrid.com", "https://www.deepbrid.com/apikey", false),
        };
        ProviderInfo {
            id: *self,
            name,
            description,
            website,
            key_url,
            supports_torrents: true,
            supports_hosters: true,
            supports_cache_check: cache,
            has_key: secrets::has(&secrets::keys::debrid(*self)),
        }
    }
}

/// A provider bound to an API key and HTTP client.
#[derive(Clone)]
pub struct Debrid {
    pub provider: Provider,
    key: String,
    http: reqwest::Client,
}

impl Debrid {
    pub fn new(provider: Provider, http: reqwest::Client) -> Option<Self> {
        let key = secrets::get(&secrets::keys::debrid(provider))?;
        Some(Self { provider, key, http })
    }

    pub fn with_key(provider: Provider, key: String, http: reqwest::Client) -> Self {
        Self { provider, key, http }
    }

    pub async fn account(&self) -> Result<Account> {
        match self.provider {
            Provider::TorBox => torbox::account(&self.http, &self.key).await,
            Provider::RealDebrid => realdebrid::account(&self.http, &self.key).await,
            Provider::AllDebrid => alldebrid::account(&self.http, &self.key).await,
            Provider::Premiumize => premiumize::account(&self.http, &self.key).await,
            Provider::DebridLink => debridlink::account(&self.http, &self.key).await,
            Provider::Deepbrid => deepbrid::account(&self.http, &self.key).await,
        }
    }

    /// Turn a hoster link into direct download link(s).
    pub async fn unlock(&self, link: &str) -> Result<Vec<DirectLink>> {
        match self.provider {
            Provider::TorBox => torbox::unlock(&self.http, &self.key, link).await,
            Provider::RealDebrid => realdebrid::unlock(&self.http, &self.key, link).await,
            Provider::AllDebrid => alldebrid::unlock(&self.http, &self.key, link).await,
            Provider::Premiumize => premiumize::unlock(&self.http, &self.key, link).await,
            Provider::DebridLink => debridlink::unlock(&self.http, &self.key, link).await,
            Provider::Deepbrid => deepbrid::unlock(&self.http, &self.key, link).await,
        }
    }

    /// `Some(true/false)` when the provider can tell; `None` if unsupported.
    pub async fn is_cached(&self, hash: &str) -> Option<bool> {
        match self.provider {
            Provider::TorBox => torbox::is_cached(&self.http, &self.key, hash).await.ok(),
            Provider::Premiumize => premiumize::is_cached(&self.http, &self.key, hash).await.ok(),
            _ => None,
        }
    }

    pub async fn add_magnet(&self, magnet: &str) -> Result<String> {
        match self.provider {
            Provider::TorBox => torbox::add_magnet(&self.http, &self.key, magnet).await,
            Provider::RealDebrid => realdebrid::add_magnet(&self.http, &self.key, magnet).await,
            Provider::AllDebrid => alldebrid::add_magnet(&self.http, &self.key, magnet).await,
            Provider::Premiumize => premiumize::add_magnet(&self.http, &self.key, magnet).await,
            Provider::DebridLink => debridlink::add_magnet(&self.http, &self.key, magnet).await,
            Provider::Deepbrid => deepbrid::add_magnet(&self.http, &self.key, magnet).await,
        }
    }

    pub async fn add_torrent_file(&self, bytes: Vec<u8>) -> Result<String> {
        match self.provider {
            Provider::TorBox => torbox::add_torrent_file(&self.http, &self.key, bytes).await,
            Provider::RealDebrid => realdebrid::add_torrent_file(&self.http, &self.key, bytes).await,
            Provider::AllDebrid => alldebrid::add_torrent_file(&self.http, &self.key, bytes).await,
            Provider::Premiumize => premiumize::add_torrent_file(&self.http, &self.key, bytes).await,
            Provider::DebridLink => debridlink::add_torrent_file(&self.http, &self.key, bytes).await,
            Provider::Deepbrid => deepbrid::add_torrent_file(&self.http, &self.key, bytes).await,
        }
    }

    pub async fn status(&self, id: &str) -> Result<RemoteStatus> {
        match self.provider {
            Provider::TorBox => torbox::status(&self.http, &self.key, id).await,
            Provider::RealDebrid => realdebrid::status(&self.http, &self.key, id).await,
            Provider::AllDebrid => alldebrid::status(&self.http, &self.key, id).await,
            Provider::Premiumize => premiumize::status(&self.http, &self.key, id).await,
            Provider::DebridLink => debridlink::status(&self.http, &self.key, id).await,
            Provider::Deepbrid => deepbrid::status(&self.http, &self.key, id).await,
        }
    }

    /// Direct links for a finished torrent.
    pub async fn links(&self, id: &str) -> Result<Vec<DirectLink>> {
        match self.provider {
            Provider::TorBox => torbox::links(&self.http, &self.key, id).await,
            Provider::RealDebrid => realdebrid::links(&self.http, &self.key, id).await,
            Provider::AllDebrid => alldebrid::links(&self.http, &self.key, id).await,
            Provider::Premiumize => premiumize::links(&self.http, &self.key, id).await,
            Provider::DebridLink => debridlink::links(&self.http, &self.key, id).await,
            Provider::Deepbrid => deepbrid::links(&self.http, &self.key, id).await,
        }
    }

    pub async fn delete(&self, id: &str) -> Result<()> {
        match self.provider {
            Provider::TorBox => torbox::delete(&self.http, &self.key, id).await,
            Provider::RealDebrid => realdebrid::delete(&self.http, &self.key, id).await,
            Provider::AllDebrid => alldebrid::delete(&self.http, &self.key, id).await,
            Provider::Premiumize => premiumize::delete(&self.http, &self.key, id).await,
            Provider::DebridLink => debridlink::delete(&self.http, &self.key, id).await,
            Provider::Deepbrid => deepbrid::delete(&self.http, &self.key, id).await,
        }
    }

    /// Add a torrent and wait until the provider has it, reporting progress.
    pub async fn resolve_torrent(
        &self,
        magnet: Option<&str>,
        torrent: Option<Vec<u8>>,
        cancel: &tokio_util::sync::CancellationToken,
        mut on_progress: impl FnMut(&RemoteStatus),
    ) -> Result<(String, Vec<DirectLink>)> {
        let id = match (magnet, torrent) {
            (_, Some(bytes)) => self.add_torrent_file(bytes).await?,
            (Some(m), None) => self.add_magnet(m).await?,
            _ => bail!("No magnet or torrent to send to {}", self.provider.info().name),
        };
        let mut delay = Duration::from_secs(2);
        loop {
            if cancel.is_cancelled() {
                bail!("cancelled");
            }
            let st = self.status(&id).await?;
            on_progress(&st);
            if st.failed {
                bail!("{} reported the torrent as {}", self.provider.info().name, st.status);
            }
            if st.ready {
                let links = self.links(&id).await?;
                if links.is_empty() {
                    bail!("{} finished the torrent but returned no links", self.provider.info().name);
                }
                return Ok((id, links));
            }
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = cancel.cancelled() => bail!("cancelled"),
            }
            delay = (delay * 3 / 2).min(Duration::from_secs(15));
        }
    }
}

// ---- small helpers shared by providers

pub(crate) fn jstr(v: &serde_json::Value, k: &str) -> Option<String> {
    match v.get(k)? {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

pub(crate) fn ju64(v: &serde_json::Value, k: &str) -> Option<u64> {
    match v.get(k)? {
        serde_json::Value::Number(n) => n.as_u64().or_else(|| n.as_f64().map(|f| f as u64)),
        serde_json::Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

pub(crate) fn jf64(v: &serde_json::Value, k: &str) -> Option<f64> {
    match v.get(k)? {
        serde_json::Value::Number(n) => n.as_f64(),
        serde_json::Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

pub(crate) async fn json(resp: reqwest::Response, who: &str) -> Result<serde_json::Value> {
    let status = resp.status();
    let text = resp.text().await?;
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        bail!("{who}: API key rejected ({status})");
    }
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        bail!("{who}: rate limited, try again shortly");
    }
    let v: serde_json::Value = serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text.clone()));
    if !status.is_success() {
        let msg = jstr(&v, "error").or_else(|| jstr(&v, "message")).or_else(|| jstr(&v, "detail")).unwrap_or(text);
        bail!("{who}: {status} {msg}");
    }
    Ok(v)
}

pub(crate) fn file_name_from_url(url: &str) -> String {
    let p = url.split(['?', '#']).next().unwrap_or(url);
    let last = p.rsplit('/').next().unwrap_or("download");
    percent_encoding::percent_decode_str(last).decode_utf8_lossy().to_string()
}
