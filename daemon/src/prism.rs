//! Accounts taken from Prism Launcher's own store, so they need no browser sign-in.
//!
//! Prism's refresh tokens only work with Prism's client id, and the Microsoft tokens that
//! client gets need "d=" in front at Xbox Live, which the library does not put there. So
//! these accounts are renewed here and the result is written into the library's cache: the
//! library then only ever finds a Minecraft token that is still good, and uses it as it is.
use std::{
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use azalea::auth::{
    self, AccessTokenResponse, MinecraftAuthResponse, ProfileResponse, XboxLiveAuth,
    cache::{self, CachedAccount, ExpiringValue},
};
use serde::Deserialize;

/// Prism Launcher's Microsoft client id, and what it signs in with.
// ponytail: Prism's official client id only; a Prism build with its own would need it kept per account.
const CLIENT_ID: &str = "c36a9fb6-4f2a-41ff-90bd-ae7cc92031eb";
const SCOPE: &str = "XboxLive.SignIn XboxLive.offline_access";
const TOKEN_URL: &str = "https://login.microsoftonline.com/consumers/oauth2/v2.0/token";

/// A Minecraft token with less than this left is renewed before it is used.
pub const MARGIN: Duration = Duration::from_secs(2 * 3600);

/// One renewal at a time: each rewrites the whole cache file.
static RENEWING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Deserialize)]
struct Store {
    #[serde(default)]
    accounts: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(rename = "msa-client-id", default)]
    client_id: String,
    #[serde(default)]
    msa: Token,
    /// The Minecraft token.
    #[serde(default)]
    ygg: Token,
    profile: Option<Profile>,
    #[serde(default)]
    active: bool,
}

#[derive(Deserialize, Default)]
struct Token {
    #[serde(default)]
    token: String,
    #[serde(default)]
    refresh_token: String,
    #[serde(default)]
    exp: f64,
}

#[derive(Deserialize)]
struct Profile {
    id: String,
    name: String,
}

/// A Microsoft account Prism is signed in to.
#[derive(Debug, PartialEq)]
pub struct Found {
    /// The profile id as Prism writes it; it is the account's key here too.
    pub id: String,
    pub name: String,
}

/// Full token record extracted from Prism's `accounts.json` for importing into `vault_accounts`.
#[derive(Clone)]
pub struct ExportedPrismAccount {
    pub id: String,
    pub name: String,
    pub refresh_token: String,
    pub access_token: Option<String>,
    pub expires_at_ms: i64,
    pub msa_client_id: Option<String>,
}

impl std::fmt::Debug for ExportedPrismAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExportedPrismAccount")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("has_refresh", &!self.refresh_token.is_empty())
            .field("has_access", &self.access_token.is_some())
            .field("expires_at_ms", &self.expires_at_ms)
            .field("has_custom_client_id", &self.msa_client_id.is_some())
            .finish()
    }
}

/// Read one Prism MSA account's refresh & Minecraft tokens without modifying Prism's store.
pub fn export_entry(store: &Path, profile_id: &str) -> Result<ExportedPrismAccount> {
    let text = std::fs::read_to_string(store).with_context(|| format!("reading Prism's accounts from {}", store.display()))?;
    let parsed: Store = serde_json::from_str(&text).with_context(|| format!("parsing {}", store.display()))?;
    let entry = parsed
        .accounts
        .into_iter()
        .find(|e| e.kind == "MSA" && e.profile.as_ref().is_some_and(|p| p.id.eq_ignore_ascii_case(profile_id)))
        .with_context(|| format!("Prism has no Microsoft account with profile id {profile_id}"))?;
    ensure!(!entry.msa.refresh_token.is_empty(), "Prism account has no refresh token; sign it in inside Prism first");
    let profile = entry.profile.context("Prism entry missing profile")?;
    let msa_client_id = if entry.client_id.trim().is_empty() { None } else { Some(entry.client_id) };
    Ok(ExportedPrismAccount {
        id: profile.id,
        name: profile.name,
        refresh_token: entry.msa.refresh_token,
        access_token: if entry.ygg.token.is_empty() { None } else { Some(entry.ygg.token) },
        expires_at_ms: (entry.ygg.exp * 1000.0) as i64,
        msa_client_id,
    })
}

