//! Developer JWT scraped from music.apple.com's web player bundle.
//!
//! The live bundle's token header is `{"typ":"JWT",…}` (`eyJ0…`), not `{"alg":…}` (`eyJh…`).
//! MusicKit's `developerToken` is the JWT whose payload `iss` is `AMPWebPlay`; other JWTs in
//! the same file are metrics/SDK tokens and are rejected by amp-api.

use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::{USER_AGENT, agent, text};

const BROWSE_URL: &str = "https://music.apple.com/us/browse";
const PAGE_LIMIT: u64 = 8 * 1024 * 1024;
const SCRIPT_LIMIT: u64 = 32 * 1024 * 1024;
const FRESH_SLACK_SECS: u64 = 60 * 60;
const WEB_PLAY_ISS: &str = "AMPWebPlay";

static MEMORY: Mutex<Option<CachedToken>> = Mutex::new(None);
/// Serializes disk cache load + web-bundle scraping so concurrent startup calls share one fetch.
static SCRAPE_LOCK: Mutex<()> = Mutex::new(());
/// Shared agent for static [`fetch_developer_token`] calls so HTML + JS reuse TLS.
static SHARED_AGENT: LazyLock<ureq::Agent> = LazyLock::new(agent);

struct CachedToken {
    token: String,
    exp: u64,
}

#[derive(Serialize, Deserialize)]
struct TokenFile {
    token: String,
    exp: u64,
}

#[derive(Deserialize)]
struct JwtClaims {
    #[serde(default)]
    exp: Option<u64>,
    #[serde(default)]
    iss: Option<String>,
}

pub(crate) fn fetch_developer_token() -> lyra_core::Result<String> {
    fetch_developer_token_with(&SHARED_AGENT)
}

pub(crate) fn fetch_developer_token_with(http: &ureq::Agent) -> lyra_core::Result<String> {
    if let Some(token) = memory_cached(unix_now()) {
        return Ok(token);
    }
    let _guard = crate::lock(&SCRAPE_LOCK);
    let now = unix_now();
    if let Some(token) = memory_cached(now) {
        return Ok(token);
    }
    if let Some(file) = read_cache()
        && token_fresh(file.exp, now)
        && contains_jwt(&file.token)
    {
        remember(&file.token, file.exp);
        return Ok(file.token);
    }
    let token = scrape(http)?;
    if let Some(exp) = jwt_exp(&token) {
        remember(&token, exp);
        if let Err(err) = write_cache(&token, exp) {
            log::warn!("developer token cache write failed: {err}");
        }
    }
    Ok(token)
}

/// True while `exp` is more than one hour after `now`.
pub(crate) fn token_fresh(exp: u64, now: u64) -> bool {
    exp > now.saturating_add(FRESH_SLACK_SECS)
}

#[cfg(test)]
pub(crate) fn reuse_stored_developer_token(token: &str, _media_user_token: &str, now: u64) -> bool {
    if token.is_empty() {
        return false;
    }
    jwt_exp(token).is_none_or(|exp| token_fresh(exp, now))
}

/// Payload `exp` (unix seconds). No signature check.
pub(crate) fn jwt_exp(token: &str) -> Option<u64> {
    jwt_claims(token)?.exp
}

fn memory_cached(now: u64) -> Option<String> {
    let guard = crate::lock(&MEMORY);
    guard
        .as_ref()
        .filter(|hit| token_fresh(hit.exp, now))
        .map(|hit| hit.token.clone())
}

fn remember(token: &str, exp: u64) {
    *crate::lock(&MEMORY) = Some(CachedToken {
        token: token.to_string(),
        exp,
    });
}

fn scrape(http: &ureq::Agent) -> lyra_core::Result<String> {
    let html = get_text(http, BROWSE_URL, PAGE_LIMIT)?;
    let path = bundle_path(&html)
        .ok_or_else(|| lyra_core::Error::Other("web player script not found".into()))?;
    let js = get_text(
        http,
        &format!("https://music.apple.com{path}"),
        SCRIPT_LIMIT,
    )?;
    select_developer_token(&js)
        .ok_or_else(|| lyra_core::Error::Other(format!("developer token not found in {path}")))
}

