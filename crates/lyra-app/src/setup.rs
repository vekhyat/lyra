//! First-run setup of Apple's Android FairPlay libraries, which cannot ship with Lyra.
//! They download from the sources pinned in `android/fairplay-libs.lock`, four at a time with
//! byte progress for the setup screen, and each is checked against its SHA-256 before it
//! is used. The player's "available" flag only describes build support, so the runtime
//! is checked here before a sign-in form is offered.
use lyra_core::proxy::EnvProxyOutcome;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

#[cfg(unix)]
use std::process::{Command, Stdio};

#[cfg(target_arch = "aarch64")]
const MANIFEST: &str = include_str!("../../../android/fairplay-libs-aarch64.lock");
#[cfg(not(target_arch = "aarch64"))]
const MANIFEST: &str = include_str!("../../../android/fairplay-libs.lock");
#[cfg(unix)]
const STUBS: [&str; 3] = ["libandroid.so", "libOpenSLES.so", "libdl.so"];
/// lyra-bionic does without them.
#[cfg(windows)]
const STUBS: [&str; 0] = [];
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

pub(crate) fn parse_ureq_proxy(url: &str, no_proxy: &[String]) -> Option<ureq::Proxy> {
    let base = ureq::Proxy::new(url).ok()?;
    if no_proxy.is_empty() {
        return Some(base);
    }
    let mut builder = ureq::Proxy::builder(base.protocol())
        .host(base.host())
        .port(base.port())
        .resolve_target(base.resolve_target());
    if let Some(user) = base.username() {
        builder = builder.username(user);
        if let Some(pass) = base.password() {
            builder = builder.password(pass);
        }
    } else if let Some(pass) = base.password() {
        builder = builder.username("").password(pass);
    }
    for entry in no_proxy {
        builder = builder.no_proxy(entry);
    }
    builder.build().ok()
}

pub(crate) fn resolve_proxy_with(
    get_env: impl Fn(&str) -> Option<String>,
) -> EnvProxyOutcome<ureq::Proxy> {
    lyra_core::proxy::resolve_with(get_env, parse_ureq_proxy)
}

fn env_proxy_outcome() -> &'static EnvProxyOutcome<ureq::Proxy> {
    static OUTCOME: OnceLock<EnvProxyOutcome<ureq::Proxy>> = OnceLock::new();
    OUTCOME.get_or_init(|| {
        let outcome = resolve_proxy_with(|key| std::env::var(key).ok());
        if let EnvProxyOutcome::Invalid { source_var } = &outcome {
            log::warn!("ignoring invalid proxy URL in {source_var}");
        }
        outcome
    })
}

pub(crate) fn env_proxy() -> Option<ureq::Proxy> {
    env_proxy_outcome()
        .as_resolved()
        .map(|resolved| resolved.proxy.clone())
}

pub(crate) fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .proxy(env_proxy())
            .https_only(true)
            .timeout_resolve(Some(Duration::from_secs(10)))
            .timeout_connect(Some(Duration::from_secs(15)))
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SizeProbe {
    Ok,
    Skipped,
    Unreachable,
}

enum DownloadError {
    Transport(String),
    Status(u16),
    Copy(CopyError),
    Fs,
}

impl DownloadError {
    fn is_transport(&self) -> bool {
        matches!(self, Self::Transport(_))
    }
}

/// Downloads every library not already in place and verified, then installs the stubs.
pub fn install(progress: &Progress) -> Result<(), String> {
    if let Some(cfg) = dirs::config_dir() {
        let _ = crate::account::ensure_private_dir(&cfg.join("lyra"));
    }
    let dest = lib_dir().ok_or("Cannot find your config folder.")?;
    fs::create_dir_all(&dest).map_err(|_| "Cannot create the library folder.".to_string())?;
    let todo: Vec<(&str, &str)> = entries()
        .filter(|(hash, name)| sha256_file(&dest.join(name)).as_deref() != Some(*hash))
        .collect();
    let srcs: Vec<&str> = sources().collect();
    fetch_libraries(agent(), &srcs, &dest, &todo, progress, env_proxy_outcome())?;
    #[cfg(unix)]
    install_stubs()?;
    if installed() {
        Ok(())
    } else {
        Err("Setup finished, but some files are still missing. Try again.".into())
    }
}

