//! Multi-provider encrypted account vault & authentication engine.
//!
//! Supports all 6 account providers in Rust:
//! - `microsoft`: OAuth2 Authorization Code + PKCE S256 (with local callback listener & rotated refresh tokens)
//! - `prism`: Prism Launcher `accounts.json` discovery, import & custom `"d="` Xbox renewal
//! - `session`: Raw Minecraft Bearer access token validated against Mojang profile API
//! - `cracked`: Offline username with canonical Mojang offline UUIDv3
//! - `generated`: Bulk cracked account generator & `name[:password]` list importer
//! - `altening`: Legacy TheAltening token authenticator with clientToken echo verification

use std::{
    collections::HashSet,
    net::SocketAddr,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use aws_lc_rs::{
    digest::{SHA256, digest},
    rand::{SecureRandom, SystemRandom},
};
use azalea::account::Account;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::oneshot,
    time::timeout,
};
use url::Url;

use crate::{
    db::VaultAccountRow,
    egress::ParsedProxy,
    vault::{decrypt_secret, encrypt_secret},
};

/// Official Prism / MSA OAuth2 public client ID (overridable via `TAZZY_MSAUTH_CLIENT_ID`).
const DEFAULT_MS_CLIENT_ID: &str = "c36a9fb6-4f2a-41ff-90bd-ae7cc92031eb";
const MS_AUTHORIZE_URL: &str = "https://login.microsoftonline.com/consumers/oauth2/v2.0/authorize";
const MS_TOKEN_URL: &str = "https://login.microsoftonline.com/consumers/oauth2/v2.0/token";
const MS_LIVE_TOKEN_URL: &str = "https://login.live.com/oauth20_token.srf";
const MODRINTH_SCOPE: &str = "service::user.auth.xboxlive.com::MBI_SSL";
const MODRINTH_REDIRECT_URI: &str = "https://login.live.com/oauth20_desktop.srf";
const XBL_AUTH_URL: &str = "https://user.auth.xboxlive.com/user/authenticate";
const XSTS_AUTH_URL: &str = "https://xsts.auth.xboxlive.com/xsts/authorize";
const MC_LOGIN_XBOX_URL: &str = "https://api.minecraftservices.com/authentication/login_with_xbox";
const MC_PROFILE_URL: &str = "https://api.minecraftservices.com/minecraft/profile";
const ALTENING_AUTH_URL: &str = "https://authserver.thealtening.com/authenticate";
const DEFAULT_CALLBACK_PORT: u16 = 9675;
const TOKEN_REFRESH_MARGIN_MS: i64 = 300_000;
const MAX_ALTENING_BODY_BYTES: usize = 1024 * 1024;

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct AccountSecret {
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub access_token: Option<String>,
    #[serde(default)]
    pub expires_at_ms: i64,
    #[serde(default)]
    pub altening_token: Option<String>,
    #[serde(default)]
    pub authme_password: Option<String>,
    #[serde(default)]
    pub msa_client_id: Option<String>,
}

impl std::fmt::Debug for AccountSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountSecret")
            .field("has_refresh", &self.refresh_token.is_some())
            .field("has_access", &self.access_token.is_some())
            .field("expires_at_ms", &self.expires_at_ms)
            .field("has_altening", &self.altening_token.is_some())
            .field("has_password", &self.authme_password.is_some())
            .finish()
    }
}

impl AccountSecret {
    pub fn seal(&self, data_dir: &Path) -> Result<Vec<u8>> {
        let raw = serde_json::to_vec(self)?;
        encrypt_secret(data_dir, &raw)
    }

    pub fn unseal(data_dir: &Path, enc: Option<&[u8]>) -> Result<Self> {
        let Some(blob) = enc else {
            return Ok(Self::default());
        };
        if blob.is_empty() {
            return Ok(Self::default());
        }
        let raw = decrypt_secret(data_dir, blob)?;
        Ok(serde_json::from_slice(&raw)?)
    }

