//! Native Apple Music lossless streaming.
//!
//! ```text
//! catalog (enhancedHls URL) → master playlist (ALAC variant) → media playlist
//!   (one byte-ranged fMP4 + skd:// key per segment) → HTTP download
//!   → fMP4 fragments → CBCS sample decryption (FairPlay) → ALAC packets
//! ```
//!
//! A song without a playlist is one `.m4p` file: its own index stands in for both playlists.
//!
//! Decryption is behind [`SampleDecryptor`], so this crate stays safe Rust and
//! tests can use a software AES-CBC key. `lyra-fairplay` provides the real one.
#![forbid(unsafe_code)]

pub mod cache;
pub mod catalog;
pub mod cbcs;
pub mod downloads;
pub mod fmp4;
mod folder;
pub mod hls;
pub mod library;
mod media;
pub mod meter;
pub mod stream;

pub use cbcs::SampleDecryptor;
/// The HTTP agent type [`agent`] returns, so callers need no direct ureq dependency.
pub use ureq::Agent;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("network: {0}")]
    Http(String),
    #[error("HTTP {0}")]
    Status(u16),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("playlist: {0}")]
    Playlist(String),
    #[error("mp4: {0}")]
    Mp4(String),
    #[error("decrypt: {0}")]
    Decrypt(String),
    /// The FairPlay key context was freed by a lease refresh; reopen the key and retry.
    #[error("FairPlay key context is stale")]
    StaleKey,
    #[error("{}", lyra_core::downloads::KEY_MESSAGE)]
    DownloadKey,
    #[error("catalog: {0}")]
    Catalog(String),
    /// No playable catalog song in this storefront, regardless of audio format.
    #[error("song unavailable: {0}")]
    SongUnavailable(String),
    #[error("not available: {0}")]
    Unavailable(String),
}