fn fetch_libraries<'a>(
    agent: &ureq::Agent,
    sources: &[&str],
    dest: &Path,
    todo: &[(&str, &'a str)],
    progress: &Progress,
    proxy_outcome: &EnvProxyOutcome<ureq::Proxy>,
) -> Result<(), String> {
    if todo.is_empty() {
        return Ok(());
    }
    if progress.cancelled.load(Ordering::Acquire) {
        return Err("Setup was cancelled.".into());
    }
    let probe = sizes(agent, sources, todo, progress);
    if progress.cancelled.load(Ordering::Acquire) {
        return Err("Setup was cancelled.".into());
    }

    let failed: Mutex<Vec<&'a str>> = Mutex::new(Vec::new());
    let had_transport_error = AtomicBool::new(false);
    let consecutive_transport = AtomicUsize::new(0);
    let aborted = AtomicBool::new(false);

    let run_one = |hash: &str, name: &'a str, abort_on_first_transport: bool| {
        if progress.cancelled.load(Ordering::Acquire) || aborted.load(Ordering::Acquire) {
            return;
        }
        match fetch_one(agent, sources, dest, name, hash, progress) {
            Ok(()) => {
                consecutive_transport.store(0, Ordering::Release);
            }
            Err(DownloadError::Copy(CopyError::Cancelled)) => {}
            Err(err) => {
                if err.is_transport() {
                    had_transport_error.store(true, Ordering::Release);
                    let streak = consecutive_transport.fetch_add(1, Ordering::AcqRel) + 1;
                    if abort_on_first_transport || streak >= WORKERS.min(todo.len()) {
                        aborted.store(true, Ordering::Release);
                    }
                }
                failed.lock().unwrap_or_else(|e| e.into_inner()).push(name);
            }
        }
    };

    if probe == SizeProbe::Unreachable {
        // Sizes already failed at the transport layer: probe one GET before fanning out
        // across all libraries so an unreachable network or broken proxy fails fast.
        let (hash, name) = todo[0];
        run_one(hash, name, true);
        if !aborted.load(Ordering::Acquire) && !progress.cancelled.load(Ordering::Acquire) {
            run_parallel(&todo[1..], |&(hash, name)| run_one(hash, name, false));
        }
    } else {
        run_parallel(todo, |&(hash, name)| run_one(hash, name, false));
    }

    if progress.cancelled.load(Ordering::Acquire) {
        return Err("Setup was cancelled.".into());
    }
    let failed = failed.into_inner().unwrap_or_else(|e| e.into_inner());
    if !failed.is_empty() {
        log::warn!("FairPlay libraries failed: {}", failed.join(", "));
        return Err(failure_message(
            sources,
            proxy_outcome,
            had_transport_error.load(Ordering::Acquire),
        ));
    }
    Ok(())
}

fn failure_message(
    sources: &[&str],
    proxy_outcome: &EnvProxyOutcome<ureq::Proxy>,
    had_transport_error: bool,
) -> String {
    if had_transport_error {
        match proxy_outcome {
            EnvProxyOutcome::Proxy(resolved)
                if proxy_applies_to_sources(sources, &resolved.proxy) =>
            {
                return format!(
                    "Could not download FairPlay libraries via {}. Check your proxy settings or connection and try again.",
                    resolved.source_var
                );
            }
            EnvProxyOutcome::Invalid { source_var } => {
                return format!(
                    "Could not download FairPlay libraries. {source_var} has an invalid or unsupported proxy URL."
                );
            }
            EnvProxyOutcome::Proxy(_) | EnvProxyOutcome::None => {}
        }
    }
    "Some files could not be downloaded or verified. Check your connection and try again.".into()
}

