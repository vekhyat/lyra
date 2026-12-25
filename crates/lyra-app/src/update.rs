//! In-app updates from Lyra's GitHub releases.
//!
//! Lyra asks GitHub for the latest release, and when it is newer than this build it can put
//! it in place itself: the AppImage is replaced beside the running one, and a tarball install
//! (`install.sh`, `<prefix>/lib/lyra/lyra`) is reinstalled into the same prefix by the
//! release's own `install.sh`. Every download is checked against the release's `SHA256SUMS`
//! before anything is replaced. Any other build (a source checkout, a distro package, a
//! folder Lyra cannot write to) is only told about the release and offered its page.
use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::{OnceLock, atomic::Ordering},
    time::Duration,
};

use flate2::read::GzDecoder;
use serde::Deserialize;

use crate::setup::{CopyError, Progress, stream_verified};

pub const REPO: &str = "vekhyat/lyra";
pub const CURRENT: &str = env!("CARGO_PKG_VERSION");
const LATEST_URL: &str = "https://api.github.com/repos/vekhyat/lyra/releases/latest";
const DOWNLOAD_PREFIX: &str = "https://github.com/vekhyat/lyra/releases/download/";
const RELEASE_PAGE_PREFIX: &str = "https://github.com/vekhyat/lyra/releases/";
const ALLOWED_DOWNLOAD_HOSTS: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "github-releases.githubusercontent.com",
];
/// The 0.1.0 AppImage and tarball are ~31 MiB each.
const MAX_PACKAGE: u64 = 512 << 20;
const MAX_SMALL: u64 = 1 << 20;
const MAX_REDIRECTS: usize = 5;

/// Guardrails against tar/gzip decompression bombs during update extraction.
const MAX_EXTRACTED_BYTES: u64 = 1024 << 20;
const MAX_ENTRY_BYTES: u64 = 512 << 20;
const MAX_ARCHIVE_ENTRIES: usize = 4096;
const MAX_META_BYTES: u64 = 64 << 10;

#[derive(Clone, Copy)]
struct ExtractLimits {
    max_total_bytes: u64,
    max_entry_bytes: u64,
    max_entries: usize,
}

const DEFAULT_EXTRACT_LIMITS: ExtractLimits = ExtractLimits {
    max_total_bytes: MAX_EXTRACTED_BYTES,
    max_entry_bytes: MAX_ENTRY_BYTES,
    max_entries: MAX_ARCHIVE_ENTRIES,
};

fn updater_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .proxy(crate::setup::env_proxy())
            .https_only(true)
            .max_redirects(0)
            .timeout_resolve(Some(Duration::from_secs(10)))
            .timeout_connect(Some(Duration::from_secs(20)))
            .timeout_recv_response(Some(Duration::from_secs(30)))
            .timeout_per_read(Some(Duration::from_secs(30)))
            .http_status_as_error(false)
            .build()
            .into()
    })
}

/// Validates a GitHub release asset URL (initial download URL or redirect target).
fn is_allowed_download_url(url: &str, require_repo_prefix: bool) -> bool {
    if crate::share::validate_external_url(url).is_err() {
        return false;
    }
    let Ok(uri) = url.parse::<ureq::http::Uri>() else {
        return false;
    };
    let Some(authority) = uri.authority() else {
        return false;
    };
    if authority.port_u16().is_some_and(|p| p != 443) {
        return false;
    }
    let host = authority.host().to_ascii_lowercase();
    if require_repo_prefix {
        return host == "github.com"
            && url.starts_with(DOWNLOAD_PREFIX)
            && !uri.path().contains("..");
    }
    if host == "github.com" {
        return uri.path().starts_with("/vekhyat/lyra/releases/") && !uri.path().contains("..");
    }
    ALLOWED_DOWNLOAD_HOSTS.contains(&host.as_str())
}

fn is_allowed_release_page(url: &str) -> bool {
    crate::share::validate_external_url(url).is_ok()
        && url.starts_with(RELEASE_PAGE_PREFIX)
        && !url.contains("..")
}

fn is_valid_version_tag(tag: &str) -> bool {
    let ver = tag.strip_prefix('v').unwrap_or(tag);
    if ver.is_empty() || ver.len() > 64 || ver.contains("..") {
        return false;
    }
    let (core, suffix) = match ver.find(['-', '+']) {
        Some(i) => (&ver[..i], Some(&ver[i + 1..])),
        None => (ver, None),
    };
    if version_triple(core).is_none() {
        return false;
    }
    match suffix {
        None => true,
        Some(s) => {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        }
    }
}

fn resolve_redirect_url(current: &str, location: &str) -> Option<String> {
    let location = location.trim();
    if location.is_empty() {
        return None;
    }
    if location.starts_with("https://") || location.starts_with("http://") {
        return Some(location.to_string());
    }
    if let Some(rest) = location.strip_prefix("//") {
        return Some(format!("https://{rest}"));
    }
    let uri = current.parse::<ureq::http::Uri>().ok()?;
    let authority = uri.authority()?;
    if location.starts_with('/') {
        return Some(format!("https://{authority}{location}"));
    }
    None
}

/// Performs a GET for a release asset, validating the initial URL and every redirect hop against
/// [`is_allowed_download_url`].
fn get_release_asset(initial_url: &str) -> Result<ureq::http::Response<ureq::Body>, String> {
    if !is_allowed_download_url(initial_url, true) {
        return Err("Refused untrusted release download URL.".into());
    }
    let mut url = initial_url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        let mut response = updater_agent()
            .get(&url)
            .header("User-Agent", concat!("Lyra/", env!("CARGO_PKG_VERSION")))
            .call()
            .map_err(|e| {
                log::warn!("update download: {e}");
                "The download failed. Check your connection and try again.".to_string()
            })?;
        let status = response.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let location = response
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let _ = response
                .body_mut()
                .with_config()
                .limit(64 * 1024)
                .read_to_vec();
            let next = resolve_redirect_url(&url, &location)
                .filter(|u| is_allowed_download_url(u, false))
                .ok_or_else(|| {
                    log::warn!("update: refused redirect from {url}");
                    "Refused untrusted release download redirect.".to_string()
                })?;
            url = next;
            continue;
        }
        return Ok(response);
    }
    Err("Too many redirects while downloading update.".into())
}

