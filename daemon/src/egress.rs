//! Proxy URL parsing (with credential scrubbing) and native Rust HTTP/SOCKS egress probing.
//!
//! Removes the hard requirement for shell `curl` scripts (`check_cmd`) so any Linux user
//! can pin and verify egress IPv4/IPv6 addresses through SOCKS5, SOCKS4, HTTP, or direct routes.

use std::{
    fmt,
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use socks5_impl::UserKey;
use url::Url;

/// Built-in fallback IP-echo endpoints used when a route enables native probing
/// without specifying custom `check_urls`.
pub const DEFAULT_IPV4_CHECK_URL: &str = "https://api4.ipify.org";
pub const DEFAULT_IPV6_CHECK_URL: &str = "https://api6.ipify.org";
const MAX_PROBE_BODY_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyScheme {
    Socks5,
    Socks4,
    Http,
}

impl ProxyScheme {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Socks5 => "socks5",
            Self::Socks4 => "socks4",
            Self::Http => "http",
        }
    }
}

/// Parsed upstream proxy endpoint. Credentials are omitted from both `Display` and `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct ParsedProxy {
    pub scheme: ProxyScheme,
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
}

impl fmt::Debug for ParsedProxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParsedProxy")
            .field("scheme", &self.scheme)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("has_auth", &self.username.is_some())
            .finish()
    }
}

impl ParsedProxy {
    pub fn parse(raw: &str) -> Result<Self> {
        let parsed = Url::parse(raw.trim()).with_context(|| format!("invalid proxy URL: {}", redact_proxy_url(raw)))?;
        let scheme = match parsed.scheme() {
            "socks5" | "socks5h" => ProxyScheme::Socks5,
            "socks4" | "socks4a" => ProxyScheme::Socks4,
            "http" => ProxyScheme::Http,
            "https" => bail!("https:// TLS-to-proxy is not supported; use socks5:// or http:// (never downgrading silently)"),
            other => bail!("unsupported proxy scheme {other:?} (expected socks5://, socks4://, or http://)"),
        };
        let host = parsed.host_str().context("proxy URL missing host")?.to_string();
        ensure!(!host.is_empty(), "proxy URL host cannot be empty");
        let port = parsed.port().context("proxy URL missing explicit port")?;
        let username = if parsed.username().is_empty() {
            None
        } else {
            Some(percent_decode(parsed.username()))
        };
        let password = parsed.password().map(percent_decode);
        Ok(Self { scheme, host, port, username, password })
    }