    pub fn token_valid(&self, now_ms: i64) -> bool {
        self.access_token.as_deref().is_some_and(|t| !t.is_empty()) && self.expires_at_ms > now_ms + TOKEN_REFRESH_MARGIN_MS
    }
}

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

pub fn offline_uuid(username: &str) -> String {
    Account::offline(username).uuid().to_string()
}

pub fn valid_username(name: &str) -> bool {
    (1..=16).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

pub fn format_dashed_uuid(raw: &str) -> String {
    let clean: String = raw.chars().filter(|c| *c != '-').collect();
    if clean.len() == 32 && clean.bytes().all(|b| b.is_ascii_hexdigit()) {
        format!("{}-{}-{}-{}-{}", &clean[0..8], &clean[8..12], &clean[12..16], &clean[16..20], &clean[20..32]).to_lowercase()
    } else {
        raw.to_lowercase()
    }
}

pub fn ms_client_id() -> String {
    std::env::var("TAZZY_MSAUTH_CLIENT_ID")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_MS_CLIENT_ID.to_string())
}

/// Build an HTTP client strictly pinned to `proxy` (no direct fallback, no auto-redirects).
pub fn http_client(proxy: Option<&ParsedProxy>) -> Result<reqwest::Client> {
    let mut b = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy();
    if let Some(p) = proxy {
        b = b.proxy(p.to_reqwest_proxy()?);
    }
    Ok(b.build()?)
}

/// Public safe JSON view of a vault account (NEVER includes tokens or passwords).
pub fn account_public_json(a: &VaultAccountRow, has_password: bool) -> Value {
    json!({
        "id": a.id,
        "kind": a.kind,
        "username": a.username,
        "uuid": a.player_uuid,
        "player_uuid": a.player_uuid,
        "label": a.label,
        "route_id": a.route_id,
        "pin_mode": a.pin_mode,
        "pinned_egress": a.pinned_egress,
        "has_password": has_password,
        "last_checked_at": a.last_checked_at,
        "last_status": a.last_status,
        "created_at": a.created_at,
        "updated_at": a.updated_at,
    })
}

/// Validate a raw Minecraft session Bearer token via Mojang's profile API.
pub async fn validate_session_token(token: &str, proxy: Option<&ParsedProxy>) -> Result<(String, String)> {
    let token = token.trim();
    ensure!(!token.is_empty(), "session token is empty");
    let client = http_client(proxy)?;
    let resp = client.get(MC_PROFILE_URL).bearer_auth(token).send().await.context("contacting Mojang profile API")?;
    let status = resp.status();
    if !status.is_success() {
        bail!("session token rejected by Mojang (HTTP {status})");
    }
    let body: Value = resp.json().await.context("parsing Mojang profile JSON")?;
    let name = body.get("name").and_then(Value::as_str).context("Mojang profile missing name")?.to_string();
    let id = body.get("id").and_then(Value::as_str).context("Mojang profile missing id")?;
    Ok((name, format_dashed_uuid(id)))
}

/// Authenticate a legacy TheAltening token with random clientToken echo verification.
pub async fn authenticate_altening(token: &str, proxy: Option<&ParsedProxy>) -> Result<(String, String, String)> {
    let token = token.trim();
    ensure!(!token.is_empty(), "TheAltening token is empty");
    let client_token = uuid::Uuid::new_v4().simple().to_string();
    let client = http_client(proxy)?;
    let payload = json!({
        "agent": { "name": "Minecraft", "version": 1 },
        "username": token,
        "password": "Tazzyronth",
        "clientToken": client_token,
        "requestUser": false,
    });
    let resp = client.post(ALTENING_AUTH_URL).json(&payload).send().await.context("contacting TheAltening authserver")?;
    let status = resp.status();
    let bytes = resp.bytes().await.context("reading TheAltening response")?;
    ensure!(bytes.len() <= MAX_ALTENING_BODY_BYTES, "TheAltening response exceeded 1 MiB");
    ensure!(status.is_success(), "TheAltening authentication failed (HTTP {status})");
    let body: Value = serde_json::from_slice(&bytes).context("parsing TheAltening JSON")?;
    let echoed = body.get("clientToken").and_then(Value::as_str).unwrap_or_default();
    ensure!(echoed == client_token, "TheAltening clientToken mismatch");
    let access_token = body.get("accessToken").and_then(Value::as_str).context("missing accessToken")?.to_string();
    let prof = body.get("selectedProfile").context("missing selectedProfile")?;
    let username = prof.get("name").and_then(Value::as_str).context("missing profile name")?.to_string();
    let id = prof.get("id").and_then(Value::as_str).context("missing profile id")?;
    Ok((username, format_dashed_uuid(id), access_token))
}

