//! Fail-closed local SOCKS5 & Authenticated HTTP CONNECT gateway over Unix domain socket
//! (`tazzyronth-gateway.sock`, mode 0600, `SO_PEERCRED` UID verified).
//!
//! Supports BOTH:
//! - **SOCKS5 (RFC 1928 + RFC 1929)** with `ATYP=3` remote DNS (for Netty MC connections,
//!   `ScopedHttpUrlConnection`, ViaFabricPlus).
//! - **Authenticated HTTP CONNECT / HTTP Proxy (RFC 7616 Digest SHA-256 + Basic + Bearer)** so OpenJDK
//!   `HttpURLConnection` (`Proxy.Type.HTTP`) and `java.net.http.HttpClient` (Realms `FileDownload`/`FileUpload`)
//!   route Mojang authlib / skins / Realms / packs through the gateway with ZERO local DNS leaks and ZERO
//!   unauthenticated loopback relays.

use std::{
    collections::{HashMap, HashSet},
    fmt,
    future::Future,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    os::unix::fs::PermissionsExt,
    path::Path,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail};
use aws_lc_rs::{
    digest::{SHA256, digest},
    rand::{SecureRandom, SystemRandom},
};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpStream, UnixListener, UnixStream},
    task::AbortHandle,
    time::{Instant, timeout, timeout_at},
};

use crate::egress::{ParsedProxy, ProxyScheme};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_HTTP_HEADER: usize = 16 * 1024;
const DIGEST_REALM: &str = "tazzyronth";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum GatewayPolicy {
    /// No active pin — forward directly over host network.
    #[default]
    Direct,
    /// Forward exclusively through a configured route, failing closed on any preflight/pin/proxy error.
    Route {
        route_id: String,
        #[serde(default = "default_true")]
        strict_pin: bool,
        #[serde(default)]
        account_id: Option<String>,
    },
}

fn default_true() -> bool {
    true
}

/// What the gateway should dial after evaluating policy, preflight, and route health.
#[derive(Clone)]
pub enum UpstreamDecision {
    Direct,
    HostRoute { route_id: String },
    Proxy { route_id: String, proxy: ParsedProxy, resolved: Option<SocketAddr> },
    Deny { reason: String },
}

impl fmt::Debug for UpstreamDecision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Direct => write!(f, "Direct"),
            Self::HostRoute { route_id } => f.debug_struct("HostRoute").field("route_id", route_id).finish(),
            Self::Proxy { route_id, proxy, resolved } => f
                .debug_struct("Proxy")
                .field("route_id", route_id)
                .field("proxy", &proxy.redacted_url())
                .field("resolved", resolved)
                .finish(),
            Self::Deny { reason } => f.debug_struct("Deny").field("reason", reason).finish(),
        }
    }
}

/// Destination parsed from SOCKS5 or HTTP CONNECT request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TargetAddr {
    Ip(IpAddr, u16),
    Domain(String, u16),
}

impl TargetAddr {
    pub fn host_port(&self) -> String {
        match self {
            Self::Ip(IpAddr::V6(v6), port) => format!("[{v6}]:{port}"),
            Self::Ip(IpAddr::V4(v4), port) => format!("{v4}:{port}"),
            Self::Domain(host, port) => format!("{host}:{port}"),
        }
    }
}

struct TunnelRegistry {
    policy_gen: u64,
    active_tunnels: HashMap<u64, AbortHandle>,
}

const MAX_DIGEST_SEEN_PER_NONCE: usize = 2048;
const MAX_INTERIM_RESPONSES: usize = 4;

struct DigestState {
    current_nonce: String,
    current_seen: HashSet<(String, String)>,
    prev_nonce: Option<String>,
    prev_seen: HashSet<(String, String)>,
}

impl DigestState {
    fn new() -> Self {
        Self {
            current_nonce: random_nonce_hex(),
            current_seen: HashSet::new(),
            prev_nonce: None,
            prev_seen: HashSet::new(),
        }
    }

    fn current_nonce(&self) -> String {
        self.current_nonce.clone()
    }

    fn accept_nonce(&mut self, nonce: &str, replay_key: (String, String)) -> bool {
        if replay_key.0.is_empty()
            || replay_key.1.is_empty()
            || replay_key.0.len() > 64
            || replay_key.1.len() > 256
        {
            return false;
        }
        if ct_eq(nonce.as_bytes(), self.current_nonce.as_bytes()) {
            if !self.current_seen.insert(replay_key) {
                return false;
            }
            if self.current_seen.len() >= MAX_DIGEST_SEEN_PER_NONCE {
                self.prev_nonce = Some(std::mem::replace(&mut self.current_nonce, random_nonce_hex()));
                self.prev_seen = std::mem::take(&mut self.current_seen);
            }
            return true;
        }
        if self.prev_nonce.as_deref().is_some_and(|p| ct_eq(nonce.as_bytes(), p.as_bytes())) {
            if self.prev_seen.contains(&replay_key) {
                return false;
            }
            if self.prev_seen.len() >= MAX_DIGEST_SEEN_PER_NONCE * 2 {
                // Never clear a replay set while its nonce stays valid; retire both together.
                self.prev_nonce = None;
                self.prev_seen.clear();
                return false;
            }
            return self.prev_seen.insert(replay_key);
        }
        false
    }
}

pub struct GatewayState {
    pub token: String,
    digest: Mutex<DigestState>,
    pub active_policy: Mutex<GatewayPolicy>,
    pub allowed: AtomicU64,
    pub blocked: AtomicU64,
    pub last_blocked: Mutex<Option<String>>,
    next_tunnel_id: AtomicU64,
    tunnels: Mutex<TunnelRegistry>,
}

impl GatewayState {
    pub fn new(token: String) -> Self {
        Self {
            token,
            digest: Mutex::new(DigestState::new()),
            active_policy: Mutex::new(GatewayPolicy::Direct),
            allowed: AtomicU64::new(0),
            blocked: AtomicU64::new(0),
            last_blocked: Mutex::new(None),
            next_tunnel_id: AtomicU64::new(1),
            tunnels: Mutex::new(TunnelRegistry { policy_gen: 1, active_tunnels: HashMap::new() }),
        }
    }

    pub fn policy(&self) -> GatewayPolicy {
        self.active_policy.lock().unwrap().clone()
    }

    pub fn policy_gen(&self) -> u64 {
        self.tunnels.lock().unwrap().policy_gen
    }

    /// Update the active gateway policy and immediately abort existing open tunnels when policy changes.
    pub fn set_policy(&self, policy: GatewayPolicy) {
        let changed = {
            let mut guard = self.active_policy.lock().unwrap();
            let changed = *guard != policy;
            *guard = policy;
            changed
        };
        if changed {
            self.abort_all_tunnels();
        }
    }

    pub fn abort_all_tunnels(&self) {
        let handles: Vec<AbortHandle> = {
            let mut reg = self.tunnels.lock().unwrap();
            reg.policy_gen = reg.policy_gen.wrapping_add(1);
            reg.active_tunnels.drain().map(|(_, h)| h).collect()
        };
        for h in handles {
            h.abort();
        }
    }

    /// Atomically register `handle` iff `policy_gen` has not advanced since `expected_gen`.
    fn register_tunnel_if_gen(&self, expected_gen: u64, handle: AbortHandle) -> Option<u64> {
        let mut reg = self.tunnels.lock().unwrap();
        if reg.policy_gen != expected_gen {
            handle.abort();
            return None;
        }
        let id = self.next_tunnel_id.fetch_add(1, Ordering::Relaxed);
        reg.active_tunnels.insert(id, handle);
        Some(id)
    }

    fn unregister_tunnel(&self, id: u64) {
        self.tunnels.lock().unwrap().active_tunnels.remove(&id);
    }

    pub fn record_allowed(&self) {
        self.allowed.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_blocked(&self, reason: String) {
        self.blocked.fetch_add(1, Ordering::Relaxed);
        *self.last_blocked.lock().unwrap() = Some(reason);
    }

    pub fn status_json(&self) -> Value {
        let policy = self.policy();
        let (account_id, route_id, pin_mode) = match &policy {
            GatewayPolicy::Direct => (Value::Null, Value::Null, "off"),
            GatewayPolicy::Route { route_id, strict_pin, account_id } => (
                account_id.as_ref().map(|s| Value::String(s.clone())).unwrap_or(Value::Null),
                Value::String(route_id.clone()),
                if *strict_pin { "strict_pin" } else { "proxy" },
            ),
        };
        let last_blocked = self.last_blocked.lock().unwrap().clone();
        json!({
            "policy": policy,
            "account_id": account_id,
            "route_id": route_id,
            "pin_mode": pin_mode,
            "connections_allowed": self.allowed.load(Ordering::Relaxed),
            "connections_blocked": self.blocked.load(Ordering::Relaxed),
            "last_blocked": last_blocked,
        })
    }
}

pub type DecisionFn = Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = UpstreamDecision> + Send>> + Send + Sync>;

/// Verify that a Unix domain socket peer belongs to the same effective UID as this daemon.
pub fn verify_peer_uid(stream: &UnixStream) -> Result<()> {
    let cred = stream.peer_cred().context("reading SO_PEERCRED")?;
    let expected = unsafe { libc::geteuid() };
    if cred.uid() != expected {
        bail!("rejected Unix socket peer UID {} (expected {expected})", cred.uid());
    }
    Ok(())
}

/// Start the fail-closed SOCKS5 + HTTP CONNECT gateway on `socket_path` (explicit mode 0600).
pub async fn serve(socket_path: &Path, state: Arc<GatewayState>, decide: DecisionFn) -> Result<()> {
    if let Some(parent) = socket_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let _ = std::fs::remove_file(socket_path);
    let listener = UnixListener::bind(socket_path).with_context(|| format!("binding gateway socket {}", socket_path.display()))?;
    std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("setting 0600 on {}", socket_path.display()))?;
    serve_listener(listener, state, decide).await
}

