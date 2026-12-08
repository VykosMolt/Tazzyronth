//! Accounts read from Modrinth App's SQLite database (`app.db`), so they need no browser sign-in.
//!
//! Modrinth App stores signed-in Minecraft accounts in the `minecraft_users` table with their
//! Microsoft OAuth refresh token (`client_id = 00000000402b5328` on `login.live.com`) and current
//! Minecraft access token. We only ever open `app.db` read-only with a busy timeout so WAL-mode
//! reads work safely while Modrinth App is running.
use std::{
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use azalea::auth::{
    AccessTokenResponse, MinecraftAuthResponse, ProfileResponse, XboxLiveAuth,
    cache::{self, CachedAccount, ExpiringValue},
};
use rusqlite::{Connection, OpenFlags};

/// Modrinth App's Microsoft OAuth client ID (official Minecraft Live client).
pub const CLIENT_ID: &str = "00000000402b5328";
/// A Minecraft token with less than this left is renewed before it is used.
pub const MARGIN: Duration = Duration::from_secs(2 * 3600);
const SCOPE: &str = "service::user.auth.xboxlive.com::MBI_SSL";

/// One renewal at a time: each rewrites the whole cache file.
static RENEWING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A Microsoft/Minecraft account found in Modrinth App's `app.db`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// Dashed UUID string as stored in Modrinth App.
    pub id: String,
    pub name: String,
    pub active: bool,
}

/// Full token record extracted from Modrinth App's `minecraft_users` table for importing into `vault_accounts`.
#[derive(Clone)]
pub struct ExportedModrinthAccount {
    pub id: String,
    pub name: String,
    pub refresh_token: Option<String>,
    pub access_token: Option<String>,
    pub expires_at_ms: i64,
}

impl std::fmt::Debug for ExportedModrinthAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExportedModrinthAccount")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("has_refresh", &self.refresh_token.as_ref().is_some_and(|s| !s.is_empty()))
            .field("has_access", &self.access_token.as_ref().is_some_and(|s| !s.is_empty()))
            .field("expires_at_ms", &self.expires_at_ms)
            .finish()
    }
}

/// Resolve the real OS user's home directory via `getpwuid(getuid())` as a fallback when launchers
/// like Modrinth App override `HOME` / `XDG_DATA_HOME` to `ModrinthApp/instance-data/...`.
#[cfg(unix)]
pub(crate) fn real_os_home() -> Option<PathBuf> {
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if pw.is_null() || (*pw).pw_dir.is_null() {
            return None;
        }
        let dir = std::ffi::CStr::from_ptr((*pw).pw_dir).to_string_lossy();
        let trimmed = dir.trim();
        if trimmed.is_empty() { None } else { Some(PathBuf::from(trimmed)) }
    }
}

#[cfg(not(unix))]
pub(crate) fn real_os_home() -> Option<PathBuf> {
    None
}