/// Result of exchanging a Microsoft refresh token or OAuth2 authorization code for a Minecraft token.
pub struct MicrosoftAuthOutcome {
    pub username: String,
    pub uuid: String,
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at_ms: i64,
}

/// Refresh a Microsoft or Prism account's Minecraft token via the full MSA -> XBL -> XSTS -> MC chain.
/// Always returns any rotated refresh token even if a downstream Mojang step fails.
pub async fn refresh_microsoft_token(
    refresh_token: &str,
    is_prism: bool,
    custom_client_id: Option<&str>,
    proxy: Option<&ParsedProxy>,
) -> std::result::Result<MicrosoftAuthOutcome, (anyhow::Error, Option<String>)> {
    let client = match http_client(proxy) {
        Ok(c) => c,
        Err(e) => return Err((e, None)),
    };
    let client_id = custom_client_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| if is_prism { DEFAULT_MS_CLIENT_ID.to_string() } else { ms_client_id() });
    let scope = if is_prism { "XboxLive.signin offline_access" } else { "XboxLive.SignIn XboxLive.offline_access" };
    let form = [
        ("client_id", client_id.as_str()),
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("scope", scope),
    ];
    let resp = match client.post(MS_TOKEN_URL).form(&form).send().await {
        Ok(r) => r,
        Err(e) => return Err((anyhow!("Microsoft token refresh request failed: {}", e.without_url()), None)),
    };
    let status = resp.status();
    let body: Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => return Err((anyhow!("parsing Microsoft token response (HTTP {status}): {e}"), None)),
    };
    if !status.is_success() {
        let code = body.get("error").and_then(Value::as_str).unwrap_or("oauth_error");
        let desc = body.get("error_description").and_then(Value::as_str).unwrap_or("");
        return Err((anyhow!("Microsoft token refresh failed ({code}): {desc}"), None));
    }
    let msa_access = match body.get("access_token").and_then(Value::as_str) {
        Some(t) => t.to_string(),
        None => return Err((anyhow!("Microsoft token response missing access_token"), None)),
    };
    let rotated = body.get("refresh_token").and_then(Value::as_str).map(String::from);
    let effective_refresh = rotated.clone().unwrap_or_else(|| refresh_token.to_string());
    match finish_xbox_mc_chain(&client, &msa_access, effective_refresh, false).await {
        Ok(ok) => Ok(ok),
        Err(e) => Err((e, rotated)),
    }
}