pub async fn serve_listener(listener: UnixListener, state: Arc<GatewayState>, decide: DecisionFn) -> Result<()> {
    loop {
        let (stream, _) = listener.accept().await?;
        if let Err(e) = verify_peer_uid(&stream) {
            state.record_blocked(format!("{e:#}"));
            continue;
        }
        let state = state.clone();
        let decide = decide.clone();
        let task = tokio::spawn(async move {
            if let Err(e) = handle_client(stream, state, decide).await {
                tracing::debug!("gateway session closed: {e:#}");
            }
        });
        drop(task);
    }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Strict RFC 1035/1123 ASCII hostname validation blocking CRLF, NUL, whitespace, and colon injection.
pub fn validate_domain_host(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_')
}

/// Returns true iff `ip` is a public global unicast address safe for HostRoute/HTTP-proxy fetches.
/// Matches `PackUrlValidator.classifyAddress`: blocks loopback, RFC1918, CGNAT, link-local,
/// benchmark, IETF protocol assignments (`192.0.0.0/24`, `192.88.99.0/24`), IPv4-mapped/compatible
/// IPv6, NAT64 (`64:ff9b::/96`, `64:ff9b:1::/48`), site-local (`fec0::/10`), Teredo, 6to4, and ULA.
pub fn is_public_unicast_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            let cgnat = o[0] == 100 && (o[1] & 0xC0) == 64;
            let ietf = o[0] == 192 && o[1] == 0 && o[2] == 0;
            let sixtofour_relay = o[0] == 192 && o[1] == 88 && o[2] == 99;
            let bench = o[0] == 198 && (o[1] == 18 || o[1] == 19);
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || v4.is_multicast()
                || o[0] == 0
                || o[0] >= 240
                || cgnat
                || ietf
                || sixtofour_relay
                || bench)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_unicast_ip(IpAddr::V4(v4));
            }
            let seg = v6.segments();
            // Require IANA Global Unicast (2000::/3). Automatically rejects ::/96, ::ffff:0:0/96,
            // NAT64 (64:ff9b::/96, 64:ff9b:1::/48), 100::/64, fc00::/7, fe80::/10, fec0::/10, ff00::/8.
            if (seg[0] & 0xe000) != 0x2000 {
                return false;
            }
            let ietf_2001 = seg[0] == 0x2001 && (seg[1] & 0xfe00) == 0x0000;
            let doc_2001 = seg[0] == 0x2001 && seg[1] == 0x0db8;
            let sixtofour = seg[0] == 0x2002;
            !(ietf_2001 || doc_2001 || sixtofour)
        }
    }
}

async fn handle_client(mut client: UnixStream, state: Arc<GatewayState>, decide: DecisionFn) -> Result<()> {
    let mut first = [0u8; 1];
    timeout(HANDSHAKE_TIMEOUT, client.read_exact(&mut first)).await.context("gateway greeting timeout")??;
    if first[0] == 0x05 {
        handle_socks5(client, state, decide).await
    } else {
        handle_http_proxy(client, first[0], state, decide).await
    }
}

async fn handle_socks5(mut client: UnixStream, state: Arc<GatewayState>, decide: DecisionFn) -> Result<()> {
    // 1. SOCKS5 method negotiation (first byte 0x05 already read).
    let mut nmethods = [0u8; 1];
    timeout(HANDSHAKE_TIMEOUT, client.read_exact(&mut nmethods)).await.context("SOCKS5 nmethods timeout")??;
    let mut methods = vec![0u8; nmethods[0] as usize];
    timeout(HANDSHAKE_TIMEOUT, client.read_exact(&mut methods)).await.context("SOCKS5 methods timeout")??;
    if !methods.contains(&0x02) {
        let _ = client.write_all(&[0x05, 0xFF]).await;
        state.record_blocked("SOCKS5 client did not offer username/password auth".into());
        bail!("client did not offer SOCKS5 auth method 0x02");
    }
    client.write_all(&[0x05, 0x02]).await?;

    // 2. RFC 1929 Username/Password authentication (password MUST equal daemon gateway_token).
    let (selector, valid) = timeout(HANDSHAKE_TIMEOUT, async {
        let mut auth_ver = [0u8; 1];
        client.read_exact(&mut auth_ver).await?;
        if auth_ver[0] != 0x01 {
            return Ok::<_, std::io::Error>((String::new(), false));
        }
        let mut ulen = [0u8; 1];
        client.read_exact(&mut ulen).await?;
        let mut uname = vec![0u8; ulen[0] as usize];
        client.read_exact(&mut uname).await?;
        let mut plen = [0u8; 1];
        client.read_exact(&mut plen).await?;
        let mut pass = vec![0u8; plen[0] as usize];
        client.read_exact(&mut pass).await?;
        let ok = !state.token.is_empty() && ct_eq(&pass, state.token.as_bytes());
        Ok((String::from_utf8_lossy(&uname).into_owned(), ok))
    })
    .await
    .context("SOCKS5 auth timeout")??;
    if !valid {
        let _ = client.write_all(&[0x01, 0x01]).await;
        state.record_blocked("gateway authentication failed".into());
        crate::ipc::emit_if_ready("gateway", json!({"event": "blocked", "reason": "invalid gateway token"}));
        bail!("invalid gateway token");
    }
    client.write_all(&[0x01, 0x00]).await?;

    // 3. SOCKS5 CONNECT request.
    let target = match timeout(HANDSHAKE_TIMEOUT, read_socks5_request(&mut client)).await {
        Ok(Ok(t)) => t,
        Ok(Err((rep, msg))) => {
            let _ = write_socks5_reply(&mut client, rep).await;
            bail!("{msg}");
        }
        Err(_) => bail!("SOCKS5 request timeout"),
    };

    // 4. Fail-closed policy & route check, snapshotting policy_gen so in-flight dials cannot survive policy switch.
    let pgen = state.policy_gen();
    let is_pack_selector = selector.eq_ignore_ascii_case("pack") || selector.starts_with("pack:");
    let upstream = match dial_authorized(&selector, &target, is_pack_selector, pgen, &state, &decide).await {
        Ok(s) => s,
        Err((rep, reason)) => {
            let _ = write_socks5_reply(&mut client, rep).await;
            bail!("{reason}");
        }
    };
    if state.policy_gen() != pgen {
        let _ = write_socks5_reply(&mut client, 0x02).await;
        bail!("gateway policy changed during dial");
    }

    let _ = upstream.set_nodelay(true);
    state.record_allowed();
    write_socks5_reply(&mut client, 0x00).await?;

    // 5. Tracked bidirectional stream tunnel (aborted immediately if gateway policy changes).
    run_tracked_tunnel(state, pgen, client, upstream).await
}