fn proxy_applies_to_sources(sources: &[&str], proxy: &ureq::Proxy) -> bool {
    if sources.is_empty() {
        return true;
    }
    sources.iter().any(|src| {
        src.parse::<ureq::http::Uri>()
            .map(|uri| !proxy.is_no_proxy(&uri))
            .unwrap_or(true)
    })
}

fn cap_timeout(configured: Option<Duration>, cap: Duration) -> Option<Duration> {
    Some(configured.map_or(cap, |d| d.min(cap)))
}

/// Asks the first source for every file's size, so the bar can show bytes from the start. The
/// total stays unknown unless every size is known.
fn sizes(
    agent: &ureq::Agent,
    sources: &[&str],
    todo: &[(&str, &str)],
    progress: &Progress,
) -> SizeProbe {
    let Some(&source) = sources.first() else {
        return SizeProbe::Skipped;
    };
    if todo.is_empty() || progress.cancelled.load(Ordering::Acquire) {
        return SizeProbe::Skipped;
    }
    let timeouts = agent.config().timeouts();
    let resolve_cap = cap_timeout(timeouts.resolve, Duration::from_secs(5));
    let connect_cap = cap_timeout(timeouts.connect, Duration::from_secs(5));
    let recv_cap = cap_timeout(timeouts.recv_response, Duration::from_secs(8));
    let probe = |name: &str| -> Result<Option<u64>, ()> {
        match agent
            .head(format!("{source}/{name}"))
            .config()
            .timeout_resolve(resolve_cap)
            .timeout_connect(connect_cap)
            .timeout_recv_response(recv_cap)
            .build()
            .call()
        {
            Ok(r) => Ok((r.status() == 200)
                // The answer has no body, so only the header knows the size.
                .then(|| {
                    r.headers()
                        .get("content-length")?
                        .to_str()
                        .ok()?
                        .parse()
                        .ok()
                })
                .flatten()
                .filter(|len| *len <= MAX_BYTES)),
            Err(_) => Err(()),
        }
    };

    let total = AtomicU64::new(0);
    match probe(todo[0].1) {
        Ok(Some(len)) => total.fetch_add(len, Ordering::AcqRel),
        Ok(None) => return SizeProbe::Skipped,
        Err(()) => return SizeProbe::Unreachable,
    };

    let aborted = AtomicBool::new(false);
    run_parallel(&todo[1..], |&(_, name)| {
        if progress.cancelled.load(Ordering::Acquire) || aborted.load(Ordering::Acquire) {
            return;
        }
        match probe(name) {
            Ok(Some(len)) => {
                total.fetch_add(len, Ordering::AcqRel);
            }
            Ok(None) | Err(()) => {
                aborted.store(true, Ordering::Release);
            }
        }
    });
    if !aborted.into_inner() {
        progress.total.store(total.into_inner(), Ordering::Release);
    }
    SizeProbe::Ok
}