/// How this copy of Lyra was installed, which decides how it updates.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Install {
    /// Running from this AppImage file, in a folder Lyra can write to.
    AppImage(PathBuf),
    /// `install.sh` put Lyra in `<prefix>/lib/lyra`, and Lyra can write there.
    Prefix(PathBuf),
    /// Built from source, packaged by someone else, or in a read-only folder.
    #[default]
    Unmanaged,
}

impl Install {
    pub fn detect() -> Install {
        if let Some(path) = std::env::var_os("APPIMAGE").map(PathBuf::from)
            && path.is_file()
        {
            return match path.parent() {
                Some(dir) if writable(dir) => Install::AppImage(path),
                _ => Install::Unmanaged,
            };
        }
        let Ok(exe) = std::env::current_exe().and_then(fs::canonicalize) else {
            return Install::Unmanaged;
        };
        match prefix_of(&exe) {
            Some(prefix) if writable(&prefix.join("lib")) => Install::Prefix(prefix),
            _ => Install::Unmanaged,
        }
    }

    pub fn can_update(&self) -> bool {
        !matches!(self, Install::Unmanaged)
    }

    /// The release file this install updates from.
    fn asset(&self, version: &str) -> Option<String> {
        let arch = std::env::consts::ARCH;
        match self {
            Install::AppImage(_) => Some(format!("Lyra-{version}-{arch}.AppImage")),
            Install::Prefix(_) => Some(format!("Lyra-{version}-{arch}.tar.gz")),
            Install::Unmanaged => None,
        }
    }
}

/// `<prefix>` when `exe` is `<prefix>/lib/lyra/lyra` as `install-lyra.sh` lays it out.
fn prefix_of(exe: &Path) -> Option<PathBuf> {
    let lib_lyra = exe.parent()?;
    let lib = lib_lyra.parent()?;
    (exe.file_name()? == "lyra"
        && lib_lyra.file_name()? == "lyra"
        && lib.file_name()? == "lib"
        && lib_lyra.join("fetch-fairplay-libs.sh").is_file())
    .then(|| lib.parent().map(Path::to_path_buf))
    .flatten()
}

fn writable(dir: &Path) -> bool {
    tempfile::tempfile_in(dir).is_ok()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub tag: String,
    /// `tag` without its `v`.
    pub version: String,
    /// The release's GitHub page.
    pub page: String,
    assets: Vec<(String, String)>,
}

impl Release {
    /// A release with no downloads, for headless scenes.
    pub fn preview(version: &str) -> Release {
        Release {
            tag: format!("v{version}"),
            version: version.to_string(),
            page: format!("https://github.com/{REPO}/releases/tag/v{version}"),
            assets: Vec::new(),
        }
    }

    fn asset_url(&self, name: &str) -> Option<&str> {
        self.assets
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, url)| url.as_str())
    }
}

/// The newest published release, when it is newer than this build.
pub fn check() -> Result<Option<Release>, String> {
    let mut response = updater_agent()
        .get(LATEST_URL)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", concat!("Lyra/", env!("CARGO_PKG_VERSION")))
        .call()
        .map_err(|e| {
            log::warn!("update check: {e}");
            "Couldn't reach GitHub. Check your connection and try again.".to_string()
        })?;
    match response.status().as_u16() {
        200 => {}
        404 => return Ok(None),
        403 | 429 => return Err("GitHub is busy. Try again in a little while.".into()),
        code => return Err(format!("GitHub answered {code}. Try again later.")),
    }
    let body = response
        .body_mut()
        .with_config()
        .limit(MAX_SMALL)
        .read_to_string()
        .map_err(|_| "GitHub's answer could not be read.".to_string())?;
    let release = parse_release(&body).ok_or("GitHub's answer could not be read.")?;
    Ok(newer(CURRENT, &release.version).then_some(release))
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    html_url: Option<String>,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
}

fn parse_release(body: &str) -> Option<Release> {
    let gh: GhRelease = serde_json::from_str(body).ok()?;
    if gh.draft || gh.prerelease {
        return None;
    }
    if !is_valid_version_tag(&gh.tag_name) {
        return None;
    }
    let version = gh
        .tag_name
        .strip_prefix('v')
        .unwrap_or(&gh.tag_name)
        .to_string();
    version_triple(&version)?;
    let page = gh
        .html_url
        .filter(|u| is_allowed_release_page(u))
        .unwrap_or_else(|| format!("https://github.com/{REPO}/releases/tag/{}", gh.tag_name));
    let assets = gh
        .assets
        .into_iter()
        .filter(|a| is_allowed_download_url(&a.browser_download_url, true))
        .map(|a| (a.name, a.browser_download_url))
        .collect();
    Some(Release {
        tag: gh.tag_name,
        version,
        page,
        assets,
    })
}

fn version_triple(v: &str) -> Option<(u64, u64, u64)> {
    let core = v.split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
    let triple = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(triple)
}

/// `latest` is a later release than `current`. A pre-release of `current` is older than it.
pub fn newer(current: &str, latest: &str) -> bool {
    match (version_triple(current), version_triple(latest)) {
        (Some(c), Some(l)) => l > c || (l == c && current.contains('-') && !latest.contains('-')),
        _ => false,
    }
}