#[inline]
fn is_b64url(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// Length of a JWT matching `eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+`
/// starting at index 0 of `input`, or `0` if none matches.
pub(crate) fn jwt_span(input: &str) -> usize {
    let bytes = input.as_bytes();
    if !bytes.starts_with(b"eyJ") {
        return 0;
    }
    let mut i = 3;
    let mut seg_len = 0usize;
    let mut dots = 0u8;
    while i < bytes.len() {
        let b = bytes[i];
        if is_b64url(b) {
            seg_len += 1;
            i += 1;
        } else if b == b'.' && dots < 2 && seg_len > 0 {
            dots += 1;
            seg_len = 0;
            i += 1;
        } else {
            break;
        }
    }
    if dots == 2 && seg_len > 0 { i } else { 0 }
}

fn contains_jwt(s: &str) -> bool {
    let mut rest = s;
    while let Some(pos) = rest.find("eyJ") {
        let tail = &rest[pos..];
        if jwt_span(tail) > 0 {
            return true;
        }
        rest = &tail[3..];
    }
    false
}

pub(crate) fn select_developer_token(js: &str) -> Option<String> {
    let mut fallback = None;
    let mut rest = js;
    while let Some(pos) = rest.find("eyJ") {
        let tail = &rest[pos..];
        let len = jwt_span(tail);
        if len == 0 {
            rest = &tail[3..];
            continue;
        }
        let token = &tail[..len];
        rest = &tail[len..];
        let Some(claims) = jwt_claims(token) else {
            continue;
        };
        if claims.exp.is_none() {
            continue;
        }
        if fallback.is_none() {
            fallback = Some(token.to_string());
        }
        if claims.iss.as_deref() == Some(WEB_PLAY_ISS) {
            return Some(token.to_string());
        }
    }
    fallback
}

/// Scans HTML for `(?i)/assets/index[~-][A-Za-z0-9_-]+\.js`, preferring `index~`.
fn bundle_path(html: &str) -> Option<String> {
    const PREFIX: &str = "/assets/index";
    let mut fallback = None;
    let mut rest = html;
    while let Some(pos) = text::find_ignore_ascii_case(rest, PREFIX) {
        let tail = &rest[pos..];
        let bytes = tail.as_bytes();
        if bytes.len() > PREFIX.len() + 4 && matches!(bytes[PREFIX.len()], b'~' | b'-') {
            let mut end = PREFIX.len() + 1;
            while end < bytes.len() && is_b64url(bytes[end]) {
                end += 1;
            }
            if end > PREFIX.len() + 1
                && bytes
                    .get(end..end + 3)
                    .is_some_and(|s| s.eq_ignore_ascii_case(b".js"))
            {
                let path = &tail[..end + 3];
                if bytes[PREFIX.len()] == b'~' && &tail[7..13] == "/index" {
                    return Some(path.to_string());
                }
                if path.contains("index~") {
                    return Some(path.to_string());
                }
                if fallback.is_none() {
                    fallback = Some(path.to_string());
                }
                rest = &tail[end + 3..];
                continue;
            }
        }
        rest = &tail[PREFIX.len()..];
    }
    fallback
}

fn jwt_claims(token: &str) -> Option<JwtClaims> {
    let payload = token.split('.').nth(1)?;
    let bytes = base64url_decode(payload)?;
    serde_json::from_slice(&bytes).ok()
}

pub(crate) fn base64url_decode(input: &str) -> Option<Vec<u8>> {
    fn value(byte: u8) -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'+' | b'-' => Some(62),
            b'/' | b'_' => Some(63),
            _ => None,
        }
    }
    if input.is_empty() {
        return Some(Vec::new());
    }
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for byte in input.bytes() {
        if byte == b'=' {
            continue;
        }
        buf = (buf << 6) | u32::from(value(byte)?);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
            buf &= (1 << bits) - 1;
        }
    }
    Some(out)
}

fn get_text(http: &ureq::Agent, url: &str, limit: u64) -> lyra_core::Result<String> {
    let fetched = crate::get_limited(
        http,
        url,
        &[
            ("User-Agent", USER_AGENT),
            (
                "Accept",
                "text/html,application/xhtml+xml,application/javascript,*/*",
            ),
            ("Accept-Language", "en-US,en;q=0.9"),
        ],
        &[],
        limit,
        crate::browse_host_allowed,
    )?;
    if let Some(err) = crate::map_http_status(fetched.status, fetched.retry_after) {
        return Err(err);
    }
    String::from_utf8(fetched.body)
        .map_err(|_| lyra_core::Error::Other("response was not utf-8".into()))
}

fn cache_path() -> Option<PathBuf> {
    Some(dirs::cache_dir()?.join("lyra").join("devtoken.json"))
}