impl From<ureq::Error> for Error {
    fn from(e: ureq::Error) -> Self {
        match e {
            ureq::Error::StatusCode(status) => Error::Status(status),
            ureq::Error::InvalidProxyUrl => {
                Error::Unavailable("invalid proxy URL configured in environment".into())
            }
            _ => Error::Http("request could not be completed".into()),
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    /// The CDN rejected a signed URL. The download worker reports its status
    /// through the MP4 reader's io::Read boundary, while seeks fetch init directly.
    pub fn is_url_rejected(&self) -> bool {
        let error = match self {
            Self::Io(e) => e.get_ref().and_then(|e| e.downcast_ref::<Self>()),
            e => Some(e),
        };
        matches!(error, Some(Self::Status(401 | 403 | 410)))
    }

    /// A dropped or stalled connection, or a server hiccup: worth asking again.
    fn is_transient(&self) -> bool {
        matches!(self, Error::Http(_) | Error::Io(_))
            || matches!(self, Error::Status(s) if *s == 429 || *s >= 500)
    }
}

/// How long a connection is kept open for the next request. A new one costs well under a tenth of
/// a second; a kept one that died costs [`lyra_core::net::FIRST_ANSWER`].
pub(crate) const MAX_IDLE: std::time::Duration = std::time::Duration::from_secs(10);
/// The same for a song's own file, which someone is waiting to hear: long enough to go from its
/// header to its first sound.
pub(crate) const MAX_MEDIA_IDLE: std::time::Duration = std::time::Duration::from_secs(1);

/// Pauses before the second and third try of a small GET.
const RETRY_DELAYS: [std::time::Duration; 2] = [
    std::time::Duration::from_millis(300),
    std::time::Duration::from_millis(1200),
];

/// Runs a small idempotent request (catalog, playlist, init section) up to three
/// times when the connection drops. Media bodies resume on their own in [`stream`].
pub(crate) fn retry<T>(what: &str, mut f: impl FnMut() -> Result<T>) -> Result<T> {
    let mut delays = RETRY_DELAYS.iter();
    loop {
        match f() {
            Err(e) if e.is_transient() => match delays.next() {
                Some(delay) => {
                    log::warn!("{what} failed ({e}), retrying");
                    if !matches!(e, Error::Status(_)) {
                        lyra_core::net::found_dead();
                    }
                    std::thread::sleep(*delay);
                }
                None => return Err(e),
            },
            other => return other,
        }
    }
}

fn parse_ureq_proxy(url: &str, no_proxy: &[String]) -> Option<ureq::Proxy> {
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

fn reject_invalid_proxy(
    _req: ureq::http::Request<ureq::SendBody>,
    _next: ureq::middleware::MiddlewareNext,
) -> std::result::Result<ureq::http::Response<ureq::Body>, ureq::Error> {
    Err(ureq::Error::InvalidProxyUrl)
}

fn agent_with_proxy(outcome: lyra_core::proxy::EnvProxyOutcome<ureq::Proxy>) -> ureq::Agent {
    use std::time::Duration;
    let (proxy, fail_closed) = match outcome {
        lyra_core::proxy::EnvProxyOutcome::Proxy(resolved) => (Some(resolved.proxy), false),
        lyra_core::proxy::EnvProxyOutcome::Invalid { source_var } => {
            log::error!(
                "invalid proxy URL in {source_var}; failing closed instead of falling back to a direct connection"
            );
            (None, true)
        }
        lyra_core::proxy::EnvProxyOutcome::None => (None, false),
    };
    let ip_family = if proxy.as_ref().is_some_and(|p| p.host().starts_with('[')) {
        ureq::config::IpFamily::Any
    } else {
        ureq::config::IpFamily::Ipv4Only
    };
    let mut builder = ureq::Agent::config_builder()
        .proxy(proxy)
        .ip_family(ip_family)
        .timeout_resolve(Some(Duration::from_secs(10)))
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_recv_response(Some(Duration::from_secs(15)))
        .timeout_per_read(Some(Duration::from_secs(12)))
        .max_idle_connections_per_host(6)
        .max_idle_age(MAX_IDLE)
        .https_only(true)
        .http_status_as_error(false);
    if fail_closed {
        builder = builder.middleware(reject_invalid_proxy);
    }
    ureq::Agent::with_parts(
        builder.build(),
        lyra_core::net::connector(),
        ureq::unversioned::resolver::DefaultResolver::default(),
    )
}

/// Blocking HTTPS agent shared by catalog, playlist and media downloads.
/// No global timeout: media bodies stream for minutes. Each socket read has
/// its own deadline so a stalled body can be retried from the last byte read.
pub fn agent() -> ureq::Agent {
    agent_with_proxy(lyra_core::proxy::resolve_env_with(parse_ureq_proxy))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_explicit_proxy_fails_closed_without_direct_connection() {
        use std::net::TcpListener;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let saw_direct = Arc::new(AtomicBool::new(false));
        let flag = saw_direct.clone();

        let outcome = lyra_core::proxy::resolve_with(
            |key| (key == "HTTPS_PROXY").then(|| "ftp://invalid-proxy:8080".to_owned()),
            parse_ureq_proxy,
        );
        assert!(matches!(
            outcome,
            lyra_core::proxy::EnvProxyOutcome::Invalid {
                source_var: "HTTPS_PROXY"
            }
        ));

        let agent = agent_with_proxy(outcome);
        let err = agent
            .get(&format!("https://{addr}/should-not-connect"))
            .call()
            .unwrap_err();
        assert!(
            matches!(err, ureq::Error::InvalidProxyUrl),
            "expected InvalidProxyUrl, got {err:?}"
        );
        if listener.accept().is_ok() {
            flag.store(true, Ordering::SeqCst);
        }
        assert!(
            !saw_direct.load(Ordering::SeqCst),
            "invalid explicit proxy must fail closed and never open a direct connection"
        );
        // Verify Error conversion marks InvalidProxyUrl as non-transient Unavailable.
        let stream_err: Error = err.into();
        assert!(matches!(stream_err, Error::Unavailable(_)));
        assert!(!stream_err.is_transient());
    }
}