/// Downloads the release's package for `install`, checks it against `SHA256SUMS`, and puts
/// it in place. The running Lyra keeps working until it is restarted.
pub fn apply(release: &Release, install: &Install, progress: &Progress) -> Result<(), String> {
    if !is_valid_version_tag(&release.version) {
        return Err("Invalid release version.".into());
    }
    let name = install
        .asset(&release.version)
        .ok_or("This copy of Lyra can't update itself.")?;
    if name.contains(['/', '\\', '\0']) || name.contains("..") {
        return Err("Invalid release package name.".into());
    }
    let url = release
        .asset_url(&name)
        .ok_or("This release has no package for this install yet.")?;
    let sums_url = release
        .asset_url("SHA256SUMS")
        .ok_or("This release has no checksums, so it can't be installed safely.")?;
    let sums = fetch_small(sums_url)?;
    let expected = expected_hash(&sums, &name).ok_or("The release's checksums don't list it.")?;

    match install {
        Install::AppImage(path) => {
            let dir = path.parent().ok_or("Can't find the AppImage's folder.")?;
            let mut part = tempfile::Builder::new()
                .prefix(".lyra-update-")
                .tempfile_in(dir)
                .map_err(|_| "Can't write next to the AppImage.".to_string())?;
            download(url, part.as_file_mut(), &expected, progress)?;
            set_executable(part.path())?;
            part.persist(path)
                .map_err(|_| "Couldn't replace the AppImage.".to_string())?;
            Ok(())
        }
        Install::Prefix(prefix) => {
            let work = tempfile::Builder::new()
                .prefix("lyra-update-")
                .tempdir()
                .map_err(|_| "Can't make a folder for the download.".to_string())?;
            let tarball = work.path().join(&name);
            let mut file =
                File::create(&tarball).map_err(|_| "Can't save the download.".to_string())?;
            download(url, &mut file, &expected, progress)?;
            drop(file);
            let unpack_dir = work.path().join("unpack");
            fs::create_dir(&unpack_dir).map_err(|_| "Couldn't unpack the update.".to_string())?;
            extract_tar_gz(&tarball, &unpack_dir).map_err(|why| {
                log::warn!("update: rejected archive: {why}");
                "Couldn't unpack the update.".to_string()
            })?;
            let script = unpack_dir.join("lyra/install.sh");
            let script_is_regular =
                fs::symlink_metadata(&script).is_ok_and(|meta| meta.file_type().is_file());
            if !script_is_regular {
                return Err("The update package is missing its installer.".into());
            }
            run(
                Command::new("bash")
                    .arg("--")
                    .arg(script)
                    .arg("--prefix")
                    .arg(prefix),
                "Installing the update failed.",
            )
        }
        Install::Unmanaged => Err("This copy of Lyra can't update itself.".into()),
    }
}

// ── Hardened pure-Rust `.tar.gz` extraction ──────────────────────────────────

struct BoundedReader<R> {
    inner: R,
    read: u64,
    limit: u64,
}

impl<R: Read> BoundedReader<R> {
    fn new(inner: R, limit: u64) -> Self {
        Self {
            inner,
            read: 0,
            limit,
        }
    }
}

impl<R: Read> Read for BoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let max_read = self
            .limit
            .saturating_sub(self.read)
            .saturating_add(1)
            .min(buf.len() as u64) as usize;
        let n = self.inner.read(&mut buf[..max_read])?;
        self.read = self.read.saturating_add(n as u64);
        if self.read > self.limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "archive exceeds maximum decompressed size",
            ));
        }
        Ok(n)
    }
}

fn extract_tar_gz(tarball: &Path, dest: &Path) -> Result<(), String> {
    let file = File::open(tarball).map_err(|e| format!("open archive: {e}"))?;
    extract_tar_gz_reader(file, dest, DEFAULT_EXTRACT_LIMITS)
}