/// Authenticated HTTP CONNECT & single-request HTTP proxy mode for OpenJDK `Proxy.Type.HTTP` (zero local DNS!).
/// Requires RFC 7616 Digest (SHA-256), RFC 2617 Digest (MD5), Basic, or Bearer `Proxy-Authorization`
/// proving knowledge of `state.token`, and unconditionally enforces public-unicast SSRF filtering
/// on `HostRoute` and `Direct` regardless of OpenJDK's `(host, port)`-only `AuthCache`.
async fn handle_http_proxy(
    mut client: UnixStream,
    first_byte: u8,
    state: Arc<GatewayState>,
    decide: DecisionFn,
) -> Result<()> {
    let mut initial = Some(vec![first_byte]);

    // Allow up to 2 requests on this connection (unauthenticated -> 407 challenge -> authenticated retry).
    for attempt in 0..2 {
        let raw_hdr = match read_http_header(&mut client, initial.take()).await {
            Ok(Some(h)) => h,
            Ok(None) => return Ok(()),
            Err(e) => {
                let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n").await;
                return Err(e);
            }
        };
        let hdr_str = String::from_utf8_lossy(&raw_hdr);
        let mut lines = hdr_str.split("\r\n");
        let req_line = lines.next().unwrap_or_default();
        if req_line.contains('\r') || req_line.contains('\n') {
            let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            bail!("bare CR/LF in HTTP proxy request line");
        }
        let mut parts = req_line.split(' ');
        let method = parts.next().unwrap_or_default();
        let uri = parts.next().unwrap_or_default();
        let ver = parts.next().unwrap_or_default();
        if method.is_empty()
            || !method.bytes().all(is_http_tchar)
            || uri.is_empty()
            || parts.next().is_some()
            || !matches!(ver, "HTTP/1.0" | "HTTP/1.1")
        {
            let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            bail!("malformed HTTP proxy request line");
        }

        let mut proxy_auth: Option<&str> = None;
        let mut content_length: Option<u64> = None;
        let mut has_transfer_encoding = false;
        let mut has_chunked = false;
        let mut has_expect = false;
        let mut req_conn_tokens: HashSet<String> = HashSet::new();
        for line in lines {
            if line.is_empty() {
                break;
            }
            if line.contains('\r') || line.contains('\n') {
                let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                bail!("bare CR/LF in HTTP proxy header line");
            }
            let Some((k, v)) = line.split_once(':') else {
                let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                bail!("malformed HTTP proxy header line");
            };
            if k.is_empty() || k.bytes().any(|b| b <= 0x20 || b >= 0x7f) {
                let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                bail!("invalid HTTP proxy header name");
            }
            let kl = k.to_ascii_lowercase();
            let vt = v.trim();
            if kl == "proxy-authorization" {
                proxy_auth = Some(vt);
            } else if kl == "content-length" {
                let Some(parsed_cl) = parse_strict_content_length(vt) else {
                    let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    bail!("malformed Content-Length header");
                };
                if let Some(prev) = content_length
                    && prev != parsed_cl
                {
                    let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    bail!("conflicting duplicate Content-Length headers");
                }
                content_length = Some(parsed_cl);
            } else if kl == "transfer-encoding" {
                has_transfer_encoding = true;
                if vt.to_ascii_lowercase().contains("chunked") {
                    has_chunked = true;
                }
            } else if kl == "expect" && !vt.is_empty() {
                has_expect = true;
            } else if kl == "connection" || kl == "proxy-connection" {
                for tok in vt.split(',') {
                    let t = tok.trim().to_ascii_lowercase();
                    if !t.is_empty() {
                        req_conn_tokens.insert(t);
                    }
                }
            }
        }
        if has_transfer_encoding && content_length.is_some() {
            let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            bail!("both Transfer-Encoding and Content-Length present");
        }
        let content_length_val = content_length.unwrap_or(0);
        let has_unread_body = content_length_val > 0 || has_transfer_encoding;

        let authed_selector = proxy_auth.and_then(|val| verify_http_proxy_auth_state(val, method, uri, &state));
        let Some(selector) = authed_selector else {
            if attempt == 0 {
                let nonce = state.digest.lock().unwrap().current_nonce();
                let conn_hdr = if has_unread_body { "close" } else { "keep-alive" };
                let resp = format!(
                    "HTTP/1.1 407 Proxy Authentication Required\r\n\
                     Proxy-Authenticate: Digest realm=\"{DIGEST_REALM}\", nonce=\"{nonce}\", qop=\"auth\", algorithm=SHA-256\r\n\
                     Content-Length: 0\r\n\
                     Connection: {conn_hdr}\r\n\r\n"
                );
                client.write_all(resp.as_bytes()).await?;
                if has_unread_body {
                    if proxy_auth.is_some() {
                        state.record_blocked("HTTP proxy authentication failed".into());
                    }
                    let _ = client.shutdown().await;
                    return Ok(());
                }
                continue;
            }
            state.record_blocked("HTTP proxy authentication failed".into());
            let _ = client
                .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
            bail!("HTTP proxy authentication failed");
        };

        let pgen = state.policy_gen();
        if method.eq_ignore_ascii_case("CONNECT") {
            if has_unread_body {
                let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                bail!("CONNECT request must not carry a body");
            }
            let target = match parse_authority_target(uri, 443) {
                Ok(t) => t,
                Err(e) => {
                    let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    return Err(e);
                }
            };
            // Always enforce public-unicast SSRF filtering for HTTP CONNECT on HostRoute/Direct.
            let upstream = match dial_authorized(&selector, &target, true, pgen, &state, &decide).await {
                Ok(s) => s,
                Err((rep, reason)) => {
                    let status = if rep == 0x02 { "403 Forbidden" } else { "502 Bad Gateway" };
                    let _ = client
                        .write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes())
                        .await;
                    bail!("{reason}");
                }
            };
            if state.policy_gen() != pgen {
                let _ = client.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                bail!("gateway policy changed during CONNECT dial");
            }
            let _ = upstream.set_nodelay(true);
            state.record_allowed();
            client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await?;
            return run_tracked_tunnel(state, pgen, client, upstream).await;
        }

        // Plain HTTP proxy request (e.g., GET http://host:port/path HTTP/1.1):
        // Enforce http:// scheme, strip hop-by-hop + Proxy-Authorization headers, force Connection: close
        // in BOTH directions, and never forward a second pipelined/keep-alive request to upstream.
        if has_transfer_encoding {
            let status = if has_chunked { "501 Not Implemented" } else { "400 Bad Request" };
            let _ = client
                .write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes())
                .await;
            bail!("Transfer-Encoding plain HTTP proxy requests are not supported");
        }
        if has_expect {
            let _ = client
                .write_all(b"HTTP/1.1 417 Expectation Failed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
            bail!("Expect header not supported on plain HTTP proxy");
        }
        let parsed = match url::Url::parse(uri) {
            Ok(u) if u.scheme().eq_ignore_ascii_case("http") => u,
            _ => {
                let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                bail!("invalid plain HTTP proxy URI {uri:?}");
            }
        };
        let host = parsed.host_str().context("HTTP proxy URI missing host")?;
        let port = parsed.port_or_known_default().unwrap_or(80);
        let target = parse_host_and_port(host, port)?;
        // Always enforce public-unicast SSRF filtering for plain HTTP proxy on HostRoute/Direct.
        let upstream = match dial_authorized(&selector, &target, true, pgen, &state, &decide).await {
            Ok(s) => s,
            Err((rep, reason)) => {
                let status = if rep == 0x02 { "403 Forbidden" } else { "502 Bad Gateway" };
                let _ = client
                    .write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes())
                    .await;
                bail!("{reason}");
            }
        };
        if state.policy_gen() != pgen {
            let _ = client.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            bail!("gateway policy changed during HTTP dial");
        }
        let _ = upstream.set_nodelay(true);
        state.record_allowed();

        let path_q = match parsed.query() {
            Some(q) => format!("{}?{q}", parsed.path()),
            None => parsed.path().to_string(),
        };
        let mut rebuilt = format!("{method} {path_q} HTTP/1.1\r\n");
        let mut has_host = false;
        for line in hdr_str.split("\r\n").skip(1) {
            if line.is_empty() {
                break;
            }
            if let Some((k, _)) = line.split_once(':') {
                let kl = k.to_ascii_lowercase();
                if matches!(
                    kl.as_str(),
                    "proxy-authorization" | "proxy-connection" | "connection" | "keep-alive" | "te" | "trailer" | "upgrade" | "expect"
                ) || (req_conn_tokens.contains(&kl) && kl != "host" && kl != "content-length")
                {
                    continue;
                }
                if kl == "host" {
                    has_host = true;
                }
            }
            rebuilt.push_str(line);
            rebuilt.push_str("\r\n");
        }
        if !has_host {
            rebuilt.push_str(&format!("Host: {}\r\n", target.host_port()));
        }
        rebuilt.push_str("Connection: close\r\n\r\n");

        return run_tracked_single_http_exchange(state, pgen, client, upstream, rebuilt, content_length_val).await;
    }
    Ok(())
}

fn is_http_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
        )
}

fn parse_strict_content_length(raw: &str) -> Option<u64> {
    let mut value: Option<u64> = None;
    for part in raw.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let parsed = trimmed.parse::<u64>().ok()?;
        if let Some(prev) = value
            && prev != parsed
        {
            return None;
        }
        value = Some(parsed);
    }
    value
}

fn parse_http_status_code(status_line: &str) -> Option<u16> {
    let mut parts = status_line.split(' ');
    let ver = parts.next()?;
    if !ver.starts_with("HTTP/") {
        return None;
    }
    let code = parts.next()?;
    if code.len() != 3 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    code.parse::<u16>().ok()
}

async fn run_tracked_single_http_exchange(
    state: Arc<GatewayState>,
    expected_gen: u64,
    mut client: UnixStream,
    mut upstream: TcpStream,
    req_header: String,
    req_content_length: u64,
) -> Result<()> {
    let relay = tokio::spawn(async move {
        if upstream.write_all(req_header.as_bytes()).await.is_err() {
            return;
        }
        if req_content_length > 0 {
            let mut limited = (&mut client).take(req_content_length);
            match tokio::io::copy(&mut limited, &mut upstream).await {
                Ok(n) if n == req_content_length => {}
                _ => return,
            }
        }
        // Half-close write side to upstream immediately so NO subsequent keep-alive/pipelined
        // request (or Proxy-Authorization header) can ever reach the remote origin server.
        let _ = upstream.shutdown().await;

        let mut interim_count = 0usize;
        let final_resp_raw = loop {
            let Ok(Some(resp_raw)) = read_http_header_async(&mut upstream, None).await else {
                return;
            };
            let resp_str = String::from_utf8_lossy(&resp_raw);
            let Some(status_line) = resp_str.split("\r\n").next() else {
                return;
            };
            let Some(code) = parse_http_status_code(status_line) else {
                let _ = client
                    .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
                let _ = client.shutdown().await;
                return;
            };
            if (100..200).contains(&code) {
                if code == 101 || interim_count >= MAX_INTERIM_RESPONSES {
                    let _ = client
                        .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    let _ = client.shutdown().await;
                    return;
                }
                interim_count += 1;
                if client.write_all(&resp_raw).await.is_err() {
                    return;
                }
                continue;
            }
            if code == 407 {
                // Never forward an origin-generated 407 Proxy Authentication Required challenge
                // (prevents origin-induced Digest->Basic downgrade prompts on the local gateway port).
                let _ = client
                    .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
                let _ = client.shutdown().await;
                return;
            }
            break resp_raw;
        };

        let resp_str = String::from_utf8_lossy(&final_resp_raw);
        let mut lines = resp_str.split("\r\n");
        let Some(status_line) = lines.next() else {
            return;
        };
        let header_lines: Vec<&str> = lines.take_while(|l| !l.is_empty()).collect();
        let mut resp_conn_tokens: HashSet<String> = HashSet::new();
        for line in &header_lines {
            if let Some((k, v)) = line.split_once(':') {
                let kl = k.trim().to_ascii_lowercase();
                if kl == "connection" || kl == "proxy-connection" {
                    for tok in v.split(',') {
                        let t = tok.trim().to_ascii_lowercase();
                        if !t.is_empty() {
                            resp_conn_tokens.insert(t);
                        }
                    }
                }
            }
        }
        let mut out_hdr = format!("{status_line}\r\n");
        for line in header_lines {
            if let Some((k, _)) = line.split_once(':') {
                let kl = k.trim().to_ascii_lowercase();
                if matches!(
                    kl.as_str(),
                    "connection" | "keep-alive" | "proxy-connection" | "proxy-authenticate" | "upgrade" | "te" | "trailer"
                )
                    || (resp_conn_tokens.contains(&kl) && kl != "transfer-encoding" && kl != "content-length")
                {
                    continue;
                }
            }
            out_hdr.push_str(line);
            out_hdr.push_str("\r\n");
        }
        out_hdr.push_str("Connection: close\r\n\r\n");
        if client.write_all(out_hdr.as_bytes()).await.is_err() {
            return;
        }
        let _ = tokio::io::copy(&mut upstream, &mut client).await;
        let _ = client.shutdown().await;
    });
    let Some(tid) = state.register_tunnel_if_gen(expected_gen, relay.abort_handle()) else {
        let _ = relay.await;
        bail!("gateway policy changed before HTTP exchange registered");
    };
    let _ = relay.await;
    state.unregister_tunnel(tid);
    Ok(())
}

