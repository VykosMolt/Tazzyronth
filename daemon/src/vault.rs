//! Portable encrypted token & secret vault for Linux x86_64.
//!
//! Uses `systemd-creds --user` (TPM / host key) when available and enabled, and falls back
//! transparently to AES-256-GCM (via `aws-lc-rs`) with an owner-only (`0600`) key file so
//! Tazzyronth works on any Linux distribution (with or without systemd/TPM).

use std::{
    collections::HashMap,
    fs,
    io::{ErrorKind, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Mutex, OnceLock},
};

use anyhow::{Context, Result, bail, ensure};
use aws_lc_rs::{
    aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey},
    rand::{SecureRandom, SystemRandom},
};

const MAGIC_AES_V1: &[u8; 4] = b"TZV1";
const AAD_V1: &[u8] = b"tazzyronth-vault-v1";
const KEY_LEN: usize = 32;

/// In-memory cache of loaded master AES keys keyed by canonical keyfile path so high-frequency
/// operations (`account_list`, chat/policy checks) never hammer disk.
static KEY_CACHE: OnceLock<Mutex<HashMap<PathBuf, [u8; KEY_LEN]>>> = OnceLock::new();
static KEY_INIT_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static PREFERRED_VAULT_MODE: OnceLock<Mutex<VaultMode>> = OnceLock::new();

fn key_cache() -> &'static Mutex<HashMap<PathBuf, [u8; KEY_LEN]>> {
    KEY_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn key_init_lock() -> &'static Mutex<()> {
    KEY_INIT_LOCK.get_or_init(|| Mutex::new(()))
}

/// Configure the preferred sealing backend for SQLite secret vault master keys.
pub fn set_preferred_vault_mode(mode: VaultMode) {
    *PREFERRED_VAULT_MODE.get_or_init(|| Mutex::new(VaultMode::Auto)).lock().unwrap() = mode;
}

fn preferred_vault_mode() -> VaultMode {
    *PREFERRED_VAULT_MODE.get_or_init(|| Mutex::new(VaultMode::Auto)).lock().unwrap()
}

/// Preferred sealing backend.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VaultMode {
    /// Prefer `systemd-creds --user` when functional, otherwise fall back to AES-256-GCM.
    #[default]
    Auto,
    /// Require `systemd-creds --user` (fail if unavailable).
    SystemdCreds,
    /// Always use portable AES-256-GCM with an owner-only key file.
    AesGcm,
}

/// Runtime directory for the decrypted Azalea token cache (RAM tmpfs when `XDG_RUNTIME_DIR`
/// is available, otherwise an owner-only `.runtime/` folder beside the sealed file). Each sealed
/// cache gets a folder of its own, so two daemons (the mod's sidecar and a standalone one, or a
/// test run) never read, re-seal or delete each other's decrypted tokens.
pub fn plain_cache_path(sealed: &Path) -> Result<PathBuf> {
    let dir = match std::env::var("XDG_RUNTIME_DIR").ok().filter(|s| !s.is_empty()) {
        Some(rt) => {
            let base = PathBuf::from(rt).join("tazzyronth");
            fs::create_dir_all(&base).with_context(|| format!("creating runtime dir {}", base.display()))?;
            fs::set_permissions(&base, fs::Permissions::from_mode(0o700))?;
            let abs = std::path::absolute(sealed).unwrap_or_else(|_| sealed.to_path_buf());
            let hash = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, abs.as_os_str().as_encoded_bytes());
            base.join(hash.as_ref()[..6].iter().map(|b| format!("{b:02x}")).collect::<String>())
        }
        None => sealed.parent().unwrap_or_else(|| Path::new(".")).join(".runtime"),
    };
    fs::create_dir_all(&dir).with_context(|| format!("creating runtime dir {}", dir.display()))?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    Ok(dir.join("auth.json"))
}

fn key_path_for(sealed: &Path) -> PathBuf {
    sealed.parent().unwrap_or_else(|| Path::new(".")).join("tazzy-seal.key")
}

fn cred_key_path_for(sealed: &Path) -> PathBuf {
    sealed.parent().unwrap_or_else(|| Path::new(".")).join("tazzy-seal.key.cred")
}

fn unique_tmp_path(dest: &Path) -> PathBuf {
    let name = dest.file_name().and_then(|n| n.to_str()).unwrap_or("vault");
    let unique = format!(".{name}.{}.{}.tmp", std::process::id(), uuid::Uuid::new_v4());
    dest.parent().unwrap_or_else(|| Path::new(".")).join(unique)
}

/// Encrypt an arbitrary secret blob (e.g., per-account credentials or proxy password in SQLite)
/// using the owner-only (`0600`) AES-256-GCM master key stored in `data_dir/tazzy-seal.key`.
pub fn encrypt_secret(data_dir: &Path, plaintext: &[u8]) -> Result<Vec<u8>> {
    let sentinel = data_dir.join("vault.sentinel");
    let key = load_or_create_key(&sentinel)?;
    encrypt_bytes_aes(&key, plaintext)
}

