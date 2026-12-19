//! External torrent clients: qBittorrent (WebUI API v2) and Transmission (RPC).

use std::{path::PathBuf, time::Duration};

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use reqwest::multipart::{Form, Part};
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use tokio_util::sync::CancellationToken;

use crate::config::{RemoteClient, Settings};
use crate::secrets;

#[derive(Debug, Clone, Default)]
pub struct TorrentProgress {
    pub progress: f64,
    pub speed: u64,
    pub peers: u32,
    pub total: u64,
    pub state: String,
}

/// Info-hash (hex) of a .torrent file: sha1 of the bencoded `info` dictionary.
pub fn torrent_info_hash(bytes: &[u8]) -> Option<String> {
    fn skip(b: &[u8], i: usize) -> Option<usize> {
        match *b.get(i)? {
            b'i' => Some(i + b[i..].iter().position(|&c| c == b'e')? + 1),
            b'l' | b'd' => {
                let mut j = i + 1;
                while *b.get(j)? != b'e' {
                    j = skip(b, j)?;
                }
                Some(j + 1)
            }
            b'0'..=b'9' => {
                let colon = i + b[i..].iter().position(|&c| c == b':')?;
                let len: usize = std::str::from_utf8(&b[i..colon]).ok()?.parse().ok()?;
                Some(colon + 1 + len)
            }
            _ => None,
        }
    }
    if bytes.first() != Some(&b'd') {
        return None;
    }
    let mut i = 1;
    while *bytes.get(i)? != b'e' {
        let key_start = i;
        let key_end = skip(bytes, i)?;
        let colon = key_start + bytes[key_start..].iter().position(|&c| c == b':')?;
        let key = &bytes[colon + 1..key_end];
        let val_end = skip(bytes, key_end)?;
        if key == b"info" {
            return Some(hex::encode(Sha1::digest(&bytes[key_end..val_end])));
        }
        i = val_end;
    }
    None
}

// ------------------------------------------------------------------ qBittorrent

async fn qb_login(http: &reqwest::Client, c: &RemoteClient) -> Result<String> {
    let base = c.url.trim_end_matches('/');
    let pw = secrets::get(secrets::keys::QBITTORRENT).unwrap_or_default();
    let r = http
        .post(format!("{base}/api/v2/auth/login"))
        .header("Referer", base)
        .form(&[("username", c.username.as_str()), ("password", pw.as_str())])
        .send()
        .await
        .context("could not reach qBittorrent WebUI")?;
    let body = r.text().await.unwrap_or_default();
    if !body.trim().eq_ignore_ascii_case("ok.") {
        bail!("qBittorrent login failed ({body}). Check the WebUI username/password.");
    }
    Ok(base.to_string())
}

