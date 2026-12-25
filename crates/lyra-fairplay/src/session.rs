//! The saved FairPlay session on disk: the session lock, the device identity, the
//! session-ready marker, the key store and the account's tokens.

use crate::Error;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::SystemTime;

/// Nine-field Android device string prefix without its last field, the Android ID.
const DEVICE_INFO_PREFIX: &str = "Music/4.9/Android/10/Samsung S9/7663313/en-US/en-US/";
/// Fallback Android ID for a pre-existing session created without a per-install device-id.
const LEGACY_ANDROID_ID: &str = "dc28071e981c439e";
/// Saved sessions are reused only when this marker exists.
pub(crate) const SESSION_READY: &str = "session-ready";

/// Creates `dir` (and parents) with private 0700 permissions, tightening an existing directory
/// if its permissions were looser. On Windows the user's profile folder is private already.
pub(crate) fn mkdir_private(dir: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    builder.recursive(true).create(dir)?;
    #[cfg(unix)]
    if (fs::metadata(dir)?.permissions().mode() & 0o777) != 0o700 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Options for a file only the user can read.
fn private() -> OpenOptions {
    #[allow(unused_mut)]
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    options.mode(0o600);
    options
}

/// Tightens a file's permissions to 0600 if they were looser.
#[cfg_attr(windows, allow(clippy::unnecessary_wraps))]
fn keep_private(_file: &File) -> std::io::Result<()> {
    #[cfg(unix)]
    if (_file.metadata()?.permissions().mode() & 0o777) != 0o600 {
        _file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Takes the exclusive session lock: a non-blocking flock on
/// `dir/session.lock` holding the owner's pid. Keep the file open to keep the lock.
pub(crate) fn lock(dir: &Path) -> Result<File, Error> {
    mkdir_private(dir)?;
    let path = dir.join("session.lock");
    let mut file = private()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)?;
    keep_private(&file)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            let pid = fs::read_to_string(&path)
                .ok()
                .and_then(|s| s.trim().parse().ok());
            return Err(Error::Busy { pid });
        }
        Err(TryLockError::Error(e)) => return Err(e.into()),
    }
    file.set_len(0)?;
    writeln!(file, "{}", std::process::id())?;
    Ok(file)
}

/// This install's device string. Only reads: the Android ID is tied to the
/// saved login, so a missing or malformed device-id means the session cannot be reused.
pub(crate) fn device_info(base_dir: &Path) -> Result<String, Error> {
    let path = base_dir.join("device-id");
    let id = read_trimmed(&path).ok_or_else(|| {
        Error::NotSignedIn(format!(
            "{} is missing; sign in to Apple Music in Lyra's Settings",
            path.display()
        ))
    })?;
    if !valid_android_id(&id) {
        return Err(Error::Setup(format!(
            "{} does not hold a 16-digit lowercase hex Android ID",
            path.display()
        )));
    }
    Ok(format!("{DEVICE_INFO_PREFIX}{id}"))
}

/// This install's device string for a sign-in: the saved Android ID,
/// or a new one (64 random bits) written to `device-id`. An install that already has a session
/// but no ID keeps the fallback ID the saved login was made with.
pub(crate) fn ensure_device_info(base_dir: &Path) -> Result<String, Error> {
    let path = base_dir.join("device-id");
    if let Some(id) = read_trimmed(&path).filter(|id| valid_android_id(id)) {
        return Ok(format!("{DEVICE_INFO_PREFIX}{id}"));
    }
    let id = if base_dir.join("session-ready").exists() {
        LEGACY_ANDROID_ID.to_owned()
    } else {
        let mut bytes = [0_u8; 8];
        crate::random(&mut bytes)?;
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    };
    mkdir_private(base_dir)?;
    write_private(&path, format!("{id}\n").as_bytes())?;
    Ok(format!("{DEVICE_INFO_PREFIX}{id}"))
}