/// Prism Launcher's account store. Checks env override, native Linux/macOS/Windows data dirs, and Flatpak.
pub fn store() -> PathBuf {
    if let Ok(path) = std::env::var("TAZZY_PRISM_ACCOUNTS") {
        return path.into();
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            let p = PathBuf::from(appdata).join("PrismLauncher/accounts.json");
            if p.exists() {
                return p;
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        let home = PathBuf::from(std::env::var("HOME").unwrap_or_default());
        let p = home.join("Library/Application Support/PrismLauncher/accounts.json");
        if p.exists() {
            return p;
        }
    }
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_default());
    let native = std::env::var("XDG_DATA_HOME")
        .map_or_else(|_| home.join(".local/share"), PathBuf::from)
        .join("PrismLauncher/accounts.json");
    if native.exists() {
        return native;
    }
    let flatpak = home.join(".var/app/org.prismlauncher.PrismLauncher/data/PrismLauncher/accounts.json");
    if flatpak.exists() {
        return flatpak;
    }
    if let Some(real_home) = crate::modrinth::real_os_home()
        && real_home != home
    {
        let real_native = real_home.join(".local/share/PrismLauncher/accounts.json");
        if real_native.exists() {
            return real_native;
        }
        let real_flatpak = real_home.join(".var/app/org.prismlauncher.PrismLauncher/data/PrismLauncher/accounts.json");
        if real_flatpak.exists() {
            return real_flatpak;
        }
    }
    native
}

/// The player of the account Prism has selected: the one its next game starts with.
pub fn active_player(store: &Path) -> Result<Option<String>> {
    let text = std::fs::read_to_string(store).with_context(|| format!("reading Prism's accounts from {}", store.display()))?;
    let parsed: Store = serde_json::from_str(&text).with_context(|| format!("parsing {}", store.display()))?;
    Ok(parsed.accounts.into_iter().find(|e| e.active).and_then(|e| e.profile).map(|p| p.name))
}

/// What Prism Launcher writes to `org.prismlauncher.EntryPoint` on stdin before `launch` or `abort`.
#[derive(Debug, PartialEq, Eq)]
pub enum LaunchScript {
    /// Proceed with the launch; `raw` holds the exact stdin bytes to replay to EntryPoint.
    Launch { raw: Vec<u8>, player: Option<String>, uuid: Option<String> },
    /// Both `userName` and `param --username` were present and named different players.
    Conflict { user_name: String, param_user: String },
    /// Prism sent `abort`, or closed stdin before sending `launch`.
    Aborted,
}

/// Read Prism Launcher's `org.prismlauncher.EntryPoint` stdin script up through the terminating
/// `launch` or `abort` line without waiting for EOF (Prism keeps the pipe open after `launch`),
/// preserving the exact bytes so they can be replayed to Java.
pub fn read_launch(reader: impl std::io::Read) -> std::io::Result<LaunchScript> {
    use std::io::BufRead;
    let mut reader = std::io::BufReader::new(reader);
    let mut raw = Vec::new();
    let mut line = Vec::new();
    let mut user_name: Option<String> = None;
    let mut param_user: Option<String> = None;
    let mut param_uuid: Option<String> = None;
    let mut expect_param: Option<&'static str> = None;
    let mut saw_launch = false;
    let mut aborted = false;

    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        raw.extend_from_slice(&line);
        let text = String::from_utf8_lossy(&line);
        let trimmed = text.trim_end_matches(['\r', '\n']);
        match trimmed {
            "" => continue,
            "launch" => {
                saw_launch = true;
                break;
            }
            "abort" => {
                aborted = true;
                break;
            }
            _ => {}
        }
        if let Some(name) = trimmed.strip_prefix("userName ") {
            let name = name.trim();
            if !name.is_empty() {
                user_name = Some(name.to_string());
            }
        } else if let Some(val) = trimmed.strip_prefix("param ") {
            match expect_param.take() {
                Some("username") => {
                    let v = val.trim();
                    if !v.is_empty() {
                        param_user = Some(v.to_string());
                    }
                }
                Some("uuid") => {
                    let v = val.trim();
                    if !v.is_empty() {
                        param_uuid = Some(v.to_string());
                    }
                }
                _ => match val {
                    "--username" => expect_param = Some("username"),
                    "--uuid" => expect_param = Some("uuid"),
                    _ => {
                        if let Some(v) = val.strip_prefix("--username=").map(str::trim).filter(|s| !s.is_empty()) {
                            param_user = Some(v.to_string());
                        } else if let Some(v) = val.strip_prefix("--uuid=").map(str::trim).filter(|s| !s.is_empty()) {
                            param_uuid = Some(v.to_string());
                        }
                    }
                },
            }
        }
    }
    let trailing = reader.buffer();
    if !trailing.is_empty() {
        raw.extend_from_slice(trailing);
    }
    if aborted || !saw_launch {
        return Ok(LaunchScript::Aborted);
    }
    if let (Some(u), Some(p)) = (&user_name, &param_user)
        && !u.eq_ignore_ascii_case(p)
    {
        return Ok(LaunchScript::Conflict { user_name: u.clone(), param_user: p.clone() });
    }
    Ok(LaunchScript::Launch { raw, player: user_name.or(param_user), uuid: param_uuid })
}