fn read_cache() -> Option<TokenFile> {
    let bytes = std::fs::read(cache_path()?).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_cache(token: &str, exp: u64) -> std::io::Result<()> {
    let Some(path) = cache_path() else {
        return Ok(());
    };
    write_cache_at(&path, token, exp)
}

fn write_cache_at(path: &Path, token: &str, exp: u64) -> std::io::Result<()> {
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
            let meta = std::fs::metadata(dir)?;
            if (meta.permissions().mode() & 0o777) != 0o700 {
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
            }
        }
        #[cfg(not(unix))]
        std::fs::create_dir_all(dir)?;
    }
    let body = serde_json::to_vec(&TokenFile {
        token: token.to_string(),
        exp,
    })
    .map_err(std::io::Error::other)?;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    use std::io::Write;
    tmp.write_all(&body)?;
    tmp.as_file().sync_all()?;
    // Not `persist`: on Windows that fails while anything has the old file open.
    std::fs::rename(tmp.into_temp_path(), path)?;
    Ok(())
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_jwt_exp() {
        let file: serde_json::Value = serde_json::from_str(&crate::fixture("jwt.json")).unwrap();
        let token = file["token"].as_str().expect("token");
        let exp = jwt_exp(token).expect("exp");
        assert_eq!(exp, file["exp"].as_u64().expect("fixture exp"));
        assert_eq!(exp, 1_893_456_000);
        assert_eq!(
            jwt_claims(token).unwrap().iss.as_deref(),
            Some("AMPWebPlay")
        );
    }

    #[test]
    fn alg_first_jwt_also_decodes() {
        let token = "eyJhbGciOiJFUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJBTVBXZWJQbGF5IiwiZXhwIjoxODkzNDU2MDAwfQ.bm90LWEtcmVhbC1zaWduYXR1cmU";
        assert!(token.starts_with("eyJh"));
        assert_eq!(jwt_exp(token), Some(1_893_456_000));
    }

    #[test]
    fn prefers_web_play_issuer() {
        let decoy = "eyJ0eXAiOiJKV1QiLCJhbGciOiJub25lIn0.eyJpc3MiOiJvdGhlciIsImV4cCI6MX0.e30";
        let file: serde_json::Value = serde_json::from_str(&crate::fixture("jwt.json")).unwrap();
        let web = file["token"].as_str().unwrap();
        let js = format!(r#"const other="{decoy}";const $a="{web}";"#);
        let picked = select_developer_token(&js).expect("token");
        assert_eq!(
            jwt_claims(&picked).unwrap().iss.as_deref(),
            Some("AMPWebPlay")
        );
        assert_ne!(picked, decoy);
    }

    #[test]
    fn signed_out_developer_token_is_not_reused_after_it_expires() {
        let token = "eyJhbGciOiJFUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJBTVBXZWJQbGF5IiwiZXhwIjoxODkzNDU2MDAwfQ.bm90LWEtcmVhbC1zaWduYXR1cmU";
        let exp = 1_893_456_000;
        assert!(reuse_stored_developer_token(token, "", exp - 3601));
        assert!(!reuse_stored_developer_token(token, "", exp - 3600));
        assert!(!reuse_stored_developer_token(token, "", exp + 10));
        assert!(!reuse_stored_developer_token(token, "mut", exp + 10));
        assert!(reuse_stored_developer_token(token, "mut", exp - 3601));
        assert!(!reuse_stored_developer_token("", "mut", exp));
        assert!(reuse_stored_developer_token("not-a-jwt", "", exp));
    }

    #[test]
    fn freshness_requires_more_than_one_hour() {
        let now = 1_000_000;
        assert!(!token_fresh(now + 3600, now));
        assert!(token_fresh(now + 3601, now));
        assert!(!token_fresh(now, now));
    }

    #[test]
    fn finds_index_tilde_bundle() {
        let html = r#"<script type="module" src="/assets/index~BNq2E3hH4J.js"></script>"#;
        assert_eq!(
            bundle_path(html).as_deref(),
            Some("/assets/index~BNq2E3hH4J.js")
        );
        let dashed = r#"<link href="/assets/index-abc123.js">"#;
        assert_eq!(
            bundle_path(dashed).as_deref(),
            Some("/assets/index-abc123.js")
        );
    }

    #[cfg(unix)]
    #[test]
    fn token_cache_uses_private_dir_and_file_modes() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("lyra-cache");
        let path = dir.join("devtoken.json");
        write_cache_at(&path, "eyJ.test.sig", 1_893_456_000).unwrap();
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