async fn read_http_header(client: &mut UnixStream, seed: Option<Vec<u8>>) -> Result<Option<Vec<u8>>> {
    read_http_header_async(client, seed).await
}

async fn read_http_header_async<R: AsyncRead + Unpin>(stream: &mut R, seed: Option<Vec<u8>>) -> Result<Option<Vec<u8>>> {
    let mut buf = seed.unwrap_or_default();
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if buf.len() >= MAX_HTTP_HEADER {
            bail!("HTTP header exceeded {MAX_HTTP_HEADER} bytes");
        }
        let n = timeout_at(deadline, stream.read(&mut byte)).await.context("HTTP header timeout")??;
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            bail!("unexpected EOF reading HTTP header");
        }
        buf.push(byte[0]);
    }
    Ok(Some(buf))
}

fn parse_authority_target(authority: &str, default_port: u16) -> Result<TargetAddr> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (v6_str, port_part) = rest.split_once(']').context("invalid IPv6 authority")?;
        let port = if port_part.is_empty() {
            default_port
        } else if let Some(p) = port_part.strip_prefix(':') {
            p.parse::<u16>().context("invalid port")?
        } else {
            bail!("unexpected trailing characters in IPv6 authority {authority:?}");
        };
        let ip: Ipv6Addr = v6_str.parse().context("invalid IPv6 literal")?;
        return Ok(TargetAddr::Ip(IpAddr::V6(ip), port));
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().context("invalid port")?),
        None => (authority, default_port),
    };
    parse_host_and_port(host, port)
}

fn parse_host_and_port(host: &str, port: u16) -> Result<TargetAddr> {
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        return Ok(TargetAddr::Ip(ip, port));
    }
    if !validate_domain_host(host) {
        bail!("invalid destination hostname");
    }
    Ok(TargetAddr::Domain(host.to_string(), port))
}

async fn dial_authorized(
    selector: &str,
    target: &TargetAddr,
    enforce_public_unicast: bool,
    expected_gen: u64,
    state: &GatewayState,
    decide: &DecisionFn,
) -> std::result::Result<TcpStream, (u8, String)> {
    let decision = decide(selector.to_string()).await;
    // Re-check policy generation BEFORE initiating any upstream DNS lookup or TCP SYN (`A-R8-M4`).
    if state.policy_gen() != expected_gen {
        let reason = "gateway policy changed during route authorization".to_string();
        state.record_blocked(reason.clone());
        crate::ipc::emit_if_ready(
            "gateway",
            json!({"event": "blocked", "selector": selector, "target": target.host_port(), "reason": reason}),
        );
        return Err((0x02, format!("gateway denied connection: {reason}")));
    }
    match decision {
        UpstreamDecision::Deny { reason } => {
            state.record_blocked(reason.clone());
            crate::ipc::emit_if_ready(
                "gateway",
                json!({"event": "blocked", "selector": selector, "target": target.host_port(), "reason": reason}),
            );
            Err((0x02, format!("gateway denied connection: {reason}")))
        }
        UpstreamDecision::Direct => dial_direct(target, enforce_public_unicast).await.map_err(|e| {
            let msg = format!("{e:#}");
            let rep = if msg.contains("blocked non-public") { 0x02 } else { 0x04 };
            let reason = format!("direct dial to {} failed: {msg}", target.host_port());
            state.record_blocked(reason.clone());
            (rep, reason)
        }),
        UpstreamDecision::HostRoute { route_id } => dial_direct(target, enforce_public_unicast).await.map_err(|e| {
            let msg = format!("{e:#}");
            let rep = if msg.contains("blocked non-public") { 0x02 } else { 0x04 };
            let reason = format!("host route {route_id} dial to {} failed: {msg}", target.host_port());
            state.record_blocked(reason.clone());
            (rep, reason)
        }),
        UpstreamDecision::Proxy { route_id, proxy, resolved } => dial_via_proxy(&proxy, resolved, target).await.map_err(|e| {
            let reason = format!("route {route_id} upstream proxy ({}) failed: {e:#}", proxy.redacted_url());
            state.record_blocked(reason.clone());
            crate::ipc::emit_if_ready(
                "gateway",
                json!({"event": "blocked", "route": route_id, "target": target.host_port(), "reason": reason}),
            );
            (0x05, reason)
        }),
    }
}

async fn run_tracked_tunnel(state: Arc<GatewayState>, expected_gen: u64, mut client: UnixStream, mut upstream: TcpStream) -> Result<()> {
    let relay = tokio::spawn(async move {
        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    });
    let Some(tid) = state.register_tunnel_if_gen(expected_gen, relay.abort_handle()) else {
        let _ = relay.await;
        bail!("gateway policy changed before tunnel registered");
    };
    let _ = relay.await;
    state.unregister_tunnel(tid);
    Ok(())
}

async fn read_socks5_request<R: AsyncRead + Unpin>(r: &mut R) -> std::result::Result<TargetAddr, (u8, String)> {
    let mut hdr = [0u8; 4];
    r.read_exact(&mut hdr).await.map_err(|e| (0x01, format!("reading SOCKS5 header: {e}")))?;
    if hdr[0] != 0x05 {
        return Err((0x01, format!("bad SOCKS5 request version {}", hdr[0])));
    }
    if hdr[1] != 0x01 {
        return Err((0x07, format!("unsupported SOCKS5 command {}", hdr[1])));
    }
    let target = match hdr[3] {
        0x01 => {
            let mut b = [0u8; 6];
            r.read_exact(&mut b).await.map_err(|e| (0x01, format!("reading IPv4 addr: {e}")))?;
            let ip = IpAddr::V4(Ipv4Addr::new(b[0], b[1], b[2], b[3]));
            let port = u16::from_be_bytes([b[4], b[5]]);
            TargetAddr::Ip(ip, port)
        }
        0x03 => {
            let mut len = [0u8; 1];
            r.read_exact(&mut len).await.map_err(|e| (0x01, format!("reading domain length: {e}")))?;
            let n = len[0] as usize;
            if n == 0 {
                return Err((0x01, "empty SOCKS5 domain".into()));
            }
            let mut buf = vec![0u8; n + 2];
            r.read_exact(&mut buf).await.map_err(|e| (0x01, format!("reading domain addr: {e}")))?;
            let host = String::from_utf8(buf[..n].to_vec()).map_err(|_| (0x01, "non-UTF8 SOCKS5 domain".into()))?;
            if !validate_domain_host(&host) {
                return Err((0x02, "invalid SOCKS5 domain characters".into()));
            }
            let port = u16::from_be_bytes([buf[n], buf[n + 1]]);
            TargetAddr::Domain(host, port)
        }
        0x04 => {
            let mut b = [0u8; 18];
            r.read_exact(&mut b).await.map_err(|e| (0x01, format!("reading IPv6 addr: {e}")))?;
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&b[..16]);
            let ip = IpAddr::V6(Ipv6Addr::from(octets));
            let port = u16::from_be_bytes([b[16], b[17]]);
            TargetAddr::Ip(ip, port)
        }
        other => return Err((0x08, format!("unsupported SOCKS5 ATYP {other}"))),
    };
    Ok(target)
}

async fn write_socks5_reply<W: AsyncWrite + Unpin>(w: &mut W, rep: u8) -> std::io::Result<()> {
    w.write_all(&[0x05, rep, 0x00, 0x01, 0, 0, 0, 0, 0, 0]).await
}

