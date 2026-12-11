//! Optional status page on loopback. It has no login, so it answers only requests
//! addressed to the address it listens on, and takes commands only with the token
//! that it hands to its own page.
use std::time::Duration;

use anyhow::{Context, Result};
use reqwest::Url;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::spawn_local,
    time::timeout,
};

use crate::{db::new_id, fleet};

const PAGE: &str = include_str!("dashboard.html");
const RELAY_LIST_MAX: usize = 256 * 1024;

/// What the page may ask for. Not `backup`: that writes a file wherever it is told.
const ALLOWED: &[&str] = &["server", "restart", "shutdown", "stop", "start", "pause", "resume", "takeover", "release", "sneak", "collect", "inspect", "approve", "accept-route", "set-route", "close", "critical", "exec", "pin", "unpin", "probe"];

/// Where the page's key is kept: next to the state database, readable by the owner only.
pub fn key_path(cfg: &crate::config::Config) -> std::path::PathBuf {
    cfg.db.with_file_name("dashboard.key")
}

pub async fn serve(addr: &str) -> Result<()> {
    let listener = TcpListener::bind(addr).await.with_context(|| format!("binding {addr}"))?;
    // Loopback is open to every program on the machine. The page is therefore served only to
    // someone who can read this file (`tazzyronth dashboard` prints the address with it), and
    // everything else needs the token that the page carries.
    let path = key_path(fleet::config());
    let key = match std::fs::read_to_string(&path) {
        Ok(k) if k.trim().len() >= 32 => k.trim().to_string(),
        _ => {
            let k = format!("{}{}", new_id(), new_id()).replace('-', "");
            std::fs::write(&path, &k).with_context(|| format!("writing {}", path.display()))?;
            k
        }
    };
    let token = new_id();
    tracing::info!("dashboard on http://{addr}/ (address with key: tazzyronth dashboard)");
    loop {
        let (stream, _) = listener.accept().await?;
        let (addr, token, key) = (addr.to_string(), token.clone(), key.clone());
        spawn_local(async move {
            let _ = answer(stream, &addr, &token, &key).await;
        });
    }
}

async fn read_request(s: &mut TcpStream) -> Result<Option<(Vec<u8>, usize)>> {
    let mut buf = Vec::new();
    let head_end = loop {
        let mut chunk = [0u8; 2048];
        let n = s.read(&mut chunk).await?;
        if n == 0 || buf.len() > 16 * 1024 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    // Take the body before answering, also when refusing: closing on unread data resets the connection.
    let head = String::from_utf8_lossy(&buf[..head_end]).to_ascii_lowercase();
    // A command is one line; only a relay list (pasted or imported) is long.
    let cap = if head.starts_with("post /api/relays ") { RELAY_LIST_MAX } else { 1024 };
    let len = head.lines().find_map(|l| l.strip_prefix("content-length:")).and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(0).min(cap);
    while buf.len() < head_end + len {
        let mut chunk = [0u8; 8192];
        let n = s.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(Some((buf, head_end)))
}

fn activity(query: &str) -> Option<serde_json::Value> {
    let mut url = Url::parse("http://localhost/").ok()?;
    url.set_query(Some(query));
    let (mut category, mut worker, mut before, mut search) = (None, None, None, None);
    for (name, value) in url.query_pairs() {
        match name.as_ref() {
            "category" => category = Some(value),
            "worker" if !value.is_empty() => worker = Some(value),
            "before" => before = Some(value.parse::<i64>().ok().filter(|n| *n > 0)?),
            "q" if !value.trim().is_empty() => search = Some(value),
            _ => {}
        }
    }
    let category = category.as_deref().unwrap_or("all");
    if !matches!(category, "all" | "money" | "commands" | "payments" | "spawners") {
        return None;
    }
    Some(fleet::activity(category, worker.as_deref(), before, search.as_deref()))
}

async fn answer(mut s: TcpStream, addr: &str, token: &str, key: &str) -> Result<()> {
    // Only reading the request is on a clock. A command, once accepted, runs to its end.
    let Ok(Ok(Some((buf, head_end)))) = timeout(Duration::from_secs(15), read_request(&mut s)).await else { return Ok(()) };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut request = head.lines().next().unwrap_or("").split(' ');
    let (method, target) = (request.next().unwrap_or(""), request.next().unwrap_or(""));
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let header = |name: &str| {
        head.lines().skip(1).find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case(name).then(|| v.trim().to_string())
        })
    };
    let has_key = query.split('&').any(|p| p.strip_prefix("key=") == Some(key));
    let has_token = header("x-tazzyronth-token").as_deref() == Some(token);
    // Another site can make the browser call this port, but not under this name.
    let port = addr.rsplit(':').next().unwrap_or("");
    let host = header("host").unwrap_or_default();
    let (status, kind, body) = if host != addr && host != format!("localhost:{port}") {
        ("403 Forbidden", "text/plain", "wrong host".to_string())
    } else {
        match (method, path) {
            // The first state rides along in the page, so it paints with data. `<` is escaped
            // because the JSON sits inside a script element and holds text from the game server.
            ("GET", "/") if has_key => {
                let state = fleet::state().to_string().replace('<', "\\u003c");
                ("200 OK", "text/html; charset=utf-8", PAGE.replace("__TOKEN__", token).replace("__STATE__", &state))
            }
            ("GET", "/") => ("403 Forbidden", "text/plain", "open the dashboard with the address that `tazzyronth dashboard` prints".to_string()),
            ("GET", "/api/state") if has_token => ("200 OK", "application/json", fleet::state().to_string()),
            ("GET", "/api/activity") if has_token => match activity(query) {
                Some(page) => ("200 OK", "application/json", page.to_string()),
                None => ("400 Bad Request", "text/plain", "invalid activity filter or cursor".to_string()),
            },
            ("POST", "/api/command") if has_token => {
                let line = String::from_utf8_lossy(&buf[head_end.min(buf.len())..]).trim().to_string();
                if ALLOWED.contains(&line.split_whitespace().next().unwrap_or("")) {
                    ("200 OK", "text/plain; charset=utf-8", fleet::command(&line).await.unwrap_or_else(|e| format!("error: {e:#}")))
                } else {
                    ("403 Forbidden", "text/plain", "not available from the dashboard".to_string())
                }
            }
            ("GET", "/api/relays") if has_token => ("200 OK", "text/plain; charset=utf-8", crate::relays::read_list()),
            ("POST", "/api/relays") if has_token && header("content-length").and_then(|v| v.parse::<usize>().ok()).unwrap_or(0) > RELAY_LIST_MAX => {
                ("413 Payload Too Large", "text/plain", format!("not saved: the list is over {} KiB", RELAY_LIST_MAX / 1024))
            }
            ("POST", "/api/relays") if has_token => {
                let body = &buf[head_end.min(buf.len())..];
                match std::str::from_utf8(body).map_err(anyhow::Error::from).and_then(crate::relays::write_list) {
                    Ok(n) => ("200 OK", "text/plain; charset=utf-8", format!("saved: {n} relays")),
                    Err(e) => ("400 Bad Request", "text/plain", format!("not saved: {e:#}")),
                }
            }
            ("GET", "/api/state" | "/api/activity" | "/api/relays") | ("POST", "/api/command" | "/api/relays") => ("403 Forbidden", "text/plain", "missing token".to_string()),
            _ => ("404 Not Found", "text/plain", "not found".to_string()),
        }
    };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nConnection: close\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).await?;
    s.write_all(body.as_bytes()).await?;
    Ok(())
}