fn extract_tar_gz_reader<R: Read>(
    reader: R,
    dest: &Path,
    limits: ExtractLimits,
) -> Result<(), String> {
    let gz = GzDecoder::new(reader);
    let mut stream = BoundedReader::new(gz, limits.max_total_bytes);
    let mut entries = 0usize;
    let mut total_payload = 0u64;
    let mut next_path: Option<Vec<u8>> = None;
    let mut next_size: Option<u64> = None;
    let mut header = [0u8; 512];

    loop {
        if !read_tar_block(&mut stream, &mut header)? {
            if next_path.is_some() || next_size.is_some() {
                return Err("dangling tar metadata header at EOF".into());
            }
            break;
        }
        if header.iter().all(|&b| b == 0) {
            if next_path.is_some() || next_size.is_some() {
                return Err("dangling tar metadata header before EOF".into());
            }
            // Drain any remaining trailing zero blocks & verify gzip CRC/ISIZE trailer under the cap.
            let mut drain = [0u8; 4096];
            loop {
                match stream.read(&mut drain) {
                    Ok(0) => break,
                    Ok(_) => continue,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(format!("trailing archive read failed: {e}")),
                }
            }
            break;
        }

        entries += 1;
        if entries > limits.max_entries {
            return Err("archive exceeds maximum entry count".into());
        }

        verify_tar_checksum(&header)?;
        let typeflag = header[156];
        let hdr_size = parse_tar_size(&header[124..136])?;
        let raw_mode = parse_octal_u64(&header[100..108])? as u32;

        match typeflag {
            b'L' => {
                if hdr_size == 0 || hdr_size > MAX_META_BYTES {
                    return Err("invalid GNU long name size".into());
                }
                let mut data = read_tar_meta(&mut stream, hdr_size)?;
                if data.last() == Some(&0) {
                    data.pop();
                }
                next_path = Some(data);
                continue;
            }
            b'x' => {
                if hdr_size > MAX_META_BYTES {
                    return Err("PAX header exceeds size limit".into());
                }
                let data = read_tar_meta(&mut stream, hdr_size)?;
                parse_pax_records(&data, false, &mut next_path, &mut next_size)?;
                continue;
            }
            b'g' => {
                if hdr_size > MAX_META_BYTES {
                    return Err("global PAX header exceeds size limit".into());
                }
                let data = read_tar_meta(&mut stream, hdr_size)?;
                let mut unused_path = None;
                let mut unused_size = None;
                parse_pax_records(&data, true, &mut unused_path, &mut unused_size)?;
                continue;
            }
            b'0' | b'\0' | b'5' => {}
            other => {
                return Err(format!(
                    "archive contains forbidden entry type (0x{other:02x})"
                ));
            }
        }

        let raw_path = match next_path.take() {
            Some(p) => p,
            None => ustar_path(&header),
        };
        let entry_size = next_size.take().unwrap_or(hdr_size);
        let rel_path = validate_archive_path(&raw_path, typeflag == b'5')?;

        if typeflag == b'5' {
            if entry_size != 0 {
                return Err("directory entry has non-zero payload size".into());
            }
            if let Some(rel) = rel_path {
                create_safe_dir(dest, &rel, raw_mode)?;
            }
            continue;
        }

        let Some(rel) = rel_path else {
            return Err("regular file entry has empty path".into());
        };
        if entry_size > limits.max_entry_bytes {
            return Err("archive file exceeds maximum single-entry size".into());
        }
        total_payload = total_payload
            .checked_add(entry_size)
            .ok_or_else(|| "archive payload size overflow".to_string())?;
        if total_payload > limits.max_total_bytes {
            return Err("archive exceeds maximum extracted size".into());
        }

        if let Some(parent) = rel.parent()
            && !parent.as_os_str().is_empty()
        {
            create_safe_dir(dest, parent, 0o755)?;
        }
        ensure_no_symlinks_under(dest, &rel)?;
        let target = dest.join(&rel);
        #[cfg(unix)]
        let safe_mode = sanitize_file_mode(raw_mode);
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(safe_mode);
        }
        let mut out = opts
            .open(&target)
            .map_err(|e| format!("create extracted file: {e}"))?;
        copy_exact(&mut stream, &mut out, entry_size)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            out.set_permissions(fs::Permissions::from_mode(safe_mode))
                .map_err(|e| format!("set file permissions: {e}"))?;
        }
        skip_tar_padding(&mut stream, entry_size)?;
    }

    Ok(())
}

fn read_tar_block(r: &mut impl Read, block: &mut [u8; 512]) -> Result<bool, String> {
    let mut got = 0usize;
    while got < 512 {
        match r.read(&mut block[got..]) {
            Ok(0) => {
                return if got == 0 {
                    Ok(false)
                } else {
                    Err("truncated tar block".into())
                };
            }
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("read tar block: {e}")),
        }
    }
    Ok(true)
}

fn verify_tar_checksum(hdr: &[u8; 512]) -> Result<(), String> {
    let stored = parse_octal_u64(&hdr[148..156])?;
    let mut unsigned_sum = 0u64;
    let mut signed_sum = 0i64;
    for (i, &b) in hdr.iter().enumerate() {
        let val = if (148..156).contains(&i) { b' ' } else { b };
        unsigned_sum += u64::from(val);
        signed_sum += i64::from(val as i8);
    }
    if stored == unsigned_sum || (signed_sum >= 0 && stored == signed_sum as u64) {
        Ok(())
    } else {
        Err("tar header checksum mismatch".into())
    }
}

fn parse_octal_u64(field: &[u8]) -> Result<u64, String> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    let trimmed = std::str::from_utf8(&field[..end])
        .map_err(|_| "non-UTF-8 tar octal field".to_string())?
        .trim();
    if trimmed.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(trimmed, 8).map_err(|_| "invalid tar octal field".into())
}

fn parse_tar_size(field: &[u8]) -> Result<u64, String> {
    if field.first().is_some_and(|&b| b & 0x80 != 0) {
        if field[0] & 0x40 != 0 {
            return Err("negative tar entry size".into());
        }
        let mut val = u64::from(field[0] & 0x7f);
        for &b in &field[1..] {
            val = val
                .checked_shl(8)
                .ok_or_else(|| "tar entry size overflow".to_string())?
                | u64::from(b);
        }
        return Ok(val);
    }
    parse_octal_u64(field)
}

fn trim_nul(field: &[u8]) -> &[u8] {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    &field[..end]
}

fn ustar_path(hdr: &[u8; 512]) -> Vec<u8> {
    let name = trim_nul(&hdr[0..100]);
    if &hdr[257..263] == b"ustar\0" {
        let prefix = trim_nul(&hdr[345..500]);
        if !prefix.is_empty() {
            let mut out = Vec::with_capacity(prefix.len() + 1 + name.len());
            out.extend_from_slice(prefix);
            out.push(b'/');
            out.extend_from_slice(name);
            return out;
        }
    }
    name.to_vec()
}

fn read_tar_meta(r: &mut impl Read, size: u64) -> Result<Vec<u8>, String> {
    let mut buf = vec![0u8; size as usize];
    read_exact_bytes(r, &mut buf)?;
    skip_tar_padding(r, size)?;
    Ok(buf)
}