async fn dial_direct(target: &TargetAddr, enforce_public_unicast: bool) -> Result<TcpStream> {
    if enforce_public_unicast {
        let addrs: Vec<SocketAddr> = match target {
            TargetAddr::Ip(ip, port) => {
                if !is_public_unicast_ip(*ip) {
                    bail!("blocked non-public IP {ip} for resource pack fetch");
                }
                vec![SocketAddr::new(*ip, *port)]
            }
            TargetAddr::Domain(host, port) => {
                let resolved: Vec<SocketAddr> = timeout(CONNECT_TIMEOUT, tokio::net::lookup_host((host.as_str(), *port)))
                    .await
                    .context("host route DNS lookup timeout")??
                    .collect();
                if resolved.is_empty() {
                    bail!("DNS returned no addresses for {host}");
                }
                for sa in &resolved {
                    if !is_public_unicast_ip(sa.ip()) {
                        bail!("blocked non-public resolved IP {} for resource pack host {host}", sa.ip());
                    }
                }
                resolved
            }
        };
        let mut last_err = None;
        for sa in addrs {
            match timeout(CONNECT_TIMEOUT, TcpStream::connect(sa)).await {
                Ok(Ok(s)) => return Ok(s),
                Ok(Err(e)) => last_err = Some(anyhow::Error::from(e)),
                Err(_) => last_err = Some(anyhow::anyhow!("direct dial timeout")),
            }
        }
        return Err(last_err.unwrap_or_else(|| anyhow::anyhow!("failed dialing {target:?}")));
    }

    let stream = match target {
        TargetAddr::Ip(ip, port) => timeout(CONNECT_TIMEOUT, TcpStream::connect(SocketAddr::new(*ip, *port))).await.context("direct dial timeout")??,
        TargetAddr::Domain(host, port) => timeout(CONNECT_TIMEOUT, TcpStream::connect((host.as_str(), *port))).await.context("direct dial timeout")??,
    };
    Ok(stream)
}

pub(crate) async fn dial_via_proxy(proxy: &ParsedProxy, resolved: Option<SocketAddr>, target: &TargetAddr) -> Result<TcpStream> {
    let mut stream = match resolved {
        Some(addr) => timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await.context("upstream proxy connect timeout")??,
        None => timeout(CONNECT_TIMEOUT, TcpStream::connect(proxy.host_port())).await.context("upstream proxy connect timeout")??,
    };
    let _ = stream.set_nodelay(true);
    match proxy.scheme {
        ProxyScheme::Socks5 => handshake_upstream_socks5(&mut stream, proxy, target).await?,
        ProxyScheme::Socks4 => handshake_upstream_socks4(&mut stream, proxy, target).await?,
        ProxyScheme::Http => handshake_upstream_http_connect(&mut stream, proxy, target).await?,
    }
    Ok(stream)
}

async fn handshake_upstream_socks5(stream: &mut TcpStream, proxy: &ParsedProxy, target: &TargetAddr) -> Result<()> {
    let has_auth = proxy.username.is_some();
    if has_auth {
        stream.write_all(&[0x05, 0x02, 0x00, 0x02]).await?;
    } else {
        stream.write_all(&[0x05, 0x01, 0x00]).await?;
    }
    let mut greet = [0u8; 2];
    timeout(HANDSHAKE_TIMEOUT, stream.read_exact(&mut greet)).await.context("upstream SOCKS5 greeting timeout")??;
    if greet[0] != 0x05 {
        bail!("upstream proxy returned invalid SOCKS version {}", greet[0]);
    }
    match greet[1] {
        0x00 => {}
        0x02 if has_auth => {
            let user = proxy.username.as_deref().unwrap_or_default().as_bytes();
            let pass = proxy.password.as_deref().unwrap_or_default().as_bytes();
            if user.len() > 255 || pass.len() > 255 {
                bail!("upstream SOCKS5 credentials exceed 255 bytes");
            }
            let mut pkt = Vec::with_capacity(3 + user.len() + pass.len());
            pkt.push(0x01);
            pkt.push(user.len() as u8);
            pkt.extend_from_slice(user);
            pkt.push(pass.len() as u8);
            pkt.extend_from_slice(pass);
            stream.write_all(&pkt).await?;
            let mut resp = [0u8; 2];
            timeout(HANDSHAKE_TIMEOUT, stream.read_exact(&mut resp)).await.context("upstream SOCKS5 auth timeout")??;
            if resp[0] != 0x01 || resp[1] != 0x00 {
                bail!("upstream SOCKS5 authentication refused (status {})", resp[1]);
            }
        }
        other => bail!("upstream SOCKS5 selected unsupported auth method {other:#x}"),
    }

    let mut req = Vec::with_capacity(32);
    req.extend_from_slice(&[0x05, 0x01, 0x00]);
    match target {
        TargetAddr::Ip(IpAddr::V4(v4), port) => {
            req.push(0x01);
            req.extend_from_slice(&v4.octets());
            req.extend_from_slice(&port.to_be_bytes());
        }
        TargetAddr::Domain(host, port) => {
            let b = host.as_bytes();
            if b.is_empty() || b.len() > 255 {
                bail!("invalid domain length {}", b.len());
            }
            req.push(0x03);
            req.push(b.len() as u8);
            req.extend_from_slice(b);
            req.extend_from_slice(&port.to_be_bytes());
        }
        TargetAddr::Ip(IpAddr::V6(v6), port) => {
            req.push(0x04);
            req.extend_from_slice(&v6.octets());
            req.extend_from_slice(&port.to_be_bytes());
        }
    }
    stream.write_all(&req).await?;

    let mut hdr = [0u8; 4];
    timeout(CONNECT_TIMEOUT, stream.read_exact(&mut hdr)).await.context("upstream SOCKS5 connect timeout")??;
    if hdr[0] != 0x05 || hdr[1] != 0x00 {
        bail!("upstream SOCKS5 CONNECT failed (ver={}, rep={:#x})", hdr[0], hdr[1]);
    }
    let skip = match hdr[3] {
        0x01 => 4 + 2,
        0x04 => 16 + 2,
        0x03 => {
            let mut l = [0u8; 1];
            timeout(CONNECT_TIMEOUT, stream.read_exact(&mut l)).await.context("upstream SOCKS5 bind domain len")??;
            l[0] as usize + 2
        }
        other => bail!("upstream SOCKS5 invalid bind ATYP {other:#x}"),
    };
    let mut discard = vec![0u8; skip];
    timeout(CONNECT_TIMEOUT, stream.read_exact(&mut discard)).await.context("upstream SOCKS5 bind addr")??;
    Ok(())
}

async fn handshake_upstream_socks4(stream: &mut TcpStream, proxy: &ParsedProxy, target: &TargetAddr) -> Result<()> {
    let user = proxy.username.as_deref().unwrap_or_default().as_bytes();
    if user.contains(&0) {
        bail!("upstream SOCKS4 username contains NUL byte");
    }
    let mut pkt = Vec::with_capacity(16 + user.len());
    match target {
        TargetAddr::Ip(IpAddr::V4(v4), port) => {
            pkt.extend_from_slice(&[0x04, 0x01]);
            pkt.extend_from_slice(&port.to_be_bytes());
            pkt.extend_from_slice(&v4.octets());
            pkt.extend_from_slice(user);
            pkt.push(0x00);
        }
        TargetAddr::Domain(host, port) => {
            if !validate_domain_host(host) {
                bail!("invalid domain for SOCKS4a");
            }
            pkt.extend_from_slice(&[0x04, 0x01]);
            pkt.extend_from_slice(&port.to_be_bytes());
            pkt.extend_from_slice(&[0, 0, 0, 1]);
            pkt.extend_from_slice(user);
            pkt.push(0x00);
            pkt.extend_from_slice(host.as_bytes());
            pkt.push(0x00);
        }
        TargetAddr::Ip(IpAddr::V6(_), _) => bail!("SOCKS4 does not support IPv6 targets"),
    }
    stream.write_all(&pkt).await?;
    let mut resp = [0u8; 8];
    timeout(CONNECT_TIMEOUT, stream.read_exact(&mut resp)).await.context("upstream SOCKS4 connect timeout")??;
    if resp[0] != 0x00 || resp[1] != 0x5A {
        bail!("upstream SOCKS4 CONNECT refused (status={:#x})", resp[1]);
    }
    Ok(())
}