    /// `host:port` formatted for DNS lookup (brackets IPv6 literals).
    pub fn host_port(&self) -> String {
        if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// Redacted URL safe for logs, alerts, status output, and JSON state.
    pub fn redacted_url(&self) -> String {
        format!("{}://{}", self.scheme.as_str(), self.host_port())
    }

    /// URL for `reqwest::Proxy::all`, using remote hostname resolution (`socks5h://`) for SOCKS5.
    pub fn reqwest_url(&self) -> String {
        let scheme = match self.scheme {
            ProxyScheme::Socks5 => "socks5h",
            ProxyScheme::Socks4 => "socks4a",
            ProxyScheme::Http => "http",
        };
        format!("{scheme}://{}", self.host_port())
    }

    /// Build a `reqwest::Proxy` with credentials applied cleanly without exposing them in logs.
    pub fn to_reqwest_proxy(&self) -> Result<reqwest::Proxy> {
        let mut p = reqwest::Proxy::all(self.reqwest_url()).context("building reqwest proxy")?;
        if let Some(user) = &self.username {
            if self.scheme == ProxyScheme::Socks4 {
                bail!("SOCKS4 proxies do not support username/password auth in HTTP egress probing; use socks5://");
            }
            p = p.basic_auth(user, self.password.as_deref().unwrap_or(""));
        }
        Ok(p)
    }

    /// Build Azalea's SOCKS5 proxy struct (for SOCKS5 routes).
    pub fn to_azalea_proxy(&self, resolved: SocketAddr) -> Result<azalea::protocol::connect::Proxy> {
        ensure!(self.scheme == ProxyScheme::Socks5, "Azalea game connections require socks5:// (got {}://)", self.scheme.as_str());
        let auth = self
            .username
            .as_ref()
            .map(|u| UserKey::new(u.clone(), self.password.clone().unwrap_or_default()));
        Ok(azalea::protocol::connect::Proxy::new(resolved, auth))
    }
}

/// Scrub `user:pass@` from any proxy URL before printing it in error messages.
pub fn redact_proxy_url(raw: &str) -> String {
    match Url::parse(raw.trim()) {
        Ok(mut u) => {
            let _ = u.set_username("");
            let _ = u.set_password(None);
            u.to_string()
        }
        Err(_) => {
            if let Some((head, tail)) = raw.split_once("://")
                && let Some((_, after_at)) = tail.rsplit_once('@')
            {
                return format!("{head}://{after_at}");
            }
            raw.to_string()
        }
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Probe the observed egress IP address(es) natively over HTTP(S) through `proxy` (or direct if None).
/// Probes endpoints concurrently with bounded body reads so IPv4-only proxies don't stall on IPv6.
pub async fn probe_urls(proxy: Option<&ParsedProxy>, urls: &[String], require_ipv6: bool) -> Result<String, String> {
    let make_client = |req_timeout: Duration| -> Result<reqwest::Client, String> {
        let mut builder = reqwest::Client::builder()
            .timeout(req_timeout)
            .connect_timeout(req_timeout.min(Duration::from_secs(5)))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy();
        if let Some(p) = proxy {
            let rp = p.to_reqwest_proxy().map_err(|e| format!("invalid proxy: {e}"))?;
            builder = builder.proxy(rp);
        }
        builder.build().map_err(|e| format!("building egress HTTP client: {e}"))
    };

    let primary_client = make_client(Duration::from_secs(6))?;
    let v6_client = make_client(if require_ipv6 { Duration::from_secs(6) } else { Duration::from_millis(2200) })?;

    let mut addrs: Vec<IpAddr> = Vec::new();
    let mut last_err: Option<String> = None;

    if urls.is_empty() {
        let (r4, r6) = tokio::join!(
            fetch_ip(&primary_client, DEFAULT_IPV4_CHECK_URL),
            fetch_ip(&v6_client, DEFAULT_IPV6_CHECK_URL)
        );
        for res in [r4, r6] {
            match res {
                Ok(found) => {
                    for ip in found {
                        if !addrs.contains(&ip) {
                            addrs.push(ip);
                        }
                    }
                }
                Err(e) => last_err = Some(e),
            }
        }
    } else {
        let mut set = tokio::task::JoinSet::new();
        for u in urls {
            let cli = primary_client.clone();
            let url = u.clone();
            set.spawn(async move { fetch_ip(&cli, &url).await });
        }
        while let Some(joined) = set.join_next().await {
            if let Ok(res) = joined {
                match res {
                    Ok(found) => {
                        for ip in found {
                            if !addrs.contains(&ip) {
                                addrs.push(ip);
                            }
                        }
                    }
                    Err(e) => last_err = Some(e),
                }
            }
        }
    }

    if addrs.is_empty() {
        return Err(last_err.unwrap_or_else(|| "native egress check returned no IP address".into()));
    }
    if require_ipv6 && !addrs.iter().any(IpAddr::is_ipv6) {
        return Err("native egress check reported no IPv6 address".into());
    }
    addrs.sort_by_key(|ip| (ip.is_ipv6(), ip.to_string()));
    Ok(addrs.iter().map(ToString::to_string).collect::<Vec<_>>().join(" "))
}

async fn fetch_ip(client: &reqwest::Client, url: &str) -> Result<Vec<IpAddr>, String> {
    let mut resp = client.get(url).send().await.map_err(|e| format!("request to {url} failed: {}", e.without_url()))?;
    if !resp.status().is_success() {
        return Err(format!("{url} returned HTTP {}", resp.status()));
    }
    let mut buf = Vec::with_capacity(256);
    while let Some(chunk) = resp.chunk().await.map_err(|e| format!("reading body from {url}: {e}"))? {
        let take = (MAX_PROBE_BODY_BYTES.saturating_sub(buf.len())).min(chunk.len());
        buf.extend_from_slice(&chunk[..take]);
        if buf.len() >= MAX_PROBE_BODY_BYTES {
            break;
        }
    }
    let body = String::from_utf8_lossy(&buf);
    let mut found = Vec::new();
    for token in body.split_whitespace() {
        let trimmed = token.trim_matches(|c: char| c == '"' || c == '\'' || c == ',' || c == ';');
        if let Ok(ip) = trimmed.parse::<IpAddr>() {
            found.push(ip);
        }
    }
    if found.is_empty() {
        return Err(format!("{url} returned no parseable IP address"));
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn proxy_url_parsing_and_redaction() {
        let p = ParsedProxy::parse("socks5://alice:s3cr%40t@10.0.0.5:1080").unwrap();
        assert_eq!(p.scheme, ProxyScheme::Socks5);
        assert_eq!(p.host, "10.0.0.5");
        assert_eq!(p.port, 1080);
        assert_eq!(p.username.as_deref(), Some("alice"));
        assert_eq!(p.password.as_deref(), Some("s3cr@t"));
        assert_eq!(p.redacted_url(), "socks5://10.0.0.5:1080");
        assert!(!p.redacted_url().contains("alice"));
        assert!(!format!("{p:?}").contains("s3cr"));

        let v6 = ParsedProxy::parse("socks5://[2001:db8::1]:1080").unwrap();
        assert_eq!(v6.host_port(), "[2001:db8::1]:1080");
        assert_eq!(v6.redacted_url(), "socks5://[2001:db8::1]:1080");

        let http = ParsedProxy::parse("http://user:pass@proxy.example:8080").unwrap();
        assert_eq!(http.scheme, ProxyScheme::Http);
        assert_eq!(http.reqwest_url(), "http://proxy.example:8080");

        // https:// must be rejected rather than silently downgraded to cleartext http://.
        assert!(ParsedProxy::parse("https://user:pass@proxy.example:8080").is_err());
        // SOCKS4 with username must error cleanly instead of panicking in reqwest.
        let s4 = ParsedProxy::parse("socks4://alice@127.0.0.1:1080").unwrap();
        assert!(s4.to_reqwest_proxy().is_err());
    }

    #[tokio::test]
    async fn native_probe_parses_dual_stack_from_local_http_endpoints() {
        async fn serve_once(body: &'static str) -> String {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                if let Ok((mut s, _)) = listener.accept().await {
                    let mut buf = [0u8; 512];
                    let _ = s.read(&mut buf).await;
                    let resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    let _ = s.write_all(resp.as_bytes()).await;
                }
            });
            format!("http://{addr}/")
        }

        let u4 = serve_once("198.51.100.42").await;
        let u6 = serve_once("2001:db8::42").await;
        let res = probe_urls(None, &[u6, u4], true).await.unwrap();
        assert_eq!(res, "198.51.100.42 2001:db8::42");
    }
}
