use anyhow::{anyhow, bail, Result};
use reqwest::multipart::{Form, Part};
use serde_json::Value;

use super::*;

const BASE: &str = "https://www.premiumize.me/api";
const WHO: &str = "Premiumize";

fn ok(v: Value) -> Result<Value> {
    if jstr(&v, "status").as_deref() == Some("error") {
        bail!("{WHO}: {}", jstr(&v, "message").unwrap_or_else(|| "request failed".into()));
    }
    Ok(v)
}

pub async fn account(h: &reqwest::Client, k: &str) -> Result<Account> {
    let v = ok(json(h.get(format!("{BASE}/account/info?apikey={k}")).send().await?, WHO).await?)?;
    let until = ju64(&v, "premium_until").unwrap_or(0);
    Ok(Account {
        username: jstr(&v, "customer_id").unwrap_or_default(),
        premium: until > 0,
        expires: chrono::DateTime::from_timestamp(until as i64, 0).filter(|_| until > 0).map(|d| d.to_rfc3339()),
        detail: jf64(&v, "limit_used").map(|l| format!("{:.0}% fair-use used", l * 100.0)),
    })
}

pub async fn is_cached(h: &reqwest::Client, k: &str, hash: &str) -> Result<bool> {
    let v = ok(json(h.get(format!("{BASE}/cache/check?apikey={k}&items[]={hash}")).send().await?, WHO).await?)?;
    Ok(v.get("response").and_then(|r| r.get(0)).and_then(|b| b.as_bool()).unwrap_or(false))
}

fn content_links(v: &Value) -> Vec<DirectLink> {
    v.get("content")
        .and_then(|c| c.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|f| {
                    let url = jstr(f, "link")?;
                    let name = jstr(f, "path").or_else(|| jstr(f, "name")).unwrap_or_else(|| file_name_from_url(&url));
                    Some(DirectLink { filename: name.rsplit('/').next().unwrap_or(&name).to_string(), size: ju64(f, "size"), url })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub async fn unlock(h: &reqwest::Client, k: &str, link: &str) -> Result<Vec<DirectLink>> {
    let v = ok(json(h.post(format!("{BASE}/transfer/directdl?apikey={k}")).form(&[("src", link)]).send().await?, WHO).await?)?;
    let l = content_links(&v);
    if l.is_empty() {
        bail!("{WHO}: no links for {link}");
    }
    Ok(l)
}

pub async fn add_magnet(h: &reqwest::Client, k: &str, magnet: &str) -> Result<String> {
    let v = ok(json(h.post(format!("{BASE}/transfer/create?apikey={k}")).form(&[("src", magnet)]).send().await?, WHO).await?)?;
    jstr(&v, "id").ok_or_else(|| anyhow!("{WHO}: no transfer id"))
}

pub async fn add_torrent_file(h: &reqwest::Client, k: &str, bytes: Vec<u8>) -> Result<String> {
    let form = Form::new().part("file", Part::bytes(bytes).file_name("file.torrent"));
    let v = ok(json(h.post(format!("{BASE}/transfer/create?apikey={k}")).multipart(form).send().await?, WHO).await?)?;
    jstr(&v, "id").ok_or_else(|| anyhow!("{WHO}: no transfer id"))
}

async fn transfer(h: &reqwest::Client, k: &str, id: &str) -> Result<Value> {
    let v = ok(json(h.get(format!("{BASE}/transfer/list?apikey={k}")).send().await?, WHO).await?)?;
    v.get("transfers")
        .and_then(|t| t.as_array())
        .and_then(|a| a.iter().find(|t| jstr(t, "id").as_deref() == Some(id)).cloned())
        .ok_or_else(|| anyhow!("{WHO}: transfer {id} not found"))
}

pub async fn status(h: &reqwest::Client, k: &str, id: &str) -> Result<RemoteStatus> {
    let t = transfer(h, k, id).await?;
    let st = jstr(&t, "status").unwrap_or_default();
    Ok(RemoteStatus {
        ready: matches!(st.as_str(), "finished" | "seeding"),
        failed: matches!(st.as_str(), "error" | "deleted" | "banned" | "timeout"),
        progress: jf64(&t, "progress").unwrap_or(0.0) * 100.0,
        name: jstr(&t, "name"),
        status: if st == "running" { jstr(&t, "message").unwrap_or(st) } else { st },
        ..Default::default()
    })
}

async fn folder_links(h: &reqwest::Client, k: &str, folder: &str, out: &mut Vec<DirectLink>, depth: u32) -> Result<()> {
    let v = ok(json(h.get(format!("{BASE}/folder/list?apikey={k}&id={folder}")).send().await?, WHO).await?)?;
    for c in v.get("content").and_then(|c| c.as_array()).cloned().unwrap_or_default() {
        if jstr(&c, "type").as_deref() == Some("folder") && depth < 5 {
            if let Some(id) = jstr(&c, "id") {
                Box::pin(folder_links(h, k, &id, out, depth + 1)).await?;
            }
        } else if let Some(url) = jstr(&c, "link") {
            out.push(DirectLink { filename: jstr(&c, "name").unwrap_or_else(|| file_name_from_url(&url)), size: ju64(&c, "size"), url });
        }
    }
    Ok(())
}

pub async fn links(h: &reqwest::Client, k: &str, id: &str) -> Result<Vec<DirectLink>> {
    let t = transfer(h, k, id).await?;
    let mut out = vec![];
    if let Some(folder) = jstr(&t, "folder_id") {
        folder_links(h, k, &folder, &mut out, 0).await?;
    } else if let Some(file) = jstr(&t, "file_id") {
        let v = ok(json(h.get(format!("{BASE}/item/details?apikey={k}&id={file}")).send().await?, WHO).await?)?;
        if let Some(url) = jstr(&v, "link") {
            out.push(DirectLink { filename: jstr(&v, "name").unwrap_or_else(|| file_name_from_url(&url)), size: ju64(&v, "size"), url });
        }
    }
    Ok(out)
}

pub async fn delete(h: &reqwest::Client, k: &str, id: &str) -> Result<()> {
    h.post(format!("{BASE}/transfer/delete?apikey={k}")).form(&[("id", id)]).send().await?;
    Ok(())
}