/// Writes a private (0600) file atomically: a unique `O_EXCL` temp file renamed over `path`.
pub(crate) fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let base = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("session");
    let pid = std::process::id();
    let mut created: Option<(PathBuf, File)> = None;
    for _ in 0..64 {
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!(".{base}.{pid}.{seq}.tmp"));
        match private().write(true).create_new(true).open(&candidate) {
            Ok(file) => {
                created = Some((candidate, file));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    let (tmp, mut f) = created.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate unique temp file",
        )
    })?;
    let written = (|| {
        keep_private(&f)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

/// The session-ready marker a successful sign-in writes: saved sessions
/// are only reused when it exists.
pub(crate) fn write_session_ready(base_dir: &Path) -> std::io::Result<()> {
    write_private(&base_dir.join(SESSION_READY), b"1")
}

fn valid_android_id(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The folder of keys kept for downloads, one file each. Apple's library makes them and opens
/// them again, but leaves storing them to the app.
pub(crate) const OFFLINE_KEYS: &str = "offline-keys";

/// Held while keys are written or an account's files are deleted.
static OFFLINE_KEYS_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn lock_offline_keys() -> MutexGuard<'static, ()> {
    crate::lock(&OFFLINE_KEYS_LOCK)
}

/// Keeps `key` for a download under `name`. Refused once a sign-out was asked for: a request
/// that was still running must not bring the account's keys back. The file is dated `made_at`.
pub(crate) fn keep_offline_key(
    base_dir: &Path,
    name: &str,
    key: &[u8],
    made_at: SystemTime,
) -> std::io::Result<()> {
    let _keys = lock_offline_keys();
    if !base_dir.join(SESSION_READY).is_file() || crate::signout::has_pending(base_dir) {
        return Err(std::io::Error::other("signed out"));
    }
    let dir = base_dir.join(OFFLINE_KEYS);
    mkdir_private(&dir)?;
    let path = dir.join(name);
    write_private(&path, key)?;
    File::options()
        .write(true)
        .open(path)?
        .set_modified(made_at)
}

/// Removes the keys kept for downloads: they belong to one account.
pub(crate) fn clear_offline_keys(base_dir: &Path) {
    let _keys = lock_offline_keys();
    let _ = fs::remove_dir_all(base_dir.join(OFFLINE_KEYS));
}

/// Removes the FairPlay key store and HTTP cache before drm_init: persistent keys
/// expire within hours and a cached one decrypts to garbage. Account and cookie databases and
/// the keys kept for downloads stay.
pub(crate) fn clear_key_store(base_dir: &Path) -> Result<(), Error> {
    let db = base_dir.join("mpl_db");
    mkdir_private(&db)?;
    let removed: Vec<&str> = [
        "kvs.sqlitedb",
        "kvs.sqlitedb-wal",
        "kvs.sqlitedb-shm",
        "kvs.db",
        "httpcache.sqlitedb",
        "httpcache.sqlitedb-wal",
        "httpcache.sqlitedb-shm",
    ]
    .into_iter()
    .filter(|name| fs::remove_file(db.join(name)).is_ok())
    .collect();
    if !removed.is_empty() {
        log::info!("cleared stale FairPlay key store: {}", removed.join(", "));
    }
    Ok(())
}

/// Leaves the key store in place across startup.
pub(crate) fn preserve_key_store(base_dir: &Path) -> Result<(), Error> {
    let db = base_dir.join("mpl_db");
    mkdir_private(&db)?;
    Ok(())
}

/// Prepares the key store before `drm_init`: keeps it when `preserve` is true, or clears it.
pub(crate) fn prepare_key_store(base_dir: &Path, preserve: bool) -> Result<(), Error> {
    if preserve {
        preserve_key_store(base_dir)
    } else {
        clear_key_store(base_dir)
    }
}

/// A small session file without surrounding whitespace; None when missing, empty or larger
/// than 64 KiB.
pub(crate) fn read_trimmed(path: &Path) -> Option<String> {
    const MAX: u64 = 64 * 1024;
    let mut text = String::new();
    File::open(path)
        .ok()?
        .take(MAX + 1)
        .read_to_string(&mut text)
        .ok()?;
    if text.len() as u64 > MAX {
        return None;
    }
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// Strips the "-<platform>,<class>" suffix stored by Apple's library ("143467-2,31" → "143467").
pub(crate) fn normalize_storefront(raw: &str) -> &str {
    raw.split_once('-').map_or(raw, |(id, _)| id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::TempDir;

    #[test]
    fn second_lock_is_busy_with_the_owner_pid() {
        let t = TempDir::new("lock");
        let dir = t.0.join("files");
        let held = lock(&dir).unwrap();
        // Nobody else can read a locked file on Windows, so the owner stays unknown there.
        let owner = cfg!(unix).then(std::process::id);
        #[cfg(unix)]
        assert_eq!(
            fs::read_to_string(dir.join("session.lock")).unwrap(),
            format!("{}\n", std::process::id())
        );

        // flock belongs to the open file description, so a second open conflicts in-process.
        match lock(&dir) {
            Err(e @ Error::Busy { pid }) => {
                assert_eq!(pid, owner);
                assert!(e.to_string().contains("another Lyra process"), "{e}");
            }
            other => panic!("expected Busy, got {other:?}"),
        }
        drop(held);
        let again = lock(&dir).unwrap();
        drop(again);
    }

    #[test]
    fn busy_without_a_readable_pid() {
        let t = TempDir::new("lock-nopid");
        let path = t.0.join("session.lock");
        fs::write(&path, "not a pid\n").unwrap();
        let other = File::open(&path).unwrap();
        other.try_lock().unwrap();
        assert!(matches!(lock(&t.0), Err(Error::Busy { pid: None })));
    }

    #[test]
    fn device_info_needs_a_valid_saved_id() {
        let t = TempDir::new("device");
        assert!(matches!(device_info(&t.0), Err(Error::NotSignedIn(_))));
        assert!(
            !t.0.join("device-id").exists(),
            "must not create a device id"
        );

        fs::write(t.0.join("device-id"), "0123456789abcdef\n").unwrap();
        assert_eq!(
            device_info(&t.0).unwrap(),
            "Music/4.9/Android/10/Samsung S9/7663313/en-US/en-US/0123456789abcdef"
        );
        assert_eq!(device_info(&t.0).unwrap().split('/').count(), 9);

        for bad in [
            "0123456789ABCDEF",
            "0123456789abcde",
            "0123456789abcdef0",
            "0123456789abcdeg",
            "",
        ] {
            fs::write(t.0.join("device-id"), bad).unwrap();
            assert!(device_info(&t.0).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn sign_in_creates_a_device_id_once() {
        let t = TempDir::new("device-new");
        let dir = t.0.join("files");
        let info = ensure_device_info(&dir).unwrap();
        let id = fs::read_to_string(dir.join("device-id")).unwrap();
        let id = id.trim();
        assert!(valid_android_id(id), "{id}");
        assert_ne!(id, LEGACY_ANDROID_ID);
        assert_eq!(info, format!("{DEVICE_INFO_PREFIX}{id}"));
        assert_eq!(ensure_device_info(&dir).unwrap(), info, "stable");
        assert_eq!(device_info(&dir).unwrap(), info);

        // A session saved before device-id existed keeps the shared ID it was made with.
        let t = TempDir::new("device-legacy");
        fs::write(t.0.join("session-ready"), "1").unwrap();
        fs::write(t.0.join("device-id"), "not an id").unwrap();
        let legacy = ensure_device_info(&t.0).unwrap();
        assert!(legacy.ends_with(LEGACY_ANDROID_ID));
    }

    #[test]
    fn key_store_is_cleared_and_accounts_kept() {
        let t = TempDir::new("kvs");
        let db = t.0.join("mpl_db");
        fs::create_dir_all(&db).unwrap();
        for name in [
            "kvs.sqlitedb",
            "httpcache.sqlitedb-wal",
            "accounts.sqlitedb",
        ] {
            fs::write(db.join(name), b"x").unwrap();
        }
        clear_key_store(&t.0).unwrap();
        assert!(!db.join("kvs.sqlitedb").exists());
        assert!(!db.join("httpcache.sqlitedb-wal").exists());
        assert!(db.join("accounts.sqlitedb").exists());
    }

    #[test]
    fn preserve_key_store_keeps_cached_keys_intact_until_explicitly_cleared() {
        let t = TempDir::new("kvs-preserve");
        let db = t.0.join("mpl_db");
        fs::create_dir_all(&db).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&db, fs::Permissions::from_mode(0o755)).unwrap();
        for name in [
            "kvs.sqlitedb",
            "kvs.sqlitedb-wal",
            "kvs.sqlitedb-shm",
            "kvs.db",
            "accounts.sqlitedb",
        ] {
            fs::write(db.join(name), b"cached-key-material").unwrap();
        }
        let kept = t.0.join(OFFLINE_KEYS).join("42");
        fs::create_dir_all(kept.parent().unwrap()).unwrap();
        fs::write(&kept, b"key").unwrap();

        // Offline / preserving startup leaves kvs.sqlitedb intact and tightens mpl_db to 0700.
        prepare_key_store(&t.0, true).unwrap();
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&db).unwrap().permissions().mode() & 0o777,
            0o700
        );
        for name in [
            "kvs.sqlitedb",
            "kvs.sqlitedb-wal",
            "kvs.sqlitedb-shm",
            "kvs.db",
            "accounts.sqlitedb",
        ] {
            assert_eq!(
                fs::read(db.join(name)).unwrap(),
                b"cached-key-material",
                "{name} must be preserved"
            );
        }
        assert!(kept.exists());

        // Explicit clear removes stale key store files while keeping accounts.sqlitedb.
        prepare_key_store(&t.0, false).unwrap();
        for gone in [
            "kvs.sqlitedb",
            "kvs.sqlitedb-wal",
            "kvs.sqlitedb-shm",
            "kvs.db",
        ] {
            assert!(!db.join(gone).exists(), "{gone} should be removed");
        }
        assert!(kept.exists());
        clear_offline_keys(&t.0);
        assert!(!kept.exists());
        assert!(db.join("accounts.sqlitedb").exists());
    }

    #[test]
    fn account_files() {
        let t = TempDir::new("account");
        let tok = t.0.join("MUSIC_TOKEN");
        assert_eq!(read_trimmed(&tok), None);
        fs::write(&tok, "  \n").unwrap();
        assert_eq!(read_trimmed(&tok), None);
        fs::write(&tok, "abc\n").unwrap();
        assert_eq!(read_trimmed(&tok).as_deref(), Some("abc"));
        fs::write(t.0.join("big"), vec![b'a'; 64 * 1024 + 1]).unwrap();
        assert_eq!(read_trimmed(&t.0.join("big")), None);
        assert_eq!(normalize_storefront("143467-2,31"), "143467");
        assert_eq!(normalize_storefront("143441"), "143441");
        assert_eq!(normalize_storefront("us"), "us");
    }

    #[cfg(unix)]
    #[test]
    fn session_dir_and_files_enforce_0700_and_0600_modes() {
        let t = TempDir::new("perms");
        let dir = t.0.join("files");
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        let lock_path = dir.join("session.lock");
        fs::write(&lock_path, "").unwrap();
        fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o644)).unwrap();

        let held = lock(&dir).unwrap();
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&lock_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        drop(held);

        let token = dir.join("MUSIC_TOKEN");
        write_private(&token, b"secret-token").unwrap();
        assert_eq!(
            fs::metadata(&token).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
