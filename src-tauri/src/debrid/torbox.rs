use anyhow::{bail, Result};
use reqwest::multipart::{Form, Part};
use serde_json::Value;

use super::*;

const BASE: &str = "https://api.torbox.app/v1/api";
const WHO: &str = "TorBox";

fn data(v: Value) -> Result<Value> {
    if v.get("success").and_then(|s| s.as_bool()) == Some(false) {
        bail!("{WHO}: {}", jstr(&v, "detail").unwrap_or_else(|| "request failed".into()));
    }
    Ok(v.get("data").cloned().unwrap_or(Value::Null))
}

pub async fn account(h: &reqwest::Client, k: &str) -> Result<Account> {
    let d = data(json(h.get(format!("{BASE}/user/me")).bearer_auth(k).send().await?, WHO).await?)?;
    let plan = ju64(&d, "plan").unwrap_or(0);
    Ok(Account {
        username: jstr(&d, "email").unwrap_or_default(),
        premium: plan > 0,
        expires: jstr(&d, "premium_expires_at"),
        detail: Some(format!("Plan {plan}")),
    })
}

pub async fn is_cached(h: &reqwest::Client, k: &str, hash: &str) -> Result<bool> {
    let d = data(json(h.get(format!("{BASE}/torrents/checkcached?hash={hash}&format=list")).bearer_auth(k).send().await?, WHO).await?)?;
    Ok(d.as_array().map(|a| !a.is_empty()).unwrap_or(false))
}

pub async fn add_magnet(h: &reqwest::Client, k: &str, magnet: &str) -> Result<String> {
    let form = Form::new().text("magnet", magnet.to_string()).text("seed", "3");
    let d = data(json(h.post(format!("{BASE}/torrents/createtorrent")).bearer_auth(k).multipart(form).send().await?, WHO).await?)?;
    jstr(&d, "torrent_id").ok_or_else(|| anyhow::anyhow!("{WHO}: no torrent id returned"))
}

pub async fn add_torrent_file(h: &reqwest::Client, k: &str, bytes: Vec<u8>) -> Result<String> {
    let form = Form::new().part("file", Part::bytes(bytes).file_name("file.torrent")).text("seed", "3");
    let d = data(json(h.post(format!("{BASE}/torrents/createtorrent")).bearer_auth(k).multipart(form).send().await?, WHO).await?)?;
    jstr(&d, "torrent_id").ok_or_else(|| anyhow::anyhow!("{WHO}: no torrent id returned"))
}

async fn info(h: &reqwest::Client, k: &str, id: &str) -> Result<Value> {
    data(json(h.get(format!("{BASE}/torrents/mylist?id={id}&bypass_cache=true")).bearer_auth(k).send().await?, WHO).await?)
}

pub async fn status(h: &reqwest::Client, k: &str, id: &str) -> Result<RemoteStatus> {
    let d = info(h, k, id).await?;
    let state = jstr(&d, "download_state").unwrap_or_default();
    let finished = d.get("download_finished").and_then(|v| v.as_bool()).unwrap_or(false)
        || d.get("download_present").and_then(|v| v.as_bool()).unwrap_or(false);
    Ok(RemoteStatus {
        failed: state.contains("error") || state.contains("failed") || state == "stalled (no seeds)",
        ready: finished,
        progress: jf64(&d, "progress").unwrap_or(0.0) * 100.0,
        speed: ju64(&d, "download_speed"),
        seeders: ju64(&d, "seeds").map(|s| s as u32),
        name: jstr(&d, "name"),
        status: state,
    })
}

pub async fn links(h: &reqwest::Client, k: &str, id: &str) -> Result<Vec<DirectLink>> {
    let d = info(h, k, id).await?;
    let mut out = vec![];
    for f in d.get("files").and_then(|f| f.as_array()).cloned().unwrap_or_default() {
        let fid = jstr(&f, "id").unwrap_or_default();
        let url = data(
            json(
                h.get(format!("{BASE}/torrents/requestdl?token={k}&torrent_id={id}&file_id={fid}&zip_link=false"))
                    .send()
                    .await?,
                WHO,
            )
            .await?,
        )?;
        if let Some(u) = url.as_str() {
            out.push(DirectLink {
                url: u.to_string(),
                filename: jstr(&f, "short_name").or_else(|| jstr(&f, "name")).unwrap_or_else(|| file_name_from_url(u)),
                size: ju64(&f, "size"),
            });
        }
    }
    Ok(out)
}

pub async fn delete(h: &reqwest::Client, k: &str, id: &str) -> Result<()> {
    let body = serde_json::json!({"torrent_id": id.parse::<u64>().unwrap_or(0), "operation": "delete"});
    json(h.post(format!("{BASE}/torrents/controltorrent")).bearer_auth(k).json(&body).send().await?, WHO).await?;
    Ok(())
}

pub async fn unlock(h: &reqwest::Client, k: &str, link: &str) -> Result<Vec<DirectLink>> {
    let form = Form::new().text("link", link.to_string());
    let d = data(json(h.post(format!("{BASE}/webdl/createwebdownload")).bearer_auth(k).multipart(form).send().await?, WHO).await?)?;
    let id = jstr(&d, "webdownload_id").ok_or_else(|| anyhow::anyhow!("{WHO}: no web download id"))?;
    // Poll until TorBox has fetched the file.
    for _ in 0..120 {
        let info = data(json(h.get(format!("{BASE}/webdl/mylist?id={id}&bypass_cache=true")).bearer_auth(k).send().await?, WHO).await?)?;
        if info.get("download_finished").and_then(|v| v.as_bool()).unwrap_or(false) {
            let mut out = vec![];
            for f in info.get("files").and_then(|f| f.as_array()).cloned().unwrap_or_default() {
                let fid = jstr(&f, "id").unwrap_or_default();
                let u = data(json(h.get(format!("{BASE}/webdl/requestdl?token={k}&web_id={id}&file_id={fid}")).send().await?, WHO).await?)?;
                if let Some(u) = u.as_str() {
                    out.push(DirectLink { url: u.into(), filename: jstr(&f, "short_name").unwrap_or_else(|| file_name_from_url(u)), size: ju64(&f, "size") });
                }
            }
            return Ok(out);
        }
        if jstr(&info, "download_state").map(|s| s.contains("error")).unwrap_or(false) {
            bail!("{WHO}: could not fetch {link}");
        }
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    }
    bail!("{WHO}: timed out waiting for {link}")
}