/// Downloads `name` from the first source that serves it with the right hash.
fn fetch_one(
    agent: &ureq::Agent,
    sources: &[&str],
    dest: &Path,
    name: &str,
    hash: &str,
    progress: &Progress,
) -> Result<(), DownloadError> {
    let target = dest.join(name);
    let mut last_err = DownloadError::Transport("no download sources configured".into());
    for source in sources {
        if progress.cancelled.load(Ordering::Acquire) {
            return Err(DownloadError::Copy(CopyError::Cancelled));
        }
        let mut kept = 0u64;
        let Ok(mut part) = tempfile::Builder::new()
            .prefix(".fairplay-")
            .suffix(".part")
            .tempfile_in(dest)
        else {
            return Err(DownloadError::Fs);
        };
        let result = download(
            agent,
            &format!("{source}/{name}"),
            part.as_file_mut(),
            hash,
            progress,
            &mut kept,
        );
        match result {
            Ok(()) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = part
                        .as_file()
                        .set_permissions(fs::Permissions::from_mode(0o644));
                }
                if lyra_core::persist(part, &target).is_ok() {
                    return Ok(());
                }
                progress.done.fetch_sub(kept, Ordering::AcqRel);
                log::warn!("{name} from {source} could not be saved");
                last_err = DownloadError::Fs;
            }
            Err(err) => {
                // This copy does not count: take its bytes back off the bar.
                progress.done.fetch_sub(kept, Ordering::AcqRel);
                match &err {
                    DownloadError::Transport(reason) => {
                        log::warn!("{name} from {source} failed: {reason}");
                    }
                    DownloadError::Status(code) => {
                        log::warn!("{name} from {source} returned HTTP {code}");
                    }
                    DownloadError::Copy(CopyError::Checksum) => {
                        log::warn!("{name} from {source} did not match its checksum");
                    }
                    DownloadError::Copy(CopyError::Cancelled) => {
                        return Err(err);
                    }
                    DownloadError::Copy(_) | DownloadError::Fs => {
                        log::warn!("{name} from {source} failed during download");
                    }
                }
                last_err = err;
            }
        }
        if progress.cancelled.load(Ordering::Acquire) {
            return Err(DownloadError::Copy(CopyError::Cancelled));
        }
    }
    Err(last_err)
}

fn download(
    agent: &ureq::Agent,
    url: &str,
    file: &mut File,
    hash: &str,
    progress: &Progress,
    kept: &mut u64,
) -> Result<(), DownloadError> {
    let mut response = agent
        .get(url)
        .call()
        .map_err(|err| DownloadError::Transport(err.to_string()))?;
    if response.status() != 200 {
        return Err(DownloadError::Status(response.status().as_u16()));
    }
    let mut body = response.body_mut().as_reader();
    stream_verified(&mut body, file, hash, MAX_BYTES, progress, true, kept)
        .map_err(DownloadError::Copy)
}

