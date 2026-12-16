//! The library session: the native Apple ID sign-in's DRM account token ([`link_drm_account`]),
//! checked against Apple Music API and saved in the OS credential store.
//! Every function here blocks; callers run them on workers. Tokens are never logged.
//!
//! The OS store is preferred. If it cannot be written (no Secret Service on Linux, for
//! example), the session is saved as owner-only JSON under the config directory. Each save
//! carries a generation so a newer fallback is not hidden by an older keyring entry once the
//! keyring can be read again. Sign-out writes a newer tombstone when that entry cannot be
//! deleted, so a later read cannot sign the user back in.

use std::path::{Path, PathBuf};

use lyra_core::{Credentials, DrmAccount, Error};

const SERVICE: &str = "dev.lyra.apple-music";
// Named for the web sign-in that came first. Kept so saved sessions still load.
const ACCOUNT: &str = "web-session";

/// Why the signed-in DRM account could not become the library session.
#[derive(Debug, PartialEq, Eq)]
pub enum LinkError {
    /// Apple Music API answered 401/403 to the account's token.
    Rejected,
    /// Anything else (player, network). Retrying may work.
    Failed(String),
}

/// What [`link_drm_account`] needs: `Backend` in the app, fakes in tests.
pub trait AccountServices {
    fn drm_account(&self) -> lyra_core::Result<DrmAccount>;
    /// The web developer JWT (`Authorization: Bearer …`).
    fn developer_token(&self) -> lyra_core::Result<String>;
    /// Hands credentials to the catalog and the player.
    fn apply_credentials(&self, creds: &Credentials) -> lyra_core::Result<()>;
    /// `GET /v1/me/storefront` with the applied credentials.
    fn account_storefront(&self) -> lyra_core::Result<String>;
}

/// Uses the DRM sign-in's Media-User-Token as the library credential, with the developer
/// token Lyra already scrapes, exactly like a web session (`Authorization: Bearer <dev>` +
/// `Media-User-Token`). `GET /v1/me/storefront` both proves Apple Music API accepts the token
/// and turns the DRM layer's numeric storefront ID into the two-letter code amp-api paths
/// take. If Apple refuses the token, the signed-out credentials are put back.
pub fn link_drm_account(svc: &impl AccountServices) -> Result<Credentials, LinkError> {
    let account = svc.drm_account().map_err(|e| match e {
        Error::Unauthorized => {
            LinkError::Failed("the Apple ID sign-in has not finished. Try again.".into())
        }
        e => LinkError::Failed(e.to_string()),
    })?;
    let developer_token = svc
        .developer_token()
        .map_err(|e| LinkError::Failed(format!("couldn't reach Apple Music ({e})")))?;
    let mut creds = Credentials {
        developer_token,
        media_user_token: account.media_user_token,
        storefront: String::new(),
    };
    if !creds.signed_in() {
        return Err(LinkError::Failed(
            "Apple Music returned an empty session.".into(),
        ));
    }
    svc.apply_credentials(&creds)
        .map_err(|e| LinkError::Failed(e.to_string()))?;
    let checked = match svc.account_storefront() {
        Ok(code) if !code.trim().is_empty() => Ok(code.trim().to_ascii_lowercase()),
        Ok(_) => Err(LinkError::Failed(
            "Apple Music didn't report your storefront.".into(),
        )),
        Err(Error::Unauthorized) => Err(LinkError::Rejected),
        Err(e) => Err(LinkError::Failed(e.to_string())),
    };
    match checked {
        Ok(code) => {
            creds.storefront = code;
            svc.apply_credentials(&creds)
                .map_err(|e| LinkError::Failed(e.to_string()))?;
            Ok(creds)
        }
        Err(e) => {
            let _ = svc.apply_credentials(&Credentials {
                developer_token: creds.developer_token,
                ..Default::default()
            });
            Err(e)
        }
    }
}

trait Vault {
    fn write(&self, bytes: &[u8]) -> Result<(), String>;
    fn read(&self) -> Result<Option<Vec<u8>>, String>;
    fn delete(&self) -> Result<(), String>;
}