/// Decrypt a secret blob produced by [`encrypt_secret`].
pub fn decrypt_secret(data_dir: &Path, blob: &[u8]) -> Result<Vec<u8>> {
    let sentinel = data_dir.join("vault.sentinel");
    let key = load_or_create_key(&sentinel)?;
    decrypt_bytes_aes(&key, blob)
}

fn read_verified_key(path: &Path) -> Result<[u8; KEY_LEN]> {
    let mode = fs::metadata(path)?.permissions().mode();
    ensure!(mode & 0o077 == 0, "{} is readable by other users; run: chmod 600 {}", path.display(), path.display());
    let raw = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    ensure!(raw.len() == KEY_LEN, "corrupt vault key file {} (expected {KEY_LEN} bytes, got {})", path.display(), raw.len());
    let mut key = [0u8; KEY_LEN];
    key.copy_from_slice(&raw);
    Ok(key)
}

fn load_or_create_key(sealed: &Path) -> Result<[u8; KEY_LEN]> {
    let path = key_path_for(sealed);
    let cred_path = cred_key_path_for(sealed);
    if let Some(&cached) = key_cache().lock().unwrap().get(&path) {
        return Ok(cached);
    }
    let _guard = key_init_lock().lock().unwrap();
    if let Some(&cached) = key_cache().lock().unwrap().get(&path) {
        return Ok(cached);
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    // 1. If a systemd-creds sealed master key already exists, unseal directly into memory via stdout (never to disk).
    if cred_path.exists() {
        let key = try_systemd_creds_decrypt_stdout("tazzyronth-master-key", &cred_path)?;
        key_cache().lock().unwrap().insert(path, key);
        return Ok(key);
    }

    // 2. If raw keyfile already exists, verify permissions + length and use it.
    if path.exists() {
        let key = read_verified_key(&path)?;
        key_cache().lock().unwrap().insert(path, key);
        return Ok(key);
    }

    // 3. Generate a fresh 32-byte key and publish atomically (0600 tmp -> write+fsync -> hard_link -> unlink tmp)
    // so concurrent first-run processes can NEVER observe a 0-byte key file.
    let rng = SystemRandom::new();
    let mut fresh = [0u8; KEY_LEN];
    rng.fill(&mut fresh).map_err(|_| anyhow::anyhow!("CSPRNG failure generating vault key"))?;

    let mode = preferred_vault_mode();
    if matches!(mode, VaultMode::SystemdCreds | VaultMode::Auto) {
        let tmp_cred = unique_tmp_path(&cred_path);
        let cred_attempt = (|| -> Result<[u8; KEY_LEN]> {
            try_systemd_creds_encrypt_stdin("tazzyronth-master-key", &fresh, &tmp_cred)?;
            match fs::hard_link(&tmp_cred, &cred_path) {
                Ok(()) => Ok(fresh),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    try_systemd_creds_decrypt_stdout("tazzyronth-master-key", &cred_path)
                }
                Err(e) => Err(e.into()),
            }
        })();
        let _ = fs::remove_file(&tmp_cred);
        match cred_attempt {
            Ok(key) => {
                key_cache().lock().unwrap().insert(path, key);
                return Ok(key);
            }
            Err(e) if mode == VaultMode::SystemdCreds => return Err(e),
            Err(_) => {} // VaultMode::Auto falls back cleanly to portable 0600 AES master key.
        }
    }

    let tmp = unique_tmp_path(&path);
    let mut file = fs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(&tmp)?;
    if let Err(e) = file.write_all(&fresh).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    drop(file);
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    let key = match fs::hard_link(&tmp, &path) {
        Ok(()) => fresh,
        Err(e) if e.kind() == ErrorKind::AlreadyExists => read_verified_key(&path)?,
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("publishing {}", path.display()));
        }
    };
    let _ = fs::remove_file(&tmp);

    key_cache().lock().unwrap().insert(path, key);
    Ok(key)
}

pub fn encrypt_bytes_aes(key: &[u8; KEY_LEN], plaintext: &[u8]) -> Result<Vec<u8>> {
    let rng = SystemRandom::new();
    let mut nonce_bytes = [0u8; NONCE_LEN];
    rng.fill(&mut nonce_bytes).map_err(|_| anyhow::anyhow!("CSPRNG failure generating nonce"))?;
    let unbound = UnboundKey::new(&AES_256_GCM, key).map_err(|_| anyhow::anyhow!("invalid AES-256-GCM key"))?;
    let cipher = LessSafeKey::new(unbound);
    let mut in_out = plaintext.to_vec();
    cipher
        .seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce_bytes), Aad::from(AAD_V1), &mut in_out)
        .map_err(|_| anyhow::anyhow!("AES-256-GCM encryption failed"))?;
    let mut out = Vec::with_capacity(MAGIC_AES_V1.len() + NONCE_LEN + in_out.len());
    out.extend_from_slice(MAGIC_AES_V1);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&in_out);
    Ok(out)
}