#[cfg(unix)]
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
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    use super::*;

    fn env_from<'a>(pairs: &[(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        let map: HashMap<&str, &str> = pairs.iter().copied().collect();
        move |key| map.get(key).map(|v| (*v).to_string())
    }

    fn sha256_bytes(data: &[u8]) -> String {
        hex(&Sha256::digest(data))
    }

    fn serve_http_requests(mut stream: TcpStream, payload: &[u8]) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut line = String::new();
        {
            let mut reader = BufReader::new(&stream);
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            loop {
                let mut hdr = String::new();
                match reader.read_line(&mut hdr) {
                    Ok(0) | Err(_) => return,
                    Ok(_) if hdr == "\r\n" || hdr == "\n" => break,
                    Ok(_) => {}
                }
            }
        }
        if line.starts_with("HEAD ") {
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        } else if line.starts_with("GET ") {
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.write_all(payload);
        } else {
            let _ =
                stream.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nConnection: close\r\n\r\n");
        }
    }

    fn test_agent(proxy: Option<ureq::Proxy>) -> ureq::Agent {
        ureq::Agent::config_builder()
            .proxy(proxy)
            .https_only(false)
            .timeout_resolve(Some(Duration::from_secs(3)))
            .timeout_connect(Some(Duration::from_secs(3)))
            .timeout_recv_response(Some(Duration::from_secs(5)))
            .timeout_per_read(Some(Duration::from_secs(5)))
            .http_status_as_error(false)
            .build()
            .into()
    }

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
    fn the_whole_size_is_known_before_the_download() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let source = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for _ in 0..3 {
                serve_http_requests(listener.accept().unwrap().0, b"0123456789");
            }
        });
        let progress = Progress::default();
        let todo = [("", "a.so"), ("", "b.so"), ("", "c.so")];
        let probe = sizes(&test_agent(None), &[&source], &todo, &progress);
        assert!(probe == SizeProbe::Ok);
        assert_eq!(progress.total.load(Ordering::Acquire), 30);
        server.join().unwrap();

        // The connection fails after two answers.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let source = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                serve_http_requests(listener.accept().unwrap().0, b"0123456789");
            }
        });
        let progress = Progress::default();
        sizes(&test_agent(None), &[&source], &todo, &progress);
        assert_eq!(
            progress.fraction(),
            None,
            "a part is not shown as the whole"
        );
        server.join().unwrap();
    }

    #[test]
    fn progress_is_a_fraction_of_known_bytes() {
        let p = Progress::default();
        assert_eq!(p.fraction(), None);
        p.total.store(200, Ordering::Release);
        p.done.store(50, Ordering::Release);
        assert_eq!(p.fraction(), Some(0.25));
    }

    #[test]
    fn ureq_proxy_prefers_https_proxy_over_socks_all_proxy_and_honors_no_proxy() {
        let outcome = resolve_proxy_with(env_from(&[
            ("HTTP_PROXY", "http://127.0.0.1:2080"),
            ("HTTPS_PROXY", "http://127.0.0.1:2080"),
            ("ALL_PROXY", "socks://127.0.0.1:2080"),
            ("NO_PROXY", "localhost, 127.0.0.1, .internal.local"),
        ]));
        let resolved = outcome.as_resolved().expect("expected HTTP proxy");
        assert_eq!(resolved.source_var, "HTTPS_PROXY");
        assert_eq!(resolved.proxy.protocol(), ureq::ProxyProtocol::Http);
        assert_eq!(resolved.proxy.host(), "127.0.0.1");
        assert_eq!(resolved.proxy.port(), 2080);
        assert!(
            resolved
                .proxy
                .is_no_proxy(&"https://127.0.0.1/a".parse().unwrap())
        );
        assert!(
            resolved
                .proxy
                .is_no_proxy(&"https://localhost/a".parse().unwrap())
        );
        assert!(
            resolved
                .proxy
                .is_no_proxy(&"https://pkg.internal.local/a".parse().unwrap())
        );
        assert!(
            !resolved
                .proxy
                .is_no_proxy(&"https://raw.githubusercontent.com/a".parse().unwrap())
        );
    }

    #[test]
    fn ureq_proxy_normalizes_socks_and_preserves_credentials_and_ipv6() {
        let socks = resolve_proxy_with(env_from(&[("ALL_PROXY", "socks://127.0.0.1:2080")]));
        let socks = socks.as_resolved().expect("expected SOCKS5h proxy");
        assert_eq!(socks.source_var, "ALL_PROXY");
        assert_eq!(socks.proxy.protocol(), ureq::ProxyProtocol::Socks5h);
        assert!(!socks.proxy.resolve_target());
        assert_eq!(socks.proxy.host(), "127.0.0.1");
        assert_eq!(socks.proxy.port(), 2080);

        let auth = resolve_proxy_with(env_from(&[
            ("ALL_PROXY", "socks5://alice:p%40ss@127.0.0.1:2080"),
            ("NO_PROXY", "localhost"),
        ]));
        let auth = auth
            .as_resolved()
            .expect("expected authenticated SOCKS5 proxy");
        assert_eq!(auth.proxy.protocol(), ureq::ProxyProtocol::Socks5);
        assert!(auth.proxy.resolve_target());
        assert_eq!(auth.proxy.username(), Some("alice"));
        assert_eq!(auth.proxy.password(), Some("p@ss"));
        assert!(
            auth.proxy
                .is_no_proxy(&"https://localhost/".parse().unwrap())
        );

        let v6 = resolve_proxy_with(env_from(&[
            ("HTTPS_PROXY", "http://[::1]:2080"),
            ("NO_PROXY", "::1"),
        ]));
        let v6 = v6.as_resolved().expect("expected IPv6 HTTP proxy");
        assert_eq!(v6.proxy.host(), "[::1]");
        assert_eq!(v6.proxy.port(), 2080);
        assert!(v6.proxy.is_no_proxy(&"https://[::1]/".parse().unwrap()));
    }

    #[test]
    fn setup_downloads_via_http_proxy_when_all_proxy_is_socks() {
        let payload = b"fairplay-library-bytes-http-proxy".to_vec();
        let expected_hash = sha256_bytes(&payload);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let connect_hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&connect_hits);
        let payload_bg = payload.clone();

        let server = std::thread::spawn(move || {
            // Serve HEAD (sizes) and GET (download) over HTTP CONNECT tunnels.
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut connect_line = String::new();
                {
                    let mut reader = BufReader::new(&stream);
                    reader.read_line(&mut connect_line).unwrap();
                    assert!(
                        connect_line.starts_with("CONNECT fairplay.invalid:80 HTTP/1.1"),
                        "unexpected proxy line: {connect_line:?}"
                    );
                    loop {
                        let mut hdr = String::new();
                        reader.read_line(&mut hdr).unwrap();
                        if hdr == "\r\n" || hdr == "\n" {
                            break;
                        }
                    }
                }
                hits_bg.fetch_add(1, Ordering::AcqRel);
                stream
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .unwrap();
                serve_http_requests(stream, &payload_bg);
            }
        });

        let http_proxy = format!("http://{proxy_addr}");
        let outcome = resolve_proxy_with(env_from(&[
            ("HTTP_PROXY", http_proxy.as_str()),
            ("HTTPS_PROXY", http_proxy.as_str()),
            // Dead SOCKS port proves HTTP/HTTPS proxy was chosen over ALL_PROXY.
            ("ALL_PROXY", "socks://127.0.0.1:1"),
        ]));
        let agent = test_agent(outcome.as_resolved().map(|r| r.proxy.clone()));
        let dir = tempfile::tempdir().unwrap();
        let progress = Progress::default();
        let todo = [(expected_hash.as_str(), "libc.so")];

        fetch_libraries(
            &agent,
            &["http://fairplay.invalid/libs"],
            dir.path(),
            &todo,
            &progress,
            &outcome,
        )
        .expect("setup should download cleanly via HTTPS_PROXY");

        server.join().unwrap();
        assert_eq!(connect_hits.load(Ordering::Acquire), 2);
        assert_eq!(std::fs::read(dir.path().join("libc.so")).unwrap(), payload);
        assert_eq!(progress.done.load(Ordering::Acquire), payload.len() as u64);
    }

    #[test]
    fn setup_downloads_via_socks_all_proxy_only() {
        let payload = b"fairplay-library-bytes-socks5h-proxy".to_vec();
        let expected_hash = sha256_bytes(&payload);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let saw_domain_atyp = Arc::new(AtomicBool::new(false));
        let domain_bg = Arc::clone(&saw_domain_atyp);
        let payload_bg = payload.clone();

        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                // SOCKS5 greeting: [ver=5, nmethods=1, no-auth=0]
                let mut greeting = [0u8; 3];
                stream.read_exact(&mut greeting).unwrap();
                assert_eq!(greeting, [5, 1, 0]);
                stream.write_all(&[5, 0]).unwrap();

                // SOCKS5 CONNECT header: [ver=5, cmd=1, rsv=0, atyp]
                let mut hdr = [0u8; 4];
                stream.read_exact(&mut hdr).unwrap();
                assert_eq!(&hdr[..3], &[5, 1, 0]);
                assert_eq!(hdr[3], 3, "socks:// must use ATYP=3 domain resolution");
                let mut len = [0u8; 1];
                stream.read_exact(&mut len).unwrap();
                let mut host = vec![0u8; len[0] as usize];
                stream.read_exact(&mut host).unwrap();
                assert_eq!(host, b"fairplay.invalid");
                let mut port = [0u8; 2];
                stream.read_exact(&mut port).unwrap();
                assert_eq!(u16::from_be_bytes(port), 80);
                domain_bg.store(true, Ordering::Release);

                stream.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).unwrap();
                serve_http_requests(stream, &payload_bg);
            }
        });

        let socks_proxy = format!("socks://{proxy_addr}");
        let outcome = resolve_proxy_with(env_from(&[("ALL_PROXY", socks_proxy.as_str())]));
        let agent = test_agent(outcome.as_resolved().map(|r| r.proxy.clone()));
        let dir = tempfile::tempdir().unwrap();
        let progress = Progress::default();
        let todo = [(expected_hash.as_str(), "libc.so")];

        fetch_libraries(
            &agent,
            &["http://fairplay.invalid/libs"],
            dir.path(),
            &todo,
            &progress,
            &outcome,
        )
        .expect("setup should download cleanly via ALL_PROXY=socks://");

        server.join().unwrap();
        assert!(saw_domain_atyp.load(Ordering::Acquire));
        assert_eq!(std::fs::read(dir.path().join("libc.so")).unwrap(), payload);
    }

    #[test]
    fn setup_honors_no_proxy_bypass_end_to_end() {
        let payload = b"direct-no-proxy-bytes".to_vec();
        let expected_hash = sha256_bytes(&payload);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server_addr = listener.local_addr().unwrap();
        let payload_bg = payload.clone();

        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((stream, _)) = listener.accept() else {
                    break;
                };
                serve_http_requests(stream, &payload_bg);
            }
        });

        // Dead proxy port, but NO_PROXY includes 127.0.0.1 so requests go direct.
        let outcome = resolve_proxy_with(env_from(&[
            ("HTTPS_PROXY", "http://127.0.0.1:1"),
            ("NO_PROXY", "localhost, 127.0.0.1"),
        ]));
        let agent = test_agent(outcome.as_resolved().map(|r| r.proxy.clone()));
        let dir = tempfile::tempdir().unwrap();
        let progress = Progress::default();
        let source = format!("http://{server_addr}/libs");
        let todo = [(expected_hash.as_str(), "libc.so")];

        fetch_libraries(
            &agent,
            &[source.as_str()],
            dir.path(),
            &todo,
            &progress,
            &outcome,
        )
        .expect("NO_PROXY should bypass the broken proxy");

        server.join().unwrap();
        assert_eq!(std::fs::read(dir.path().join("libc.so")).unwrap(), payload);
    }

    #[test]
    fn setup_fails_fast_with_actionable_proxy_error_instead_of_hanging() {
        // Reserve an ephemeral port and immediately close it so connections are refused.
        let dead_port = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let socks_proxy = format!("socks://127.0.0.1:{dead_port}");
        let outcome = resolve_proxy_with(env_from(&[("ALL_PROXY", socks_proxy.as_str())]));
        let agent = test_agent(outcome.as_resolved().map(|r| r.proxy.clone()));
        let dir = tempfile::tempdir().unwrap();
        let progress = Progress::default();
        let todo: Vec<(&str, &str)> = entries().collect();
        assert!(todo.len() >= 20);

        let started = Instant::now();
        let err = fetch_libraries(
            &agent,
            &["http://fairplay.invalid/libs"],
            dir.path(),
            &todo,
            &progress,
            &outcome,
        )
        .expect_err("broken proxy must fail");

        assert!(
            started.elapsed() < Duration::from_secs(5),
            "setup took too long to fail: {:?}",
            started.elapsed()
        );
        assert!(err.contains("ALL_PROXY"), "expected ALL_PROXY in: {err}");
        assert!(
            err.to_ascii_lowercase().contains("proxy"),
            "expected proxy guidance in: {err}"
        );
    }

    #[test]
    fn setup_reports_invalid_proxy_env_var_on_network_failure() {
        let dead_port = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let outcome = resolve_proxy_with(env_from(&[("ALL_PROXY", "ftp://127.0.0.1:2080")]));
        assert_eq!(
            outcome,
            EnvProxyOutcome::Invalid {
                source_var: "ALL_PROXY"
            }
        );
        let agent = test_agent(None);
        let dir = tempfile::tempdir().unwrap();
        let progress = Progress::default();
        let source = format!("http://127.0.0.1:{dead_port}/libs");
        let todo = [(
            "421be2eaae5cd2c730048b4b8ea176d4287e21b126ead4075a52a9b9cc41e51e",
            "libc.so",
        )];

        let err = fetch_libraries(
            &agent,
            &[source.as_str()],
            dir.path(),
            &todo,
            &progress,
            &outcome,
        )
        .expect_err("unreachable source should fail");

        assert!(err.contains("ALL_PROXY"), "expected ALL_PROXY in: {err}");
        assert!(
            err.contains("invalid or unsupported proxy URL"),
            "expected invalid proxy hint in: {err}"
        );
    }

    #[test]
    fn setup_aborts_after_first_probe_when_proxy_stalls_silently() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let accepted_bg = Arc::clone(&accepted);
        let stop_bg = Arc::clone(&stop);

        // Silent SOCKS proxy: accepts TCP connections and never replies, simulating a stall.
        let server = std::thread::spawn(move || {
            let _ = listener.set_nonblocking(true);
            let mut held = Vec::new();
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        accepted_bg.fetch_add(1, Ordering::AcqRel);
                        held.push(stream);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
            drop(held);
        });

        let socks_proxy = format!("socks://{proxy_addr}");
        let outcome = resolve_proxy_with(env_from(&[("ALL_PROXY", socks_proxy.as_str())]));
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .proxy(outcome.as_resolved().map(|r| r.proxy.clone()))
            .https_only(false)
            .timeout_resolve(Some(Duration::from_millis(200)))
            .timeout_connect(Some(Duration::from_millis(200)))
            .timeout_recv_response(Some(Duration::from_millis(200)))
            .timeout_per_read(Some(Duration::from_millis(200)))
            .http_status_as_error(false)
            .build()
            .into();

        let dir = tempfile::tempdir().unwrap();
        let progress = Progress::default();
        let todo: Vec<(&str, &str)> = entries().collect();
        assert!(todo.len() >= 20);

        let started = Instant::now();
        let err = fetch_libraries(
            &agent,
            &["http://fairplay.invalid/libs"],
            dir.path(),
            &todo,
            &progress,
            &outcome,
        )
        .expect_err("stalled proxy must fail instead of hanging");

        stop.store(true, Ordering::Release);
        server.join().unwrap();

        assert!(
            started.elapsed() < Duration::from_secs(3),
            "setup should fail fast on a stalled proxy, elapsed={:?}",
            started.elapsed()
        );
        // Only 1 HEAD probe + 1 GET probe instead of 44 sequential timeouts across 22 libraries.
        assert_eq!(accepted.load(Ordering::Acquire), 2);
        assert!(err.contains("ALL_PROXY"), "expected ALL_PROXY in: {err}");
    }

    #[test]
    fn setup_respects_cancellation_before_requests() {
        let dir = tempfile::tempdir().unwrap();
        let progress = Progress::default();
        progress.cancelled.store(true, Ordering::Release);
        let todo = [(
            "421be2eaae5cd2c730048b4b8ea176d4287e21b126ead4075a52a9b9cc41e51e",
            "libc.so",
        )];
        let err = fetch_libraries(
            &test_agent(None),
            &["http://fairplay.invalid/libs"],
            dir.path(),
            &todo,
            &progress,
            &EnvProxyOutcome::None,
        )
        .expect_err("cancelled install must return Err");
        assert_eq!(err, "Setup was cancelled.");
    }
}