fn parse_pax_records(
    data: &[u8],
    global: bool,
    next_path: &mut Option<Vec<u8>>,
    next_size: &mut Option<u64>,
) -> Result<(), String> {
    let mut pos = 0usize;
    while pos < data.len() {
        let space = data[pos..]
            .iter()
            .position(|&b| b == b' ')
            .ok_or_else(|| "malformed PAX header".to_string())?;
        let rec_len: usize = std::str::from_utf8(&data[pos..pos + space])
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| "invalid PAX record length".to_string())?;
        if rec_len < space + 3 || pos.checked_add(rec_len).is_none_or(|end| end > data.len()) {
            return Err("PAX record length out of bounds".into());
        }
        let record = &data[pos + space + 1..pos + rec_len];
        if record.last() != Some(&b'\n') {
            return Err("PAX record missing newline".into());
        }
        let kv = &record[..record.len() - 1];
        let eq = kv
            .iter()
            .position(|&b| b == b'=')
            .ok_or_else(|| "PAX record missing '='".to_string())?;
        let key = &kv[..eq];
        let val = &kv[eq + 1..];
        match key {
            b"linkpath" => return Err("archive contains forbidden PAX linkpath".into()),
            b"path" if global => return Err("global PAX header must not override path".into()),
            b"path" => *next_path = Some(val.to_vec()),
            b"size" if !global => {
                let sz = std::str::from_utf8(val)
                    .ok()
                    .and_then(|s| s.parse::<u64>().ok())
                    .ok_or_else(|| "invalid PAX size".to_string())?;
                *next_size = Some(sz);
            }
            _ => {}
        }
        pos += rec_len;
    }
    Ok(())
}

/// Validates a raw archive path before extraction, rejecting absolute paths, `..`,
/// prefixes, backslashes, NUL bytes, control characters, and non-UTF-8 sequences.
fn validate_archive_path(raw: &[u8], is_dir: bool) -> Result<Option<PathBuf>, String> {
    if raw.is_empty() || raw.len() > 1024 {
        return Err("archive entry path is empty or too long".into());
    }
    if raw.contains(&0) {
        return Err("archive entry path contains a NUL byte".into());
    }
    let text =
        std::str::from_utf8(raw).map_err(|_| "archive entry path is not UTF-8".to_string())?;
    if text.chars().any(char::is_control) {
        return Err("archive entry path contains control characters".into());
    }
    if text.starts_with('/') || text.contains('\\') {
        return Err("archive entry path is absolute or contains backslash".into());
    }
    let mut clean = PathBuf::new();
    for component in Path::new(text).components() {
        match component {
            Component::Prefix(_) | Component::RootDir => {
                return Err("archive entry path is absolute".into());
            }
            Component::ParentDir => {
                return Err("archive entry path traverses parent directory".into());
            }
            Component::CurDir => {}
            Component::Normal(part) => clean.push(part),
        }
    }
    if clean.as_os_str().is_empty() {
        if is_dir {
            return Ok(None);
        }
        return Err("archive regular file has empty normalized path".into());
    }
    Ok(Some(clean))
}

fn ensure_no_symlinks_under(dest: &Path, rel: &Path) -> Result<(), String> {
    let mut cur = dest.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err("symlink encountered in extraction target".into());
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(e) => return Err(format!("inspect extraction path: {e}")),
        }
    }
    Ok(())
}

fn create_safe_dir(dest: &Path, rel: &Path, raw_mode: u32) -> Result<(), String> {
    let mut cur = dest.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err("symlink encountered in extraction directory".into());
            }
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => return Err("non-directory blocks directory creation".into()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&cur).map_err(|e| format!("create dir: {e}"))?;
            }
            Err(e) => return Err(format!("inspect dir: {e}")),
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let safe_mode = sanitize_dir_mode(raw_mode);
        fs::set_permissions(&cur, fs::Permissions::from_mode(safe_mode))
            .map_err(|e| format!("set dir permissions: {e}"))?;
    }
    #[cfg(not(unix))]
    let _ = raw_mode;
    Ok(())
}

#[cfg(unix)]
fn sanitize_file_mode(raw: u32) -> u32 {
    (raw & 0o755) | 0o600
}

#[cfg(unix)]
fn sanitize_dir_mode(raw: u32) -> u32 {
    (raw & 0o755) | 0o700
}

fn read_exact_bytes(r: &mut impl Read, mut out: &mut [u8]) -> Result<(), String> {
    while !out.is_empty() {
        match r.read(out) {
            Ok(0) => return Err("unexpected EOF in tar entry".into()),
            Ok(n) => out = &mut out[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("read tar entry: {e}")),
        }
    }
    Ok(())
}

fn copy_exact(r: &mut impl Read, out: &mut File, mut left: u64) -> Result<(), String> {
    let mut buf = [0u8; 64 << 10];
    while left > 0 {
        let want = (left as usize).min(buf.len());
        match r.read(&mut buf[..want]) {
            Ok(0) => return Err("unexpected EOF in tar file payload".into()),
            Ok(n) => {
                out.write_all(&buf[..n])
                    .map_err(|e| format!("write extracted file: {e}"))?;
                left -= n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("read tar file payload: {e}")),
        }
    }
    Ok(())
}

fn skip_tar_padding(r: &mut impl Read, size: u64) -> Result<(), String> {
    let pad = ((512 - (size % 512)) % 512) as usize;
    if pad == 0 {
        return Ok(());
    }
    let mut scratch = [0u8; 512];
    read_exact_bytes(r, &mut scratch[..pad])
}

fn run(cmd: &mut Command, failure: &str) -> Result<(), String> {
    let out = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| {
            log::warn!("update: {e}");
            failure.to_string()
        })?;
    if out.status.success() {
        Ok(())
    } else {
        log::warn!("update: {}", String::from_utf8_lossy(&out.stderr).trim());
        Err(failure.to_string())
    }
}

#[cfg(unix)]
fn set_executable(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
        .map_err(|_| "Couldn't make the new AppImage executable.".to_string())
}

#[cfg(not(unix))]
fn set_executable(_: &Path) -> Result<(), String> {
    Ok(())
}

fn fetch_small(url: &str) -> Result<String, String> {
    let mut response = get_release_asset(url)
        .map_err(|_| "Couldn't download the release's checksums.".to_string())?;
    if response.status() != 200 {
        return Err("Couldn't download the release's checksums.".into());
    }
    response
        .body_mut()
        .with_config()
        .limit(MAX_SMALL)
        .read_to_string()
        .map_err(|_| "Couldn't read the release's checksums.".to_string())
}