/// Refresh a Modrinth App account's Minecraft token via Live OAuth (`00000000402b5328` / `MBI_SSL`)
/// followed by the XBL -> XSTS -> Minecraft Services chain.
/// Always returns any rotated refresh token even if a downstream Mojang step fails.
pub async fn refresh_modrinth_token(
    refresh_token: &str,
    proxy: Option<&ParsedProxy>,
) -> std::result::Result<MicrosoftAuthOutcome, (anyhow::Error, Option<String>)> {
    let client = match http_client(proxy) {
        Ok(c) => c,
        Err(e) => return Err((e, None)),
    };
    let form = [
        ("client_id", crate::modrinth::CLIENT_ID),
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("scope", MODRINTH_SCOPE),
        ("redirect_uri", MODRINTH_REDIRECT_URI),
    ];
    let resp = match client.post(MS_LIVE_TOKEN_URL).form(&form).send().await {
        Ok(r) => r,
        Err(e) => return Err((anyhow!("Modrinth Microsoft token refresh request failed: {}", e.without_url()), None)),
    };
    let status = resp.status();
    let body: Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => return Err((anyhow!("parsing Modrinth Microsoft token response (HTTP {status}): {e}"), None)),
    };
    if !status.is_success() {
        let code = body.get("error").and_then(Value::as_str).unwrap_or("oauth_error");
        let desc = body.get("error_description").and_then(Value::as_str).unwrap_or("");
        return Err((anyhow!("Modrinth Microsoft token refresh failed ({code}): {desc}"), None));
    }
    let msa_access = match body.get("access_token").and_then(Value::as_str) {
        Some(t) => t.to_string(),
        None => return Err((anyhow!("Modrinth Microsoft token response missing access_token"), None)),
    };
    let rotated = body.get("refresh_token").and_then(Value::as_str).map(String::from);
    let effective_refresh = rotated.clone().unwrap_or_else(|| refresh_token.to_string());
    match finish_xbox_mc_chain(&client, &msa_access, effective_refresh, true).await {
        Ok(ok) => Ok(ok),
        Err(e) => Err((e, rotated)),
    }
}

async fn finish_xbox_mc_chain(
    client: &reqwest::Client,
    msa_access_token: &str,
    refresh_token: String,
    prefer_t_prefix: bool,
) -> Result<MicrosoftAuthOutcome> {
    let tickets: Vec<String> = if prefer_t_prefix {
        vec![
            format!("t={msa_access_token}"),
            format!("d={msa_access_token}"),
            msa_access_token.to_string(),
        ]
    } else {
        vec![format!("d={msa_access_token}")]
    };
    // 1. Xbox Live user authenticate.
    let mut xbl_json: Option<Value> = None;
    let mut last_status = reqwest::StatusCode::BAD_REQUEST;
    for rps_ticket in &tickets {
        let xbl_resp = client
            .post(XBL_AUTH_URL)
            .header("Accept", "application/json")
            .json(&json!({
                "Properties": {
                    "AuthMethod": "RPS",
                    "SiteName": "user.auth.xboxlive.com",
                    "RpsTicket": rps_ticket,
                },
                "RelyingParty": "http://auth.xboxlive.com",
                "TokenType": "JWT"
            }))
            .send()
            .await
            .context("Xbox Live authenticate")?;
        last_status = xbl_resp.status();
        if last_status.is_success() {
            xbl_json = Some(xbl_resp.json().await.context("parsing Xbox Live JSON")?);
            break;
        }
        if last_status != reqwest::StatusCode::BAD_REQUEST && last_status != reqwest::StatusCode::UNAUTHORIZED {
            break;
        }
    }
    let xbl = xbl_json.ok_or_else(|| anyhow!("Xbox Live authentication failed (HTTP {last_status})"))?;
    let xbl_token = xbl.get("Token").and_then(Value::as_str).context("XBL missing Token")?;
    let uhs = xbl
        .pointer("/DisplayClaims/xui/0/uhs")
        .and_then(Value::as_str)
        .context("XBL missing DisplayClaims.xui[0].uhs")?;

    // 2. XSTS authorize.
    let xsts_resp = client
        .post(XSTS_AUTH_URL)
        .header("Accept", "application/json")
        .json(&json!({
            "Properties": {
                "SandboxId": "RETAIL",
                "UserTokens": [xbl_token]
            },
            "RelyingParty": "rp://api.minecraftservices.com/",
            "TokenType": "JWT"
        }))
        .send()
        .await
        .context("XSTS authorize")?;
    if !xsts_resp.status().is_success() {
        let status = xsts_resp.status();
        let body = xsts_resp.text().await.unwrap_or_default();
        bail!("XSTS authorization failed (HTTP {status}): {body}");
    }
    let xsts: Value = xsts_resp.json().await.context("parsing XSTS JSON")?;
    let xsts_token = xsts.get("Token").and_then(Value::as_str).context("XSTS missing Token")?;

    // 3. Minecraft login_with_xbox.
    let mc_resp = client
        .post(MC_LOGIN_XBOX_URL)
        .json(&json!({ "identityToken": format!("XBL3.0 x={uhs};{xsts_token}") }))
        .send()
        .await
        .context("Minecraft login_with_xbox")?;
    ensure!(mc_resp.status().is_success(), "Minecraft Xbox login failed (HTTP {})", mc_resp.status());
    let mc: Value = mc_resp.json().await.context("parsing Minecraft login JSON")?;
    let mc_token = mc.get("access_token").and_then(Value::as_str).context("Minecraft login missing access_token")?.to_string();
    let expires_in = mc.get("expires_in").and_then(Value::as_i64).unwrap_or(86400);
    let expires_at_ms = now_ms() + expires_in * 1000;

    // 4. Minecraft profile.
    let prof_resp = client.get(MC_PROFILE_URL).bearer_auth(&mc_token).send().await.context("fetching Minecraft profile")?;
    ensure!(prof_resp.status().is_success(), "Account does not own Minecraft Java or profile lookup failed (HTTP {})", prof_resp.status());
    let prof: Value = prof_resp.json().await.context("parsing Minecraft profile JSON")?;
    let username = prof.get("name").and_then(Value::as_str).context("Minecraft profile missing name")?.to_string();
    let id = prof.get("id").and_then(Value::as_str).context("Minecraft profile missing id")?;
    Ok(MicrosoftAuthOutcome {
        username,
        uuid: format_dashed_uuid(id),
        access_token: mc_token,
        refresh_token,
        expires_at_ms,
    })
}

