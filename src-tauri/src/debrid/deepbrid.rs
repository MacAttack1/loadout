//! Deepbrid API v1 — https://www.deepbrid.com/api-docs
//! Auth: `Authorization: Bearer <key>`. Torrents need a premium account.

use anyhow::{anyhow, bail, Result};
use reqwest::multipart::{Form, Part};
use serde_json::Value;

use super::*;

const BASE: &str = "https://www.deepbrid.com/api/v1";
const WHO: &str = "Deepbrid";

/// Deepbrid puts `error` in the body: 0 = ok, anything else = failure.
fn ok(v: Value) -> Result<Value> {
    match v.get("error") {
        Some(Value::Number(n)) if n.as_u64() != Some(0) => {
            let code = n.as_u64().unwrap_or(0);
            let msg = jstr(&v, "message").unwrap_or_default();
            if code == 2 {
                bail!("{WHO}: this needs a premium account ({msg})");
            }
            bail!("{WHO}: {msg} (error {code})")
        }
        Some(Value::Bool(true)) => bail!("{WHO}: {}", jstr(&v, "message").unwrap_or_default()),
        _ => Ok(v),
    }
}

pub async fn account(h: &reqwest::Client, k: &str) -> Result<Account> {
    let v = ok(json(h.get(format!("{BASE}/user")).bearer_auth(k).send().await?, WHO).await?)?;
    let kind = jstr(&v, "type").unwrap_or_default();
    Ok(Account {
        username: jstr(&v, "username").unwrap_or_default(),
        premium: kind.eq_ignore_ascii_case("premium"),
        expires: jstr(&v, "expiration"),
        detail: Some(format!(
            "{kind} · {} fidelity points · {} max connections",
            jstr(&v, "fidelity_points").unwrap_or_else(|| "0".into()),
            jstr(&v, "maxConnections").unwrap_or_else(|| "?".into())
        )),
    })
}

pub async fn unlock(h: &reqwest::Client, k: &str, link: &str) -> Result<Vec<DirectLink>> {
    let v = ok(json(h.post(format!("{BASE}/generate/link")).bearer_auth(k).form(&[("link", link)]).send().await?, WHO).await?)?;
    let url = jstr(&v, "link").ok_or_else(|| anyhow!("{WHO}: no link returned"))?;
    Ok(vec![DirectLink {
        filename: jstr(&v, "filename").unwrap_or_else(|| file_name_from_url(&url)),
        size: ju64(&v, "size").or_else(|| jstr(&v, "size").and_then(|s| crate::sources::parse_size(&s))),
        url,
    }])
}

fn torrent_id(v: &Value) -> Result<String> {
    jstr(v, "id")
        .or_else(|| v.get("torrent").and_then(|t| jstr(t, "id")))
        .or_else(|| v.get("data").and_then(|t| jstr(t, "id")))
        .ok_or_else(|| anyhow!("{WHO}: no torrent id returned"))
}

pub async fn add_magnet(h: &reqwest::Client, k: &str, magnet: &str) -> Result<String> {
    let v = ok(json(h.post(format!("{BASE}/torrents/add")).bearer_auth(k).form(&[("magnet", magnet)]).send().await?, WHO).await?)?;
    torrent_id(&v)
}

pub async fn add_torrent_file(h: &reqwest::Client, k: &str, bytes: Vec<u8>) -> Result<String> {
    let form = Form::new().part("torrent_file", Part::bytes(bytes).file_name("file.torrent"));
    let v = ok(json(h.post(format!("{BASE}/torrents/add")).bearer_auth(k).multipart(form).send().await?, WHO).await?)?;
    torrent_id(&v)
}

async fn info(h: &reqwest::Client, k: &str, id: &str) -> Result<Value> {
    ok(json(h.get(format!("{BASE}/torrents/info?id={id}")).bearer_auth(k).send().await?, WHO).await?)
}

pub async fn status(h: &reqwest::Client, k: &str, id: &str) -> Result<RemoteStatus> {
    let v = info(h, k, id).await?;
    let st = jstr(&v, "status").unwrap_or_default();
    Ok(RemoteStatus {
        ready: st == "downloaded",
        failed: matches!(st.as_str(), "error" | "dead" | "magnet_error" | "virus"),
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
        let raw = l.as_str().map(String::from).or_else(|| jstr(&l, "link"));
        if let Some(raw) = raw {
            // Torrent links are hoster links on Deepbrid's side; generate premium links for them.
            match unlock(h, k, &raw).await {
                Ok(mut d) => out.append(&mut d),
                Err(_) => out.push(DirectLink { filename: file_name_from_url(&raw), size: None, url: raw }),
            }
        }
    }
    Ok(out)
}

pub async fn delete(h: &reqwest::Client, k: &str, id: &str) -> Result<()> {
    h.delete(format!("{BASE}/torrents/delete/{id}")).bearer_auth(k).send().await?;
    Ok(())
}