pub fn decrypt_bytes_aes(key: &[u8; KEY_LEN], blob: &[u8]) -> Result<Vec<u8>> {
    ensure!(blob.len() >= MAGIC_AES_V1.len() + NONCE_LEN + 16, "vault blob truncated");
    ensure!(&blob[..4] == MAGIC_AES_V1, "vault blob missing TZV1 header");
    let mut nonce_bytes = [0u8; NONCE_LEN];
    nonce_bytes.copy_from_slice(&blob[4..4 + NONCE_LEN]);
    let mut in_out = blob[4 + NONCE_LEN..].to_vec();
    let unbound = UnboundKey::new(&AES_256_GCM, key).map_err(|_| anyhow::anyhow!("invalid AES-256-GCM key"))?;
    let cipher = LessSafeKey::new(unbound);
    let plain = cipher
        .open_in_place(Nonce::assume_unique_for_key(nonce_bytes), Aad::from(AAD_V1), &mut in_out)
        .map_err(|_| anyhow::anyhow!("AES-256-GCM decryption failed (wrong key or tampered ciphertext)"))?;
    Ok(plain.to_vec())
}

fn try_systemd_creds(verb: &str, name: &str, from: &Path, to: &Path) -> Result<()> {
    let _ = fs::remove_file(to);
    let out = Command::new("systemd-creds")
        .args(["--user", verb, &format!("--name={name}")])
        .args([from, to])
        .env("SYSTEMD_NO_POLKIT", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .context("running systemd-creds")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("systemd-creds {verb} failed ({}): {}", out.status, stderr.trim());
    }
    fs::set_permissions(to, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("setting 0600 on {}", to.display()))?;
    Ok(())
}

fn try_systemd_creds_decrypt_stdout(name: &str, from: &Path) -> Result<[u8; KEY_LEN]> {
    let out = Command::new("systemd-creds")
        .args(["--user", "decrypt", &format!("--name={name}")])
        .arg(from)
        .arg("-")
        .env("SYSTEMD_NO_POLKIT", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .context("running systemd-creds decrypt")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("systemd-creds decrypt failed ({}): {}", out.status, stderr.trim());
    }
    ensure!(
        out.stdout.len() == KEY_LEN,
        "corrupt decrypted vault key from {} (expected {KEY_LEN} bytes, got {})",
        from.display(),
        out.stdout.len()
    );
    let mut key = [0u8; KEY_LEN];
    key.copy_from_slice(&out.stdout);
    Ok(key)
}

fn try_systemd_creds_encrypt_stdin(name: &str, plaintext: &[u8], to: &Path) -> Result<()> {
    let _ = fs::remove_file(to);
    let mut child = Command::new("systemd-creds")
        .args(["--user", "encrypt", &format!("--name={name}"), "-"])
        .arg(to)
        .env("SYSTEMD_NO_POLKIT", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawning systemd-creds encrypt")?;
    let write_res = if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(plaintext)
    } else {
        Ok(())
    };
    let out = child.wait_with_output().context("waiting for systemd-creds encrypt")?;
    if !out.status.success() {
        let _ = fs::remove_file(to);
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("systemd-creds encrypt failed ({}): {}", out.status, stderr.trim());
    }
    write_res.context("writing key to systemd-creds stdin")?;
    fs::set_permissions(to, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("setting 0600 on {}", to.display()))?;
    Ok(())
}