pub async fn qbittorrent(
    http: &reqwest::Client,
    s: &Settings,
    magnet: Option<&str>,
    torrent: Option<Vec<u8>>,
    save: &std::path::Path,
    cancel: &CancellationToken,
    mut on_progress: impl FnMut(&TorrentProgress),
) -> Result<PathBuf> {
    let c = &s.engines.qbittorrent;
    let base = qb_login(http, c).await?;
    let save_path = if c.save_path.trim().is_empty() { save.to_string_lossy().to_string() } else { c.save_path.clone() };
    let hash = match (&torrent, magnet) {
        (Some(b), _) => torrent_info_hash(b),
        (None, Some(m)) => crate::sources::magnet_hash(m),
        _ => None,
    }
    .ok_or_else(|| anyhow!("could not determine the torrent's info-hash"))?;

    let mut form = Form::new().text("savepath", save_path.clone()).text("category", "loadout");
    if let Some(r) = s.bittorrent.seed_ratio {
        form = form.text("ratioLimit", r.to_string());
    }
    if let Some(t) = s.bittorrent.seed_time {
        form = form.text("seedingTimeLimit", t.to_string());
    }
    if let Some(l) = s.limits.max_download {
        form = form.text("dlLimit", l.to_string());
    }
    if let Some(l) = s.limits.max_upload {
        form = form.text("upLimit", l.to_string());
    }
    form = match (torrent, magnet) {
        (Some(b), _) => form.part("torrents", Part::bytes(b).file_name("file.torrent")),
        (None, Some(m)) => form.text("urls", m.to_string()),
        _ => unreachable!(),
    };
    let r = http.post(format!("{base}/api/v2/torrents/add")).multipart(form).send().await?;
    if !r.status().is_success() {
        bail!("qBittorrent refused the torrent ({})", r.status());
    }

    loop {
        if cancel.is_cancelled() {
            let _ = http.post(format!("{base}/api/v2/torrents/delete")).form(&[("hashes", hash.as_str()), ("deleteFiles", "false")]).send().await;
            bail!("cancelled");
        }
        let list: Value = http.get(format!("{base}/api/v2/torrents/info?hashes={hash}")).send().await?.json().await?;
        if let Some(t) = list.get(0) {
            let p = TorrentProgress {
                progress: t.get("progress").and_then(|v| v.as_f64()).unwrap_or(0.0) * 100.0,
                speed: t.get("dlspeed").and_then(|v| v.as_u64()).unwrap_or(0),
                peers: t.get("num_seeds").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
                total: t.get("total_size").and_then(|v| v.as_u64()).unwrap_or(0),
                state: t.get("state").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            };
            on_progress(&p);
            if p.state == "error" || p.state == "missingFiles" {
                bail!("qBittorrent reported {}", p.state);
            }
            if p.progress >= 100.0 {
                let content = t.get("content_path").and_then(|v| v.as_str()).map(PathBuf::from);
                return Ok(content.unwrap_or_else(|| PathBuf::from(&save_path)));
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

// ------------------------------------------------------------------ Transmission

async fn tr_call(http: &reqwest::Client, c: &RemoteClient, sid: &mut String, body: &Value) -> Result<Value> {
    let pw = secrets::get(secrets::keys::TRANSMISSION);
    for _ in 0..2 {
        let mut rb = http.post(&c.url).header("X-Transmission-Session-Id", sid.as_str()).json(body);
        if !c.username.is_empty() {
            rb = rb.basic_auth(&c.username, pw.clone());
        }
        let r = rb.send().await.context("could not reach Transmission RPC")?;
        if r.status() == reqwest::StatusCode::CONFLICT {
            *sid = r.headers().get("X-Transmission-Session-Id").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
            continue;
        }
        if r.status() == reqwest::StatusCode::UNAUTHORIZED {
            bail!("Transmission rejected the username/password");
        }
        let v: Value = r.json().await?;
        if v.get("result").and_then(|r| r.as_str()) != Some("success") {
            bail!("Transmission: {}", v.get("result").and_then(|r| r.as_str()).unwrap_or("error"));
        }
        return Ok(v.get("arguments").cloned().unwrap_or(Value::Null));
    }
    bail!("Transmission session handshake failed")
}

pub async fn transmission(
    http: &reqwest::Client,
    s: &Settings,
    magnet: Option<&str>,
    torrent: Option<Vec<u8>>,
    save: &std::path::Path,
    cancel: &CancellationToken,
    mut on_progress: impl FnMut(&TorrentProgress),
) -> Result<PathBuf> {
    let c = &s.engines.transmission;
    let mut sid = String::new();
    let dir = if c.save_path.trim().is_empty() { save.to_string_lossy().to_string() } else { c.save_path.clone() };
    let mut args = json!({"download-dir": dir});
    match (torrent, magnet) {
        (Some(b), _) => args["metainfo"] = json!(base64::engine::general_purpose::STANDARD.encode(b)),
        (None, Some(m)) => args["filename"] = json!(m),
        _ => bail!("nothing to add"),
    }
    let added = tr_call(http, c, &mut sid, &json!({"method": "torrent-add", "arguments": args})).await?;
    let t = added.get("torrent-added").or_else(|| added.get("torrent-duplicate")).ok_or_else(|| anyhow!("Transmission did not add the torrent"))?;
    let id = t.get("id").cloned().unwrap_or(Value::Null);

    if s.bittorrent.seed_ratio.is_some() || s.bittorrent.seed_time.is_some() {
        let mut a = json!({"ids": [id]});
        if let Some(r) = s.bittorrent.seed_ratio {
            a["seedRatioLimit"] = json!(r);
            a["seedRatioMode"] = json!(1);
        }
        if let Some(m) = s.bittorrent.seed_time {
            a["seedIdleLimit"] = json!(m);
            a["seedIdleMode"] = json!(1);
        }
        let _ = tr_call(http, c, &mut sid, &json!({"method": "torrent-set", "arguments": a})).await;
    }

    loop {
        if cancel.is_cancelled() {
            let _ = tr_call(http, c, &mut sid, &json!({"method": "torrent-remove", "arguments": {"ids": [id], "delete-local-data": false}})).await;
            bail!("cancelled");
        }
        let v = tr_call(
            http,
            c,
            &mut sid,
            &json!({"method": "torrent-get", "arguments": {"ids": [id], "fields": ["percentDone", "rateDownload", "peersSendingToUs", "totalSize", "status", "error", "errorString", "name", "downloadDir"]}}),
        )
        .await?;
        let t = v.get("torrents").and_then(|t| t.get(0)).cloned().unwrap_or(Value::Null);
        let p = TorrentProgress {
            progress: t.get("percentDone").and_then(|v| v.as_f64()).unwrap_or(0.0) * 100.0,
            speed: t.get("rateDownload").and_then(|v| v.as_u64()).unwrap_or(0),
            peers: t.get("peersSendingToUs").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
            total: t.get("totalSize").and_then(|v| v.as_u64()).unwrap_or(0),
            state: format!("status {}", t.get("status").and_then(|v| v.as_u64()).unwrap_or(0)),
        };
        on_progress(&p);
        if t.get("error").and_then(|e| e.as_u64()).unwrap_or(0) == 3 {
            bail!("Transmission: {}", t.get("errorString").and_then(|e| e.as_str()).unwrap_or("error"));
        }
        if p.progress >= 100.0 {
            let dir = t.get("downloadDir").and_then(|d| d.as_str()).unwrap_or(&dir).to_string();
            let name = t.get("name").and_then(|d| d.as_str()).unwrap_or("").to_string();
            return Ok(PathBuf::from(dir).join(name));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn info_hash() {
        // d4:infod4:name1:xee  -> sha1("d4:name1:xe")
        let t = b"d8:announce3:abc4:infod4:name1:xee";
        let h = super::torrent_info_hash(t).unwrap();
        use sha1::Digest;
        assert_eq!(h, hex::encode(sha1::Sha1::digest(b"d4:name1:xe")));
    }
}