struct SystemVault;

impl Vault for SystemVault {
    fn write(&self, bytes: &[u8]) -> Result<(), String> {
        rune::credentials::Credentials::system()
            .write(SERVICE, ACCOUNT, bytes)
            .map_err(|e| e.to_string())
    }

    fn read(&self) -> Result<Option<Vec<u8>>, String> {
        match rune::credentials::Credentials::system().read(SERVICE) {
            Ok(Some(stored)) => Ok(Some(stored.secret().to_vec())),
            Ok(None) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    fn delete(&self) -> Result<(), String> {
        rune::credentials::Credentials::system()
            .delete(SERVICE)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

struct StoredSession {
    creds: Credentials,
    generation: u64,
    forgotten: bool,
}

fn encode(creds: &Credentials, generation: u64, forgotten: bool) -> Option<Vec<u8>> {
    let mut value = serde_json::to_value(creds).ok()?;
    let obj = value.as_object_mut()?;
    obj.insert("generation".into(), serde_json::json!(generation));
    obj.insert("forgotten".into(), serde_json::json!(forgotten));
    serde_json::to_vec(&value).ok()
}

fn decode(bytes: &[u8]) -> Option<StoredSession> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let generation = value
        .get("generation")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let forgotten = value
        .get("forgotten")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let creds = serde_json::from_value::<Credentials>(value).ok()?;
    Some(StoredSession {
        creds,
        generation,
        forgotten,
    })
}

fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn next_generation(existing: u64) -> u64 {
    let now = unix_millis();
    if now > existing {
        now
    } else {
        existing.saturating_add(1)
    }
}

fn read_stored(vault: &impl Vault) -> Option<StoredSession> {
    vault.read().ok().flatten().and_then(|bytes| decode(&bytes))
}

fn current_generation(vault: &impl Vault, config: Option<&Path>) -> u64 {
    let from_vault = read_stored(vault).map(|s| s.generation).unwrap_or(0);
    let from_file = config
        .and_then(read_fallback)
        .map(|s| s.generation)
        .unwrap_or(0);
    from_vault.max(from_file)
}

pub fn store(creds: &Credentials) {
    store_in(
        &SystemVault,
        fallback_dir().as_deref(),
        rune::is_headless(),
        creds,
    );
}

fn store_in(vault: &impl Vault, config: Option<&Path>, headless: bool, creds: &Credentials) {
    let generation = next_generation(if headless {
        0
    } else {
        current_generation(vault, config)
    });
    let Some(json) = encode(creds, generation, false) else {
        return;
    };
    match vault.write(&json) {
        Ok(()) => {
            if !headless {
                remove_fallback(config);
            }
        }
        Err(e) => {
            log::warn!("OS credential store unavailable ({e}); falling back to config file");
            if !headless {
                write_fallback(config, &json);
            }
        }
    }
}

pub fn load() -> Option<Credentials> {
    load_in(&SystemVault, fallback_dir().as_deref(), rune::is_headless())
}

fn load_in(vault: &impl Vault, config: Option<&Path>, headless: bool) -> Option<Credentials> {
    if headless {
        return None;
    }
    let from_vault = read_stored(vault);
    let from_file = config.and_then(read_fallback);
    let winner = match (from_vault, from_file) {
        (Some(vault_session), Some(file_session)) => {
            if file_session.generation > vault_session.generation {
                file_session
            } else {
                vault_session
            }
        }
        (Some(session), None) | (None, Some(session)) => session,
        (None, None) => return None,
    };
    if winner.forgotten || !winner.creds.signed_in() {
        None
    } else {
        Some(winner.creds)
    }
}

pub fn forget() {
    forget_in(&SystemVault, fallback_dir().as_deref(), rune::is_headless());
}

fn forget_in(vault: &impl Vault, config: Option<&Path>, headless: bool) {
    if headless {
        return;
    }
    let generation = next_generation(current_generation(vault, config));
    match vault.delete() {
        Ok(()) => remove_fallback(config),
        Err(e) => {
            log::warn!("OS credential store unavailable ({e}); recording sign-out locally");
            let Some(json) = encode(&Credentials::default(), generation, true) else {
                return;
            };
            write_fallback(config, &json);
        }
    }
}

fn fallback_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("lyra"))
}

fn fallback_path(dir: &Path) -> PathBuf {
    dir.join("credentials.json")
}

fn read_fallback(dir: &Path) -> Option<StoredSession> {
    let bytes = std::fs::read(fallback_path(dir)).ok()?;
    decode(&bytes)
}

fn write_fallback(dir: Option<&Path>, json: &[u8]) {
    let Some(dir) = dir else { return };
    if let Err(e) = std::fs::create_dir_all(dir) {
        log::warn!("couldn't create config directory: {e}");
        return;
    }
    let path = fallback_path(dir);
    let tmp = dir.join(".credentials.json.tmp");
    let write_res = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        file.write_all(json)?;
        file.sync_all()?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        log::warn!("couldn't save the Apple Music session: {e}");
    }
}