/// Modrinth App's SQLite store. Checks env override, ancestors of sandboxed launcher paths
/// (`HOME`/`XDG_DATA_HOME`/cwd when launched by Modrinth App), real OS home XDG dir, and Flatpak dir.
pub fn store() -> PathBuf {
    if let Ok(path) = std::env::var("TAZZY_MODRINTH_DB") {
        let trimmed = path.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }

    // 1. When launched from Modrinth App, HOME/XDG_DATA_HOME/cwd live inside
    //    `<ModrinthDir>/instance-data/...` or `<ModrinthDir>/profiles/<name>` — walk ancestors
    //    first so custom Modrinth storage directories are found automatically.
    let mut seed_dirs: Vec<PathBuf> = Vec::new();
    for var in ["HOME", "XDG_DATA_HOME", "XDG_CONFIG_HOME"] {
        if let Ok(val) = std::env::var(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                seed_dirs.push(PathBuf::from(trimmed));
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        seed_dirs.push(cwd);
    }
    for seed in &seed_dirs {
        for ancestor in seed.ancestors().take(5) {
            let candidate = ancestor.join("app.db");
            if candidate.is_file() {
                return candidate;
            }
        }
    }

    // 2. Check OS-native & Flatpak locations under both real OS home (passwd) and $HOME / %APPDATA%.
    let mut homes: Vec<PathBuf> = Vec::new();
    if let Some(real_home) = real_os_home() {
        homes.push(real_home);
    }
    if let Ok(env_home) = std::env::var("HOME") {
        let p = PathBuf::from(env_home.trim());
        if !p.as_os_str().is_empty() && !homes.contains(&p) {
            homes.push(p);
        }
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    #[cfg(target_os = "windows")]
    {
        for var in ["APPDATA", "LOCALAPPDATA"] {
            if let Ok(base) = std::env::var(var) {
                let p = PathBuf::from(base.trim());
                if !p.as_os_str().is_empty() {
                    candidates.push(p.join("ModrinthApp/app.db"));
                    candidates.push(p.join("com.modrinth.theseus/app.db"));
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        for home in &homes {
            let app_support = home.join("Library/Application Support");
            candidates.push(app_support.join("ModrinthApp/app.db"));
            candidates.push(app_support.join("com.modrinth.theseus/app.db"));
        }
    }
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        let p = PathBuf::from(xdg.trim());
        if !p.as_os_str().is_empty() {
            candidates.push(p.join("ModrinthApp/app.db"));
            candidates.push(p.join("com.modrinth.theseus/app.db"));
        }
    }
    for home in &homes {
        candidates.push(home.join(".local/share/ModrinthApp/app.db"));
        candidates.push(home.join(".local/share/com.modrinth.theseus/app.db"));
        candidates.push(home.join(".var/app/com.modrinth.ModrinthApp/data/ModrinthApp/app.db"));
        candidates.push(home.join(".var/app/com.modrinth.ModrinthApp/data/com.modrinth.theseus/app.db"));
    }
    for candidate in &candidates {
        if candidate.is_file() {
            return candidate.clone();
        }
    }
    candidates
        .into_iter()
        .next()
        .unwrap_or_else(|| PathBuf::from(".local/share/ModrinthApp/app.db"))
}

fn open_readonly(store: &Path) -> Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(store, flags)
        .with_context(|| format!("opening Modrinth App database at {}", store.display()))?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(3));
    Ok(conn)
}

fn normalize_expires_ms(raw: i64) -> i64 {
    if raw <= 0 {
        0
    } else if raw > 10_000_000_000 {
        // Already epoch milliseconds.
        raw
    } else {
        // Modrinth stores Unix epoch seconds in `minecraft_users.expires`.
        raw.saturating_mul(1000)
    }
}

/// List signed-in Minecraft accounts in Modrinth App's `app.db`, active account first.
pub fn accounts(store: &Path) -> Result<Vec<Found>> {
    let conn = open_readonly(store)?;
    let mut stmt = conn
        .prepare(
            "SELECT uuid, username, active
             FROM minecraft_users
             WHERE trim(uuid) != '' AND trim(username) != ''
               AND (trim(refresh_token) != '' OR trim(access_token) != '')
             ORDER BY active DESC, username COLLATE NOCASE ASC",
        )
        .with_context(|| format!("querying minecraft_users in {}", store.display()))?;
    let rows = stmt
        .query_map([], |r| {
            let id: String = r.get(0)?;
            let name: String = r.get(1)?;
            let active: i64 = r.get(2).unwrap_or(0);
            Ok(Found {
                id: id.trim().to_string(),
                name: name.trim().to_string(),
                active: active != 0,
            })
        })
        .with_context(|| format!("reading minecraft_users from {}", store.display()))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Read one Modrinth App account's refresh & Minecraft tokens without modifying `app.db`.
pub fn export_entry(store: &Path, profile_id: &str) -> Result<ExportedModrinthAccount> {
    let conn = open_readonly(store)?;
    let needle = profile_id.trim().replace('-', "").to_ascii_lowercase();
    let mut stmt = conn
        .prepare(
            "SELECT uuid, username, access_token, refresh_token, expires
             FROM minecraft_users
             WHERE lower(replace(trim(uuid), '-', '')) = ?1
             LIMIT 1",
        )
        .with_context(|| format!("querying Modrinth user {profile_id} in {}", store.display()))?;
    let row = stmt
        .query_row([&needle], |r| {
            let uuid: String = r.get(0)?;
            let username: String = r.get(1)?;
            let access: String = r.get::<_, Option<String>>(2)?.unwrap_or_default();
            let refresh: String = r.get::<_, Option<String>>(3)?.unwrap_or_default();
            let expires: i64 = r.get::<_, Option<i64>>(4)?.unwrap_or(0);
            Ok((uuid, username, access, refresh, expires))
        })
        .ok()
        .with_context(|| format!("Modrinth App has no Minecraft account with UUID {profile_id}"))?;

    let access_token = {
        let t = row.2.trim();
        if t.is_empty() { None } else { Some(t.to_string()) }
    };
    let refresh_token = {
        let t = row.3.trim();
        if t.is_empty() { None } else { Some(t.to_string()) }
    };
    ensure!(
        refresh_token.is_some() || access_token.is_some(),
        "Modrinth account has neither refresh token nor access token; sign it in inside Modrinth App first"
    );

    Ok(ExportedModrinthAccount {
        id: row.0.trim().to_string(),
        name: row.1.trim().to_string(),
        refresh_token,
        access_token,
        expires_at_ms: normalize_expires_ms(row.4),
    })
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Copy one Modrinth App account's tokens into Azalea's auth cache under `id`.
/// Nothing is sent over the network. Returns the player name.
pub async fn import(store: &Path, cache_file: &Path, id: &str) -> Result<String> {
    let entry = export_entry(store, id)?;
    let parsed_uuid = uuid::Uuid::parse_str(&entry.id).context("Modrinth profile UUID")?;
    let mca_expires_secs = if entry.access_token.is_some() && entry.expires_at_ms > 0 {
        (entry.expires_at_ms / 1000) as u64
    } else {
        0
    };
    let account = CachedAccount {
        cache_key: id.into(),
        msa: ExpiringValue {
            expires_at: 0,
            data: AccessTokenResponse {
                token_type: "Bearer".into(),
                expires_in: 0,
                scope: SCOPE.into(),
                access_token: String::new(),
                refresh_token: entry.refresh_token.unwrap_or_default(),
                user_id: CLIENT_ID.into(),
            },
        },
        xbl: ExpiringValue { expires_at: 0, data: XboxLiveAuth { token: String::new(), user_hash: String::new() } },
        mca: ExpiringValue {
            expires_at: mca_expires_secs,
            data: MinecraftAuthResponse {
                username: id.into(),
                roles: vec![],
                access_token: entry.access_token.unwrap_or_default(),
                token_type: "Bearer".into(),
                expires_in: 0,
            },
        },
        profile: ProfileResponse { id: parsed_uuid, name: entry.name.clone(), skins: vec![], capes: vec![] },
    };
    cache::set_account_in_cache(cache_file, id, account).await?;
    Ok(entry.name)
}

/// Renew an imported Modrinth App account's Minecraft token if it has less than `margin` left.
/// Returns `true` if a fresh token was fetched.
pub async fn renew(cache_file: &Path, id: &str, margin: Duration) -> Result<bool> {
    let _one_at_a_time = RENEWING.lock().await;
    let old = cache::get_account_in_cache(cache_file, id).await.context("its tokens are not in the cache")?;
    if !old.mca.data.access_token.is_empty() && old.mca.expires_at > now_secs().saturating_add(margin.as_secs()) {
        return Ok(false);
    }
    ensure!(
        !old.msa.data.refresh_token.trim().is_empty(),
        "Modrinth account {id} has no refresh token; sign it in inside Modrinth App and re-import"
    );
    match crate::accounts::refresh_modrinth_token(&old.msa.data.refresh_token, None).await {
        Ok(outcome) => {
            let parsed_uuid = uuid::Uuid::parse_str(&outcome.uuid).unwrap_or(old.profile.id);
            let expires_at = (outcome.expires_at_ms.max(0) / 1000) as u64;
            let updated = CachedAccount {
                cache_key: id.into(),
                msa: ExpiringValue {
                    expires_at: now_secs() + 3600,
                    data: AccessTokenResponse {
                        refresh_token: outcome.refresh_token,
                        ..old.msa.data
                    },
                },
                xbl: old.xbl,
                mca: ExpiringValue {
                    expires_at,
                    data: MinecraftAuthResponse {
                        access_token: outcome.access_token,
                        ..old.mca.data
                    },
                },
                profile: ProfileResponse { id: parsed_uuid, name: outcome.username, ..old.profile },
            };
            cache::set_account_in_cache(cache_file, id, updated).await?;
            Ok(true)
        }
        Err((err, rotated)) => {
            if let Some(new_rt) = rotated {
                let mut preserved = old;
                preserved.msa.data.refresh_token = new_rt;
                let _ = cache::set_account_in_cache(cache_file, id, preserved).await;
            }
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_test_db(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE minecraft_users (
                uuid TEXT NOT NULL PRIMARY KEY,
                active INTEGER NOT NULL DEFAULT FALSE,
                username TEXT NOT NULL,
                access_token TEXT NOT NULL,
                refresh_token TEXT NOT NULL,
                expires INTEGER NOT NULL
            );
            INSERT INTO minecraft_users VALUES
                ('069a79f4-44e9-4726-a5be-fca90e38aaf5', 0, 'BetaPlayer', 'mc-tok-beta', 'ms-ref-beta', 1796673231),
                ('853c80ef-3c37-49fd-aa49-938b674adae6', 1, 'AlphaActive', 'mc-tok-alpha', 'ms-ref-alpha', 1796672333),
                ('11111111-2222-3333-4444-555555555555', 0, 'EmptyTokens', '', '', 0);",
        )
        .unwrap();
    }

    #[test]
    fn lists_active_first_and_exports_with_sec_to_ms_and_redacted_debug() {
        let dir = std::env::temp_dir().join(format!("tazzy-modrinth-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("app.db");
        create_test_db(&db);

        let found = accounts(&db).unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].name, "AlphaActive");
        assert!(found[0].active);
        assert_eq!(found[1].name, "BetaPlayer");
        assert!(!found[1].active);

        // Undashed lookup should match dashed UUID in app.db.
        let exp = export_entry(&db, "069a79f444e94726a5befca90e38aaf5").unwrap();
        assert_eq!(exp.name, "BetaPlayer");
        assert_eq!(exp.access_token.as_deref(), Some("mc-tok-beta"));
        assert_eq!(exp.refresh_token.as_deref(), Some("ms-ref-beta"));
        assert_eq!(exp.expires_at_ms, 1_796_673_231_000);

        let dbg = format!("{exp:?}");
        assert!(!dbg.contains("mc-tok-beta"), "Debug must never leak access_token");
        assert!(!dbg.contains("ms-ref-beta"), "Debug must never leak refresh_token");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn modrinth_account_imports_into_azalea_cache_and_loads_without_sign_in() {
        use azalea::account::{Account, microsoft::MicrosoftAccountOpts};

        let dir = std::env::temp_dir().join(format!("tazzy-modrinth-import-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("app.db");
        let far_future = (now_secs() + 24 * 3600) as i64;
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE minecraft_users (
                uuid TEXT NOT NULL PRIMARY KEY,
                active INTEGER NOT NULL DEFAULT FALSE,
                username TEXT NOT NULL,
                access_token TEXT NOT NULL,
                refresh_token TEXT NOT NULL,
                expires INTEGER NOT NULL
            );
            INSERT INTO minecraft_users VALUES
                ('069a79f4-44e9-4726-a5be-fca90e38aaf5', 1, 'ModrinthAlt', 'mc-live-tok', 'ms-ref-tok', {far_future});"
        ))
        .unwrap();
        drop(conn);

        let cache = dir.join("auth.json");
        let key = "069a79f444e94726a5befca90e38aaf5";
        let name = import(&db, &cache, key).await.unwrap();
        assert_eq!(name, "ModrinthAlt");
        // Token is fresh -> renew() must be a no-op with zero network calls.
        assert!(!renew(&cache, key, MARGIN).await.unwrap());
        let opts = MicrosoftAccountOpts { cache_file: Some(cache), ..Default::default() };
        let acc = Account::microsoft_with_opts(key, opts).await.unwrap();
        assert_eq!(acc.username(), "ModrinthAlt");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