async fn handshake_upstream_http_connect(stream: &mut TcpStream, proxy: &ParsedProxy, target: &TargetAddr) -> Result<()> {
    if let TargetAddr::Domain(host, _) = target
        && !validate_domain_host(host)
    {
        bail!("invalid destination host for HTTP CONNECT");
    }
    let dest = target.host_port();
    let mut req = format!("CONNECT {dest} HTTP/1.1\r\nHost: {dest}\r\n");
    if let Some(user) = &proxy.username {
        let creds = format!("{user}:{}", proxy.password.as_deref().unwrap_or_default());
        let encoded = base64::engine::general_purpose::STANDARD.encode(creds.as_bytes());
        req.push_str(&format!("Proxy-Authorization: Basic {encoded}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await?;

    let deadline = Instant::now() + CONNECT_TIMEOUT;
    let mut buf = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if buf.len() >= MAX_HTTP_HEADER {
            bail!("upstream HTTP CONNECT header exceeded {MAX_HTTP_HEADER} bytes");
        }
        timeout_at(deadline, stream.read_exact(&mut byte)).await.context("upstream HTTP CONNECT timeout")??;
        buf.push(byte[0]);
    }
    let header = String::from_utf8_lossy(&buf);
    let status_line = header.lines().next().unwrap_or_default();
    let code = status_line.split_whitespace().nth(1).unwrap_or_default();
    if !code.starts_with('2') {
        bail!("upstream HTTP CONNECT refused ({status_line})");
    }
    Ok(())
}

// ---- RFC 7616 HTTP Digest (SHA-256 / MD5), Basic & Bearer Proxy Auth ----

fn random_nonce_hex() -> String {
    let mut buf = [0u8; 16];
    if SystemRandom::new().fill(&mut buf).is_err() {
        buf = *uuid::Uuid::new_v4().as_bytes();
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256_hex(input: &[u8]) -> String {
    digest(&SHA256, input).as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

fn digest_uri_matches(method: &str, req_uri: &str, digest_uri: &str) -> bool {
    if digest_uri == req_uri {
        return true;
    }
    if method.eq_ignore_ascii_case("CONNECT") {
        return false;
    }
    if let Ok(parsed) = url::Url::parse(req_uri) {
        let path_q = match parsed.query() {
            Some(q) => format!("{}?{q}", parsed.path()),
            None => parsed.path().to_string(),
        };
        if digest_uri == path_q || (path_q == "/" && digest_uri.is_empty()) {
            return true;
        }
    }
    false
}

fn strip_auth_scheme<'a>(header_val: &'a str, scheme: &str) -> Option<&'a str> {
    let (head, rest) = header_val.trim().split_once(' ')?;
    head.eq_ignore_ascii_case(scheme).then(|| rest.trim())
}

fn verify_http_proxy_auth_state(header_val: &str, method: &str, req_uri: &str, state: &GatewayState) -> Option<String> {
    if state.token.is_empty() {
        return None;
    }
    if let Some(tok) = strip_auth_scheme(header_val, "Bearer") {
        return (!tok.is_empty() && ct_eq(tok.as_bytes(), state.token.as_bytes())).then(|| "http".to_string());
    }
    if let Some(b64) = strip_auth_scheme(header_val, "Basic") {
        let raw = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
        let text = std::str::from_utf8(&raw).ok()?;
        let (user, pass) = text.split_once(':')?;
        return ct_eq(pass.as_bytes(), state.token.as_bytes()).then(|| user.to_string());
    }
    let rest = strip_auth_scheme(header_val, "Digest")?;
    let params = parse_digest_params(rest);
    let nonce = params.get("nonce")?;
    let qop = params.get("qop")?;
    if !qop.eq_ignore_ascii_case("auth") {
        return None;
    }
    let nc = params.get("nc")?;
    let cnonce = params.get("cnonce")?;
    if nc.is_empty() || cnonce.is_empty() || nc.len() > 64 || cnonce.len() > 256 {
        return None;
    }
    let user = verify_http_proxy_auth(header_val, method, req_uri, nonce, &state.token)?;
    if !state.digest.lock().unwrap().accept_nonce(nonce, (nc.clone(), cnonce.clone())) {
        return None;
    }
    Some(user)
}

fn verify_http_proxy_auth(header_val: &str, method: &str, req_uri: &str, expected_nonce: &str, token: &str) -> Option<String> {
    if token.is_empty() {
        return None;
    }
    if let Some(tok) = strip_auth_scheme(header_val, "Bearer") {
        return (!tok.is_empty() && ct_eq(tok.as_bytes(), token.as_bytes())).then(|| "http".to_string());
    }
    if let Some(b64) = strip_auth_scheme(header_val, "Basic") {
        let raw = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
        let text = std::str::from_utf8(&raw).ok()?;
        let (user, pass) = text.split_once(':')?;
        return ct_eq(pass.as_bytes(), token.as_bytes()).then(|| user.to_string());
    }
    let rest = strip_auth_scheme(header_val, "Digest")?;
    let params = parse_digest_params(rest);
    let username = params.get("username")?;
    let realm = params.get("realm")?;
    let nonce = params.get("nonce")?;
    let uri = params.get("uri")?;
    let response = params.get("response")?;
    let qop = params.get("qop")?;
    if !qop.eq_ignore_ascii_case("auth") {
        return None;
    }
    let nc = params.get("nc")?;
    let cnonce = params.get("cnonce")?;
    if nc.is_empty() || cnonce.is_empty() || nc.len() > 64 || cnonce.len() > 256 {
        return None;
    }
    if realm != DIGEST_REALM || !ct_eq(nonce.as_bytes(), expected_nonce.as_bytes()) {
        return None;
    }
    if !digest_uri_matches(method, req_uri, uri) {
        return None;
    }
    let alg = params.get("algorithm").map(|s| s.to_ascii_uppercase());
    let hasher: fn(&[u8]) -> String = match alg.as_deref() {
        Some("MD5") => md5_hex,
        Some("SHA-256") | Some("SHA256") | None => sha256_hex,
        _ => return None,
    };
    let ha1 = hasher(format!("{username}:{realm}:{token}").as_bytes());
    let ha2 = hasher(format!("{method}:{uri}").as_bytes());
    let expected = hasher(format!("{ha1}:{nonce}:{nc}:{cnonce}:{qop}:{ha2}").as_bytes());
    ct_eq(response.to_ascii_lowercase().as_bytes(), expected.as_bytes()).then(|| username.clone())
}

fn parse_digest_params(input: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b',' || bytes[i] == b'\t') {
            i += 1;
        }
        let k_start = i;
        while i < bytes.len() && bytes[i] != b'=' && bytes[i] != b',' {
            i += 1;
        }
        let key = input[k_start..i].trim().to_ascii_lowercase();
        if i >= bytes.len() || bytes[i] != b'=' {
            break;
        }
        i += 1;
        let val = if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let mut v = String::new();
            while i < bytes.len() && bytes[i] != b'"' {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 1;
                }
                v.push(bytes[i] as char);
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'"' {
                i += 1;
            }
            v
        } else {
            let v_start = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            input[v_start..i].trim().to_string()
        };
        if !key.is_empty() {
            out.insert(key, val);
        }
    }
    out
}