/// The hash `sha256sum` wrote for `name` (`<hash>  <name>`, or `<hash> *<name>`).
fn expected_hash(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hash, file) = line.split_once(char::is_whitespace)?;
        let file = file.trim_start().trim_start_matches('*');
        (file == name && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| hash.to_ascii_lowercase())
    })
}

fn download(url: &str, out: &mut File, expected: &str, progress: &Progress) -> Result<(), String> {
    let failed = || "The download failed. Check your connection and try again.".to_string();
    let mut response = get_release_asset(url).map_err(|_| failed())?;
    if response.status() != 200 {
        return Err(failed());
    }
    if let Some(len) = response.body().content_length() {
        progress.total.store(len, Ordering::Release);
    }
    let mut body = response.body_mut().as_reader();
    let mut kept = 0u64;
    stream_verified(
        &mut body,
        out,
        expected,
        MAX_PACKAGE,
        progress,
        false,
        &mut kept,
    )
    .map_err(|err| match err {
        CopyError::Cancelled => "The update was cancelled.".into(),
        CopyError::Read | CopyError::Limit => failed(),
        CopyError::Write => "Couldn't save the download. Is the disk full?".into(),
        CopyError::Sync => "Couldn't save the download.".into(),
        CopyError::Checksum => {
            "The download didn't match its checksum, so it wasn't installed.".into()
        }
    })
}

