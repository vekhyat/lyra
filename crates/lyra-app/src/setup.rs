//! First-run setup of Apple's Android FairPlay libraries, which cannot ship with Lyra.
//! They download from the sources pinned in `android/fairplay-libs.lock`, four at a time with
//! byte progress for the setup screen, and each is checked against its SHA-256 before it
//! is used. The player's "available" flag only describes build support, so the runtime
//! is checked here before a sign-in form is offered.
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

#[cfg(target_arch = "aarch64")]
const MANIFEST: &str = include_str!("../../../android/fairplay-libs-aarch64.lock");
#[cfg(not(target_arch = "aarch64"))]
const MANIFEST: &str = include_str!("../../../android/fairplay-libs.lock");
const STUBS: [&str; 3] = ["libandroid.so", "libOpenSLES.so", "libdl.so"];
/// The largest library is ~14 MiB.
const MAX_BYTES: u64 = 64 << 20;
const WORKERS: usize = 4;

fn libraries() -> impl Iterator<Item = &'static str> {
    entries().map(|(_, name)| name).chain(STUBS)
}

/// `(sha256, file name)` of every pinned library.
fn entries() -> impl Iterator<Item = (&'static str, &'static str)> {
    MANIFEST.lines().filter_map(|line| {
        let mut fields = line.split_whitespace();
        let hash = fields.next()?;
        let name = fields.next()?;
        (hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())).then_some((hash, name))
    })
}

fn sources() -> impl Iterator<Item = &'static str> {
    MANIFEST
        .lines()
        .filter_map(|line| line.strip_prefix("source"))
        .map(str::trim)
        .filter(|url| url.starts_with("https://"))
}

fn complete(path: &Path) -> bool {
    libraries().all(|file| {
        path.join(file)
            .metadata()
            .is_ok_and(|m| m.is_file() && m.len() > 0)
    })
}

fn lib_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|p| p.join("lyra/fairplay/rootfs/system/lib64"))
}

pub fn installed() -> bool {
    lib_dir().is_some_and(|p| complete(&p))
}

/// How far a running [`install`] got. Shared with the setup screen.
#[derive(Debug, Default)]
pub struct Progress {
    /// Bytes downloaded and kept so far.
    pub done: AtomicU64,
    /// Bytes to download, as the server reported them. Grows while sizes arrive.
    pub total: AtomicU64,
    pub cancelled: AtomicBool,
}

impl Progress {
    /// 0.0..=1.0, or None before any size is known.
    pub fn fraction(&self) -> Option<f32> {
        let total = self.total.load(Ordering::Acquire);
        (total > 0)
            .then(|| (self.done.load(Ordering::Acquire) as f64 / total as f64).min(1.0) as f32)
    }
}

pub(crate) fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .https_only(true)
            .timeout_connect(Some(Duration::from_secs(20)))
            .timeout_recv_response(Some(Duration::from_secs(30)))
            .timeout_per_read(Some(Duration::from_secs(30)))
            .http_status_as_error(false)
            .build()
            .into()
    })
}

fn sha256_file(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0; 1 << 16];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some(hex(&hasher.finalize()))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0xf) as usize] as char);
    }
    out
}

pub(crate) enum CopyError {
    Cancelled,
    Read,
    Limit,
    Write,
    Sync,
    Checksum,
}

/// Streams `body` to `out`, enforcing `max_bytes`, checking cancellation, hashing with SHA-256,
/// syncing to disk, and verifying against `expected` lowercase hex.
pub(crate) fn stream_verified(
    body: &mut dyn Read,
    out: &mut File,
    expected: &str,
    max_bytes: u64,
    progress: &Progress,
    add_progress: bool,
    kept: &mut u64,
) -> Result<(), CopyError> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0; 1 << 16];
    loop {
        if progress.cancelled.load(Ordering::Acquire) {
            return Err(CopyError::Cancelled);
        }
        let n = body.read(&mut buf).map_err(|_| CopyError::Read)?;
        if n == 0 {
            break;
        }
        *kept += n as u64;
        if *kept > max_bytes {
            return Err(CopyError::Limit);
        }
        out.write_all(&buf[..n]).map_err(|_| CopyError::Write)?;
        hasher.update(&buf[..n]);
        if add_progress {
            progress.done.fetch_add(n as u64, Ordering::AcqRel);
        } else {
            progress.done.store(*kept, Ordering::Release);
        }
    }
    out.sync_all().map_err(|_| CopyError::Sync)?;
    (hex(&hasher.finalize()) == expected)
        .then_some(())
        .ok_or(CopyError::Checksum)
}

fn run_parallel<T: Sync>(items: &[T], work: impl Fn(&T) + Sync) {
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..WORKERS.min(items.len()) {
            scope.spawn(|| {
                while let Some(item) = items.get(next.fetch_add(1, Ordering::AcqRel)) {
                    work(item);
                }
            });
        }
    });
}