/// PKCE S256 pair for Microsoft OAuth2 Authorization Code flow.
pub struct PkcePair {
    pub verifier: String,
    pub challenge: String,
    pub state: String,
}

pub fn generate_pkce() -> Result<PkcePair> {
    let rng = SystemRandom::new();
    let mut verifier_raw = [0u8; 48];
    let mut state_raw = [0u8; 24];
    rng.fill(&mut verifier_raw).map_err(|_| anyhow!("CSPRNG failed"))?;
    rng.fill(&mut state_raw).map_err(|_| anyhow!("CSPRNG failed"))?;
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let verifier = b64.encode(verifier_raw);
    let challenge = b64.encode(digest(&SHA256, verifier.as_bytes()).as_ref());
    let state = b64.encode(state_raw);
    Ok(PkcePair { verifier, challenge, state })
}

pub fn build_authorize_url(client_id: &str, redirect_uri: &str, pkce: &PkcePair) -> Result<String> {
    let mut url = Url::parse(MS_AUTHORIZE_URL)?;
    url.query_pairs_mut()
        .append_pair("client_id", client_id)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("scope", "XboxLive.SignIn XboxLive.offline_access")
        .append_pair("code_challenge", &pkce.challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", &pkce.state)
        .append_pair("prompt", "select_account");
    Ok(url.to_string())
}

/// Bind a loopback HTTP listener on port 9675 (falling back to an ephemeral loopback port if busy).
pub async fn bind_oauth_callback() -> Result<(TcpListener, String)> {
    let listener = match TcpListener::bind(("127.0.0.1", DEFAULT_CALLBACK_PORT)).await {
        Ok(l) => l,
        Err(_) => TcpListener::bind(("127.0.0.1", 0)).await.context("binding local OAuth callback port")?,
    };
    let addr: SocketAddr = listener.local_addr()?;
    let redirect_uri = format!("http://127.0.0.1:{}/callback", addr.port());
    Ok((listener, redirect_uri))
}

/// Wait for one valid OAuth2 redirect on `listener`, handling connections concurrently
/// (capped by `Semaphore(16)`) so slow/stalled local sockets cannot DoS the sign-in callback.
pub async fn await_oauth_code(
    listener: TcpListener,
    expected_state: &str,
    mut cancel_rx: oneshot::Receiver<()>,
    max_wait: Duration,
) -> Result<String> {
    let deadline = tokio::time::Instant::now() + max_wait;
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(16));
    let (res_tx, mut res_rx) = tokio::sync::mpsc::channel::<Result<String>>(1);
    let expected = expected_state.to_string();
    let mut handles: Vec<tokio::task::AbortHandle> = Vec::new();

    let outcome = loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break Err(anyhow!("Microsoft sign-in timed out"));
        }
        tokio::select! {
            _ = &mut cancel_rx => break Err(anyhow!("Microsoft sign-in cancelled")),
            Some(done) = res_rx.recv() => break done,
            res = timeout(remaining, listener.accept()) => match res {
                Ok(Ok((stream, _))) => {
                    let Ok(permit) = sem.clone().try_acquire_owned() else {
                        drop(stream);
                        continue;
                    };
                    let tx = res_tx.clone();
                    let exp = expected.clone();
                    let jh = tokio::spawn(async move {
                        let _permit = permit;
                        if let Some(outcome) = handle_oauth_socket(stream, &exp).await {
                            let _ = tx.try_send(outcome);
                        }
                    });
                    handles.retain(|h| !h.is_finished());
                    handles.push(jh.abort_handle());
                }
                Ok(Err(e)) => break Err(anyhow!("OAuth callback accept error: {e}")),
                Err(_) => break Err(anyhow!("Microsoft sign-in timed out")),
            }
        }
    };
    for h in handles {
        h.abort();
    }
    outcome
}