/// Starts the updated Lyra, which waits for this process to exit (Rune's relaunch wait)
/// before it opens its window. The caller then quits.
pub fn start_updated(install: &Install) -> Result<(), String> {
    let program = match install {
        Install::AppImage(path) => path.clone(),
        Install::Prefix(prefix) => prefix.join("lib/lyra/lyra"),
        Install::Unmanaged => return Err("Restart Lyra to finish updating.".into()),
    };
    let mut cmd = Command::new(&program);
    cmd.args(std::env::args_os().skip(1))
        .env("RUNE_RELAUNCH_AFTER", std::process::id().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // The old AppImage's mount goes away when this process exits: drop it from the paths
    // the new one inherits.
    if let Some(appdir) = std::env::var_os("APPDIR") {
        for var in ["LD_LIBRARY_PATH", "PATH"] {
            if let Some(value) = std::env::var_os(var) {
                cmd.env(var, without_dir(&value, Path::new(&appdir)));
            }
        }
        for var in ["APPDIR", "APPIMAGE", "ARGV0", "OWD"] {
            cmd.env_remove(var);
        }
    }
    cmd.spawn().map(drop).map_err(|e| {
        log::warn!("update restart: {e}");
        "Couldn't start the new Lyra. Open it again from your app menu.".to_string()
    })
}

fn without_dir(value: &std::ffi::OsStr, dir: &Path) -> OsString {
    let kept: Vec<PathBuf> = std::env::split_paths(value)
        .filter(|p| !p.starts_with(dir))
        .collect();
    std::env::join_paths(kept).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions() {
        assert!(newer("0.1.0", "0.2.0"));
        assert!(newer("0.1.9", "0.1.10"));
        assert!(newer("0.9.0", "1.0.0"));
        assert!(newer("0.2.0-rc.1", "0.2.0"));
        assert!(!newer("0.2.0", "0.2.0"));
        assert!(!newer("0.2.0", "0.1.5"));
        assert!(!newer("0.2.0", "0.2.0-rc.1"));
        assert!(!newer("0.2.0", "garbage"));
        assert!(!newer("0.2.0", "1.2"));
    }

    #[test]
    fn reads_a_github_release() {
        let body = r#"{
            "tag_name": "v0.2.0", "draft": false, "prerelease": false,
            "html_url": "https://github.com/vekhyat/lyra/releases/tag/v0.2.0",
            "assets": [
                {"name": "Lyra-0.2.0-x86_64.AppImage",
                 "browser_download_url": "https://github.com/vekhyat/lyra/releases/download/v0.2.0/Lyra-0.2.0-x86_64.AppImage"},
                {"name": "SHA256SUMS",
                 "browser_download_url": "https://github.com/vekhyat/lyra/releases/download/v0.2.0/SHA256SUMS"},
                {"name": "Lyra-0.2.0-x86_64.tar.gz",
                 "browser_download_url": "https://example.com/evil.tar.gz"}
            ]
        }"#;
        let r = parse_release(body).unwrap();
        assert_eq!(r.version, "0.2.0");
        assert_eq!(r.tag, "v0.2.0");
        assert!(r.asset_url("SHA256SUMS").is_some());
        assert!(r.asset_url("Lyra-0.2.0-x86_64.AppImage").is_some());
        // Only Lyra's own release downloads are used.
        assert!(r.asset_url("Lyra-0.2.0-x86_64.tar.gz").is_none());
        assert!(
            parse_release(&body.replace(r#""prerelease": false"#, r#""prerelease": true"#))
                .is_none()
        );
    }

    #[test]
    fn finds_a_checksum() {
        let a = "a".repeat(64);
        let b = "B".repeat(64);
        let sums = format!("{a}  Lyra-0.2.0-x86_64.AppImage\n{b} *Lyra-0.2.0-x86_64.tar.gz\n");
        assert_eq!(expected_hash(&sums, "Lyra-0.2.0-x86_64.AppImage"), Some(a));
        assert_eq!(
            expected_hash(&sums, "Lyra-0.2.0-x86_64.tar.gz"),
            Some(b.to_ascii_lowercase())
        );
        assert_eq!(expected_hash(&sums, "Lyra-0.2.0-x86_64"), None);
    }

    #[test]
    fn picks_architecture_specific_release_asset_name() {
        let arch = std::env::consts::ARCH;
        assert_eq!(
            Install::AppImage(PathBuf::from("/tmp/Lyra.AppImage")).asset("0.5.0"),
            Some(format!("Lyra-0.5.0-{arch}.AppImage"))
        );
        assert_eq!(
            Install::Prefix(PathBuf::from("/tmp/prefix")).asset("0.5.0"),
            Some(format!("Lyra-0.5.0-{arch}.tar.gz"))
        );
        assert_eq!(Install::Unmanaged.asset("0.5.0"), None);
    }

    #[test]
    fn finds_an_install_prefix() {
        let root = tempfile::tempdir().unwrap();
        let lib = root.path().join("lib/lyra");
        fs::create_dir_all(&lib).unwrap();
        fs::write(lib.join("lyra"), b"").unwrap();
        assert_eq!(prefix_of(&lib.join("lyra")), None);
        fs::write(lib.join("fetch-fairplay-libs.sh"), b"").unwrap();
        assert_eq!(
            prefix_of(&lib.join("lyra")),
            Some(root.path().to_path_buf())
        );
        assert_eq!(prefix_of(Path::new("/src/lyra/dist/lyra/lyra")), None);
    }

    fn live_v010() -> Release {
        let mut response = crate::setup::agent()
            .get(format!(
                "https://api.github.com/repos/{REPO}/releases/tags/v0.1.0"
            ))
            .header("User-Agent", "Lyra-test")
            .call()
            .unwrap();
        parse_release(&response.body_mut().read_to_string().unwrap()).unwrap()
    }

    /// Downloads the published v0.1.0 AppImage over a stand-in file, as an update would.
    #[cfg(unix)]
    #[test]
    #[ignore = "downloads ~30 MB from GitHub"]
    fn replaces_an_appimage_from_a_live_release() {
        let release = live_v010();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Lyra.AppImage");
        fs::write(&path, b"old").unwrap();
        let progress = Progress::default();
        apply(&release, &Install::AppImage(path.clone()), &progress).unwrap();
        let meta = fs::metadata(&path).unwrap();
        assert!(meta.len() > 1 << 20);
        assert_eq!(progress.fraction(), Some(1.0));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(meta.permissions().mode() & 0o777, 0o755);
        // Only the AppImage is left: the partial download was renamed into place.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// Reinstalls the published v0.1.0 tarball into a scratch prefix, as an update would.
    #[test]
    #[ignore = "downloads ~30 MB from GitHub"]
    fn reinstalls_a_prefix_from_a_live_release() {
        let release = live_v010();
        let prefix = tempfile::tempdir().unwrap();
        apply(
            &release,
            &Install::Prefix(prefix.path().into()),
            &Progress::default(),
        )
        .unwrap();
        let exe = prefix.path().join("lib/lyra/lyra");
        assert!(exe.is_file());
        assert_eq!(prefix_of(&exe), Some(prefix.path().to_path_buf()));
        assert!(prefix.path().join("bin/lyra").exists());
    }

    #[test]
    fn drops_the_old_mount_from_paths() {
        let joined = std::env::join_paths(["/tmp/.mount_x/usr/lib/lyra", "/usr/bin"]).unwrap();
        assert_eq!(
            without_dir(&joined, Path::new("/tmp/.mount_x")),
            OsString::from("/usr/bin")
        );
    }

    fn tar_entry(name: &[u8], typeflag: u8, mode: u32, payload: &[u8]) -> Vec<u8> {
        let mut hdr = [0u8; 512];
        let nlen = name.len().min(100);
        hdr[..nlen].copy_from_slice(&name[..nlen]);
        hdr[100..108].copy_from_slice(format!("{mode:07o}\0").as_bytes());
        hdr[108..116].copy_from_slice(b"0000000\0");
        hdr[116..124].copy_from_slice(b"0000000\0");
        hdr[124..136].copy_from_slice(format!("{:011o}\0", payload.len()).as_bytes());
        hdr[136..148].copy_from_slice(b"00000000000\0");
        hdr[148..156].fill(b' ');
        hdr[156] = typeflag;
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        let sum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
        hdr[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());

        let mut out = Vec::with_capacity(512 + payload.len() + 512);
        out.extend_from_slice(&hdr);
        out.extend_from_slice(payload);
        let pad = (512 - (payload.len() % 512)) % 512;
        out.resize(out.len() + pad, 0);
        out
    }

    fn gzip_tar(entries: &[Vec<u8>]) -> Vec<u8> {
        use flate2::{Compression, write::GzEncoder};
        let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
        for entry in entries {
            enc.write_all(entry).unwrap();
        }
        enc.write_all(&[0u8; 1024]).unwrap();
        enc.finish().unwrap()
    }

    fn pax_record(key: &str, value: &[u8]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(key.as_bytes());
        body.push(b'=');
        body.extend_from_slice(value);
        body.push(b'\n');
        let mut digits = 1usize;
        loop {
            let total = digits + 1 + body.len();
            let s = total.to_string();
            if s.len() == digits {
                let mut rec = Vec::with_capacity(total);
                rec.extend_from_slice(s.as_bytes());
                rec.push(b' ');
                rec.extend_from_slice(&body);
                return rec;
            }
            digits = s.len();
        }
    }

    #[test]
    fn extracts_safe_tar_gz_and_sanitizes_permissions() {
        let archive = gzip_tar(&[
            tar_entry(b"lyra/", b'5', 0o777, b""),
            tar_entry(b"lyra/install.sh", b'0', 0o4777, b"#!/bin/sh\necho ok\n"),
            tar_entry(b"lyra/NOTICE", b'0', 0o666, b"notice"),
        ]);
        let dest = tempfile::tempdir().unwrap();
        extract_tar_gz_reader(archive.as_slice(), dest.path(), DEFAULT_EXTRACT_LIMITS).unwrap();

        assert_eq!(
            fs::read_to_string(dest.path().join("lyra/install.sh")).unwrap(),
            "#!/bin/sh\necho ok\n"
        );
        assert_eq!(
            fs::read_to_string(dest.path().join("lyra/NOTICE")).unwrap(),
            "notice"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let sh_mode = fs::metadata(dest.path().join("lyra/install.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777;
            let notice_mode = fs::metadata(dest.path().join("lyra/NOTICE"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777;
            assert_eq!(sh_mode, 0o755, "setuid and group/other write stripped");
            assert_eq!(notice_mode, 0o644, "group/other write stripped");
        }
    }

    #[test]
    fn rejects_path_traversal_absolute_paths_and_nul_bytes() {
        for bad_path in [
            &b"../escape.txt"[..],
            b"lyra/../../etc/passwd",
            b"/etc/passwd",
            b"lyra\\evil",
        ] {
            let archive = gzip_tar(&[tar_entry(bad_path, b'0', 0o644, b"x")]);
            let dest = tempfile::tempdir().unwrap();
            assert!(
                extract_tar_gz_reader(archive.as_slice(), dest.path(), DEFAULT_EXTRACT_LIMITS)
                    .is_err(),
                "expected rejection for {:?}",
                String::from_utf8_lossy(bad_path)
            );
        }

        // NUL byte injected through a PAX extended path header.
        let pax = pax_record("path", b"lyra/ok\0evil");
        let archive = gzip_tar(&[
            tar_entry(b"PaxHeader", b'x', 0o644, &pax),
            tar_entry(b"lyra/placeholder", b'0', 0o644, b"x"),
        ]);
        let dest = tempfile::tempdir().unwrap();
        assert!(
            extract_tar_gz_reader(archive.as_slice(), dest.path(), DEFAULT_EXTRACT_LIMITS).is_err()
        );
    }

    #[test]
    fn rejects_symlinks_hardlinks_devices_and_fifos() {
        for kind in *b"12346K" {
            let archive = gzip_tar(&[tar_entry(b"lyra/special", kind, 0o644, b"")]);
            let dest = tempfile::tempdir().unwrap();
            assert!(
                extract_tar_gz_reader(archive.as_slice(), dest.path(), DEFAULT_EXTRACT_LIMITS)
                    .is_err(),
                "expected rejection for typeflag 0x{kind:02x}"
            );
        }
    }

    #[test]
    fn rejects_decompression_bombs_excessive_entries_and_duplicates() {
        let big = vec![0u8; 64 * 1024];
        let bomb = gzip_tar(&[tar_entry(b"lyra/big", b'0', 0o644, &big)]);
        let tight = ExtractLimits {
            max_total_bytes: 8 * 1024,
            max_entry_bytes: 8 * 1024,
            max_entries: 16,
        };
        let dest = tempfile::tempdir().unwrap();
        assert!(extract_tar_gz_reader(bomb.as_slice(), dest.path(), tight).is_err());

        // Trailing zero-block gzip bomb after a valid small entry is caught by BoundedReader.
        let mut padded_tar = tar_entry(b"lyra/ok", b'0', 0o644, b"ok");
        padded_tar.resize(padded_tar.len() + 32 * 1024, 0);
        let padded_gz = {
            use flate2::{Compression, write::GzEncoder};
            let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
            enc.write_all(&padded_tar).unwrap();
            enc.finish().unwrap()
        };
        let dest = tempfile::tempdir().unwrap();
        assert!(extract_tar_gz_reader(padded_gz.as_slice(), dest.path(), tight).is_err());

        let many: Vec<Vec<u8>> = (0..5)
            .map(|i| tar_entry(format!("lyra/f{i}").as_bytes(), b'0', 0o644, b"a"))
            .collect();
        let many_gz = gzip_tar(&many);
        let dest = tempfile::tempdir().unwrap();
        assert!(
            extract_tar_gz_reader(
                many_gz.as_slice(),
                dest.path(),
                ExtractLimits {
                    max_total_bytes: 1024 * 1024,
                    max_entry_bytes: 1024 * 1024,
                    max_entries: 3,
                }
            )
            .is_err()
        );

        let dup = gzip_tar(&[
            tar_entry(b"lyra/a", b'0', 0o644, b"first"),
            tar_entry(b"lyra/a", b'0', 0o644, b"second"),
        ]);
        let dest = tempfile::tempdir().unwrap();
        assert!(
            extract_tar_gz_reader(dup.as_slice(), dest.path(), DEFAULT_EXTRACT_LIMITS).is_err()
        );
    }

    #[test]
    fn validates_download_hosts_and_release_tags() {
        assert!(is_allowed_download_url(
            "https://github.com/vekhyat/lyra/releases/download/v0.5.0/SHA256SUMS",
            true
        ));
        assert!(is_allowed_download_url(
            "https://objects.githubusercontent.com/github-production-release-asset-2e65be/123",
            false
        ));
        assert!(is_allowed_download_url(
            "https://release-assets.githubusercontent.com/github-production-release-asset/123",
            false
        ));
        for bad in [
            "http://github.com/vekhyat/lyra/releases/download/v0.5.0/SHA256SUMS",
            "https://evil.example/vekhyat/lyra/releases/download/v0.5.0/SHA256SUMS",
            "https://github.com@evil.example/vekhyat/lyra/releases/download/v0.5.0/SHA256SUMS",
            "https://github.com/other/repo/releases/download/v0.5.0/SHA256SUMS",
            "https://github.com/vekhyat/lyra/releases/download/../../other",
            "https://objects.githubusercontent.com:8443/asset",
        ] {
            assert!(!is_allowed_download_url(bad, false), "{bad}");
            assert!(!is_allowed_download_url(bad, true), "{bad}");
        }
        assert!(is_valid_version_tag("v0.5.0"));
        assert!(is_valid_version_tag("0.5.0-rc.1"));
        assert!(!is_valid_version_tag("v0.5.0/../../evil"));
        assert!(!is_valid_version_tag("v0.5.0..1"));
        assert!(!is_valid_version_tag("v0.5.0;id"));
    }
}