fn remove_fallback(dir: Option<&Path>) {
    if let Some(dir) = dir {
        let _ = std::fs::remove_file(fallback_path(dir));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn creds(token: &str) -> Credentials {
        Credentials {
            developer_token: "eyJhbGciOiJub25lIn0.eyJleHAiOjF9.e30".into(),
            media_user_token: token.into(),
            storefront: "us".into(),
        }
    }

    struct MemVault {
        inner: std::sync::Mutex<MemState>,
    }

    struct MemState {
        secret: Option<Vec<u8>>,
        fail_write: bool,
        fail_read: bool,
        fail_delete: bool,
    }

    impl MemVault {
        fn ok(secret: Option<Vec<u8>>) -> Self {
            Self {
                inner: std::sync::Mutex::new(MemState {
                    secret,
                    fail_write: false,
                    fail_read: false,
                    fail_delete: false,
                }),
            }
        }

        fn unavailable() -> Self {
            Self {
                inner: std::sync::Mutex::new(MemState {
                    secret: None,
                    fail_write: true,
                    fail_read: true,
                    fail_delete: true,
                }),
            }
        }
    }

    impl Vault for MemVault {
        fn write(&self, bytes: &[u8]) -> Result<(), String> {
            let mut state = self.inner.lock().expect("vault");
            if state.fail_write {
                return Err("secret service unavailable".into());
            }
            state.secret = Some(bytes.to_vec());
            Ok(())
        }

        fn read(&self) -> Result<Option<Vec<u8>>, String> {
            let state = self.inner.lock().expect("vault");
            if state.fail_read {
                return Err("secret service unavailable".into());
            }
            Ok(state.secret.clone())
        }

        fn delete(&self) -> Result<(), String> {
            let mut state = self.inner.lock().expect("vault");
            if state.fail_delete {
                return Err("secret service unavailable".into());
            }
            state.secret = None;
            Ok(())
        }
    }

    fn temp_config(name: &str) -> PathBuf {
        let base = PathBuf::from("/tmp/opencode");
        let base = if base.is_dir() {
            base
        } else {
            std::env::temp_dir()
        };
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = base.join(format!(
            "lyra-account-{name}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A backend whose DRM account and `/v1/me/storefront` answers are scripted.
    struct FakeServices {
        account: std::result::Result<DrmAccount, fn() -> Error>,
        storefront: std::result::Result<&'static str, fn() -> Error>,
        applied: std::sync::Mutex<Vec<Credentials>>,
    }

    impl FakeServices {
        fn new(storefront: std::result::Result<&'static str, fn() -> Error>) -> Self {
            Self {
                account: Ok(DrmAccount {
                    media_user_token: "android-mut".into(),
                    storefront_id: "143441".into(),
                }),
                storefront,
                applied: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn last_applied(&self) -> Credentials {
            self.applied.lock().unwrap().last().cloned().unwrap()
        }
    }

    impl AccountServices for FakeServices {
        fn drm_account(&self) -> lyra_core::Result<DrmAccount> {
            self.account.clone().map_err(|e| e())
        }
        fn developer_token(&self) -> lyra_core::Result<String> {
            Ok("dev-jwt".into())
        }
        fn apply_credentials(&self, creds: &Credentials) -> lyra_core::Result<()> {
            self.applied.lock().unwrap().push(creds.clone());
            Ok(())
        }
        fn account_storefront(&self) -> lyra_core::Result<String> {
            let applied = self.last_applied();
            assert_eq!(applied.developer_token, "dev-jwt");
            assert_eq!(applied.media_user_token, "android-mut");
            self.storefront.map(String::from).map_err(|e| e())
        }
    }

    #[test]
    fn drm_account_becomes_the_library_session() {
        let svc = FakeServices::new(Ok("GB"));
        let creds = link_drm_account(&svc).unwrap();
        assert_eq!(creds.developer_token, "dev-jwt");
        assert_eq!(creds.media_user_token, "android-mut");
        assert_eq!(
            creds.storefront, "gb",
            "the numeric DRM storefront is resolved to a code"
        );
        assert_eq!(svc.last_applied(), creds);
    }

    #[test]
    fn a_refused_drm_token_is_rejected_and_the_session_rolled_back() {
        let svc = FakeServices::new(Err(|| Error::Unauthorized));
        assert_eq!(link_drm_account(&svc), Err(LinkError::Rejected));
        let back = svc.last_applied();
        assert!(!back.signed_in(), "the refused token must not stay applied");
        assert_eq!(back.developer_token, "dev-jwt");

        let svc = FakeServices::new(Err(|| Error::Network("offline".into())));
        assert!(
            matches!(link_drm_account(&svc), Err(LinkError::Failed(m)) if m.contains("offline"))
        );
        assert!(!svc.last_applied().signed_in());

        let mut svc = FakeServices::new(Ok("us"));
        svc.account = Err(|| Error::Unauthorized);
        assert!(matches!(link_drm_account(&svc), Err(LinkError::Failed(_))));
        assert!(svc.applied.lock().unwrap().is_empty());
    }

    #[test]
    fn keyring_outage_persists_the_session_in_a_private_file() {
        let dir = temp_config("fallback");
        let vault = MemVault::unavailable();
        store_in(&vault, Some(&dir), false, &creds("fresh-token"));
        let loaded = load_in(&vault, Some(&dir), false).expect("fallback session");
        assert_eq!(loaded.media_user_token, "fresh-token");
        assert!(!dir.join(".credentials.json.tmp").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("credentials.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        assert!(load_in(&vault, Some(&dir), true).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn newer_fallback_beats_a_stale_keyring_entry() {
        let dir = temp_config("stale");
        let old = encode(&creds("old-token"), 1, false).unwrap();
        let vault = MemVault {
            inner: std::sync::Mutex::new(MemState {
                secret: Some(old),
                fail_write: true,
                fail_read: false,
                fail_delete: true,
            }),
        };
        store_in(&vault, Some(&dir), false, &creds("new-token"));
        let loaded = load_in(&vault, Some(&dir), false).expect("newer fallback");
        assert_eq!(loaded.media_user_token, "new-token");

        forget_in(&vault, Some(&dir), false);
        assert!(
            load_in(&vault, Some(&dir), false).is_none(),
            "a failed keyring delete must not resurrect the session"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keyring_save_drops_the_fallback_and_old_files_still_load() {
        let dir = temp_config("migrate");
        std::fs::write(
            dir.join("credentials.json"),
            serde_json::to_vec(&creds("file-token")).unwrap(),
        )
        .unwrap();
        let vault = MemVault::ok(None);
        let loaded = load_in(&vault, Some(&dir), false).unwrap();
        assert_eq!(loaded.media_user_token, "file-token");

        store_in(&vault, Some(&dir), false, &creds("keyring-token"));
        assert!(!dir.join("credentials.json").exists());
        let loaded = load_in(&vault, Some(&dir), false).unwrap();
        assert_eq!(loaded.media_user_token, "keyring-token");

        forget_in(&vault, Some(&dir), false);
        assert!(load_in(&vault, Some(&dir), false).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
