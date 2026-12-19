use anyhow::{anyhow, bail, Result};
use reqwest::multipart::{Form, Part};
use serde_json::Value;

use super::*;

const BASE: &str = "https://api.alldebrid.com/v4";
const WHO: &str = "AllDebrid";
const AGENT: &str = "loadout";

fn data(v: Value) -> Result<Value> {
    if jstr(&v, "status").as_deref() == Some("error") {
        let msg = v.get("error").and_then(|e| jstr(e, "message")).unwrap_or_else(|| "request failed".into());
        bail!("{WHO}: {msg}");
    }
    Ok(v.get("data").cloned().unwrap_or(Value::Null))
}

pub async fn account(h: &reqwest::Client, k: &str) -> Result<Account> {
    let d = data(json(h.get(format!("{BASE}/user?agent={AGENT}")).bearer_auth(k).send().await?, WHO).await?)?;
    let u = d.get("user").cloned().unwrap_or(Value::Null);
    Ok(Account {
        username: jstr(&u, "username").unwrap_or_default(),
        premium: u.get("isPremium").and_then(|v| v.as_bool()).unwrap_or(false),
        expires: ju64(&u, "premiumUntil").filter(|t| *t > 0).and_then(|t| chrono::DateTime::from_timestamp(t as i64, 0)).map(|d| d.to_rfc3339()),
        detail: None,
    })
}

pub async fn unlock(h: &reqwest::Client, k: &str, link: &str) -> Result<Vec<DirectLink>> {
    let d = data(json(h.post(format!("{BASE}/link/unlock?agent={AGENT}")).bearer_auth(k).form(&[("link", link)]).send().await?, WHO).await?)?;
    let mut url = jstr(&d, "link").unwrap_or_default();
    if url.is_empty() {
        if let Some(delayed) = jstr(&d, "delayed") {
            for _ in 0..120 {
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                let dd = data(json(h.post(format!("{BASE}/link/delayed?agent={AGENT}")).bearer_auth(k).form(&[("id", delayed.as_str())]).send().await?, WHO).await?)?;
                if ju64(&dd, "status") == Some(2) {
                    url = jstr(&dd, "link").unwrap_or_default();
                    break;
                }
                if ju64(&dd, "status") == Some(3) {
                    bail!("{WHO}: could not generate a link for {link}");
                }
            }
        }
    }
    if url.is_empty() {
        bail!("{WHO}: no link returned");
    }
    Ok(vec![DirectLink { filename: jstr(&d, "filename").unwrap_or_else(|| file_name_from_url(&url)), size: ju64(&d, "filesize"), url }])
}

fn first_magnet_id(d: &Value) -> Result<String> {
    let m = d.get("magnets").and_then(|m| m.get(0)).or_else(|| d.get("files").and_then(|m| m.get(0))).ok_or_else(|| anyhow!("{WHO}: no magnet returned"))?;
    if let Some(e) = m.get("error") {
        bail!("{WHO}: {}", jstr(e, "message").unwrap_or_default());
    }
    jstr(m, "id").ok_or_else(|| anyhow!("{WHO}: no magnet id"))
}

pub async fn add_magnet(h: &reqwest::Client, k: &str, magnet: &str) -> Result<String> {
    let d = data(json(h.post(format!("{BASE}/magnet/upload?agent={AGENT}")).bearer_auth(k).form(&[("magnets[]", magnet)]).send().await?, WHO).await?)?;
    first_magnet_id(&d)
}

pub async fn add_torrent_file(h: &reqwest::Client, k: &str, bytes: Vec<u8>) -> Result<String> {
    let form = Form::new().part("files[0]", Part::bytes(bytes).file_name("file.torrent"));
    let d = data(json(h.post(format!("{BASE}/magnet/upload/file?agent={AGENT}")).bearer_auth(k).multipart(form).send().await?, WHO).await?)?;
    first_magnet_id(&d)
}

async fn info(h: &reqwest::Client, k: &str, id: &str) -> Result<Value> {
    let d = data(json(h.get(format!("{BASE}/magnet/status?agent={AGENT}&id={id}")).bearer_auth(k).send().await?, WHO).await?)?;
    let m = d.get("magnets").cloned().unwrap_or(Value::Null);
    Ok(if m.is_array() { m.get(0).cloned().unwrap_or(Value::Null) } else { m })
}

pub async fn status(h: &reqwest::Client, k: &str, id: &str) -> Result<RemoteStatus> {
    let m = info(h, k, id).await?;
    let code = ju64(&m, "statusCode").unwrap_or(0);
    let size = ju64(&m, "size").unwrap_or(0).max(1);
    Ok(RemoteStatus {
        status: jstr(&m, "status").unwrap_or_default(),
        ready: code == 4,
        failed: code >= 5,
        progress: ju64(&m, "downloaded").unwrap_or(0) as f64 * 100.0 / size as f64,
        speed: ju64(&m, "downloadSpeed"),
        seeders: ju64(&m, "seeders").map(|s| s as u32),
        name: jstr(&m, "filename"),
    })
}

fn collect_links(v: &Value, out: &mut Vec<String>) {
    // v4 "links":[{link}] and v4.1 nested "files":[{l, e:[...]}]
    if let Some(a) = v.as_array() {
        for x in a {
            collect_links(x, out);
        }
        return;
    }
    if let Some(l) = jstr(v, "link").or_else(|| jstr(v, "l")) {
        out.push(l);
    }
    for key in ["links", "files", "e"] {
        if let Some(x) = v.get(key) {
            collect_links(x, out);
        }
    }
}

pub async fn links(h: &reqwest::Client, k: &str, id: &str) -> Result<Vec<DirectLink>> {
    let m = info(h, k, id).await?;
    let mut raw = vec![];
    collect_links(&m.get("links").cloned().or_else(|| m.get("files").cloned()).unwrap_or(Value::Null), &mut raw);
    let mut out = vec![];
    for l in raw {
        out.extend(unlock(h, k, &l).await?);
    }
    Ok(out)
}

pub async fn delete(h: &reqwest::Client, k: &str, id: &str) -> Result<()> {
    h.post(format!("{BASE}/magnet/delete?agent={AGENT}")).bearer_auth(k).form(&[("id", id)]).send().await?;
    Ok(())
}