fn entries(store: &Path) -> Result<Vec<Entry>> {
    let text = std::fs::read_to_string(store).with_context(|| format!("reading Prism's accounts from {}", store.display()))?;
    let parsed: Store = serde_json::from_str(&text).with_context(|| format!("parsing {}", store.display()))?;
    Ok(parsed.accounts.into_iter().filter(|e| e.kind == "MSA" && e.profile.is_some() && !e.msa.refresh_token.is_empty()).collect())
}

pub fn accounts(store: &Path) -> Result<Vec<Found>> {
    Ok(entries(store)?.into_iter().filter_map(|e| e.profile).map(|p| Found { id: p.id, name: p.name }).collect())
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Copy one account's tokens from Prism into the library's cache, under its profile id.
/// Nothing is sent anywhere. Returns the player name.
pub async fn import(store: &Path, cache_file: &Path, id: &str) -> Result<String> {
    let entry = entries(store)?
        .into_iter()
        .find(|e| e.profile.as_ref().is_some_and(|p| p.id == id))
        .with_context(|| format!("Prism has no signed-in account {id}; sign it in there first"))?;
    let profile = entry.profile.expect("filtered above");
    let account = CachedAccount {
        cache_key: id.into(),
        msa: ExpiringValue {
            expires_at: entry.msa.exp as u64,
            data: AccessTokenResponse {
                token_type: "Bearer".into(),
                expires_in: 0,
                scope: SCOPE.into(),
                access_token: entry.msa.token,
                refresh_token: entry.msa.refresh_token,
                user_id: if entry.client_id.trim().is_empty() { CLIENT_ID.into() } else { entry.client_id.trim().into() },
            },
        },
        // Only read during a renewal, and renewals are done here.
        xbl: ExpiringValue { expires_at: 0, data: XboxLiveAuth { token: String::new(), user_hash: String::new() } },
        mca: ExpiringValue {
            expires_at: if entry.ygg.token.is_empty() { 0 } else { entry.ygg.exp as u64 },
            data: MinecraftAuthResponse { username: id.into(), roles: vec![], access_token: entry.ygg.token, token_type: "Bearer".into(), expires_in: 0 },
        },
        profile: ProfileResponse { id: uuid::Uuid::parse_str(&profile.id).context("Prism's profile id")?, name: profile.name.clone(), skins: vec![], capes: vec![] },
    };
    cache::set_account_in_cache(cache_file, id, account).await?;
    Ok(profile.name)
}

#[derive(Deserialize)]
struct Fresh {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: u64,
}

/// Get an imported account a new Minecraft token if its current one has less than `margin`
/// left. True if one was fetched. This talks to Microsoft: only from a host that passes its
/// preflight.
pub async fn renew(cache_file: &Path, id: &str, margin: Duration) -> Result<bool> {
    let _one_at_a_time = RENEWING.lock().await;
    let old = cache::get_account_in_cache(cache_file, id).await.context("its tokens are not in the cache")?;
    if old.mca.expires_at > now().saturating_add(margin.as_secs()) {
        return Ok(false);
    }
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let client_id = if old.msa.data.user_id.trim().is_empty() { CLIENT_ID } else { old.msa.data.user_id.trim() };
    let form = [("client_id", client_id), ("grant_type", "refresh_token"), ("refresh_token", old.msa.data.refresh_token.as_str()), ("scope", SCOPE)];
    let answer = http.post(TOKEN_URL).form(&form).send().await.map_err(|e| e.without_url())?;
    let status = answer.status();
    let body: serde_json::Value = answer.json().await.unwrap_or_default();
    // Only Microsoft's error code is repeated ("invalid_grant"): the rest of an answer can hold tokens.
    ensure!(status.is_success(), "Microsoft refused the sign-in taken from Prism ({status} {})", body["error"].as_str().unwrap_or_default());
    let fresh: Fresh = serde_json::from_value(body).context("Microsoft's answer")?;
    let minecraft = auth::get_minecraft_token(&http, &format!("d={}", fresh.access_token)).await?;
    let profile = auth::get_profile(&http, &minecraft.minecraft_access_token).await?;
    let account = CachedAccount {
        cache_key: id.into(),
        msa: ExpiringValue {
            expires_at: now() + fresh.expires_in,
            data: AccessTokenResponse {
                expires_in: fresh.expires_in,
                access_token: fresh.access_token,
                // Microsoft hands out a new one with every renewal; the one Prism holds stays good.
                refresh_token: fresh.refresh_token.unwrap_or(old.msa.data.refresh_token),
                ..old.msa.data
            },
        },
        xbl: minecraft.xbl,
        mca: minecraft.mca,
        profile,
    };
    cache::set_account_in_cache(cache_file, id, account).await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use azalea::account::{Account, microsoft::MicrosoftAccountOpts};

    const ID: &str = "0123456789abcdef0123456789abcdef";

    fn prism_store(dir: &Path, minecraft_token_expires: u64) -> PathBuf {
        let msa = |id: &str, name: &str, client: &str, refresh: &str| {
            serde_json::json!({
                "type": "MSA", "msa-client-id": client, "entitlement": {"canPlayMinecraft": true},
                "msa": {"exp": 1.0, "iat": 0, "extra": {}, "refresh_token": refresh, "token": "msa-token"},
                "ygg": {"exp": minecraft_token_expires, "iat": 0, "token": "minecraft-token"},
                "profile": {"id": id, "name": name, "capes": [], "skin": {}},
            })
        };
        let accounts = serde_json::json!({"formatVersion": 3, "accounts": [
            msa(ID, "Alt_One", CLIENT_ID, "refresh-token"),
            {"type": "Offline", "profile": {"id": "ffffffffffffffffffffffffffffffff", "name": "Local"}},
            msa("11111111111111111111111111111111", "Signed_Out", CLIENT_ID, ""),
            msa("22222222222222222222222222222222", "Other_Build", "another-client-id", "refresh-token"),
        ]});
        let path = dir.join("accounts.json");
        std::fs::write(&path, accounts.to_string()).unwrap();
        path
    }

    #[test]
    fn an_account_from_prism_loads_without_a_sign_in() {
        let dir = std::env::temp_dir().join(format!("tazzy-prism-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cache_file = dir.join("auth.json");
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let store = prism_store(&dir, now() + 86_400);
            // offline accounts and ones Prism is signed out of are not offered
            let names: Vec<String> = accounts(&store).unwrap().into_iter().map(|a| a.name).collect();
            assert_eq!(names, ["Alt_One", "Other_Build"]);
            assert_eq!(import(&store, &cache_file, ID).await.unwrap(), "Alt_One");
            assert_eq!(import(&store, &cache_file, "22222222222222222222222222222222").await.unwrap(), "Other_Build");
            let exported_other = export_entry(&store, "22222222222222222222222222222222").unwrap();
            assert_eq!(exported_other.msa_client_id.as_deref(), Some("another-client-id"));
            let cached_other = cache::get_account_in_cache(&cache_file, "22222222222222222222222222222222").await.unwrap();
            assert_eq!(cached_other.msa.data.user_id, "another-client-id");
            assert!(import(&store, &cache_file, "11111111111111111111111111111111").await.is_err());
            // a Minecraft token with a day left needs no renewal, so nothing is sent
            assert!(!renew(&cache_file, ID, MARGIN).await.unwrap());
            // and the library takes the cached account as it is
            let opts = MicrosoftAccountOpts { cache_file: Some(cache_file.clone()), ..Default::default() };
            let account = Account::microsoft_with_opts(ID, opts).await.unwrap();
            assert_eq!((account.username(), account.access_token().as_deref()), ("Alt_One", Some("minecraft-token")));
            assert_eq!(account.uuid().simple().to_string(), ID);
            // an account that was never imported is an error, not a browser prompt
            assert!(renew(&cache_file, "33333333333333333333333333333333", MARGIN).await.is_err());
            // the game Prism starts next is its selected account's
            assert_eq!(active_player(&store).unwrap(), None);
            let text = std::fs::read_to_string(&store).unwrap().replacen("\"type\":\"MSA\"", "\"type\":\"MSA\",\"active\":true", 1);
            let selected = dir.join("selected.json");
            std::fs::write(&selected, text).unwrap();
            assert_eq!(active_player(&selected).unwrap().as_deref(), Some("Alt_One"));
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn launch_script_identifies_actual_player_without_waiting_for_eof() {
        use std::{io::Write, os::fd::FromRawFd};

        let full = b"mainClass net.fabricmc.loader.impl.launch.knot.KnotClient\n\
param --username\nparam AltPlayer\n\
param --uuid\nparam aaaaaaaa111122223333444455556666\n\
param --accessToken\nparam secret-token\n\
userName AltPlayer\nsessionId token:secret-token:aaaaaaaa111122223333444455556666\n\
launcher standard\nlaunch\n";
        assert_eq!(
            read_launch(&full[..]).unwrap(),
            LaunchScript::Launch {
                raw: full.to_vec(),
                player: Some("AltPlayer".into()),
                uuid: Some("aaaaaaaa111122223333444455556666".into()),
            }
        );

        // legacy (userName only) and param-only (including --flag=value) forms
        let legacy = b"userName Alt_One\nlauncher legacy\nlaunch\n";
        assert_eq!(read_launch(&legacy[..]).unwrap(), LaunchScript::Launch { raw: legacy.to_vec(), player: Some("Alt_One".into()), uuid: None });
        let param_eq = b"param --username=Alt_Two\nparam --uuid=01234567-89ab-cdef-0123-456789abcdef\nlaunch\n";
        assert_eq!(
            read_launch(&param_eq[..]).unwrap(),
            LaunchScript::Launch { raw: param_eq.to_vec(), player: Some("Alt_Two".into()), uuid: Some("01234567-89ab-cdef-0123-456789abcdef".into()) }
        );

        // non-UTF-8 bytes in unrelated lines survive verbatim
        let mut non_utf8 = b"windowTitle Prism \xff\xfe\nuserName Alt_Three\nlaunch\n".to_vec();
        assert_eq!(
            read_launch(&non_utf8[..]).unwrap(),
            LaunchScript::Launch { raw: non_utf8.clone(), player: Some("Alt_Three".into()), uuid: None }
        );
        non_utf8.clear();

        // conflicting userName vs param --username, missing player, abort, and premature EOF
        assert_eq!(
            read_launch(&b"param --username\nparam One\nuserName Two\nlaunch\n"[..]).unwrap(),
            LaunchScript::Conflict { user_name: "Two".into(), param_user: "One".into() }
        );
        assert_eq!(
            read_launch(&b"launcher standard\nlaunch\n"[..]).unwrap(),
            LaunchScript::Launch { raw: b"launcher standard\nlaunch\n".to_vec(), player: None, uuid: None }
        );
        assert_eq!(read_launch(&b"userName Alt_One\nabort\n"[..]).unwrap(), LaunchScript::Aborted);
        assert_eq!(read_launch(&b"userName Alt_One\n"[..]).unwrap(), LaunchScript::Aborted);

        // Prism keeps the pipe write end open after writing `launch\n`; read_launch must return immediately.
        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let reader = unsafe { std::fs::File::from_raw_fd(fds[0]) };
        let mut writer = unsafe { std::fs::File::from_raw_fd(fds[1]) };
        writer.write_all(full).unwrap();
        writer.flush().unwrap();
        let got = read_launch(reader).unwrap();
        // writer is STILL open here!
        assert_eq!(
            got,
            LaunchScript::Launch {
                raw: full.to_vec(),
                player: Some("AltPlayer".into()),
                uuid: Some("aaaaaaaa111122223333444455556666".into()),
            }
        );
        drop(writer);
    }
}
