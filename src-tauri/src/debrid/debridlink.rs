use anyhow::{anyhow, bail, Result};
use reqwest::multipart::{Form, Part};
use serde_json::Value;

use super::*;

const BASE: &str = "https://debrid-link.com/api/v2";
const WHO: &str = "Debrid-Link";

fn value(v: Value) -> Result<Value> {
    if v.get("success").and_then(|s| s.as_bool()) == Some(false) {
        bail!("{WHO}: {}", jstr(&v, "error").unwrap_or_else(|| "request failed".into()));
    }
    Ok(v.get("value").cloned().unwrap_or(Value::Null))
}

pub async fn account(h: &reqwest::Client, k: &str) -> Result<Account> {
    let v = value(json(h.get(format!("{BASE}/account/infos")).bearer_auth(k).send().await?, WHO).await?)?;
    let left = ju64(&v, "premiumLeft").unwrap_or(0);
    Ok(Account {
        username: jstr(&v, "pseudo").unwrap_or_default(),
        premium: left > 0,
        expires: Some(chrono::Utc::now() + chrono::Duration::seconds(left as i64)).filter(|_| left > 0).map(|d| d.to_rfc3339()),
        detail: None,
    })
}

pub async fn unlock(h: &reqwest::Client, k: &str, link: &str) -> Result<Vec<DirectLink>> {
    let v = value(json(h.post(format!("{BASE}/downloader/add")).bearer_auth(k).json(&serde_json::json!({"url": link})).send().await?, WHO).await?)?;
    let items: Vec<Value> = if v.is_array() { v.as_array().cloned().unwrap_or_default() } else { vec![v] };
    let out: Vec<DirectLink> = items
        .iter()
        .filter_map(|i| {
            let url = jstr(i, "downloadUrl")?;
            Some(DirectLink { filename: jstr(i, "name").unwrap_or_else(|| file_name_from_url(&url)), size: ju64(i, "size"), url })
        })
        .collect();
    if out.is_empty() {
        bail!("{WHO}: no link returned");
    }
    Ok(out)
}

pub async fn add_magnet(h: &reqwest::Client, k: &str, magnet: &str) -> Result<String> {
    let v = value(json(h.post(format!("{BASE}/seedbox/add")).bearer_auth(k).json(&serde_json::json!({"url": magnet, "async": true})).send().await?, WHO).await?)?;
    jstr(&v, "id").ok_or_else(|| anyhow!("{WHO}: no torrent id"))
}

pub async fn add_torrent_file(h: &reqwest::Client, k: &str, bytes: Vec<u8>) -> Result<String> {
    let form = Form::new().part("file", Part::bytes(bytes).file_name("file.torrent")).text("async", "true");
    let v = value(json(h.post(format!("{BASE}/seedbox/add")).bearer_auth(k).multipart(form).send().await?, WHO).await?)?;
    jstr(&v, "id").ok_or_else(|| anyhow!("{WHO}: no torrent id"))
}

async fn info(h: &reqwest::Client, k: &str, id: &str) -> Result<Value> {
    let v = value(json(h.get(format!("{BASE}/seedbox/list?ids={id}")).bearer_auth(k).send().await?, WHO).await?)?;
    v.get(0).cloned().ok_or_else(|| anyhow!("{WHO}: torrent {id} not found"))
}

pub async fn status(h: &reqwest::Client, k: &str, id: &str) -> Result<RemoteStatus> {
    let t = info(h, k, id).await?;
    let pct = jf64(&t, "downloadPercent").unwrap_or(0.0);
    let code = ju64(&t, "status").unwrap_or(0);
    Ok(RemoteStatus {
        status: format!("status {code}"),
        ready: pct >= 100.0,
        failed: t.get("errorId").and_then(|e| e.as_u64()).map(|e| e > 0).unwrap_or(false),
        progress: pct,
        speed: ju64(&t, "downloadSpeed"),
        seeders: ju64(&t, "peersConnected").map(|p| p as u32),
        name: jstr(&t, "name"),
    })
}

pub async fn links(h: &reqwest::Client, k: &str, id: &str) -> Result<Vec<DirectLink>> {
    let t = info(h, k, id).await?;
    Ok(t.get("files")
        .and_then(|f| f.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|f| {
                    let url = jstr(f, "downloadUrl")?;
                    Some(DirectLink { filename: jstr(f, "name").unwrap_or_else(|| file_name_from_url(&url)), size: ju64(f, "size"), url })
                })
                .collect()
        })
        .unwrap_or_default())
}

pub async fn delete(h: &reqwest::Client, k: &str, id: &str) -> Result<()> {
    h.delete(format!("{BASE}/seedbox/{id}/remove")).bearer_auth(k).send().await?;
    Ok(())
}