fn write_atomic_private(dest: &Path, data: &[u8]) -> Result<()> {
    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let tmp = unique_tmp_path(dest);
    let mut file = fs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(&tmp)?;
    if let Err(e) = file.write_all(data).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    drop(file);
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    if let Err(e) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

/// Seal `plain` to `sealed` using the configured backend.
pub fn seal_file(plain: &Path, sealed: &Path, mode: VaultMode) -> Result<()> {
    if !plain.exists() {
        return Ok(());
    }
    if let Some(parent) = sealed.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    match mode {
        VaultMode::SystemdCreds => {
            let tmp = unique_tmp_path(sealed);
            if let Err(e) = try_systemd_creds("encrypt", "tazzyronth-auth", plain, &tmp) {
                let _ = fs::remove_file(&tmp);
                return Err(e);
            }
            fs::rename(&tmp, sealed)?;
            Ok(())
        }
        VaultMode::Auto => {
            let tmp = unique_tmp_path(sealed);
            if try_systemd_creds("encrypt", "tazzyronth-auth", plain, &tmp).is_ok() {
                fs::rename(&tmp, sealed)?;
                return Ok(());
            }
            let _ = fs::remove_file(&tmp);
            let key = load_or_create_key(sealed)?;
            let plaintext = fs::read(plain).with_context(|| format!("reading {}", plain.display()))?;
            let ciphertext = encrypt_bytes_aes(&key, &plaintext)?;
            write_atomic_private(sealed, &ciphertext)
        }
        VaultMode::AesGcm => {
            let key = load_or_create_key(sealed)?;
            let plaintext = fs::read(plain).with_context(|| format!("reading {}", plain.display()))?;
            let ciphertext = encrypt_bytes_aes(&key, &plaintext)?;
            write_atomic_private(sealed, &ciphertext)
        }
    }
}

/// Unseal `sealed` into `plain`, auto-detecting AES-256-GCM (`TZV1`) vs `systemd-creds`.
pub fn unseal_file(sealed: &Path, plain: &Path) -> Result<()> {
    if !sealed.exists() {
        return Ok(());
    }
    let raw = fs::read(sealed).with_context(|| format!("reading {}", sealed.display()))?;
    if raw.starts_with(MAGIC_AES_V1) {
        let key = load_or_create_key(sealed)?;
        let plaintext = decrypt_bytes_aes(&key, &raw)?;
        return write_atomic_private(plain, &plaintext);
    }
    // Unseal via systemd-creds into a unique 0600 tmpfile and atomically rename into place.
    let tmp = unique_tmp_path(plain);
    if try_systemd_creds("decrypt", "tazzyronth-auth", sealed, &tmp).is_ok() {
        fs::rename(&tmp, plain)?;
        return Ok(());
    }
    let _ = fs::remove_file(&tmp);
    bail!("unsealing {} via systemd-creds failed", sealed.display())
}

/// Convenience wrapper returning the runtime plaintext path and unsealing into it if `sealed` exists.
pub fn unseal_to_runtime(sealed: &Path) -> Result<PathBuf> {
    let plain = plain_cache_path(sealed)?;
    unseal_file(sealed, &plain)?;
    Ok(plain)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_sealed_cache_gets_its_own_plaintext_path() {
        // XDG_RUNTIME_DIR is read, not set: tests run in parallel and share the environment.
        let a = plain_cache_path(Path::new("/srv/one/auth.cred")).unwrap();
        let b = plain_cache_path(Path::new("/srv/two/auth.cred")).unwrap();
        assert_ne!(a, b, "two daemons must not share decrypted tokens");
        assert_eq!(a, plain_cache_path(Path::new("/srv/one/auth.cred")).unwrap(), "the same cache always lands in the same place");
        if std::env::var("XDG_RUNTIME_DIR").is_ok_and(|s| !s.is_empty()) {
            let _ = fs::remove_dir(a.parent().unwrap());
            let _ = fs::remove_dir(b.parent().unwrap());
        }
    }

    #[test]
    fn aes_gcm_vault_round_trips_and_rejects_tamper() {
        let dir = std::env::temp_dir().join(format!("tazzyronth-vault-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let plain = dir.join("plain.json");
        let sealed = dir.join("auth.cred");
        let out = dir.join("out.json");
        fs::write(&plain, b"{\"access_token\":\"super-secret-value\"}").unwrap();

        seal_file(&plain, &sealed, VaultMode::AesGcm).unwrap();
        let raw_sealed = fs::read(&sealed).unwrap();
        assert!(raw_sealed.starts_with(MAGIC_AES_V1));
        assert!(!raw_sealed.windows(12).any(|w| w == b"super-secret"));

        unseal_file(&sealed, &out).unwrap();
        assert_eq!(fs::read(&out).unwrap(), b"{\"access_token\":\"super-secret-value\"}");

        let mut tampered = raw_sealed;
        let last = tampered.len() - 1;
        tampered[last] ^= 0xFF;
        fs::write(&sealed, &tampered).unwrap();
        assert!(unseal_file(&sealed, &out).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_mode_always_produces_ciphertext_and_round_trips() {
        let dir = std::env::temp_dir().join(format!("tazzyronth-vault-auto-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let plain = dir.join("plain.json");
        let sealed = dir.join("auth.cred");
        let out = dir.join("out.json");
        fs::write(&plain, b"token-payload-12345").unwrap();

        seal_file(&plain, &sealed, VaultMode::Auto).unwrap();
        assert!(sealed.exists());
        assert!(!fs::read(&sealed).unwrap().windows(13).any(|w| w == b"token-payload"));

        unseal_file(&sealed, &out).unwrap();
        assert_eq!(fs::read(&out).unwrap(), b"token-payload-12345");

        let _ = fs::remove_dir_all(&dir);
    }
}