/// Pure-Rust RFC 1321 MD5 digest (used exclusively for OpenJDK RFC 2617 local HTTP proxy Digest auth).
fn md5_hex(input: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4,
        11, 16, 23, 4, 11, 16, 23, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be,
        0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
        0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c,
        0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
        0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1, 0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1,
        0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
    ];
    let mut msg = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let (mut a0, mut b0, mut c0, mut d0) = (0x67452301u32, 0xefcdab89u32, 0x98badcfeu32, 0x10325476u32);
    for chunk in msg.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for (i, w) in m.iter_mut().enumerate() {
            *w = u32::from_le_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(K[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut digest = [0u8; 16];
    digest[0..4].copy_from_slice(&a0.to_le_bytes());
    digest[4..8].copy_from_slice(&b0.to_le_bytes());
    digest[8..12].copy_from_slice(&c0.to_le_bytes());
    digest[12..16].copy_from_slice(&d0.to_le_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn md5_matches_rfc1321_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(md5_hex(b"message digest"), "f96b697d7cb7938d525a2f31aaf161d0");
    }

    #[test]
    fn domain_and_public_ip_validators_block_injections_and_ssrf() {
        assert!(validate_domain_host("play.example.com"));
        assert!(!validate_domain_host("evil.com\r\nX-Inject: 1"));
        assert!(!validate_domain_host("evil.com\0ignored"));
        assert!(!validate_domain_host("evil.com:25565"));

        assert!(!is_public_unicast_ip(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert!(!is_public_unicast_ip(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))));
        assert!(!is_public_unicast_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))));
        assert!(!is_public_unicast_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
        assert!(is_public_unicast_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
    }

    async fn socks5_client_handshake(
        s: &mut UnixStream,
        user: &str,
        pass: &str,
        target: &TargetAddr,
    ) -> Result<u8> {
        s.write_all(&[0x05, 0x01, 0x02]).await?;
        let mut m = [0u8; 2];
        s.read_exact(&mut m).await?;
        assert_eq!(m, [0x05, 0x02]);
        let mut auth = vec![0x01, user.len() as u8];
        auth.extend_from_slice(user.as_bytes());
        auth.push(pass.len() as u8);
        auth.extend_from_slice(pass.as_bytes());
        s.write_all(&auth).await?;
        let mut ar = [0u8; 2];
        s.read_exact(&mut ar).await?;
        if ar[1] != 0x00 {
            return Ok(0xFF);
        }
        let mut req = vec![0x05, 0x01, 0x00];
        match target {
            TargetAddr::Ip(IpAddr::V4(v4), port) => {
                req.push(0x01);
                req.extend_from_slice(&v4.octets());
                req.extend_from_slice(&port.to_be_bytes());
            }
            TargetAddr::Domain(h, port) => {
                req.push(0x03);
                req.push(h.len() as u8);
                req.extend_from_slice(h.as_bytes());
                req.extend_from_slice(&port.to_be_bytes());
            }
            TargetAddr::Ip(IpAddr::V6(v6), port) => {
                req.push(0x04);
                req.extend_from_slice(&v6.octets());
                req.extend_from_slice(&port.to_be_bytes());
            }
        }
        s.write_all(&req).await?;
        let mut rep = [0u8; 10];
        s.read_exact(&mut rep).await?;
        Ok(rep[1])
    }

    #[tokio::test]
    async fn gateway_rejects_bad_token_and_denies_fail_closed() {
        let dir = std::env::temp_dir().join(format!("tazzy-gw-test-{}", uuid::Uuid::new_v4()));
        let sock = dir.join("gw.sock");
        let state = Arc::new(GatewayState::new("secret-token".into()));
        let decide: DecisionFn = Arc::new(|_| Box::pin(async { UpstreamDecision::Deny { reason: "pin mismatch".into() } }));
        let state_srv = state.clone();
        let sock_srv = sock.clone();
        let srv = tokio::spawn(async move {
            let _ = serve(&sock_srv, state_srv, decide).await;
        });
        for _ in 0..50 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let mut s1 = UnixStream::connect(&sock).await.unwrap();
        let r1 = socks5_client_handshake(&mut s1, "active", "wrong-token", &TargetAddr::Domain("example.com".into(), 25565)).await.unwrap();
        assert_eq!(r1, 0xFF);

        let mut s2 = UnixStream::connect(&sock).await.unwrap();
        let r2 = socks5_client_handshake(&mut s2, "active", "secret-token", &TargetAddr::Domain("example.com".into(), 25565)).await.unwrap();
        assert_eq!(r2, 0x02);
        assert_eq!(state.blocked.load(Ordering::Relaxed), 2);

        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn gateway_http_connect_requires_digest_auth_and_tunnels() {
        let echo = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_addr = echo.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = echo.accept().await {
                let mut b = [0u8; 4];
                if s.read_exact(&mut b).await.is_ok() {
                    let _ = s.write_all(&b).await;
                }
            }
        });

        let dir = std::env::temp_dir().join(format!("tazzy-gw-http-{}", uuid::Uuid::new_v4()));
        let sock = dir.join("gw.sock");
        let state = Arc::new(GatewayState::new("tok-digest-99".into()));
        let decide: DecisionFn = Arc::new(|_| Box::pin(async { UpstreamDecision::Direct }));
        let state_srv = state.clone();
        let sock_srv = sock.clone();
        let srv = tokio::spawn(async move {
            let _ = serve(&sock_srv, state_srv, decide).await;
        });
        for _ in 0..50 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // Direct/HostRoute HTTP CONNECT to loopback MUST be blocked with 403 even with username="active" (SSRF guard).
        let mut c_ssrf = UnixStream::connect(&sock).await.unwrap();
        let uri = format!("{echo_addr}");
        c_ssrf.write_all(format!("CONNECT {uri} HTTP/1.1\r\nHost: {uri}\r\n\r\n").as_bytes()).await.unwrap();
        let hdr1 = String::from_utf8(read_http_header(&mut c_ssrf, None).await.unwrap().unwrap()).unwrap();
        assert!(hdr1.starts_with("HTTP/1.1 407"), "{hdr1}");
        let auth_hdr = hdr1.lines().find(|l| l.starts_with("Proxy-Authenticate:")).unwrap();
        let params = parse_digest_params(auth_hdr.split_once("Digest ").unwrap().1);
        assert_eq!(params.get("algorithm").map(String::as_str), Some("SHA-256"));
        let nonce = params.get("nonce").unwrap();
        let ha1 = sha256_hex(format!("active:{DIGEST_REALM}:tok-digest-99").as_bytes());
        let ha2 = sha256_hex(format!("CONNECT:{uri}").as_bytes());
        let resp_hash = sha256_hex(format!("{ha1}:{nonce}:00000001:deadbeef:auth:{ha2}").as_bytes());
        let req2 = format!(
            "CONNECT {uri} HTTP/1.1\r\nHost: {uri}\r\nProxy-Authorization: Digest username=\"active\", realm=\"{DIGEST_REALM}\", nonce=\"{nonce}\", uri=\"{uri}\", algorithm=SHA-256, qop=auth, nc=00000001, cnonce=\"deadbeef\", response=\"{resp_hash}\"\r\n\r\n"
        );
        // Verify Digest URI binding rejects mismatched URIs
        assert!(verify_http_proxy_auth(
            &format!("Digest username=\"active\", realm=\"{DIGEST_REALM}\", nonce=\"{nonce}\", uri=\"other:443\", algorithm=SHA-256, qop=auth, nc=00000001, cnonce=\"deadbeef\", response=\"{resp_hash}\""),
            "CONNECT",
            &uri,
            nonce,
            "tok-digest-99"
        ).is_none());
        // Verify MD5 fallback works when explicitly requested
        let ha1_md5 = md5_hex(format!("active:{DIGEST_REALM}:tok-digest-99").as_bytes());
        let ha2_md5 = md5_hex(format!("CONNECT:{uri}").as_bytes());
        let resp_md5 = md5_hex(format!("{ha1_md5}:{nonce}:00000001:deadbeef:auth:{ha2_md5}").as_bytes());
        assert_eq!(
            verify_http_proxy_auth(
                &format!("Digest username=\"active\", realm=\"{DIGEST_REALM}\", nonce=\"{nonce}\", uri=\"{uri}\", algorithm=MD5, qop=auth, nc=00000001, cnonce=\"deadbeef\", response=\"{resp_md5}\""),
                "CONNECT",
                &uri,
                nonce,
                "tok-digest-99"
            ).as_deref(),
            Some("active")
        );
        c_ssrf.write_all(req2.as_bytes()).await.unwrap();
        let hdr2 = String::from_utf8(read_http_header(&mut c_ssrf, None).await.unwrap().unwrap()).unwrap();
        assert!(hdr2.starts_with("HTTP/1.1 403"), "expected 403 SSRF block on direct loopback CONNECT, got: {hdr2}");

        // Verify IPv6 special-use SSRF addresses are rejected (NAT64, IPv4-compat, site-local, Teredo, 6to4)
        for bad in [
            "64:ff9b::169.254.169.254",
            "64:ff9b:1::10.0.0.1",
            "::7f00:1",
            "fec0::1",
            "2002:7f00:1::1",
            "2001::1",
            "192.0.0.1",
            "192.88.99.1",
        ] {
            assert!(!is_public_unicast_ip(bad.parse().unwrap()), "expected non-public: {bad}");
        }
        assert!(is_public_unicast_ip("2606:4700:4700::1111".parse().unwrap()));

        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = echo_addr;
    }

    #[tokio::test]
    async fn gateway_preserves_atyp3_domain_to_upstream_socks5_proxy() {
        let mock_up = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = mock_up.local_addr().unwrap();
        let seen_domain = Arc::new(Mutex::new(String::new()));
        let seen_clone = seen_domain.clone();
        tokio::spawn(async move {
            let (mut s, _) = mock_up.accept().await.unwrap();
            let mut g = [0u8; 3];
            s.read_exact(&mut g).await.unwrap();
            s.write_all(&[0x05, 0x00]).await.unwrap();
            let mut hdr = [0u8; 4];
            s.read_exact(&mut hdr).await.unwrap();
            assert_eq!(hdr[3], 0x03, "expected ATYP=3 domain forwarded to upstream");
            let mut l = [0u8; 1];
            s.read_exact(&mut l).await.unwrap();
            let mut dom = vec![0u8; l[0] as usize + 2];
            s.read_exact(&mut dom).await.unwrap();
            *seen_clone.lock().unwrap() = String::from_utf8(dom[..l[0] as usize].to_vec()).unwrap();
            s.write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 80]).await.unwrap();
            let mut ping = [0u8; 4];
            if s.read_exact(&mut ping).await.is_ok() {
                let _ = s.write_all(&ping).await;
            }
        });

        let dir = std::env::temp_dir().join(format!("tazzy-gw-atyp3-{}", uuid::Uuid::new_v4()));
        let sock = dir.join("gw.sock");
        let state = Arc::new(GatewayState::new("tok123".into()));
        let proxy = ParsedProxy::parse(&format!("socks5://{up_addr}")).unwrap();
        let decide: DecisionFn = Arc::new(move |_| {
            let p = proxy.clone();
            Box::pin(async move { UpstreamDecision::Proxy { route_id: "r1".into(), proxy: p, resolved: Some(up_addr) } })
        });
        let state_srv = state.clone();
        let sock_srv = sock.clone();
        let srv = tokio::spawn(async move {
            let _ = serve(&sock_srv, state_srv, decide).await;
        });
        for _ in 0..50 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let mut c = UnixStream::connect(&sock).await.unwrap();
        let rep = socks5_client_handshake(&mut c, "active", "tok123", &TargetAddr::Domain("mc.hypixel.net".into(), 25565)).await.unwrap();
        assert_eq!(rep, 0x00);
        c.write_all(b"pong").await.unwrap();
        let mut back = [0u8; 4];
        c.read_exact(&mut back).await.unwrap();
        assert_eq!(&back, b"pong");
        assert_eq!(seen_domain.lock().unwrap().as_str(), "mc.hypixel.net");

        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn digest_state_preserves_replay_cache_across_rotation_and_requires_qop() {
        let mut ds = DigestState::new();
        let n1 = ds.current_nonce();
        // Fill n1 up to rotation threshold (2048).
        for i in 0..MAX_DIGEST_SEEN_PER_NONCE {
            let nc = format!("{i:08x}");
            assert!(ds.accept_nonce(&n1, (nc, "cn".into())), "failed insert {i}");
        }
        let n2 = ds.current_nonce();
        assert_ne!(n1, n2, "nonce should have rotated at {MAX_DIGEST_SEEN_PER_NONCE}");
        // Every single entry seen under n1 MUST still be rejected while n1 stays prev_nonce!
        for i in [0usize, 1, 1024, MAX_DIGEST_SEEN_PER_NONCE - 1] {
            let nc = format!("{i:08x}");
            assert!(!ds.accept_nonce(&n1, (nc, "cn".into())), "replay accepted for {i} after rotation");
        }
        // New entries under n1 are still accepted up to cap, then n1 + prev_seen retire together.
        for i in MAX_DIGEST_SEEN_PER_NONCE..(MAX_DIGEST_SEEN_PER_NONCE * 2) {
            let nc = format!("{i:08x}");
            assert!(ds.accept_nonce(&n1, (nc, "cn".into())), "fresh prev_nonce entry {i} rejected");
        }
        // Next fresh request under n1 retires prev_nonce instead of clearing seen while keeping n1.
        assert!(!ds.accept_nonce(&n1, ("ffffffff".into(), "cn".into())));
        assert!(!ds.accept_nonce(&n1, ("00000000".into(), "cn".into())));
        assert!(ds.accept_nonce(&n2, ("00000001".into(), "cn".into())));
        assert!(!ds.accept_nonce(&n2, ("00000001".into(), "cn".into())));

        // Legacy RFC 2069 Digest without qop=auth MUST be rejected.
        let tok = "tok-qop";
        let ha1 = sha256_hex(format!("http:{DIGEST_REALM}:{tok}").as_bytes());
        let ha2 = sha256_hex(b"CONNECT:example.com:443");
        let legacy_resp = sha256_hex(format!("{ha1}:{n2}:{ha2}").as_bytes());
        let legacy_hdr = format!(
            "Digest username=\"http\", realm=\"{DIGEST_REALM}\", nonce=\"{n2}\", uri=\"example.com:443\", algorithm=SHA-256, response=\"{legacy_resp}\""
        );
        assert!(verify_http_proxy_auth(&legacy_hdr, "CONNECT", "example.com:443", &n2, tok).is_none());

        // Non-auth qop MUST be rejected.
        let bad_qop_resp = sha256_hex(format!("{ha1}:{n2}:00000001:cn:auth-int:{ha2}").as_bytes());
        let bad_qop_hdr = format!(
            "Digest username=\"http\", realm=\"{DIGEST_REALM}\", nonce=\"{n2}\", uri=\"example.com:443\", algorithm=SHA-256, qop=auth-int, nc=00000001, cnonce=\"cn\", response=\"{bad_qop_resp}\""
        );
        assert!(verify_http_proxy_auth(&bad_qop_hdr, "CONNECT", "example.com:443", &n2, tok).is_none());

        // Bearer auth returns selector "http" iff token matches.
        assert_eq!(verify_http_proxy_auth("Bearer tok-qop", "CONNECT", "example.com:443", &n2, tok).as_deref(), Some("http"));
        assert!(verify_http_proxy_auth("Bearer wrong", "CONNECT", "example.com:443", &n2, tok).is_none());
        assert!(verify_http_proxy_auth("Bearer ", "CONNECT", "example.com:443", &n2, tok).is_none());
    }

    #[tokio::test]
    async fn gateway_http_proxy_hardens_407_body_malformed_headers_and_1xx() {
        // Mock origin + mock SOCKS5 proxy so we can exercise plain HTTP proxy responses end-to-end.
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin.local_addr().unwrap();
        let saw_proxy_auth = Arc::new(Mutex::new(false));
        let saw_auth_clone = saw_proxy_auth.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = origin.accept().await {
                let flag = saw_auth_clone.clone();
                tokio::spawn(async move {
                    if let Ok(Some(hdr)) = read_http_header_async(&mut s, None).await {
                        let text = String::from_utf8_lossy(&hdr);
                        if text.to_ascii_lowercase().contains("proxy-authorization:") {
                            *flag.lock().unwrap() = true;
                        }
                        let resp = "HTTP/1.1 103 Early Hints\r\nLink: </style.css>; rel=preload\r\n\r\n\
                                    HTTP/1.1 200 OK\r\nConnection: keep-alive, X-Custom-Hop\r\nX-Custom-Hop: dropme\r\nContent-Length: 2\r\n\r\nOK";
                        let _ = s.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });

        let mock_up = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = mock_up.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = mock_up.accept().await {
                tokio::spawn(async move {
                    let mut g = [0u8; 3];
                    if s.read_exact(&mut g).await.is_err() {
                        return;
                    }
                    let _ = s.write_all(&[0x05, 0x00]).await;
                    let mut h = [0u8; 4];
                    if s.read_exact(&mut h).await.is_err() {
                        return;
                    }
                    match h[3] {
                        0x01 => { let mut b = [0u8; 6]; let _ = s.read_exact(&mut b).await; }
                        0x03 => {
                            let mut l = [0u8; 1];
                            let _ = s.read_exact(&mut l).await;
                            let mut b = vec![0u8; l[0] as usize + 2];
                            let _ = s.read_exact(&mut b).await;
                        }
                        _ => return,
                    }
                    let Ok(mut out) = TcpStream::connect(origin_addr).await else { return };
                    let _ = s.write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 80]).await;
                    let _ = tokio::io::copy_bidirectional(&mut s, &mut out).await;
                });
            }
        });

        let dir = std::env::temp_dir().join(format!("tazzy-gw-h1-{}", uuid::Uuid::new_v4()));
        let sock = dir.join("gw.sock");
        let state = Arc::new(GatewayState::new("tok-bearer-42".into()));
        let proxy = ParsedProxy::parse(&format!("socks5://{up_addr}")).unwrap();
        let seen_selector = Arc::new(Mutex::new(String::new()));
        let sel_clone = seen_selector.clone();
        let decide: DecisionFn = Arc::new(move |sel| {
            let p = proxy.clone();
            *sel_clone.lock().unwrap() = sel;
            Box::pin(async move { UpstreamDecision::Proxy { route_id: "r1".into(), proxy: p, resolved: Some(up_addr) } })
        });
        let srv = tokio::spawn({
            let sock = sock.clone();
            let state = state.clone();
            async move { let _ = serve(&sock, state, decide).await; }
        });
        for _ in 0..50 {
            if sock.exists() { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // 1. Unauthenticated POST with body -> 407 WITH Proxy-Authenticate AND Connection: close (does not loop/desync).
        let mut c1 = UnixStream::connect(&sock).await.unwrap();
        c1.write_all(b"POST http://example.test/up HTTP/1.1\r\nHost: example.test\r\nContent-Length: 5\r\n\r\nhello").await.unwrap();
        let r1 = String::from_utf8(read_http_header(&mut c1, None).await.unwrap().unwrap()).unwrap();
        assert!(r1.starts_with("HTTP/1.1 407") && r1.contains("Proxy-Authenticate: Digest") && r1.contains("Connection: close"), "{r1}");
        // Server must close immediately rather than looping to parse `hello` as a second request line.
        let mut extra = [0u8; 16];
        match c1.read(&mut extra).await {
            Ok(0) | Err(_) => {}
            Ok(n) => panic!("unexpected follow-up response after 407 Connection: close: {:?}", String::from_utf8_lossy(&extra[..n])),
        }

        // 2. Conflicting duplicate Content-Length -> 400 Bad Request.
        let mut c2 = UnixStream::connect(&sock).await.unwrap();
        c2.write_all(b"POST http://example.test/up HTTP/1.1\r\nHost: example.test\r\nContent-Length: 5\r\nContent-Length: 6\r\n\r\n").await.unwrap();
        let mut r2 = String::new();
        c2.read_to_string(&mut r2).await.unwrap();
        assert!(r2.starts_with("HTTP/1.1 400"), "{r2}");

        // 3. Bare LF inside header -> 400 Bad Request.
        let mut c3 = UnixStream::connect(&sock).await.unwrap();
        c3.write_all(b"GET http://example.test/ HTTP/1.1\r\nHost: example.test\nX-Smug: 1\r\n\r\n").await.unwrap();
        let mut r3 = String::new();
        c3.read_to_string(&mut r3).await.unwrap();
        assert!(r3.starts_with("HTTP/1.1 400"), "{r3}");

        // 4. Expect: 100-continue -> 417 Expectation Failed (no deadlock).
        let mut c4 = UnixStream::connect(&sock).await.unwrap();
        c4.write_all(b"POST http://example.test/up HTTP/1.1\r\nHost: example.test\r\nProxy-Authorization: Bearer tok-bearer-42\r\nExpect: 100-continue\r\nContent-Length: 5\r\n\r\n").await.unwrap();
        let mut r4 = String::new();
        c4.read_to_string(&mut r4).await.unwrap();
        assert!(r4.starts_with("HTTP/1.1 417"), "{r4}");

        // 5. Bearer auth + 103 Early Hints -> forwards 103, strips Proxy-Authorization upstream,
        //    strips Connection-listed hop-by-hop X-Custom-Hop, and forces Connection: close on final 200 OK.
        let mut c5 = UnixStream::connect(&sock).await.unwrap();
        c5.write_all(b"GET http://example.test/ok HTTP/1.1\r\nHost: example.test\r\nProxy-Authorization: Bearer tok-bearer-42\r\n\r\n").await.unwrap();
        let mut r5 = String::new();
        c5.read_to_string(&mut r5).await.unwrap();
        assert!(r5.starts_with("HTTP/1.1 103 Early Hints\r\n"), "{r5}");
        assert!(r5.contains("HTTP/1.1 200 OK\r\n"), "{r5}");
        assert!(r5.contains("Connection: close\r\n\r\nOK"), "{r5}");
        assert!(!r5.to_ascii_lowercase().contains("keep-alive"), "{r5}");
        assert!(!r5.contains("X-Custom-Hop"), "{r5}");
        assert_eq!(seen_selector.lock().unwrap().as_str(), "http");
        assert!(!*saw_proxy_auth.lock().unwrap(), "Proxy-Authorization leaked to origin");

        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