async fn handle_oauth_socket(mut stream: tokio::net::TcpStream, expected_state: &str) -> Option<Result<String>> {
    let mut buf = Vec::with_capacity(1024);
    let read_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut chunk = [0u8; 1024];
    loop {
        match tokio::time::timeout_at(read_deadline, stream.read(&mut chunk)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= 8192 {
                    break;
                }
            }
            _ => break,
        }
    }
    if buf.is_empty() {
        return None;
    }
    let req_text = String::from_utf8_lossy(&buf);
    let first_line = req_text.lines().next().unwrap_or_default();
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");

    if method != "GET" {
        let _ = write_http(&mut stream, "405 Method Not Allowed", "Method Not Allowed").await;
        return None;
    }
    let parsed = match Url::parse(&format!("http://127.0.0.1{target}")) {
        Ok(u) => u,
        Err(_) => {
            let _ = write_http(&mut stream, "400 Bad Request", "Invalid request").await;
            return None;
        }
    };
    if parsed.path() != "/callback" && parsed.path() != "/" {
        let _ = write_http(&mut stream, "400 Bad Request", "Ignored path").await;
        return None;
    }
    let mut code: Option<String> = None;
    let mut state: Option<String> = None;
    let mut err: Option<String> = None;
    let mut err_desc: Option<String> = None;
    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "code" => code = Some(v.into_owned()),
            "state" => state = Some(v.into_owned()),
            "error" => err = Some(v.into_owned()),
            "error_description" => err_desc = Some(v.into_owned()),
            _ => {}
        }
    }
    // Verify CSRF state BEFORE inspecting `error` so stray local requests cannot abort sign-in.
    let state_ok = state.as_deref().is_some_and(|s| ct_eq_str(s, expected_state));
    if !state_ok {
        let _ = write_http(&mut stream, "400 Bad Request", "Invalid OAuth state").await;
        return None;
    }
    if let Some(e) = err {
        let _ = write_http(&mut stream, "200 OK", "Microsoft sign-in failed. You may close this tab.").await;
        return Some(Err(anyhow!("Microsoft sign-in error ({e}): {}", err_desc.unwrap_or_default())));
    }
    if let Some(c) = code {
        let _ = write_http(&mut stream, "200 OK", "Signed in to Tazzyronth! You may close this tab.").await;
        return Some(Ok(c));
    }
    let _ = write_http(&mut stream, "400 Bad Request", "Missing authorization code").await;
    None
}