/// Downloads every library not already in place and verified, then installs the stubs.
pub fn install(progress: &Progress) -> Result<(), String> {
    let dest = lib_dir().ok_or("Cannot find your config folder.")?;
    fs::create_dir_all(&dest).map_err(|_| "Cannot create the library folder.".to_string())?;
    let todo: Vec<(&str, &str)> = entries()
        .filter(|(hash, name)| sha256_file(&dest.join(name)).as_deref() != Some(*hash))
        .collect();
    let agent = agent();
    sizes(agent, &todo, progress);
    let failed = Mutex::new(Vec::new());
    run_parallel(&todo, |&(hash, name)| {
        if !progress.cancelled.load(Ordering::Acquire)
            && !fetch_one(agent, &dest, name, hash, progress)
        {
            failed.lock().unwrap_or_else(|e| e.into_inner()).push(name);
        }
    });
    if progress.cancelled.load(Ordering::Acquire) {
        return Err("Setup was cancelled.".into());
    }
    let failed = failed.into_inner().unwrap_or_else(|e| e.into_inner());
    if !failed.is_empty() {
        log::warn!("FairPlay libraries failed: {}", failed.join(", "));
        return Err(
            "Some files could not be downloaded or verified. Check your connection and try again."
                .into(),
        );
    }
    install_stubs()?;
    if installed() {
        Ok(())
    } else {
        Err("Setup finished, but some files are still missing. Try again.".into())
    }
}

/// Asks the first source for every file's size, so the bar can show bytes from the start.
fn sizes(agent: &ureq::Agent, todo: &[(&str, &str)], progress: &Progress) {
    let Some(source) = sources().next() else {
        return;
    };
    run_parallel(todo, |&(_, name)| {
        let len = agent
            .head(format!("{source}/{name}"))
            .call()
            .ok()
            .filter(|r| r.status() == 200)
            .and_then(|r| r.body().content_length())
            .filter(|len| *len <= MAX_BYTES);
        // Unknown sizes are added when their download starts.
        if let Some(len) = len {
            progress.total.fetch_add(len, Ordering::AcqRel);
        }
    });
}

/// Downloads `name` from the first source that serves it with the right hash.
fn fetch_one(
    agent: &ureq::Agent,
    dest: &Path,
    name: &str,
    hash: &str,
    progress: &Progress,
) -> bool {
    let target = dest.join(name);
    let part = dest.join(format!(".{name}.part"));
    let mut counted_total = false;
    for source in sources() {
        let mut kept = 0u64;
        let ok = download(
            agent,
            &format!("{source}/{name}"),
            &part,
            hash,
            progress,
            &mut kept,
            &mut counted_total,
        );
        if ok && fs::rename(&part, &target).is_ok() {
            return true;
        }
        // This copy does not count: take its bytes back off the bar.
        progress.done.fetch_sub(kept, Ordering::AcqRel);
        let _ = fs::remove_file(&part);
        log::warn!("{name} from {source} failed or did not match its checksum");
        if progress.cancelled.load(Ordering::Acquire) {
            break;
        }
    }
    false
}

fn download(
    agent: &ureq::Agent,
    url: &str,
    part: &Path,
    hash: &str,
    progress: &Progress,
    kept: &mut u64,
    counted_total: &mut bool,
) -> bool {
    let Ok(mut response) = agent.get(url).call() else {
        return false;
    };
    if response.status() != 200 {
        return false;
    }
    if !*counted_total
        && progress.total.load(Ordering::Acquire) == 0
        && let Some(len) = response.body().content_length()
    {
        progress.total.fetch_add(len, Ordering::AcqRel);
        *counted_total = true;
    }
    let Ok(mut file) = File::create(part) else {
        return false;
    };
    let mut body = response.body_mut().as_reader();
    stream_verified(&mut body, &mut file, hash, MAX_BYTES, progress, true, kept).is_ok()
}

/// The libandroid/libOpenSLES/libdl stubs ship beside the helper script, which copies
/// them (or builds them with a C compiler). Every library is already current by now,
/// so the script downloads nothing.
fn install_stubs() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|_| "Cannot find Lyra.".to_string())?;
    let mut helper = exe.with_file_name("fetch-fairplay-libs.sh");
    if cfg!(debug_assertions) && !helper.is_file() {
        helper = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/fetch-fairplay-libs.sh");
    }
    if !helper.is_file() {
        return Err("Setup helper missing. Reinstall the full Lyra package.".into());
    }
    let result = Command::new("/bin/sh")
        .arg(helper)
        .arg("--quiet")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if result.is_ok_and(|status| status.success()) {
        Ok(())
    } else {
        Err("The last setup step failed. Try again.".into())
    }
}

/// A running install the setup screen can watch.
pub type Shared = Arc<Progress>;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn require_every_runtime_file() {
        let dir = tempfile::tempdir().unwrap();
        assert!(libraries().any(|n| n == "libCoreFP.so"));
        assert!(!complete(dir.path()));
        for file in libraries() {
            std::fs::write(dir.path().join(file), [1]).unwrap();
        }
        assert!(complete(dir.path()));
        std::fs::write(dir.path().join("libCoreFP.so"), []).unwrap();
        assert!(!complete(dir.path()));
    }

    #[test]
    fn manifest_lists_https_sources_and_hashes() {
        assert!(sources().count() >= 1);
        assert!(entries().count() >= 20);
        assert!(entries().all(|(hash, name)| hash.len() == 64 && name.ends_with(".so")));
    }

    #[test]
    fn hashes_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("abc");
        std::fs::write(&path, b"abc").unwrap();
        assert_eq!(
            sha256_file(&path).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn progress_is_a_fraction_of_known_bytes() {
        let p = Progress::default();
        assert_eq!(p.fraction(), None);
        p.total.store(200, Ordering::Release);
        p.done.store(50, Ordering::Release);
        assert_eq!(p.fraction(), Some(0.25));
    }
}
