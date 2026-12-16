//! In-app updates from Lyra's GitHub releases.
//!
//! Lyra asks GitHub for the latest release, and when it is newer than this build it can put
//! it in place itself: the AppImage is replaced beside the running one, and a tarball install
//! (`install.sh`, `<prefix>/lib/lyra/lyra`) is reinstalled into the same prefix by the
//! release's own `install.sh`. Every download is checked against the release's `SHA256SUMS`
//! before anything is replaced. Any other build (a source checkout, a distro package, a
//! folder Lyra cannot write to) is only told about the release and offered its page.
use sha2::{Digest, Sha256};
use std::{
    ffi::OsString,
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::Ordering,
};

use crate::setup::{Progress, agent, hex};

pub const REPO: &str = "vekhyat/lyra";
pub const CURRENT: &str = env!("CARGO_PKG_VERSION");
const LATEST_URL: &str = "https://api.github.com/repos/vekhyat/lyra/releases/latest";
const DOWNLOAD_PREFIX: &str = "https://github.com/vekhyat/lyra/releases/download/";
/// The 0.1.0 AppImage and tarball are ~31 MiB each.
const MAX_PACKAGE: u64 = 512 << 20;
const MAX_SMALL: u64 = 1 << 20;

/// How this copy of Lyra was installed, which decides how it updates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Install {
    /// Running from this AppImage file, in a folder Lyra can write to.
    AppImage(PathBuf),
    /// `install.sh` put Lyra in `<prefix>/lib/lyra`, and Lyra can write there.
    Prefix(PathBuf),
    /// Built from source, packaged by someone else, or in a read-only folder.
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
        match self {
            Install::AppImage(_) => Some(format!("Lyra-{version}-x86_64.AppImage")),
            Install::Prefix(_) => Some(format!("Lyra-{version}-x86_64.tar.gz")),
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
    let mut response = agent()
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

fn parse_release(body: &str) -> Option<Release> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    if v["draft"].as_bool() == Some(true) || v["prerelease"].as_bool() == Some(true) {
        return None;
    }
    let tag = v["tag_name"].as_str()?.to_string();
    let version = tag.strip_prefix('v').unwrap_or(&tag).to_string();
    version_triple(&version)?;
    let page = v["html_url"]
        .as_str()
        .filter(|u| u.starts_with("https://github.com/"))
        .map_or_else(
            || format!("https://github.com/{REPO}/releases/tag/{tag}"),
            str::to_string,
        );
    let assets = v["assets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| {
            let name = a["name"].as_str()?;
            let url = a["browser_download_url"].as_str()?;
            url.starts_with(DOWNLOAD_PREFIX)
                .then(|| (name.to_string(), url.to_string()))
        })
        .collect();
    Some(Release {
        tag,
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
    let name = install
        .asset(&release.version)
        .ok_or("This copy of Lyra can't update itself.")?;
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
            run(
                Command::new("tar")
                    .arg("-xzf")
                    .arg(&tarball)
                    .arg("-C")
                    .arg(work.path()),
                "Couldn't unpack the update.",
            )?;
            let script = work.path().join("lyra/install.sh");
            if !script.is_file() {
                return Err("The update package is missing its installer.".into());
            }
            run(
                Command::new("bash").arg(script).arg("--prefix").arg(prefix),
                "Installing the update failed.",
            )
        }
        Install::Unmanaged => Err("This copy of Lyra can't update itself.".into()),
    }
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
    let mut response = agent()
        .get(url)
        .call()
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
    let mut response = agent().get(url).call().map_err(|_| failed())?;
    if response.status() != 200 {
        return Err(failed());
    }
    if let Some(len) = response.body().content_length() {
        progress.total.store(len, Ordering::Release);
    }
    let mut body = response.body_mut().as_reader();
    let mut hasher = Sha256::new();
    let mut buf = vec![0; 1 << 16];
    let mut kept = 0u64;
    loop {
        if progress.cancelled.load(Ordering::Acquire) {
            return Err("The update was cancelled.".into());
        }
        let n = match body.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => return Err(failed()),
        };
        kept += n as u64;
        if kept > MAX_PACKAGE {
            return Err(failed());
        }
        out.write_all(&buf[..n])
            .map_err(|_| "Couldn't save the download. Is the disk full?".to_string())?;
        hasher.update(&buf[..n]);
        progress.done.store(kept, Ordering::Release);
    }
    out.sync_all()
        .map_err(|_| "Couldn't save the download.".to_string())?;
    if hex(&hasher.finalize()) == expected {
        Ok(())
    } else {
        Err("The download didn't match its checksum, so it wasn't installed.".into())
    }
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

    /// Downloads the published v0.1.0 AppImage over a stand-in file, as an update would.
    #[test]
    #[ignore = "downloads ~30 MB from GitHub"]
    fn replaces_an_appimage_from_a_live_release() {
        let mut response = agent()
            .get(format!(
                "https://api.github.com/repos/{REPO}/releases/tags/v0.1.0"
            ))
            .header("User-Agent", "Lyra-test")
            .call()
            .unwrap();
        let body = response.body_mut().read_to_string().unwrap();
        let release = parse_release(&body).unwrap();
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
        let mut response = agent()
            .get(format!(
                "https://api.github.com/repos/{REPO}/releases/tags/v0.1.0"
            ))
            .header("User-Agent", "Lyra-test")
            .call()
            .unwrap();
        let body = response.body_mut().read_to_string().unwrap();
        let release = parse_release(&body).unwrap();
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
}