fn ct_eq_str(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.as_bytes().iter().zip(b.as_bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn write_http(stream: &mut tokio::net::TcpStream, status: &str, body: &str) -> std::io::Result<()> {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    match timeout(Duration::from_secs(5), stream.write_all(resp.as_bytes())).await {
        Ok(res) => res,
        Err(_) => Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "write_http timeout")),
    }
}

/// Exchange an OAuth2 authorization code + PKCE verifier for a Minecraft session.
pub async fn exchange_oauth_code(
    code: &str,
    redirect_uri: &str,
    verifier: &str,
    proxy: Option<&ParsedProxy>,
) -> Result<MicrosoftAuthOutcome> {
    let client = http_client(proxy)?;
    let client_id = ms_client_id();
    let form = [
        ("client_id", client_id.as_str()),
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("code_verifier", verifier),
        ("scope", "XboxLive.SignIn XboxLive.offline_access"),
    ];
    let resp = client.post(MS_TOKEN_URL).form(&form).send().await.context("exchanging OAuth code")?;
    let status = resp.status();
    let body: Value = resp.json().await.context("parsing OAuth token response")?;
    ensure!(status.is_success(), "OAuth code exchange failed (HTTP {status}): {}", body.get("error").and_then(Value::as_str).unwrap_or("unknown"));
    let msa_access = body.get("access_token").and_then(Value::as_str).context("missing access_token")?;
    let refresh = body.get("refresh_token").and_then(Value::as_str).context("missing refresh_token")?.to_string();
    finish_xbox_mc_chain(&client, msa_access, refresh, false).await
}

// ---- Cracked bulk generator & password helper ----

const ADJECTIVES: &[&str] = &[
    "Swift", "Silent", "Frost", "Ember", "Shadow", "Pixel", "Lunar", "Solar",
    "Mossy", "Copper", "Velvet", "Crimson", "Cobalt", "Onyx", "Amber", "Ivory",
    "Storm", "Breezy", "Crisp", "Bright", "Iron", "Gilded", "Rusty", "Steady",
];

const NOUNS: &[&str] = &[
    "Fox", "Wolf", "Raven", "Lynx", "Badger", "Falcon", "Otter", "Viper",
    "Warden", "Strider", "Allay", "Golem", "Phantom", "Blaze", "Miner", "Scout",
    "Anvil", "Beacon", "Comet", "Prism", "Quartz", "Spire", "Echo", "Drift",
];

const PW_CHARS: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789!@#$%^&*";

pub fn random_password() -> Result<String> {
    let rng = SystemRandom::new();
    let mut raw = [0u8; 16];
    rng.fill(&mut raw).map_err(|_| anyhow!("CSPRNG failure generating password"))?;
    let len = 10 + (raw[0] as usize % 7); // 10..=16 chars
    let mut out = String::with_capacity(len);
    for b in raw.iter().take(len) {
        out.push(PW_CHARS[*b as usize % PW_CHARS.len()] as char);
    }
    Ok(out)
}

pub fn generate_cracked_names(count: usize, existing: &HashSet<String>) -> Vec<String> {
    let count = count.min(5000);
    let rng = SystemRandom::new();
    let mut used: HashSet<String> = existing.iter().map(|s| s.to_lowercase()).collect();
    let mut out = Vec::with_capacity(count);
    let mut attempts = 0usize;
    let max_attempts = count.saturating_mul(20).max(100);
    while out.len() < count && attempts < max_attempts {
        attempts += 1;
        let mut r = [0u8; 4];
        if rng.fill(&mut r).is_err() {
            break;
        }
        let adj = ADJECTIVES[r[0] as usize % ADJECTIVES.len()];
        let noun = NOUNS[r[1] as usize % NOUNS.len()];
        let num = u16::from_le_bytes([r[2], r[3]]) % 900 + 100;
        let mut candidate = format!("{adj}{noun}{num}");
        if candidate.len() > 16 {
            candidate.truncate(16);
        }
        let lower = candidate.to_lowercase();
        if valid_username(&candidate) && used.insert(lower) {
            out.push(candidate);
        }
    }
    out
}

