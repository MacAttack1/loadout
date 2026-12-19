use anyhow::{anyhow, Result};
use serde_json::Value;

use super::*;

const BASE: &str = "https://api.real-debrid.com/rest/1.0";
const WHO: &str = "Real-Debrid";

pub async fn account(h: &reqwest::Client, k: &str) -> Result<Account> {
    let v = json(h.get(format!("{BASE}/user")).bearer_auth(k).send().await?, WHO).await?;
    Ok(Account {
        username: jstr(&v, "username").unwrap_or_default(),
        premium: jstr(&v, "type").as_deref() == Some("premium"),
        expires: jstr(&v, "expiration"),
        detail: jstr(&v, "points").map(|p| format!("{p} fidelity points")),
    })
}

pub async fn unlock(h: &reqwest::Client, k: &str, link: &str) -> Result<Vec<DirectLink>> {
    let v = json(h.post(format!("{BASE}/unrestrict/link")).bearer_auth(k).form(&[("link", link)]).send().await?, WHO).await?;
    let url = jstr(&v, "download").ok_or_else(|| anyhow!("{WHO}: no download link"))?;
    Ok(vec![DirectLink { filename: jstr(&v, "filename").unwrap_or_else(|| file_name_from_url(&url)), size: ju64(&v, "filesize"), url }])
}

pub async fn add_magnet(h: &reqwest::Client, k: &str, magnet: &str) -> Result<String> {
    let v = json(h.post(format!("{BASE}/torrents/addMagnet")).bearer_auth(k).form(&[("magnet", magnet)]).send().await?, WHO).await?;
    let id = jstr(&v, "id").ok_or_else(|| anyhow!("{WHO}: no torrent id"))?;
    select_all(h, k, &id).await;
    Ok(id)
}

pub async fn add_torrent_file(h: &reqwest::Client, k: &str, bytes: Vec<u8>) -> Result<String> {
    let v = json(h.put(format!("{BASE}/torrents/addTorrent")).bearer_auth(k).body(bytes).send().await?, WHO).await?;
    let id = jstr(&v, "id").ok_or_else(|| anyhow!("{WHO}: no torrent id"))?;
    select_all(h, k, &id).await;
    Ok(id)
}

async fn select_all(h: &reqwest::Client, k: &str, id: &str) {
    // RD needs a moment after adding before file selection is accepted.
    for _ in 0..10 {
        if let Ok(r) = h.post(format!("{BASE}/torrents/selectFiles/{id}")).bearer_auth(k).form(&[("files", "all")]).send().await {
            if r.status().is_success() {
                return;
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
}

async fn info(h: &reqwest::Client, k: &str, id: &str) -> Result<Value> {
    json(h.get(format!("{BASE}/torrents/info/{id}")).bearer_auth(k).send().await?, WHO).await
}

pub async fn status(h: &reqwest::Client, k: &str, id: &str) -> Result<RemoteStatus> {
    let v = info(h, k, id).await?;
    let st = jstr(&v, "status").unwrap_or_default();
    if st == "waiting_files_selection" {
        select_all(h, k, id).await;
    }
    Ok(RemoteStatus {
        ready: st == "downloaded",
        failed: matches!(st.as_str(), "magnet_error" | "error" | "virus" | "dead"),
        progress: jf64(&v, "progress").unwrap_or(0.0),
        speed: ju64(&v, "speed"),
        seeders: ju64(&v, "seeders").map(|s| s as u32),
        name: jstr(&v, "filename"),
        status: st,
    })
}

pub async fn links(h: &reqwest::Client, k: &str, id: &str) -> Result<Vec<DirectLink>> {
    let v = info(h, k, id).await?;
    let mut out = vec![];
    for l in v.get("links").and_then(|l| l.as_array()).cloned().unwrap_or_default() {
        if let Some(l) = l.as_str() {
            out.extend(unlock(h, k, l).await?);
        }
    }
    Ok(out)
}

pub async fn delete(h: &reqwest::Client, k: &str, id: &str) -> Result<()> {
    h.delete(format!("{BASE}/torrents/delete/{id}")).bearer_auth(k).send().await?;
    Ok(())
}