/// Parse `username` or `username:password` lines for bulk cracked import.
pub fn parse_account_lines(raw: &str) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let (name, pw) = match trimmed.split_once(':') {
            Some((u, p)) => (u.trim(), Some(p.trim().to_string()).filter(|s| !s.is_empty())),
            None => (trimmed, None),
        };
        if valid_username(name) {
            out.push((name.to_string(), pw));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_uuid_matches_azalea_and_dashed_format() {
        let u = offline_uuid("Notch");
        assert_eq!(u.len(), 36);
        assert_eq!(u, Account::offline("Notch").uuid().to_string());
        assert_eq!(format_dashed_uuid("aaaaaaaa111122223333444455556666"), "aaaaaaaa-1111-2222-3333-444455556666");
    }

    #[test]
    fn pkce_and_authorize_url_are_valid() {
        let pkce = generate_pkce().unwrap();
        assert_eq!(pkce.verifier.len(), 64);
        assert!(!pkce.challenge.contains('='));
        assert!(!pkce.challenge.contains('+'));
        assert!(!pkce.challenge.contains('/'));
        let url = build_authorize_url(DEFAULT_MS_CLIENT_ID, "http://127.0.0.1:9675/callback", &pkce).unwrap();
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains(&pkce.state));
    }

    #[test]
    fn bulk_generator_and_line_parser_validate_usernames() {
        let names = generate_cracked_names(25, &HashSet::new());
        assert_eq!(names.len(), 25);
        assert!(names.iter().all(|n| valid_username(n)));
        let parsed = parse_account_lines("# comment\nAlice:pass123\nBob\ninvalid name!\nCharlie:\n");
        assert_eq!(
            parsed,
            vec![
                ("Alice".into(), Some("pass123".into())),
                ("Bob".into(), None),
                ("Charlie".into(), None),
            ]
        );
    }

    #[test]
    fn account_secret_seals_and_unseals_without_plaintext() {
        let dir = std::env::temp_dir().join(format!("tazzy-acc-secret-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let sec = AccountSecret {
            refresh_token: Some("rt-secret-xyz".into()),
            access_token: Some("at-secret-abc".into()),
            expires_at_ms: 9_999_999_999_999,
            altening_token: None,
            authme_password: Some("pw!123".into()),
            msa_client_id: None,
        };
        let blob = sec.seal(&dir).unwrap();
        assert!(!String::from_utf8_lossy(&blob).contains("rt-secret-xyz"));
        assert!(!String::from_utf8_lossy(&blob).contains("pw!123"));
        let back = AccountSecret::unseal(&dir, Some(&blob)).unwrap();
        assert_eq!(back.refresh_token.as_deref(), Some("rt-secret-xyz"));
        assert_eq!(back.authme_password.as_deref(), Some("pw!123"));
        assert!(back.token_valid(1000));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn oauth_callback_rejects_post_stray_paths_and_bad_state_then_accepts_valid_code() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (_cancel_tx, cancel_rx) = oneshot::channel();
        let task = tokio::spawn(async move { await_oauth_code(listener, "good-state", cancel_rx, Duration::from_secs(5)).await });

        async fn send_raw(addr: SocketAddr, req: &str) -> String {
            let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
            s.write_all(req.as_bytes()).await.unwrap();
            let mut out = String::new();
            let _ = s.read_to_string(&mut out).await;
            out
        }

        // POST -> 405
        assert!(send_raw(addr, "POST /callback HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").await.starts_with("HTTP/1.1 405"));
        // Stray favicon -> 400
        assert!(send_raw(addr, "GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").await.starts_with("HTTP/1.1 400"));
        // Wrong state -> 400
        assert!(send_raw(addr, "GET /callback?code=abc&state=wrong HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").await.starts_with("HTTP/1.1 400"));
        // Valid GET -> 200 and returns code
        assert!(send_raw(addr, "GET /callback?code=final-code&state=good-state HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").await.starts_with("HTTP/1.1 200"));
        assert_eq!(task.await.unwrap().unwrap(), "final-code");
    }
}
