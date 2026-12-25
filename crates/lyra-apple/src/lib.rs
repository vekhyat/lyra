//! Apple Music catalog client over blocking [`ureq`].
//!
//! Talks to `amp-api.music.apple.com` with the web player's developer JWT. A media-user-token
//! is sent only when the caller has one. Tokens are never written to logs.

#![forbid(unsafe_code)]

pub mod activity;
mod album_views;
mod artist_views;
mod browse;
mod favorites;
mod library_artists;
mod library_write;
mod locale;
mod lyrics;
mod map;
mod playlists;
mod radio;
mod text;
mod token;
mod wire;

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use lyra_core::net;
use lyra_core::{
    Album, Artist, BrowseHome, Catalog, Credentials, Genre, GenreDetail, Item, Lyrics, Playlist,
    SearchResults, SearchSuggestions, Shelf, StationGenre, Track,
};
use serde::de::DeserializeOwned;

use wire::{
    ApiPage, RawChartsEnvelope, RawLyricsItem, RawResource, RawSearchEnvelope, RawStorefront,
};

pub(crate) const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const API_BASE: &str = "https://amp-api.music.apple.com";
const RECENTLY_ADDED_PATH: &str = "/v1/me/library/recently-added";
const RECENTLY_PLAYED_PATH: &str = "/v1/me/recent/played";
const RECENTLY_PLAYED_TYPES: &str =
    "albums,library-albums,playlists,library-playlists,stations,artists";
const MAX_HOME_REC_PAGES: usize = 4;
const HOME_REC_QUERY: &[(&str, &str)] = &[
    ("name", "listen-now"),
    ("platform", "web"),
    ("format[resources]", "map"),
    ("timezone", "+00:00"),
    (
        "displayFilter[kind]",
        "MusicCircleCoverShelf,MusicCoverGrid,MusicCoverShelf,MusicNotesHeroShelf",
    ),
    (
        "types",
        "albums,artists,library-albums,library-playlists,music-videos,playlists,songs,stations",
    ),
    ("with", "library"),
    ("include[albums]", "artists"),
    ("include[library-playlists]", "catalog"),
    ("include[personal-recommendation]", "primary-content"),
    ("omit[resource]", "autos"),
];
const MAX_REC_CONTENTS_PAGES: usize = 2;
const MAX_REC_EXPAND_REQUESTS: usize = 12;
const MAX_RECENTLY_PLAYED_PAGES: usize = 2;
const JSON_BODY_LIMIT: u64 = 16 * 1024 * 1024;
const ALBUM_INCLUDE: &str = "tracks,artists,library";
const ALBUM_SONG_INCLUDE: &str = "artists,composers,library";
const PLAYLIST_INCLUDE: &str = "tracks,library";
const PLAYLIST_SONG_INCLUDE: &str = "albums,artists,library";
/// Enough for 100,000 songs, the most Apple keeps in one library.
const MAX_PAGES: usize = 1000;
const MAX_ATTEMPTS: u32 = 3;
const RETRY_CAP: Duration = Duration::from_secs(30);
/// How long a connection is kept open for the next request.
const MAX_IDLE: Duration = Duration::from_secs(15);
const MAX_REC_EXPAND_WORKERS: usize = 4;

const GENRES_TTL: Duration = Duration::from_secs(30 * 60);
const STATION_GENRES_TTL: Duration = Duration::from_secs(15 * 60);
const RECOMMENDATIONS_TTL: Duration = Duration::from_secs(2 * 60);
const ARTIST_ALBUMS_TTL: Duration = Duration::from_secs(10 * 60);
const ARTIST_ALBUMS_CAP: usize = 64;
const ARTIST_TOP_SONGS_TTL: Duration = Duration::from_secs(10 * 60);
const ARTIST_TOP_SONGS_CAP: usize = 64;
const ARTIST_TOP_SONGS_TRACK_LIMIT: usize = 50;
const ARTIST_TOP_SONGS_MAX_PAGES: usize = 3;
const LYRICS_TTL: Duration = Duration::from_secs(30 * 60);
const LYRICS_CAP: usize = 64;

thread_local! {
    static RETRIES_BLOCKED: Cell<bool> = const { Cell::new(false) };
}

/// Catalog retries sleep. The UI thread must not. Workers leave this unset.
pub fn forbid_retries_on_this_thread() {
    RETRIES_BLOCKED.set(true);
}

fn retries_blocked() -> bool {
    RETRIES_BLOCKED.with(Cell::get)
}

/// Spawns a scoped worker thread that inherits the caller's retry-blocking policy.
pub(crate) fn spawn_inheriting<'scope, 'env, F, T>(
    scope: &'scope std::thread::Scope<'scope, 'env>,
    f: F,
) -> std::thread::ScopedJoinHandle<'scope, T>
where
    F: FnOnce() -> T + Send + 'scope,
    T: Send + 'scope,
{
    let blocked = retries_blocked();
    scope.spawn(move || {
        if blocked {
            forbid_retries_on_this_thread();
        }
        f()
    })
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct CredsState {
    creds: Credentials,
    /// Parsed `exp` claim of `creds.developer_token`.
    developer_token_exp: Option<u64>,
    /// Pre-formatted `"Bearer <jwt>"`, validated once on set to avoid per-request allocs/scans.
    authorization: Arc<str>,
    /// Pre-validated `Media-User-Token` header value (`None` when signed out).
    media_user_token: Option<Arc<str>>,
    dev_header_safe: bool,
    mut_header_safe: bool,
}

struct AuthHeaders {
    authorization: Arc<str>,
    media_user_token: Option<Arc<str>>,
}

impl CredsState {
    fn new(creds: Credentials) -> Self {
        let developer_token_exp = token::jwt_exp(&creds.developer_token);
        let dev_header_safe = header_safe(&creds.developer_token);
        let mut_header_safe =
            creds.media_user_token.is_empty() || header_safe(&creds.media_user_token);
        let authorization = if creds.developer_token.is_empty() {
            Arc::from("")
        } else {
            Arc::from(format!("Bearer {}", creds.developer_token))
        };
        let media_user_token = (!creds.media_user_token.is_empty())
            .then(|| Arc::from(creds.media_user_token.as_str()));
        Self {
            creds,
            developer_token_exp,
            authorization,
            media_user_token,
            dev_header_safe,
            mut_header_safe,
        }
    }

    fn set_developer_token(&mut self, jwt: String) {
        self.developer_token_exp = token::jwt_exp(&jwt);
        self.dev_header_safe = header_safe(&jwt);
        self.authorization = Arc::from(format!("Bearer {jwt}"));
        self.creds.developer_token = jwt;
    }

    fn clear_session(&mut self) {
        self.creds.developer_token.clear();
        self.creds.media_user_token.clear();
        self.developer_token_exp = None;
        self.authorization = Arc::from("");
        self.media_user_token = None;
        self.dev_header_safe = false;
        self.mut_header_safe = true;
    }

    fn auth_headers(&self, require_user: bool) -> lyra_core::Result<AuthHeaders> {
        if !self.dev_header_safe {
            return Err(lyra_core::Error::Other("invalid developer token".into()));
        }
        if !self.mut_header_safe || (require_user && self.media_user_token.is_none()) {
            return Err(lyra_core::Error::Unauthorized);
        }
        Ok(AuthHeaders {
            authorization: Arc::clone(&self.authorization),
            media_user_token: self.media_user_token.clone(),
        })
    }
}

struct Timed<K, V> {
    key: K,
    value: V,
    at: Instant,
}

#[derive(Clone, Default)]
struct MappedRecommendations {
    shelves: Arc<[Shelf]>,
    top_picks_id: Option<Arc<str>>,
    made_for_you: Arc<[Playlist]>,
}

type PairKey = (String, String);
type CachedRecommendations = Timed<PairKey, MappedRecommendations>;
type CachedGenres = Timed<PairKey, Arc<[Genre]>>;
type CachedArtistContext = Timed<PairKey, Arc<ArtistContext>>;
type CachedArtistTopSongs = Timed<PairKey, Arc<[Track]>>;
type CachedLyrics = Timed<PairKey, Option<Arc<Lyrics>>>;

#[derive(Default)]
struct ArtistContext {
    albums: Arc<[Album]>,
    top_songs: Arc<[Track]>,
}

#[derive(Default)]
struct CatalogCache {
    genres: Option<CachedGenres>,
    station_genres: Option<Timed<String, Arc<[StationGenre]>>>,
    recommendations_epoch: u64,
    recommendations: Option<CachedRecommendations>,
    artist_context: Vec<CachedArtistContext>,
    artist_top_songs: Vec<CachedArtistTopSongs>,
    lyrics: Vec<CachedLyrics>,
}

impl CatalogCache {
    fn invalidate_recommendations(&mut self) {
        self.recommendations_epoch = self.recommendations_epoch.wrapping_add(1);
        self.recommendations = None;
    }

    fn clear(&mut self) {
        self.genres = None;
        self.station_genres = None;
        self.invalidate_recommendations();
        self.artist_context.clear();
        self.artist_top_songs.clear();
        self.lyrics.clear();
    }
}

fn lru_get<V: Clone>(
    entries: &mut Vec<Timed<(String, String), V>>,
    k0: &str,
    k1: &str,
    ttl: Duration,
) -> Option<V> {
    let pos = entries
        .iter()
        .position(|e| e.key.0 == k0 && e.key.1 == k1)?;
    if entries[pos].at.elapsed() >= ttl {
        entries.remove(pos);
        return None;
    }
    let val = entries[pos].value.clone();
    if pos + 1 < entries.len() {
        let entry = entries.remove(pos);
        entries.push(entry);
    }
    Some(val)
}

fn lru_put<V>(
    entries: &mut Vec<Timed<(String, String), V>>,
    k0: &str,
    k1: &str,
    value: V,
    cap: usize,
) {
    if let Some(pos) = entries.iter().position(|e| e.key.0 == k0 && e.key.1 == k1) {
        entries.remove(pos);
    } else if entries.len() >= cap {
        entries.remove(0);
    }
    entries.push(Timed {
        key: (k0.to_string(), k1.to_string()),
        value,
        at: Instant::now(),
    });
}

struct Inner {
    agent: ureq::Agent,
    creds: Mutex<CredsState>,
    storefront_lock: Mutex<()>,
    locale: Mutex<Option<locale::Cache>>,
    cache: Mutex<CatalogCache>,
    #[cfg(test)]
    api_base: String,
}

/// Blocking Apple Music catalog. Clone is cheap (`Arc` inside).
#[derive(Clone)]
pub struct AppleMusic {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for AppleMusic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppleMusic")
            .field("credentials", &self.credentials())
            .finish()
    }
}

impl AppleMusic {
    pub fn new(creds: Credentials) -> Self {
        Self {
            inner: Arc::new(Inner {
                agent: agent(),
                creds: Mutex::new(CredsState::new(creds)),
                storefront_lock: Mutex::new(()),
                locale: Mutex::new(None),
                cache: Mutex::new(CatalogCache::default()),
                #[cfg(test)]
                api_base: API_BASE.to_string(),
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_base(creds: Credentials, api_base: String, agent: ureq::Agent) -> Self {
        Self {
            inner: Arc::new(Inner {
                agent,
                creds: Mutex::new(CredsState::new(creds)),
                storefront_lock: Mutex::new(()),
                locale: Mutex::new(None),
                cache: Mutex::new(CatalogCache::default()),
                api_base,
            }),
        }
    }

    fn api_base(&self) -> &str {
        #[cfg(test)]
        {
            &self.inner.api_base
        }
        #[cfg(not(test))]
        {
            API_BASE
        }
    }

    fn is_custom_test_base(&self) -> bool {
        #[cfg(test)]
        {
            self.inner.api_base != API_BASE
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    fn absolute_url(&self, url_or_path: &str) -> String {
        let base = self.api_base();
        let trimmed = url_or_path.trim();
        if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
            #[cfg(test)]
            if base != API_BASE
                && let Some(rest) = trimmed.strip_prefix(API_BASE)
            {
                return format!("{base}{rest}");
            }
            trimmed.to_string()
        } else if trimmed.starts_with('/') {
            format!("{base}{trimmed}")
        } else {
            format!("{base}/{trimmed}")
        }
    }

    fn url_allowed(&self, url: &str) -> bool {
        #[cfg(test)]
        if self.inner.api_base != API_BASE {
            return url.starts_with(&self.inner.api_base)
                && url
                    .as_bytes()
                    .get(self.inner.api_base.len())
                    .is_none_or(|&b| matches!(b, b'/' | b'?' | b'#'));
        }
        api_host_allowed(url)
    }

    /// Scrapes music.apple.com for the web developer JWT and caches it in
    /// `~/.cache/lyra/devtoken.json` until an hour before `exp`. Works signed out.
    pub fn fetch_developer_token() -> lyra_core::Result<String> {
        token::fetch_developer_token()
    }

    pub fn set_credentials(&self, creds: Credentials) {
        *lock(&self.inner.creds) = CredsState::new(creds);
        *lock(&self.inner.locale) = None;
        lock(&self.inner.cache).clear();
    }

    pub fn credentials(&self) -> Credentials {
        lock(&self.inner.creds).creds.clone()
    }

    pub(crate) fn is_signed_in(&self) -> bool {
        lock(&self.inner.creds).media_user_token.is_some()
    }

    /// `GET /v1/me/storefront` → `"us"`. Also caches the storefront's language tag so the
    /// first catalog call does not need a second round-trip to `GET /v1/storefronts/{id}`.
    pub fn account_storefront(&self) -> lyra_core::Result<String> {
        self.require_user()?;
        let page: ApiPage<RawStorefront> = self.get_api_typed("/v1/me/storefront")?;
        let sf = page.data.first().ok_or(lyra_core::Error::NotFound)?;
        let code = sf.id.clone().ok_or(lyra_core::Error::NotFound)?;
        let encoded = encode_segment(&code);
        let fallback = locale::fallback_language(&encoded);
        let tag =
            locale::language_from_storefront(locale::system_language_tag(), fallback, Some(sf));
        if !tag.is_empty() {
            if !self.is_custom_test_base() {
                locale::remember_storefront_language(&encoded, &tag);
            }
            *lock(&self.inner.locale) = Some(locale::Cache {
                storefront: encoded,
                tag,
            });
        }
        Ok(code)
    }

    fn require_user(&self) -> lyra_core::Result<()> {
        if self.is_signed_in() {
            Ok(())
        } else {
            Err(lyra_core::Error::Unauthorized)
        }
    }

    pub(crate) fn storefront(&self) -> lyra_core::Result<String> {
        let check = || {
            let state = lock(&self.inner.creds);
            let signed_in = state.media_user_token.is_some();
            if !state.creds.storefront.trim().is_empty() || !signed_in {
                Some(locale::resolve_storefront(
                    &state.creds.storefront,
                    signed_in,
                    None,
                ))
            } else {
                None
            }
        };
        if let Some(res) = check() {
            return res;
        }
        let _guard = lock(&self.inner.storefront_lock);
        if let Some(res) = check() {
            return res;
        }
        let code = self.account_storefront()?;
        {
            let mut state = lock(&self.inner.creds);
            if state.creds.storefront.trim().is_empty() {
                state.creds.storefront = code.clone();
            }
        }
        locale::resolve_storefront(&code, true, Some(&code))
    }

    pub(crate) fn locale_tag(&self) -> lyra_core::Result<String> {
        let storefront = self.storefront()?;
        let check = || {
            lock(&self.inner.locale)
                .as_ref()
                .filter(|c| c.storefront == storefront)
                .map(|c| c.tag.clone())
        };
        if let Some(tag) = check() {
            return Ok(tag);
        }
        let _guard = lock(&self.inner.storefront_lock);
        if let Some(tag) = check() {
            return Ok(tag);
        }
        if !self.is_custom_test_base()
            && let Some(tag) = locale::cached_storefront_language(&storefront)
        {
            *lock(&self.inner.locale) = Some(locale::Cache {
                storefront,
                tag: tag.clone(),
            });
            return Ok(tag);
        }
        let tag = self.lookup_language(&storefront);
        if !self.is_custom_test_base() {
            locale::remember_storefront_language(&storefront, &tag);
        }
        *lock(&self.inner.locale) = Some(locale::Cache {
            storefront,
            tag: tag.clone(),
        });
        Ok(tag)
    }

    fn lookup_language(&self, storefront: &str) -> String {
        let system = locale::system_language_tag();
        let fallback = locale::fallback_language(storefront);
        match self.get_query_typed::<ApiPage<RawStorefront>>(
            &format!("/v1/storefronts/{storefront}"),
            &[],
        ) {
            Ok(page) => locale::language_from_storefront(system, fallback, page.data.first()),
            Err(err) => {
                log::warn!("storefront language unavailable: {err}");
                locale::pick_language(system, fallback, &[])
            }
        }
    }

    fn auth_headers(&self, require_user: bool) -> lyra_core::Result<AuthHeaders> {
        let now = token::unix_now();
        {
            let mut state = lock(&self.inner.creds);
            if signed_in_exp_expired(&state, now) {
                state.clear_session();
                drop(state);
                lock(&self.inner.cache).clear();
                return Err(lyra_core::Error::SessionExpired);
            }
            if stored_token_reusable(&state, now) {
                return state.auth_headers(require_user);
            }
            if require_user && state.media_user_token.is_none() {
                return Err(lyra_core::Error::Unauthorized);
            }
        }
        let jwt = token::fetch_developer_token_with(&self.inner.agent)?;
        let mut state = lock(&self.inner.creds);
        let now = token::unix_now();
        if signed_in_exp_expired(&state, now) {
            state.clear_session();
            drop(state);
            lock(&self.inner.cache).clear();
            return Err(lyra_core::Error::SessionExpired);
        }
        if !stored_token_reusable(&state, now) {
            state.set_developer_token(jwt);
        }
        state.auth_headers(require_user)
    }

    #[cfg(test)]
    fn developer_token(&self) -> lyra_core::Result<String> {
        let headers = self.auth_headers(false)?;
        Ok(headers
            .authorization
            .strip_prefix("Bearer ")
            .unwrap_or(&headers.authorization)
            .to_string())
    }

    /// Ends the session Apple refused. False when another one has replaced it since the
    /// request was sent with `used`.
    fn drop_user_session(&self, used: &AuthHeaders) -> bool {
        let mut state = lock(&self.inner.creds);
        if state.creds.developer_token.is_empty() && state.creds.media_user_token.is_empty() {
            return true;
        }
        if state.authorization != used.authorization
            || state.media_user_token != used.media_user_token
        {
            return false;
        }
        state.clear_session();
        drop(state);
        lock(&self.inner.cache).clear();
        true
    }

    // ── Cache accessors ──────────────────────────────────────────────────────

    pub(crate) fn cached_genres(&self, sf: &str, tag: &str) -> Option<Vec<Genre>> {
        let shared = {
            let cache = lock(&self.inner.cache);
            let e = cache.genres.as_ref()?;
            (e.key.0 == sf && e.key.1 == tag && e.at.elapsed() < GENRES_TTL)
                .then(|| Arc::clone(&e.value))?
        };
        Some(shared.to_vec())
    }

    pub(crate) fn cached_genre(&self, sf: &str, tag: &str, id: &str) -> Option<Genre> {
        let shared = {
            let cache = lock(&self.inner.cache);
            let e = cache.genres.as_ref()?;
            (e.key.0 == sf && e.key.1 == tag && e.at.elapsed() < GENRES_TTL)
                .then(|| Arc::clone(&e.value))?
        };
        shared.iter().find(|g| g.id == id).cloned()
    }

    pub(crate) fn cache_genres(&self, sf: &str, tag: &str, genres: &[Genre]) {
        let shared: Arc<[Genre]> = genres.to_vec().into();
        lock(&self.inner.cache).genres = Some(Timed {
            key: (sf.to_string(), tag.to_string()),
            value: shared,
            at: Instant::now(),
        });
    }

    pub(crate) fn cached_station_genres(&self, sf: &str) -> Option<Vec<StationGenre>> {
        let shared = {
            let cache = lock(&self.inner.cache);
            let e = cache.station_genres.as_ref()?;
            (e.key == sf && e.at.elapsed() < STATION_GENRES_TTL).then(|| Arc::clone(&e.value))?
        };
        Some(shared.to_vec())
    }

    pub(crate) fn cache_station_genres(&self, sf: &str, genres: &[StationGenre]) {
        let shared: Arc<[StationGenre]> = genres.to_vec().into();
        lock(&self.inner.cache).station_genres = Some(Timed {
            key: sf.to_string(),
            value: shared,
            at: Instant::now(),
        });
    }

    fn cached_recommendations(&self, sf: &str, tag: &str) -> Option<MappedRecommendations> {
        let cache = lock(&self.inner.cache);
        let e = cache.recommendations.as_ref()?;
        (e.key.0 == sf && e.key.1 == tag && e.at.elapsed() < RECOMMENDATIONS_TTL)
            .then(|| e.value.clone())
    }

    fn cache_recommendations(&self, epoch: u64, sf: &str, tag: &str, recs: MappedRecommendations) {
        let mut cache = lock(&self.inner.cache);
        if cache.recommendations_epoch != epoch {
            return;
        }
        cache.recommendations = Some(Timed {
            key: (sf.to_string(), tag.to_string()),
            value: recs,
            at: Instant::now(),
        });
    }

    fn cached_artist_context(&self, sf: &str, artist_id: &str) -> Option<Arc<ArtistContext>> {
        lru_get(
            &mut lock(&self.inner.cache).artist_context,
            sf,
            artist_id,
            ARTIST_ALBUMS_TTL,
        )
    }

    fn cache_artist_context(&self, sf: &str, artist_id: &str, ctx: Arc<ArtistContext>) {
        lru_put(
            &mut lock(&self.inner.cache).artist_context,
            sf,
            artist_id,
            ctx,
            ARTIST_ALBUMS_CAP,
        );
    }

    fn cached_artist_top_songs(&self, sf: &str, artist_id: &str) -> Option<Arc<[Track]>> {
        lru_get(
            &mut lock(&self.inner.cache).artist_top_songs,
            sf,
            artist_id,
            ARTIST_TOP_SONGS_TTL,
        )
    }

    fn cache_artist_top_songs(&self, sf: &str, artist_id: &str, tracks: Arc<[Track]>) {
        lru_put(
            &mut lock(&self.inner.cache).artist_top_songs,
            sf,
            artist_id,
            tracks,
            ARTIST_TOP_SONGS_CAP,
        );
    }

    fn cached_lyrics(&self, sf: &str, track_id: &str) -> Option<Option<Arc<Lyrics>>> {
        lru_get(
            &mut lock(&self.inner.cache).lyrics,
            sf,
            track_id,
            LYRICS_TTL,
        )
    }

    fn cache_lyrics(&self, sf: &str, track_id: &str, lyrics: Option<Arc<Lyrics>>) {
        lru_put(
            &mut lock(&self.inner.cache).lyrics,
            sf,
            track_id,
            lyrics,
            LYRICS_CAP,
        );
    }

    // ── HTTP transport & typed/streaming pagination ──────────────────────────

    fn check_status(
        &self,
        auth: &AuthHeaders,
        status: u16,
        retry_after: Option<Duration>,
    ) -> lyra_core::Result<()> {
        if status == 401 {
            return Err(if self.drop_user_session(auth) {
                lyra_core::Error::SessionExpired
            } else {
                lyra_core::Error::Other("Your account changed. Try again.".into())
            });
        }
        if let Some(err) = map_http_status(status, retry_after) {
            return Err(err);
        }
        Ok(())
    }

    fn fetch_bytes(&self, url: &str, query: &[(&str, &str)]) -> lyra_core::Result<Vec<u8>> {
        let auth = self.auth_headers(false)?;
        let mut headers = [
            ("Authorization", auth.authorization.as_ref()),
            ("Origin", "https://music.apple.com"),
            ("Referer", "https://music.apple.com/"),
            ("User-Agent", USER_AGENT),
            ("Accept", "application/json"),
            (
                "Media-User-Token",
                auth.media_user_token.as_deref().unwrap_or(""),
            ),
        ];
        let header_slice = if auth.media_user_token.is_some() {
            &mut headers[..6]
        } else {
            &headers[..5]
        };
        let fetched = get_limited(
            &self.inner.agent,
            url,
            header_slice,
            query,
            JSON_BODY_LIMIT,
            |candidate| self.url_allowed(candidate),
        )?;
        self.check_status(&auth, fetched.status, fetched.retry_after)?;
        Ok(fetched.body)
    }

    fn fetch_typed<T: DeserializeOwned>(
        &self,
        url: &str,
        query: &[(&str, &str)],
    ) -> lyra_core::Result<T> {
        let body = self.fetch_bytes(url, query)?;
        serde_json::from_slice(&body)
            .map_err(|_| lyra_core::Error::Other("invalid JSON response".into()))
    }

    pub(crate) fn get_api_typed<T: DeserializeOwned>(
        &self,
        url_or_path: &str,
    ) -> lyra_core::Result<T> {
        self.fetch_typed(&self.absolute_url(url_or_path), &[])
    }

    pub(crate) fn get_query_typed<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> lyra_core::Result<T> {
        self.fetch_typed(&self.absolute_url(path), query)
    }

    pub(crate) fn get_catalog_typed<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> lyra_core::Result<T> {
        let tag = self.locale_tag()?;
        let pairs = locale::catalog_pairs(&tag, query);
        self.get_query_typed(path, &pairs)
    }

    fn get_api(&self, url_or_path: &str) -> lyra_core::Result<serde_json::Value> {
        self.get_api_typed(url_or_path)
    }

    fn get_catalog(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> lyra_core::Result<serde_json::Value> {
        self.get_catalog_typed(path, query)
    }

    /// Authenticated POST helper shared by library adds, favorites, playlist writes,
    /// and station next-tracks. Retries only on pre-send resolve/connect timeouts.
    pub(crate) fn post_api(
        &self,
        url: &str,
        body: Option<&serde_json::Value>,
    ) -> lyra_core::Result<Vec<u8>> {
        let target = self.absolute_url(url);
        if !self.url_allowed(&target) {
            return Err(lyra_core::Error::Other("refused request url".into()));
        }
        let auth = self.auth_headers(true)?;
        let mut_token = auth.media_user_token.as_deref().unwrap_or("");
        let mut attempt = 1u32;
        let mut response = loop {
            let req = self
                .inner
                .agent
                .post(&target)
                .header("Authorization", auth.authorization.as_ref())
                .header("Media-User-Token", mut_token)
                .header("Origin", "https://music.apple.com")
                .header("Referer", "https://music.apple.com/")
                .header("User-Agent", USER_AGENT)
                .header("Accept", "application/json");
            let result = match body {
                Some(json) => req.send_json(json),
                None => req.send_empty(),
            };
            match result {
                Ok(resp) => break resp,
                Err(err)
                    if !retries_blocked() && is_presend_timeout(&err) && attempt < MAX_ATTEMPTS =>
                {
                    std::thread::sleep(retry_delay(attempt, 0, None));
                    attempt += 1;
                }
                Err(err) => return Err(map_ureq(err)),
            }
        };
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(parse_retry_after);
        let bytes = response
            .body_mut()
            .with_config()
            .limit(JSON_BODY_LIMIT)
            .read_to_vec()
            .map_err(map_ureq)?;
        self.check_status(&auth, status, retry_after)?;
        Ok(bytes)
    }

    /// Streams typed pages directly through `on_item`, freeing each page before fetching the next.
    fn paged_typed<T: DeserializeOwned>(
        &self,
        first_url: &str,
        max_pages: usize,
        on_item: impl FnMut(T),
    ) -> lyra_core::Result<()> {
        self.paged_typed_query(first_url, &[], max_pages, on_item)
    }

    /// Streams typed pages while preserving non-`offset` query parameters from the initial
    /// request that Apple's `next` link omitted (e.g. `limit`, `include[...]`, `fields[...]`,
    /// `sort`).
    fn paged_typed_query<T: DeserializeOwned>(
        &self,
        first_url: &str,
        carry_query: &[(&str, &str)],
        max_pages: usize,
        mut on_item: impl FnMut(T),
    ) -> lyra_core::Result<()> {
        self.each_page_typed(first_url, carry_query, max_pages, |page| {
            page.into_iter().for_each(&mut on_item);
            true
        })
    }

    /// [`Self::paged_typed_query`] by the page. Stops when `on_page` returns `false`.
    fn each_page_typed<T: DeserializeOwned>(
        &self,
        first_url: &str,
        carry_query: &[(&str, &str)],
        max_pages: usize,
        mut on_page: impl FnMut(Vec<T>) -> bool,
    ) -> lyra_core::Result<()> {
        let mut next = Some(self.absolute_url(first_url));
        let mut seen = HashSet::new();
        for _ in 0..max_pages {
            let Some(candidate) = next.take() else {
                return Ok(());
            };
            let Some(url) = accept_page_url_with(
                &candidate,
                &mut seen,
                |u| self.absolute_url(u),
                |u| self.url_allowed(u),
            )?
            else {
                return Ok(());
            };
            let extra = missing_page_query(&url, carry_query);
            let page: ApiPage<T> = self.fetch_typed(&url, &extra)?;
            next = page.next;
            if !on_page(page.data) {
                return Ok(());
            }
        }
        // Callers that ask for fewer pages mean to stop early.
        if next.is_some() && max_pages >= MAX_PAGES {
            log::warn!("stopped pagination after {max_pages} pages");
        }
        Ok(())
    }

    fn collect_typed<T: DeserializeOwned, U>(
        &self,
        path: &str,
        query: &[(&str, &str)],
        f: impl FnMut(T) -> Option<U>,
    ) -> lyra_core::Result<Vec<U>> {
        let mut out = Vec::new();
        self.collect_typed_paged(path, query, f, &mut |page| {
            out.extend(page);
            true
        })?;
        Ok(out)
    }

    /// Library songs from `offset`, by the page. Stops when `on_page` returns `false`.
    fn library_songs_from(
        &self,
        offset: usize,
        on_page: &mut dyn FnMut(Vec<Track>) -> bool,
    ) -> lyra_core::Result<()> {
        self.require_user()?;
        let offset = offset.to_string();
        let limit = ("limit", "100");
        let from = ("offset", offset.as_str());
        let with_albums = ("include[library-songs]", "catalog,albums");
        // `LibrarySongs.Attributes` omits `dateAdded` on Apple's API, whereas the song's
        // parent `library-albums` relationship carries `dateAdded` and Apple Music Web's
        // `sort=-dateAdded` orders the listing newest-added first. Scoped `include[library-songs]`
        // avoids expanding catalog albums for every row. Fall back on HTTP 400 so an API
        // restriction on `sort`/`fields` never blocks loading the Songs tab.
        let queries: [&[(&str, &str)]; 3] = [
            &[
                limit,
                from,
                with_albums,
                ("fields[library-albums]", "dateAdded"),
                ("sort", "-dateAdded"),
            ],
            &[limit, from, with_albums],
            &[limit, from, ("include", "catalog")],
        ];
        let mut delivered = false;
        for (i, query) in queries.iter().enumerate() {
            let result = self.collect_typed_paged(
                "/v1/me/library/songs",
                query,
                map::into_track,
                &mut |page| {
                    delivered = true;
                    on_page(page)
                },
            );
            match result {
                // Starting over after a page has gone out would repeat its songs.
                Err(lyra_core::Error::Network(msg))
                    if msg == "HTTP 400" && !delivered && i + 1 < queries.len() =>
                {
                    log::warn!(
                        "library songs query {} unavailable ({msg}), falling back",
                        i + 1
                    );
                }
                other => return other,
            }
        }
        Ok(())
    }

    /// [`Self::collect_typed`] by the page. Passes `(mapped_items, raw_row_count)` to `on_page`.
    /// Stops when `on_page` returns `false`.
    fn collect_typed_paged<T: DeserializeOwned, U>(
        &self,
        path: &str,
        query: &[(&str, &str)],
        mut f: impl FnMut(T) -> Option<U>,
        on_page: &mut dyn FnMut(Vec<U>) -> bool,
    ) -> lyra_core::Result<()> {
        let page: ApiPage<T> = self.get_query_typed(path, query)?;
        let mut deliver = |data: Vec<T>| on_page(data.into_iter().filter_map(&mut f).collect());
        if deliver(page.data)
            && let Some(next) = page.next
        {
            self.each_page_typed(&next, query, MAX_PAGES, deliver)?;
        }
        Ok(())
    }

    fn collect_catalog_typed_max<T: DeserializeOwned, U>(
        &self,
        path: &str,
        query: &[(&str, &str)],
        max_pages: usize,
        mut f: impl FnMut(T) -> Option<U>,
    ) -> lyra_core::Result<Vec<U>> {
        let page: ApiPage<T> = self.get_catalog_typed(path, query)?;
        let mut out = Vec::with_capacity(page.data.len());
        for item in page.data {
            if let Some(mapped) = f(item) {
                out.push(mapped);
            }
        }
        if max_pages > 1
            && let Some(next) = page.next
        {
            match self.paged_typed(&next, max_pages - 1, |item| {
                if let Some(mapped) = f(item) {
                    out.push(mapped);
                }
            }) {
                Ok(()) => {}
                Err(lyra_core::Error::SessionExpired) => {
                    return Err(lyra_core::Error::SessionExpired);
                }
                Err(err) => log::warn!("pagination stopped early for {path}: {err}"),
            }
        }
        Ok(out)
    }

    fn collect_catalog_max(
        &self,
        path: &str,
        query: &[(&str, &str)],
        max_pages: usize,
    ) -> lyra_core::Result<Vec<serde_json::Value>> {
        let mut page = self.get_catalog(path, query)?;
        let next = next_link(&page);
        let mut items = take_data_array(&mut page);
        if max_pages > 1
            && let Some(next) = next
        {
            match paginate_max_with(
                &next,
                max_pages - 1,
                |u| self.absolute_url(u),
                |u| self.url_allowed(u),
                |url| self.get_api(url),
            ) {
                Ok(more) => items.extend(more),
                Err(lyra_core::Error::SessionExpired) => {
                    return Err(lyra_core::Error::SessionExpired);
                }
                Err(err) => log::warn!("pagination stopped early for {path}: {err}"),
            }
        }
        Ok(items)
    }

    fn charts_home(&self) -> lyra_core::Result<Vec<Shelf>> {
        let sf = self.storefront()?;
        let env: RawChartsEnvelope = self.get_catalog_typed(
            &format!("/v1/catalog/{sf}/charts"),
            &[
                ("types", "albums,playlists,songs"),
                ("limit", "20"),
                ("include[songs]", "albums,artists,library"),
            ],
        )?;
        Ok(map::into_charts(env))
    }

    /// Loads, deduplicates, expands, and maps `/v1/me/recommendations`, caching mapped
    /// `Arc<[Shelf]>` and `Arc<[Playlist]>` directly so cache hits never re-deserialize
    /// `serde_json::Value` trees.
    fn load_recommendations(&self) -> lyra_core::Result<MappedRecommendations> {
        let epoch = lock(&self.inner.cache).recommendations_epoch;
        let sf = self.storefront()?;
        let tag = self.locale_tag()?;
        if let Some(cached) = self.cached_recommendations(&sf, &tag) {
            return Ok(cached);
        }
        let mut recs = match self.collect_catalog_max(
            "/v1/me/recommendations",
            HOME_REC_QUERY,
            MAX_HOME_REC_PAGES,
        ) {
            Ok(recs) if !recs.is_empty() => recs,
            Err(lyra_core::Error::SessionExpired) => return Err(lyra_core::Error::SessionExpired),
            Ok(_) => self.collect_catalog_max(
                "/v1/me/recommendations",
                &[("limit", "10")],
                MAX_HOME_REC_PAGES,
            )?,
            Err(err) => {
                log::warn!("listen-now recommendations unavailable, falling back: {err}");
                self.collect_catalog_max(
                    "/v1/me/recommendations",
                    &[("limit", "10")],
                    MAX_HOME_REC_PAGES,
                )?
            }
        };
        map::dedupe_recommendations(&mut recs);
        self.expand_recommendations_parallel(&mut recs)?;
        let non_empty = !recs.is_empty();
        let mapped = MappedRecommendations {
            shelves: map::map_recommendation_list(&recs).into(),
            top_picks_id: map::top_picks_recommendation_id(&recs).map(Arc::from),
            made_for_you: library_artists::recommendation_made_for_you_playlists(&recs).into(),
        };
        drop(recs);
        if non_empty {
            self.cache_recommendations(epoch, &sf, &tag, mapped.clone());
        }
        Ok(mapped)
    }

    fn expand_recommendations_parallel(
        &self,
        recs: &mut [serde_json::Value],
    ) -> lyra_core::Result<()> {
        let budget = AtomicUsize::new(MAX_REC_EXPAND_REQUESTS);
        let expired = AtomicBool::new(false);
        let fetch = |url: &str| self.get_api(url);
        let work_items: Vec<(usize, serde_json::Value)> = recs
            .iter_mut()
            .enumerate()
            .filter(|(_, rec)| recommendation_needs_expand(rec))
            .map(|(idx, rec)| (idx, rec.take()))
            .collect();
        if work_items.is_empty() {
            return Ok(());
        }
        if work_items.len() == 1 {
            let (idx, mut rec) = work_items.into_iter().next().unwrap();
            let res = expand_recommendation_inner(
                &mut rec,
                0,
                MAX_REC_CONTENTS_PAGES,
                &budget,
                &expired,
                |u| self.absolute_url(u),
                |u| self.url_allowed(u),
                &fetch,
            );
            recs[idx] = rec;
            return res;
        }
        let workers = work_items.len().min(MAX_REC_EXPAND_WORKERS);
        let queue = Mutex::new(work_items.into_iter());
        let done: Mutex<Vec<(usize, serde_json::Value)>> =
            Mutex::new(Vec::with_capacity(recs.len()));

        std::thread::scope(|s| {
            let handles: Vec<_> = (0..workers)
                .map(|_| {
                    spawn_inheriting(s, || {
                        while let Some((idx, mut rec)) = lock(&queue).next() {
                            if !expired.load(Ordering::Relaxed)
                                && budget.load(Ordering::Relaxed) > 0
                                && matches!(
                                    expand_recommendation_inner(
                                        &mut rec,
                                        0,
                                        MAX_REC_CONTENTS_PAGES,
                                        &budget,
                                        &expired,
                                        |u| self.absolute_url(u),
                                        |u| self.url_allowed(u),
                                        &fetch,
                                    ),
                                    Err(lyra_core::Error::SessionExpired)
                                )
                            {
                                expired.store(true, Ordering::Relaxed);
                            }
                            lock(&done).push((idx, rec));
                        }
                    })
                })
                .collect();
            for handle in handles {
                let _ = handle.join();
            }
        });

        for (idx, rec) in done
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            recs[idx] = rec;
        }
        if expired.load(Ordering::Relaxed) {
            return Err(lyra_core::Error::SessionExpired);
        }
        Ok(())
    }

    fn personal_home(&self) -> lyra_core::Result<Vec<Shelf>> {
        let (recs, recent) = std::thread::scope(|scope| {
            let recent = spawn_inheriting(scope, || self.optional_recent_played_shelf());
            let recs = self.load_recommendations();
            (recs, recent.join().unwrap_or(Ok(None)))
        });
        let mut rec_err = None;
        let (mut shelves, top_picks_id) = match recs {
            Ok(mapped) => (mapped.shelves.to_vec(), mapped.top_picks_id),
            Err(lyra_core::Error::SessionExpired) => return Err(lyra_core::Error::SessionExpired),
            Err(err) => {
                log::warn!("home recommendations unavailable: {err}");
                rec_err = Some(err);
                (Vec::new(), None)
            }
        };

        merge_home_shelves_with_top_picks(&mut shelves, recent?, top_picks_id.as_deref());
        if log::log_enabled!(log::Level::Debug) {
            let titles: Vec<&str> = shelves.iter().map(|s| s.title.as_str()).collect();
            log::debug!("home shelves ({}): {:?}", shelves.len(), titles);
        }
        if shelves.is_empty() {
            if let Some(err) = rec_err {
                return Err(err);
            }
            return self.charts_home();
        }
        Ok(shelves)
    }

    fn optional_recent_played_shelf(&self) -> lyra_core::Result<Option<Shelf>> {
        match self.collect_catalog_typed_max(
            RECENTLY_PLAYED_PATH,
            &[("types", RECENTLY_PLAYED_TYPES), ("limit", "10")],
            MAX_RECENTLY_PLAYED_PAGES,
            map::into_item,
        ) {
            Ok(mut items) => {
                map::dedupe_items(&mut items);
                Ok((!items.is_empty()).then(|| Shelf {
                    id: "recently-played".into(),
                    title: "Recently Played".into(),
                    items,
                }))
            }
            Err(lyra_core::Error::SessionExpired) => Err(lyra_core::Error::SessionExpired),
            Err(err) => {
                log::warn!("home shelf Recently Played unavailable: {err}");
                Ok(None)
            }
        }
    }

    /// Fetches (or reuses cached) "More by {Artist}" albums and artist `top-songs` in a single
    /// request so album popular-track detection adds zero extra round trips.
    fn artist_context(
        &self,
        sf: &str,
        artist_id: &str,
        album_id: &str,
    ) -> (Vec<Album>, Arc<[Track]>) {
        let filter_slice = |albums: &[Album]| -> Vec<Album> {
            albums
                .iter()
                .filter(|a| a.id != album_id && !a.title.is_empty())
                .take(24)
                .cloned()
                .collect()
        };
        if let Some(cached) = self.cached_artist_context(sf, artist_id) {
            return (filter_slice(&cached.albums), Arc::clone(&cached.top_songs));
        }
        let Ok(id) = path_id(artist_id) else {
            return (Vec::new(), Arc::from([]));
        };
        let Ok(page) = self.get_query_typed::<ApiPage<RawResource>>(
            &format!("/v1/catalog/{sf}/artists/{id}"),
            &[
                ("include", "albums"),
                ("limit[albums]", "25"),
                ("views", "full-albums,top-songs"),
            ],
        ) else {
            return (Vec::new(), Arc::from([]));
        };
        let Some((albums, top_songs)) = page
            .data
            .into_iter()
            .next()
            .and_then(map::into_artist_albums_and_top_songs)
        else {
            return (Vec::new(), Arc::from([]));
        };
        let top_songs: Arc<[Track]> = top_songs.into();
        if !albums.is_empty() || !top_songs.is_empty() {
            let more_by = filter_slice(&albums);
            let ctx = Arc::new(ArtistContext {
                albums: albums.into(),
                top_songs: Arc::clone(&top_songs),
            });
            self.cache_artist_context(sf, artist_id, ctx);
            return (more_by, top_songs);
        }
        let more_by = albums
            .into_iter()
            .filter(|a| a.id != album_id && !a.title.is_empty())
            .take(24)
            .collect();
        (more_by, top_songs)
    }

    fn extend_tracks(&self, next: Option<&str>, tracks: &mut Vec<Track>) -> lyra_core::Result<()> {
        let Some(next) = next.filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        self.paged_typed(next, MAX_PAGES, |res: RawResource| {
            if let Some(track) = map::into_track(res) {
                tracks.push(track);
            }
        })
    }

    fn catalog_album(&self, id: &str) -> lyra_core::Result<Album> {
        let sf = self.storefront()?;
        let id = path_id(id)?;
        let page: ApiPage<RawResource> = self.get_catalog_typed(
            &format!("/v1/catalog/{sf}/albums/{id}"),
            &[
                ("include", ALBUM_INCLUDE),
                ("include[songs]", ALBUM_SONG_INCLUDE),
                ("extend", "editorialNotes,extendedAssetUrls"),
                ("views", album_views::VIEWS),
            ],
        )?;
        let mut resource = page
            .data
            .into_iter()
            .next()
            .ok_or(lyra_core::Error::NotFound)?;
        let tracks_next = resource
            .relationships
            .as_mut()
            .and_then(|r| r.tracks.next.take());
        let mut album = map::into_album(resource, true).ok_or(lyra_core::Error::NotFound)?;
        let mut top_songs: Arc<[Track]> = Arc::from([]);
        match (tracks_next.as_deref(), album.artist_id.as_deref()) {
            (Some(next), Some(artist_id)) => {
                let album_id = &album.id;
                let (tracks_res, (more_by, artist_top)) = std::thread::scope(|s| {
                    let ctx_h =
                        spawn_inheriting(s, || self.artist_context(&sf, artist_id, album_id));
                    let mut extra = Vec::new();
                    let tracks_res = self.extend_tracks(Some(next), &mut extra).map(|()| extra);
                    (
                        tracks_res,
                        ctx_h.join().unwrap_or_else(|_| (Vec::new(), Arc::from([]))),
                    )
                });
                album.tracks.extend(tracks_res?);
                album.more_by = more_by;
                top_songs = artist_top;
            }
            (Some(next), None) => self.extend_tracks(Some(next), &mut album.tracks)?,
            (None, Some(artist_id)) => {
                let (more_by, artist_top) = self.artist_context(&sf, artist_id, &album.id);
                album.more_by = more_by;
                top_songs = artist_top;
            }
            (None, None) => {}
        }
        map::inherit_album(
            &mut album.tracks,
            &album.id,
            &album.title,
            &album.artist,
            album.artist_id.as_deref(),
            album.genre.as_deref(),
            album.release_date.as_deref(),
        );
        map::mark_popular_tracks(&mut album, &top_songs);
        Ok(album)
    }

    fn library_album(&self, id: &str) -> lyra_core::Result<Album> {
        self.require_user()?;
        let encoded = path_id(id)?;
        let page: ApiPage<RawResource> = self.get_query_typed(
            &format!("/v1/me/library/albums/{encoded}"),
            &[("include", "tracks,catalog")],
        )?;
        let mut resource = page
            .data
            .into_iter()
            .next()
            .ok_or(lyra_core::Error::NotFound)?;
        if let Some(catalog_id) = resource
            .relationships
            .as_deref()
            .and_then(|r| r.catalog.data.first())
            .and_then(|c| c.id.as_deref())
            .filter(|id| !id.starts_with("l."))
        {
            match self.catalog_album(catalog_id) {
                Ok(mut album) => {
                    album.in_library = true;
                    if album.date_added.is_none() {
                        album.date_added = resource.attributes.and_then(|a| a.date_added);
                    }
                    return Ok(album);
                }
                Err(lyra_core::Error::SessionExpired) => {
                    return Err(lyra_core::Error::SessionExpired);
                }
                Err(err) => {
                    log::warn!("library album catalog lookup failed for {catalog_id}: {err}")
                }
            }
        }
        let tracks_next = resource
            .relationships
            .as_mut()
            .and_then(|r| r.tracks.next.take());
        let mut album = map::into_album(resource, true).ok_or(lyra_core::Error::NotFound)?;
        album.in_library = true;
        self.extend_tracks(tracks_next.as_deref(), &mut album.tracks)?;
        map::inherit_album(
            &mut album.tracks,
            &album.id,
            &album.title,
            &album.artist,
            album.artist_id.as_deref(),
            album.genre.as_deref(),
            album.release_date.as_deref(),
        );
        if let Some(artist_id) = album
            .artist_id
            .as_deref()
            .filter(|id| !id.starts_with("r."))
            && let Ok(sf) = self.storefront()
            && let Some(cached) = self.cached_artist_context(&sf, artist_id)
        {
            map::mark_popular_tracks(&mut album, &cached.top_songs);
        }
        Ok(album)
    }
}

impl Catalog for AppleMusic {
    fn home(&self) -> lyra_core::Result<Vec<Shelf>> {
        if self.is_signed_in() {
            self.personal_home()
        } else {
            self.charts_home()
        }
    }

    fn search(&self, query: &str) -> lyra_core::Result<SearchResults> {
        let sf = self.storefront()?;
        let env: RawSearchEnvelope = self.get_catalog_typed(
            &format!("/v1/catalog/{sf}/search"),
            &[
                ("term", query),
                ("types", "songs,albums,artists,playlists,stations"),
                ("limit", "25"),
                // As Apple's web player asks. With `topResults`, Apple leaves out most albums,
                // artists and playlists: 3, 1 and 0 of them for "the end of the world".
                ("with", "serverBubbles"),
                ("platform", "web"),
                ("include[songs]", "albums,artists,library"),
                ("include[albums]", "library"),
                ("include[playlists]", "library"),
            ],
        )?;
        Ok(map::into_search(env))
    }

    fn suggestions(&self, query: &str) -> lyra_core::Result<Vec<String>> {
        Ok(browse::search_suggestions(self, query)?.terms)
    }

    fn suggest(&self, query: &str) -> lyra_core::Result<SearchSuggestions> {
        browse::search_suggestions(self, query)
    }

    fn genres(&self) -> lyra_core::Result<Vec<Genre>> {
        browse::genres(self)
    }
    fn genre(&self, id: &str) -> lyra_core::Result<GenreDetail> {
        browse::genre_detail(self, id)
    }
    fn browse(&self) -> lyra_core::Result<BrowseHome> {
        browse::browse_home(self)
    }

    fn album(&self, id: &str) -> lyra_core::Result<Album> {
        if id.starts_with("l.") {
            self.library_album(id)
        } else {
            self.catalog_album(id)
        }
    }

    fn playlist(&self, id: &str) -> lyra_core::Result<Playlist> {
        let encoded = path_id(id)?;
        let page: ApiPage<RawResource> = if id.starts_with("p.") {
            self.require_user()?;
            self.get_query_typed(
                &format!("/v1/me/library/playlists/{encoded}"),
                &[("include", "tracks,catalog")],
            )?
        } else {
            let sf = self.storefront()?;
            self.get_catalog_typed(
                &format!("/v1/catalog/{sf}/playlists/{encoded}"),
                &[
                    ("include", PLAYLIST_INCLUDE),
                    ("include[songs]", PLAYLIST_SONG_INCLUDE),
                ],
            )?
        };
        let mut resource = page
            .data
            .into_iter()
            .next()
            .ok_or(lyra_core::Error::NotFound)?;
        let tracks_next = resource
            .relationships
            .as_mut()
            .and_then(|r| r.tracks.next.take());
        let mut playlist =
            map::into_playlist(resource, Vec::new()).ok_or(lyra_core::Error::NotFound)?;
        if id.starts_with("p.") {
            playlist.is_library = true;
        }
        self.extend_tracks(tracks_next.as_deref(), &mut playlist.tracks)?;
        for track in &mut playlist.tracks {
            track.source = Some(lyra_core::PlaySource::Playlist(playlist.id.clone()));
        }
        Ok(playlist)
    }

    fn artist(&self, id: &str) -> lyra_core::Result<Artist> {
        if id.starts_with("r.") {
            return self.library_artist(id);
        }
        let sf = self.storefront()?;
        let id = path_id(id)?;
        let page: ApiPage<RawResource> = self.get_catalog_typed(
            &format!("/v1/catalog/{sf}/artists/{id}"),
            &[
                // `views=full-albums` is a short newest-first slice and, for composers,
                // other people's recordings. The albums relationship is the discography.
                // The other view names are Artists.Views on Get a Catalog Artist.
                // `include[songs]` on the artist endpoint only allows `library` (asking for
                // `albums,artists` here returns HTTP 400); `map::into_artist` inherits
                // `artist_id` onto `top_songs`.
                ("include", "albums"),
                ("include[songs]", "library"),
                ("limit[albums]", "100"),
                ("views", artist_views::VIEWS),
                ("extend", artist_views::EXTEND),
            ],
        )?;
        let mut resource = page
            .data
            .into_iter()
            .next()
            .ok_or(lyra_core::Error::NotFound)?;
        if let Some(next) = resource
            .relationships
            .as_mut()
            .and_then(|r| r.albums.next.take())
        {
            let mut extra = Vec::new();
            self.paged_typed(&next, MAX_PAGES, |item: RawResource| extra.push(item))?;
            if let Some(rels) = resource.relationships.as_mut() {
                rels.albums.data.extend(extra);
            }
        }
        let artist = map::into_artist(resource).ok_or(lyra_core::Error::NotFound)?;
        if !artist.albums.is_empty() || !artist.top_songs.is_empty() {
            let ctx = Arc::new(ArtistContext {
                albums: artist.albums.clone().into(),
                top_songs: artist.top_songs.clone().into(),
            });
            self.cache_artist_context(&sf, &artist.id, ctx);
        }
        Ok(artist)
    }

    fn artist_top_songs(&self, id: &str) -> lyra_core::Result<Vec<Track>> {
        let raw_id = id.trim();
        if raw_id.is_empty() || raw_id.starts_with("r.") {
            return Ok(Vec::new());
        }
        let sf = self.storefront()?;
        let encoded = path_id(raw_id)?;
        if let Some(cached) = self.cached_artist_top_songs(&sf, &encoded) {
            return Ok(cached.to_vec());
        }
        let tag = self.locale_tag()?;
        let pairs = locale::catalog_pairs(&tag, &[("limit", "30")]);
        let path = format!("/v1/catalog/{sf}/artists/{encoded}/view/top-songs");
        let page: ApiPage<RawResource> = self.get_query_typed(&path, &pairs)?;
        let mut out = Vec::with_capacity(page.data.len().min(ARTIST_TOP_SONGS_TRACK_LIMIT));
        let mut seen = HashSet::with_capacity(page.data.len());
        let push_resource = |res: RawResource, out: &mut Vec<Track>, seen: &mut HashSet<String>| {
            if out.len() >= ARTIST_TOP_SONGS_TRACK_LIMIT {
                return;
            }
            let Some(mut track) = map::into_track(res) else {
                return;
            };
            if track.id.is_empty() || !seen.insert(track.id.clone()) {
                return;
            }
            if track
                .artist_id
                .as_deref()
                .is_none_or(|aid| aid.trim().is_empty())
            {
                track.artist_id = Some(raw_id.to_string());
            }
            track.source = Some(lyra_core::PlaySource::Artist);
            track.popular = true;
            out.push(track);
        };
        for item in page.data {
            push_resource(item, &mut out, &mut seen);
        }
        let mut next = page.next;
        let mut seen_urls = HashSet::new();
        for _ in 1..ARTIST_TOP_SONGS_MAX_PAGES {
            if out.len() >= ARTIST_TOP_SONGS_TRACK_LIMIT {
                break;
            }
            let Some(candidate) = next.take() else {
                break;
            };
            let url = match accept_page_url_with(
                &candidate,
                &mut seen_urls,
                |u| self.absolute_url(u),
                |u| self.url_allowed(u),
            ) {
                Ok(Some(url)) => url,
                Ok(None) => break,
                Err(err) => {
                    log::warn!("pagination stopped early for {path}: {err}");
                    return Err(err);
                }
            };
            let extra = missing_page_query(&url, &pairs);
            match self.fetch_typed::<ApiPage<RawResource>>(&url, &extra) {
                Ok(more) => {
                    next = more.next;
                    for item in more.data {
                        push_resource(item, &mut out, &mut seen);
                    }
                }
                Err(err) => {
                    log::warn!("pagination stopped early for {path}: {err}");
                    return Err(err);
                }
            }
        }
        let shared: Arc<[Track]> = out.clone().into();
        self.cache_artist_top_songs(&sf, &encoded, shared);
        Ok(out)
    }

    fn lyrics(&self, track_id: &str) -> lyra_core::Result<Lyrics> {
        if lyra_core::is_library_song_id(track_id) {
            return Err(lyra_core::Error::NotFound);
        }
        let sf = self.storefront()?;
        let id = path_id(track_id)?;
        if let Some(cached) = self.cached_lyrics(&sf, &id) {
            return cached
                .map(|lyrics| (*lyrics).clone())
                .ok_or(lyra_core::Error::NotFound);
        }
        // Apple has none only if it says so both times. A failed request proves nothing.
        let mut absent = true;
        match fetch_lyrics(|kind| {
            let page = self.get_catalog_typed(
                &format!("/v1/catalog/{sf}/songs/{id}/{kind}"),
                &[("extend", "ttmlLocalizations")],
            );
            absent &= matches!(page, Ok(_) | Err(lyra_core::Error::NotFound));
            page
        }) {
            Ok(parsed) => {
                self.cache_lyrics(&sf, &id, Some(Arc::new(parsed.clone())));
                Ok(parsed)
            }
            Err(lyra_core::Error::NotFound) => {
                if absent {
                    self.cache_lyrics(&sf, &id, None);
                }
                Err(lyra_core::Error::NotFound)
            }
            Err(err) => Err(err),
        }
    }

    fn library_playlists(&self) -> lyra_core::Result<Vec<Playlist>> {
        self.require_user()?;
        self.collect_typed("/v1/me/library/playlists", &[("limit", "100")], |r| {
            map::into_playlist(r, Vec::new())
        })
    }

    fn library_albums(&self) -> lyra_core::Result<Vec<Album>> {
        self.require_user()?;
        self.collect_typed(
            "/v1/me/library/albums",
            &[("limit", "100"), ("include", "catalog")],
            |r| map::into_album(r, true),
        )
    }

    fn library_songs(&self, offset: usize) -> lyra_core::Result<Vec<Track>> {
        let mut out = Vec::new();
        self.library_songs_from(offset, &mut |page| {
            out.extend(page);
            true
        })?;
        Ok(out)
    }

    fn library_songs_paged(
        &self,
        on_page: &mut dyn FnMut(Vec<Track>) -> bool,
    ) -> lyra_core::Result<()> {
        self.library_songs_from(0, on_page)
    }

    fn recently_played(&self) -> lyra_core::Result<Vec<Item>> {
        self.require_user()?;
        let mut items = self.collect_catalog_typed_max(
            RECENTLY_PLAYED_PATH,
            &[("types", RECENTLY_PLAYED_TYPES), ("limit", "10")],
            MAX_RECENTLY_PLAYED_PAGES,
            map::into_item,
        )?;
        map::dedupe_items(&mut items);
        Ok(items)
    }

    fn recently_added(&self) -> lyra_core::Result<Vec<Item>> {
        self.require_user()?;
        self.collect_typed(
            RECENTLY_ADDED_PATH,
            &[("limit", "25"), ("include", "catalog")],
            map::into_item,
        )
    }

    fn library_artists(&self) -> lyra_core::Result<Vec<Artist>> {
        self.require_user()?;
        self.collect_typed(
            "/v1/me/library/artists",
            &[("limit", "100"), ("include", "catalog")],
            library_artists::into_artist,
        )
    }

    fn library_artist(&self, id: &str) -> lyra_core::Result<Artist> {
        self.require_user()?;
        let id = path_id(id)?;
        let (artist_res, albums_res) = std::thread::scope(|s| {
            let albums_path = format!("/v1/me/library/artists/{id}/albums");
            let albums_h = spawn_inheriting(s, move || {
                self.collect_typed(
                    &albums_path,
                    &[("limit", "100"), ("include", "catalog,tracks")],
                    |r| map::into_album(r, true),
                )
            });
            let artist_res = self.get_query_typed::<ApiPage<RawResource>>(
                &format!("/v1/me/library/artists/{id}"),
                &[("include", "catalog")],
            );
            let albums_res = albums_h.join().unwrap_or_else(|_| {
                Err(lyra_core::Error::Other(
                    "library artist worker panicked".into(),
                ))
            });
            (artist_res, albums_res)
        });
        let mut artist = artist_res?
            .data
            .into_iter()
            .next()
            .and_then(library_artists::into_artist)
            .ok_or(lyra_core::Error::NotFound)?;
        artist.albums = albums_res?;
        artist.top_songs = artist
            .albums
            .iter()
            .flat_map(|album| album.tracks.iter().cloned())
            .map(|mut t| {
                t.source = Some(lyra_core::PlaySource::Artist);
                t
            })
            .collect();
        Ok(artist)
    }

    fn made_for_you(&self) -> lyra_core::Result<Vec<Playlist>> {
        self.require_user()?;
        let _ = self.locale_tag()?;
        let (recs_res, library_res) = std::thread::scope(|s| {
            let library_h = spawn_inheriting(s, || self.library_playlists());
            let recs_res = self.load_recommendations();
            let library_res = library_h.join().unwrap_or_else(|_| {
                Err(lyra_core::Error::Other("playlists worker panicked".into()))
            });
            (recs_res, library_res)
        });
        Ok(library_artists::merge_made_for_you_with_library(
            &recs_res?.made_for_you,
            &library_res?,
        ))
    }

    fn heavy_rotation(&self) -> lyra_core::Result<Vec<Item>> {
        self.require_user()?;
        let page: ApiPage<RawResource> =
            self.get_catalog_typed("/v1/me/history/heavy-rotation", &[("limit", "10")])?;
        let mut items: Vec<Item> = page.data.into_iter().filter_map(map::into_item).collect();
        map::dedupe_items(&mut items);
        Ok(items)
    }

    fn image(&self, url: &str) -> lyra_core::Result<Vec<u8>> {
        if !https_no_userinfo(url) {
            return Err(lyra_core::Error::Other("image url must be https".into()));
        }
        let fetched = get_limited(
            &self.inner.agent,
            url,
            &[("User-Agent", USER_AGENT)],
            &[],
            10 * 1024 * 1024,
            https_no_userinfo,
        )?;
        if let Some(err) = map_http_status(fetched.status, fetched.retry_after) {
            return Err(err);
        }
        Ok(fetched.body)
    }

    fn song(&self, id: &str) -> lyra_core::Result<Track> {
        let sf = self.storefront()?;
        let id = path_id(id)?;
        let page: ApiPage<RawResource> = self.get_query_typed(
            &format!("/v1/catalog/{sf}/songs/{id}"),
            &[("include", "albums,artists,library")],
        )?;
        page.data
            .into_iter()
            .next()
            .and_then(map::into_track)
            .ok_or(lyra_core::Error::NotFound)
    }

    fn songs(&self, ids: &[&str]) -> lyra_core::Result<Vec<Track>> {
        let (library, catalog): (Vec<&str>, Vec<&str>) =
            ids.iter().partition(|id| lyra_core::is_library_song_id(id));
        let catalog_path = format!("/v1/catalog/{}/songs", self.storefront()?);
        let mut songs = Vec::with_capacity(ids.len());
        for (ids, path, include) in [
            // Albums as well take Apple several seconds for a hundred songs.
            (catalog, catalog_path.as_str(), "library"),
            (library, "/v1/me/library/songs", "catalog"),
        ] {
            for ids in ids.chunks(100) {
                let query = [("ids", &*ids.join(",")), ("include", include)];
                match self.get_query_typed::<ApiPage<RawResource>>(path, &query) {
                    Ok(page) => songs.extend(page.data.into_iter().filter_map(map::into_track)),
                    Err(lyra_core::Error::NotFound) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(songs)
    }

    fn radio(&self) -> lyra_core::Result<lyra_core::RadioHome> {
        self.load_radio()
    }
    fn station(&self, id: &str) -> lyra_core::Result<lyra_core::Station> {
        self.load_station(id)
    }
    fn station_for_song(&self, id: &str) -> lyra_core::Result<lyra_core::Station> {
        self.load_song_station(id)
    }
    fn station_for_artist(&self, id: &str) -> lyra_core::Result<lyra_core::Station> {
        self.load_artist_station(id)
    }
    fn autoplay_station(
        &self,
        ids: &[String],
        container: Option<&lyra_core::AutoplayContainer>,
    ) -> lyra_core::Result<String> {
        self.create_continuous_station(ids, container)
    }
    fn autoplay_tracks(
        &self,
        id: &str,
        _offset: usize,
        limit: usize,
    ) -> lyra_core::Result<lyra_core::StationTracks> {
        self.load_station_page(id, limit)
    }
    fn station_tracks(
        &self,
        id: &str,
        offset: usize,
    ) -> lyra_core::Result<lyra_core::StationTracks> {
        self.load_station_tracks(id, offset)
    }
    fn add_to_library(&self, kind: lyra_core::LibraryAdd, id: &str) -> lyra_core::Result<()> {
        self.add_catalog_to_library(kind, id)
    }
    fn create_library_playlist(
        &self,
        name: &str,
        description: Option<&str>,
        tracks: &[Track],
    ) -> lyra_core::Result<Playlist> {
        playlists::create_library_playlist(self, name, description, tracks)
    }
    fn add_playlist_tracks(&self, id: &str, tracks: &[Track]) -> lyra_core::Result<()> {
        playlists::add_playlist_tracks(self, id, tracks)
    }
}

/// Prefer syllable lyrics, falling back to line-timed lyrics unless rate-limited/offline.
fn fetch_lyrics(
    mut get: impl FnMut(&str) -> lyra_core::Result<ApiPage<RawLyricsItem>>,
) -> lyra_core::Result<Lyrics> {
    let parse = |page: ApiPage<RawLyricsItem>| {
        let attrs = page
            .data
            .into_iter()
            .next()
            .ok_or(lyra_core::Error::NotFound)?
            .attributes;
        for candidate in [attrs.ttml, attrs.ttml_localizations].into_iter().flatten() {
            let parsed = lyrics::parse_ttml(&candidate);
            if !parsed.lines.is_empty() {
                return Ok(parsed);
            }
        }
        Err(lyra_core::Error::NotFound)
    };
    match get("syllable-lyrics").and_then(parse) {
        Ok(lyrics) => Ok(lyrics),
        Err(err) if lyric_failure_blocks_fallback(&err) => Err(err),
        Err(_) => get("lyrics").and_then(parse),
    }
}

fn lyric_failure_blocks_fallback(err: &lyra_core::Error) -> bool {
    matches!(
        err,
        lyra_core::Error::Network(msg)
            if msg.contains("429") || !text::contains_ignore_ascii_case(msg, "http ")
    )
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

fn env_proxy() -> Option<ureq::Proxy> {
    match lyra_core::proxy::resolve_env_with(parse_ureq_proxy) {
        lyra_core::proxy::EnvProxyOutcome::Proxy(resolved) => Some(resolved.proxy),
        lyra_core::proxy::EnvProxyOutcome::Invalid { source_var } => {
            log::warn!("ignoring invalid proxy URL in {source_var}");
            None
        }
        lyra_core::proxy::EnvProxyOutcome::None => None,
    }
}

pub(crate) fn agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .proxy(env_proxy())
        .max_idle_connections(32)
        .max_idle_connections_per_host(8)
        .max_idle_age(MAX_IDLE)
        .timeout_resolve(Some(Duration::from_secs(4)))
        .timeout_connect(Some(Duration::from_secs(4)))
        .timeout_send_request(Some(Duration::from_secs(10)))
        .timeout_recv_response(Some(Duration::from_secs(12)))
        .timeout_global(Some(Duration::from_secs(25)))
        .https_only(true)
        .http_status_as_error(false)
        .max_redirects(0)
        .build();
    ureq::Agent::with_parts(
        config,
        net::connector(),
        ureq::unversioned::resolver::DefaultResolver::default(),
    )
}

fn is_presend_timeout(err: &ureq::Error) -> bool {
    matches!(
        err,
        ureq::Error::Timeout(ureq::Timeout::Connect | ureq::Timeout::Resolve)
    )
}

pub(crate) struct HttpText {
    pub status: u16,
    pub retry_after: Option<Duration>,
    pub body: Vec<u8>,
}

/// Map an HTTP status. 429 keeps `Retry-After`; response bodies are never included.
pub(crate) fn map_http_status(
    status: u16,
    retry_after: Option<Duration>,
) -> Option<lyra_core::Error> {
    match status {
        200..=299 => None,
        401 | 403 => Some(lyra_core::Error::Unauthorized),
        404 => Some(lyra_core::Error::NotFound),
        429 => {
            let wait = retry_after
                .map(|d| format!("; retry after {}s", d.as_secs().max(1)))
                .unwrap_or_default();
            Some(lyra_core::Error::Network(format!("HTTP 429{wait}")))
        }
        code => Some(lyra_core::Error::Network(format!("HTTP {code}"))),
    }
}

pub(crate) fn parse_retry_after(value: &str) -> Option<Duration> {
    parse_retry_after_at(value, unix_secs())
}

pub(crate) fn parse_retry_after_at(value: &str, now: u64) -> Option<Duration> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if let Ok(secs) = value.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    Some(Duration::from_secs(http_date(value)?.saturating_sub(now)))
}

pub(crate) fn retry_delay(attempt: u32, status: u16, retry_after: Option<Duration>) -> Duration {
    let wait = if status == 429 {
        retry_after.unwrap_or_else(|| backoff(attempt))
    } else {
        backoff(attempt)
    };
    wait.min(RETRY_CAP)
}

fn backoff(attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(4);
    let capped = Duration::from_millis(400)
        .saturating_mul(1u32 << shift)
        .min(RETRY_CAP);
    let half = capped / 2;
    (half + jitter(half)).min(RETRY_CAP)
}

fn jitter(span: Duration) -> Duration {
    let nanos = span.as_nanos();
    if nanos == 0 {
        return Duration::ZERO;
    }
    static STATE: AtomicU64 = AtomicU64::new(0);
    let mut x = STATE.load(Ordering::Relaxed);
    if x == 0 {
        x = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15)
            ^ (std::process::id() as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9)
            | 1;
        let _ = STATE.compare_exchange(0, x, Ordering::Relaxed, Ordering::Relaxed);
    }
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    STATE.store(x | 1, Ordering::Relaxed);
    Duration::from_nanos((x.wrapping_mul(0x2545_F491_4F6C_DD1D) as u128 % nanos) as u64)
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn http_date(value: &str) -> Option<u64> {
    let mut parts = value.split_once(',')?.1.split_whitespace();
    let day: u32 = parts.next()?.parse().ok()?;
    let month_str = parts.next()?;
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|&m| m == month_str)? as u32
        + 1;
    let year: i32 = parts.next()?.parse().ok()?;
    let clock = parts.next()?;
    if parts.next() != Some("GMT") {
        return None;
    }
    let mut hm = clock.split(':');
    let (hour, min, sec): (u32, u32, u32) = (
        hm.next()?.parse().ok()?,
        hm.next()?.parse().ok()?,
        hm.next()?.parse().ok()?,
    );
    if hour > 23 || min > 59 || sec > 60 || !(1..=31).contains(&day) {
        return None;
    }
    let secs = days_from_civil(year, month, day)? * 86_400
        + i64::from(hour) * 3_600
        + i64::from(min) * 60
        + i64::from(sec);
    u64::try_from(secs).ok()
}

/// Howard Hinnant's civil-from-days, inverted. `None` if the day is not in the month.
fn days_from_civil(year: i32, month: u32, day: u32) -> Option<i64> {
    const MONTH_LEN: [u32; 12] = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let len = MONTH_LEN.get(month.checked_sub(1)? as usize).copied()?;
    if day == 0 || day > if month == 2 && leap { 29 } else { len } {
        return None;
    }
    let y = i64::from(year) - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy =
        (153 * (i64::from(month) + if month > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

pub(crate) fn map_ureq(err: ureq::Error) -> lyra_core::Error {
    match err {
        ureq::Error::StatusCode(code) => {
            map_http_status(code, None).unwrap_or(lyra_core::Error::Network(format!("HTTP {code}")))
        }
        ureq::Error::Json(_) => lyra_core::Error::Other("invalid JSON response".into()),
        ureq::Error::BodyExceedsLimit(_) => {
            lyra_core::Error::Other("response exceeds size limit".into())
        }
        other => lyra_core::Error::Network(redact_secrets(&other.to_string())),
    }
}

/// Idempotent GET with redirect allowlist and bounded retry/backoff.
pub(crate) fn get_limited(
    agent: &ureq::Agent,
    start_url: &str,
    headers: &[(&str, &str)],
    query: &[(&str, &str)],
    limit: u64,
    allow: impl Fn(&str) -> bool,
) -> lyra_core::Result<HttpText> {
    if retries_blocked() {
        return get_once(agent, start_url, headers, query, limit, &allow);
    }
    let mut attempt = 1u32;
    loop {
        match get_once(agent, start_url, headers, query, limit, &allow) {
            Ok(fetched)
                if (fetched.status == 429 || (500..600).contains(&fetched.status))
                    && attempt < MAX_ATTEMPTS =>
            {
                std::thread::sleep(retry_delay(attempt, fetched.status, fetched.retry_after));
                attempt += 1;
            }
            Ok(fetched) => return Ok(fetched),
            Err(err)
                if matches!(&err, lyra_core::Error::Network(m) if !m.contains("HTTP "))
                    && attempt < MAX_ATTEMPTS =>
            {
                std::thread::sleep(retry_delay(attempt, 0, None));
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

fn get_once(
    agent: &ureq::Agent,
    start_url: &str,
    headers: &[(&str, &str)],
    query: &[(&str, &str)],
    limit: u64,
    allow: impl Fn(&str) -> bool,
) -> lyra_core::Result<HttpText> {
    if !allow(start_url) {
        return Err(lyra_core::Error::Other("refused request url".into()));
    }
    let mut url = Cow::Borrowed(start_url);
    let mut send_query = true;
    for _ in 0..5 {
        let request = || {
            let mut request = agent.get(url.as_ref());
            for &(key, value) in headers {
                request = request.header(key, value);
            }
            if send_query {
                for &(key, value) in query {
                    request = request.query(key, value);
                }
            }
            request
        };
        let mut response = if retries_blocked() {
            request().call()
        } else {
            net::ask(MAX_IDLE, || request().call())
        }
        .map_err(map_ureq)?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(parse_retry_after);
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
            let next = resolve_redirect(&url, &location)
                .ok_or_else(|| lyra_core::Error::Other("invalid redirect".into()))?;
            if !allow(&next) {
                return Err(lyra_core::Error::Other("refused redirect".into()));
            }
            url = Cow::Owned(next);
            send_query = false;
            continue;
        }
        let body = response
            .body_mut()
            .with_config()
            .limit(limit)
            .read_to_vec()
            .map_err(map_ureq)?;
        return Ok(HttpText {
            status,
            retry_after,
            body,
        });
    }
    Err(lyra_core::Error::Other("too many redirects".into()))
}

// ── Recommendation expansion & shelf merge ───────────────────────────────────

fn recommendation_needs_expand(rec: &serde_json::Value) -> bool {
    if relationship_next(rec, "contents").is_some()
        || relationship_next(rec, "recommendations").is_some()
    {
        return true;
    }
    rec.pointer("/relationships/recommendations/data")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|c| c.iter().any(recommendation_needs_expand))
        || rec
            .pointer("/relationships/contents/data")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|items| {
                items
                    .iter()
                    .filter(|i| map::is_personal_recommendation(i))
                    .any(recommendation_needs_expand)
            })
}

#[allow(clippy::too_many_arguments)]
fn expand_recommendation_inner(
    rec: &mut serde_json::Value,
    depth: u8,
    max_pages: usize,
    budget: &AtomicUsize,
    expired: &AtomicBool,
    to_absolute: impl Fn(&str) -> String + Copy,
    allow: impl Fn(&str) -> bool + Copy,
    fetch: &impl Fn(&str) -> lyra_core::Result<serde_json::Value>,
) -> lyra_core::Result<()> {
    if depth > 4 || expired.load(Ordering::Relaxed) || budget.load(Ordering::Relaxed) == 0 {
        return Ok(());
    }
    for rel in ["contents", "recommendations"] {
        if expired.load(Ordering::Relaxed) || budget.load(Ordering::Relaxed) == 0 {
            return Ok(());
        }
        if let Some(next) = relationship_next(rec, rel) {
            let mut pages_left = max_pages;
            let mut next_opt = Some(to_absolute(&next));
            let mut more = Vec::new();
            let mut seen = HashSet::new();
            while pages_left > 0 {
                let Some(candidate) = next_opt.take() else {
                    break;
                };
                if expired.load(Ordering::Relaxed) {
                    return Err(lyra_core::Error::SessionExpired);
                }
                let Some(url) = accept_page_url_with(&candidate, &mut seen, to_absolute, allow)?
                else {
                    break;
                };
                if budget
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                    .is_err()
                {
                    break;
                }
                pages_left -= 1;
                match fetch(&url) {
                    Ok(mut page) => {
                        next_opt = next_link(&page);
                        more.extend(take_data_array(&mut page));
                    }
                    Err(lyra_core::Error::SessionExpired) => {
                        expired.store(true, Ordering::Relaxed);
                        return Err(lyra_core::Error::SessionExpired);
                    }
                    Err(err) => {
                        log::warn!("recommendation {rel} next unavailable: {err}");
                        break;
                    }
                }
            }
            if !more.is_empty() {
                append_relationship(rec, rel, more);
            }
        }
    }
    if expired.load(Ordering::Relaxed) || budget.load(Ordering::Relaxed) == 0 {
        return Ok(());
    }
    for (pointer, only_recs) in [
        ("/relationships/recommendations/data", false),
        ("/relationships/contents/data", true),
    ] {
        if let Some(nested) = rec
            .pointer_mut(pointer)
            .and_then(serde_json::Value::as_array_mut)
        {
            for child in nested {
                if expired.load(Ordering::Relaxed) || budget.load(Ordering::Relaxed) == 0 {
                    break;
                }
                if only_recs && !map::is_personal_recommendation(child) {
                    continue;
                }
                expand_recommendation_inner(
                    child,
                    depth + 1,
                    max_pages,
                    budget,
                    expired,
                    to_absolute,
                    allow,
                    fetch,
                )?;
            }
        }
    }
    Ok(())
}

fn relationship_next(rec: &serde_json::Value, rel: &str) -> Option<String> {
    rec.get("relationships")?
        .get(rel)?
        .get("next")?
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn merge_home_shelves_with_top_picks(
    shelves: &mut Vec<Shelf>,
    recent: Option<Shelf>,
    top_picks_id: Option<&str>,
) {
    shelves.retain(|sh| !sh.title.trim().eq_ignore_ascii_case("heavy rotation"));
    let Some(recent_shelf) = recent else { return };
    if let Some(existing) = shelves
        .iter_mut()
        .find(|sh| sh.title.trim().eq_ignore_ascii_case("recently played"))
    {
        existing.items = recent_shelf.items;
        return;
    }
    let pos = usize::from(shelves.first().is_some_and(|sh| {
        top_picks_id.is_some_and(|id| sh.id == id)
            || text::starts_with_ignore_ascii_case(sh.title.trim(), "top picks")
    }));
    shelves.insert(pos, recent_shelf);
}

#[cfg(test)]
fn paginate(
    first_url: &str,
    fetch: impl FnMut(&str) -> lyra_core::Result<serde_json::Value>,
) -> lyra_core::Result<Vec<serde_json::Value>> {
    paginate_max_with(first_url, MAX_PAGES, absolute_api, api_host_allowed, fetch)
}

fn paginate_max_with(
    first_url: &str,
    max_pages: usize,
    to_absolute: impl Fn(&str) -> String,
    allow: impl Fn(&str) -> bool,
    mut fetch: impl FnMut(&str) -> lyra_core::Result<serde_json::Value>,
) -> lyra_core::Result<Vec<serde_json::Value>> {
    let mut next = Some(to_absolute(first_url));
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for _ in 0..max_pages {
        let Some(candidate) = next.take() else {
            return Ok(out);
        };
        let Some(url) = accept_page_url_with(&candidate, &mut seen, &to_absolute, &allow)? else {
            return Ok(out);
        };
        let mut page = fetch(&url)?;
        next = next_link(&page);
        out.extend(take_data_array(&mut page));
    }
    if next.is_some() && max_pages >= MAX_PAGES {
        log::warn!(
            "stopped pagination after {max_pages} pages; returning {} resources",
            out.len()
        );
    }
    Ok(out)
}

fn accept_page_url_with(
    url: &str,
    seen: &mut HashSet<String>,
    to_absolute: impl Fn(&str) -> String,
    allow: impl Fn(&str) -> bool,
) -> lyra_core::Result<Option<String>> {
    let absolute = to_absolute(url);
    if !allow(&absolute) {
        log::warn!("stopped pagination: next link is not on amp-api");
        return Ok(None);
    }
    let canonical = absolute.split('#').next().unwrap_or(&absolute).to_string();
    if !seen.insert(canonical.clone()) {
        return Err(lyra_core::Error::Other("pagination loop".into()));
    }
    Ok(Some(canonical))
}

/// Returns the non-`offset` query parameters from `query` that are not already present on `url`.
fn missing_page_query<'a>(url: &str, query: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    if query.is_empty() {
        return Vec::new();
    }
    let existing: Vec<Cow<'_, str>> = url
        .split_once('?')
        .map(|(_, q)| q.split('#').next().unwrap_or(q))
        .into_iter()
        .flat_map(|q| q.split('&'))
        .filter(|pair| !pair.is_empty())
        .map(|pair| pair.split_once('=').map_or(pair, |(k, _)| k))
        .map(percent_decode_key)
        .collect();
    query
        .iter()
        .copied()
        .filter(|(k, _)| *k != "offset" && !existing.iter().any(|have| have.as_ref() == *k))
        .collect()
}

fn percent_decode_key(raw: &str) -> Cow<'_, str> {
    if !raw.contains('%') {
        return Cow::Borrowed(raw);
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    Cow::Owned(String::from_utf8_lossy(&out).into_owned())
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn next_link(page: &serde_json::Value) -> Option<String> {
    page.get("next")
        .and_then(serde_json::Value::as_str)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

fn take_data_array(page: &mut serde_json::Value) -> Vec<serde_json::Value> {
    let resources = page.get_mut("resources").map(serde_json::Value::take);
    let mut items = match page.get_mut("data").map(serde_json::Value::take) {
        Some(serde_json::Value::Array(items)) => items,
        _ => Vec::new(),
    };
    if let Some(serde_json::Value::Object(map)) = resources.as_ref() {
        for item in &mut items {
            hydrate_resource(item, map, 0);
        }
    }
    items
}

/// Resolves JSON:API `{id, type}` resource stubs from `resources[type][id]` (`format[resources]=map`).
fn hydrate_resource(
    value: &mut serde_json::Value,
    resources: &serde_json::Map<String, serde_json::Value>,
    depth: u8,
) {
    if depth > 5 {
        return;
    }
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    if !obj.contains_key("attributes")
        && let (Some(id), Some(kind)) = (
            obj.get("id").and_then(serde_json::Value::as_str),
            obj.get("type").and_then(serde_json::Value::as_str),
        )
        && let Some(full) = resources
            .get(kind)
            .and_then(|bucket| bucket.get(id))
            .and_then(serde_json::Value::as_object)
    {
        for (k, v) in full {
            if !obj.contains_key(k) {
                obj.insert(k.clone(), v.clone());
            }
        }
    }
    if let Some(rels) = obj
        .get_mut("relationships")
        .and_then(serde_json::Value::as_object_mut)
    {
        for rel in rels.values_mut() {
            if let Some(data) = rel
                .get_mut("data")
                .and_then(serde_json::Value::as_array_mut)
            {
                for child in data {
                    hydrate_resource(child, resources, depth + 1);
                }
            }
        }
    }
}

// ── URL validation & secret redaction ────────────────────────────────────────

fn api_host_allowed(url: &str) -> bool {
    https_host(url).is_some_and(|h| h.eq_ignore_ascii_case("amp-api.music.apple.com"))
}

pub(crate) fn browse_host_allowed(url: &str) -> bool {
    https_host(url).is_some_and(|h| h.eq_ignore_ascii_case("music.apple.com"))
}

fn https_no_userinfo(url: &str) -> bool {
    https_host(url).is_some()
}

fn https_host(url: &str) -> Option<&str> {
    let hostport = url
        .trim()
        .strip_prefix("https://")?
        .split(['/', '?', '#'])
        .next()?;
    if hostport.is_empty() || hostport.contains('@') {
        return None;
    }
    match hostport.rsplit_once(':') {
        Some((host, port))
            if !host.is_empty()
                && !host.contains(':')
                && !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit()) =>
        {
            Some(host)
        }
        None => Some(hostport),
        Some(_) => None,
    }
}

fn resolve_redirect(current: &str, location: &str) -> Option<String> {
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
    let origin = current.split(['?', '#']).next()?;
    if location.starts_with('/') {
        let mut parts = origin.splitn(4, '/');
        let (scheme, empty, host) = (parts.next()?, parts.next()?, parts.next()?);
        return empty
            .is_empty()
            .then(|| format!("{scheme}//{host}{location}"));
    }
    let base = origin.rsplit_once('/').map_or(origin, |(dir, _)| dir);
    Some(format!("{base}/{location}"))
}

fn redact_secrets(input: &str) -> String {
    let mut s = redact_jwts(Cow::Borrowed(input));
    for field in ["musicUserToken", "mediaUserToken", "music_user_token"] {
        s = redact_json_string_field(s, field);
    }
    s = redact_header_value(s, "Media-User-Token");
    s = redact_header_value(s, "Authorization");
    redact_cookie(s, "media-user-token").into_owned()
}

fn redact_jwts(input: Cow<'_, str>) -> Cow<'_, str> {
    if !input.contains("eyJ") {
        return input;
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input.as_ref();
    while let Some(start) = rest.find("eyJ") {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let len = token::jwt_span(tail);
        if len >= 8 {
            out.push_str("<redacted>");
            rest = &tail[len..];
        } else {
            out.push_str("eyJ");
            rest = &tail[3..];
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

fn redact_json_string_field<'a>(input: Cow<'a, str>, field: &str) -> Cow<'a, str> {
    if !input.contains(field) {
        return input;
    }
    let needle = format!("\"{field}\"");
    if !input.contains(&needle) {
        return input;
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input.as_ref();
    while let Some(start) = rest.find(&needle) {
        out.push_str(&rest[..start + needle.len()]);
        rest = &rest[start + needle.len()..];
        let trimmed = rest.trim_start();
        let skipped = rest.len() - trimmed.len();
        if let Some(value) = trimmed.strip_prefix(':') {
            let after = value.trim_start();
            let colon_skip = value.len() - after.len();
            if let Some(quoted) = after.strip_prefix('"')
                && let Some(end) = quoted.find('"')
            {
                out.push_str(&rest[..skipped]);
                out.push(':');
                out.push_str(&value[..colon_skip]);
                out.push_str("\"<redacted>\"");
                rest = &quoted[end + 1..];
                continue;
            }
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

fn redact_header_value<'a>(input: Cow<'a, str>, header: &str) -> Cow<'a, str> {
    if !text::contains_ignore_ascii_case(&input, header) {
        return input;
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input.as_ref();
    while let Some(start) = text::find_ignore_ascii_case(rest, header) {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let after_name = &tail[header.len()..];
        let Some(colon) = after_name.find(':') else {
            out.push_str(&tail[..header.len()]);
            rest = after_name;
            continue;
        };
        let value = after_name[colon + 1..].trim_start();
        out.push_str(&tail[..tail.len() - value.len()]);
        let after_val = if header.eq_ignore_ascii_case("authorization")
            && text::starts_with_ignore_ascii_case(value, "bearer ")
        {
            out.push_str("Bearer <redacted>");
            &value[7..]
        } else {
            out.push_str("<redacted>");
            value
        };
        let end = after_val
            .find(|c: char| c.is_whitespace() || c == ',' || c == ';')
            .unwrap_or(after_val.len());
        rest = &after_val[end..];
    }
    out.push_str(rest);
    Cow::Owned(out)
}

fn redact_cookie<'a>(input: Cow<'a, str>, name: &str) -> Cow<'a, str> {
    if !text::contains_ignore_ascii_case(&input, name) {
        return input;
    }
    let needle = format!("{name}=");
    if !text::contains_ignore_ascii_case(&input, &needle) {
        return input;
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input.as_ref();
    while let Some(start) = text::find_ignore_ascii_case(rest, &needle) {
        out.push_str(&rest[..start + needle.len()]);
        let value = &rest[start + needle.len()..];
        out.push_str("<redacted>");
        let end = value
            .find(|c: char| c.is_whitespace() || c == ';')
            .unwrap_or(value.len());
        rest = &value[end..];
    }
    out.push_str(rest);
    Cow::Owned(out)
}

fn signed_in_exp_expired(state: &CredsState, now: u64) -> bool {
    state.media_user_token.is_some()
        && state
            .developer_token_exp
            .is_some_and(|exp| !token::token_fresh(exp, now))
}

fn stored_token_reusable(state: &CredsState, now: u64) -> bool {
    !state.creds.developer_token.is_empty()
        && state
            .developer_token_exp
            .is_none_or(|exp| token::token_fresh(exp, now))
}

fn append_relationship(resource: &mut serde_json::Value, name: &str, more: Vec<serde_json::Value>) {
    let Some(rel) = resource
        .get_mut("relationships")
        .and_then(|rels| rels.get_mut(name))
        .and_then(serde_json::Value::as_object_mut)
    else {
        return;
    };
    if let Some(data) = rel
        .entry("data")
        .or_insert_with(|| serde_json::Value::Array(Vec::new()))
        .as_array_mut()
    {
        data.extend(more);
    }
}

#[cfg(test)]
fn absolute_api(url_or_path: &str) -> String {
    let trimmed = url_or_path.trim();
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        trimmed.to_string()
    } else if trimmed.starts_with('/') {
        format!("{API_BASE}{trimmed}")
    } else {
        format!("{API_BASE}/{trimmed}")
    }
}

fn path_id(id: &str) -> lyra_core::Result<String> {
    if id.is_empty() {
        Err(lyra_core::Error::NotFound)
    } else {
        Ok(encode_segment(id))
    }
}

pub(crate) fn encode_segment(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(byte));
            }
            _ => {
                out.push('%');
                out.push(HEX[(byte >> 4) as usize] as char);
                out.push(HEX[(byte & 0x0f) as usize] as char);
            }
        }
    }
    out
}

fn header_safe(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| (32..127).contains(&b))
}

#[cfg(test)]
pub(crate) fn fixture(name: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("read fixture {name}: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accept_page_url(url: &str, seen: &mut HashSet<String>) -> lyra_core::Result<Option<String>> {
        accept_page_url_with(url, seen, absolute_api, api_host_allowed)
    }

    fn merge_home_shelves(shelves: &mut Vec<Shelf>, recent: Option<Shelf>) {
        merge_home_shelves_with_top_picks(shelves, recent, None);
    }

    fn expand_recommendation_with(
        rec: &mut serde_json::Value,
        depth: u8,
        max_pages: usize,
        budget: &mut usize,
        fetch: &mut impl FnMut(&str) -> lyra_core::Result<serde_json::Value>,
    ) -> lyra_core::Result<()> {
        let atomic_budget = AtomicUsize::new(*budget);
        let expired = AtomicBool::new(false);
        let fetch = Mutex::new(fetch);
        let res = expand_recommendation_inner(
            rec,
            depth,
            max_pages,
            &atomic_budget,
            &expired,
            absolute_api,
            api_host_allowed,
            &|url| (lock(&fetch))(url),
        );
        *budget = atomic_budget.load(Ordering::Relaxed);
        res
    }

    #[test]
    fn catalog_reads_ask_for_the_library_relationship() {
        assert!(ALBUM_INCLUDE.split(',').any(|part| part == "library"));
        assert!(ALBUM_SONG_INCLUDE.split(',').any(|part| part == "library"));
        assert!(PLAYLIST_INCLUDE.split(',').any(|part| part == "library"));
        assert!(
            PLAYLIST_SONG_INCLUDE
                .split(',')
                .any(|part| part == "library")
        );
        assert!(
            PLAYLIST_SONG_INCLUDE
                .split(',')
                .any(|part| part == "artists")
        );
        assert!(
            PLAYLIST_SONG_INCLUDE
                .split(',')
                .any(|part| part == "albums")
        );
    }

    #[test]
    fn recently_added_is_the_library_resource_not_play_history() {
        assert_eq!(RECENTLY_ADDED_PATH, "/v1/me/library/recently-added");
        assert_eq!(RECENTLY_PLAYED_PATH, "/v1/me/recent/played");
        let signed_out = AppleMusic::new(Credentials::default());
        assert!(matches!(
            Catalog::recently_added(&signed_out),
            Err(lyra_core::Error::Unauthorized)
        ));
    }

    #[test]
    fn library_song_pages_join_catalog_ids() {
        let first = "https://amp-api.music.apple.com/v1/me/library/songs?limit=100&offset=0";
        let second = "https://amp-api.music.apple.com/v1/me/library/songs?limit=100&offset=100";
        let pages = paginate(first, |url| {
            let (id, next) = if url.contains("offset=100") { ("9002", None) } else { ("9001", Some(second)) };
            Ok(serde_json::json!({
                "data": [{ "id": format!("i.{id}"), "type": "library-songs", "attributes": { "name": id, "artistName": "A", "playParams": { "catalogId": id } } }],
                "next": next,
            }))
        })
        .unwrap();
        let tracks = map::map_collected_tracks(&pages);
        assert_eq!(
            tracks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["9001", "9002"]
        );
    }

    #[test]
    fn redacts_media_user_tokens_and_bearer_values() {
        let raw = concat!(
            "Media-User-Token: mut-secret\n",
            "Authorization: Bearer bearer-secret\n",
            r#"{"musicUserToken":"json-secret","mediaUserToken":"json2","music_user_token":"json3"}"#,
            "\nCookie: media-user-token=cookie-secret; theme=dark\n",
        );
        let out = redact_secrets(raw);
        for secret in [
            "mut-secret",
            "bearer-secret",
            "json-secret",
            "json2",
            "json3",
            "cookie-secret",
        ] {
            assert!(!out.contains(secret), "{out}");
        }
        assert!(out.contains("<redacted>"));
        assert!(out.contains("theme=dark"));
    }

    #[test]
    fn expired_signed_in_developer_token_drops_the_pair_once() {
        let client = AppleMusic::new(Credentials {
            developer_token: "eyJhbGciOiJub25lIn0.eyJleHAiOjF9.e30".into(),
            media_user_token: "mut-secret".into(),
            storefront: "us".into(),
        });
        let err = client.developer_token().unwrap_err();
        assert!(matches!(err, lyra_core::Error::SessionExpired));
        assert!(!err.to_string().contains("mut-secret"));
        let creds = client.credentials();
        assert!(creds.developer_token.is_empty() && creds.media_user_token.is_empty());
    }

    #[test]
    fn client_is_clone_send_sync() {
        fn assert_bounds<T: Clone + Send + Sync>() {}
        assert_bounds::<AppleMusic>();
    }

    #[test]
    fn empty_storefront_defaults_without_logging_secrets() {
        let signed_out = AppleMusic::new(Credentials {
            developer_token: "secret-token".into(),
            media_user_token: String::new(),
            storefront: String::new(),
        });
        assert_eq!(signed_out.storefront().unwrap(), "us");
        let client = AppleMusic::new(Credentials {
            developer_token: "secret-token".into(),
            media_user_token: "secret-mut".into(),
            storefront: String::new(),
        });
        let rendered = format!("{client:?}");
        assert!(
            !rendered.contains("secret-token")
                && !rendered.contains("secret-mut")
                && rendered.contains("<redacted>")
        );
        assert!(locale::resolve_storefront("", true, None).is_err());
        assert_eq!(
            locale::resolve_storefront("", true, Some("gb")).unwrap(),
            "gb"
        );
    }

    #[test]
    fn status_mapping_keeps_retry_after_and_hides_bodies() {
        assert!(matches!(
            map_http_status(401, None),
            Some(lyra_core::Error::Unauthorized)
        ));
        assert!(matches!(
            map_http_status(403, None),
            Some(lyra_core::Error::Unauthorized)
        ));
        assert!(matches!(
            map_http_status(404, None),
            Some(lyra_core::Error::NotFound)
        ));
        let limited = map_http_status(429, Some(Duration::from_secs(30))).expect("429");
        let text = limited.to_string();
        assert!(text.contains("429") && text.contains("30") && !text.contains("eyJ"));
        assert_eq!(parse_retry_after(" 12 "), Some(Duration::from_secs(12)));
        assert_eq!(parse_retry_after("soon"), None);
        assert_eq!(
            parse_retry_after_at("Sun, 06 Nov 1994 08:49:37 GMT", 784111777),
            Some(Duration::from_secs(0))
        );
        assert_eq!(
            parse_retry_after_at("Sun, 06 Nov 1994 08:49:37 GMT", 784111767),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            retry_delay(1, 429, Some(Duration::from_secs(120))),
            RETRY_CAP
        );
        assert!(retry_delay(1, 500, None) <= RETRY_CAP);
    }

    #[test]
    fn pagination_stops_on_a_loop_and_refuses_off_host_next() {
        let mut seen = HashSet::new();
        let first = accept_page_url("/v1/me/library/songs?offset=0", &mut seen)
            .unwrap()
            .unwrap();
        assert!(first.starts_with("https://amp-api.music.apple.com/"));
        assert!(
            accept_page_url(&first, &mut seen)
                .unwrap_err()
                .to_string()
                .contains("pagination loop")
        );

        let mut seen = HashSet::new();
        assert!(
            accept_page_url("https://evil.example/next?token=secret-token", &mut seen)
                .unwrap()
                .is_none()
        );

        static N: AtomicU64 = AtomicU64::new(1);
        let pages = paginate("/v1/catalog/us/albums", |_| {
            Ok(serde_json::json!({
                "data": [{"id": "1"}],
                "next": format!("/v1/catalog/us/albums?cursor={}", N.fetch_add(1, Ordering::Relaxed))
            }))
        })
        .unwrap();
        assert_eq!(pages.len(), MAX_PAGES);
    }

    #[test]
    fn redirects_stay_on_the_allowed_host() {
        assert!(api_host_allowed(
            "https://amp-api.music.apple.com/v1/catalog/us/songs/1"
        ));
        assert!(!api_host_allowed("http://amp-api.music.apple.com/v1"));
        assert!(!api_host_allowed(
            "https://user:secret-token@amp-api.music.apple.com/v1"
        ));
        assert!(!api_host_allowed("https://evil.example/v1"));
        assert_eq!(
            resolve_redirect(
                "https://amp-api.music.apple.com/v1/catalog/us/songs/1",
                "/v1/catalog/us/songs/2"
            )
            .as_deref(),
            Some("https://amp-api.music.apple.com/v1/catalog/us/songs/2")
        );
        assert!(!https_no_userinfo("http://example.test/art.jpg"));
        assert!(!https_no_userinfo("https://user@example.test/art.jpg"));
        assert!(https_no_userinfo("https://example.test/art.jpg"));
    }

    #[test]
    fn merge_home_shelves_orders_recently_played_and_drops_heavy_rotation() {
        let make = |id: &str, title: &str| Shelf {
            id: id.into(),
            title: title.into(),
            items: Vec::new(),
        };
        let mut shelves = vec![
            make("top", "Top Picks for You"),
            make("rec-hr", "Heavy Rotation"),
            make("mfy", "Made for You"),
        ];
        merge_home_shelves(
            &mut shelves,
            Some(make("recently-played", "Recently Played")),
        );
        let titles: Vec<_> = shelves.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(
            titles,
            ["Top Picks for You", "Recently Played", "Made for You"]
        );

        let item = |id: &str| {
            Item::Album(Album {
                id: id.into(),
                ..Default::default()
            })
        };
        let mut stale = vec![
            make("mfy", "Made for You"),
            Shelf {
                items: vec![item("old")],
                ..make("rec-rp", "Recently Played")
            },
        ];
        merge_home_shelves(
            &mut stale,
            Some(Shelf {
                items: vec![item("new"), item("old")],
                ..make("recently-played", "Recently Played")
            }),
        );
        assert_eq!(stale.len(), 2);
        assert_eq!(
            stale[1].items.iter().map(Item::id).collect::<Vec<_>>(),
            ["new", "old"]
        );
        merge_home_shelves(&mut stale, None);
        assert_eq!(stale[1].items.len(), 2);

        let mut no_top = vec![make("mfy", "Made for You")];
        merge_home_shelves(
            &mut no_top,
            Some(make("recently-played", "Recently Played")),
        );
        assert_eq!(no_top[0].title, "Recently Played");
    }

    #[test]
    fn library_album_and_artist_ids_require_user_and_recent_types_cover_containers() {
        let signed_out = AppleMusic::new(Credentials::default());
        assert!(matches!(
            Catalog::album(&signed_out, "l.12345"),
            Err(lyra_core::Error::Unauthorized)
        ));
        assert!(matches!(
            Catalog::artist(&signed_out, "r.12345"),
            Err(lyra_core::Error::Unauthorized)
        ));
        for required in [
            "albums",
            "library-albums",
            "playlists",
            "library-playlists",
            "stations",
            "artists",
        ] {
            assert!(RECENTLY_PLAYED_TYPES.split(',').any(|t| t == required));
        }
        let mut rec = serde_json::json!({ "relationships": { "contents": { "next": "/v1/me/recommendations/1/contents?offset=10" } } });
        append_relationship(&mut rec, "contents", vec![serde_json::json!({"id": "1"})]);
        assert_eq!(
            rec.pointer("/relationships/contents/data")
                .and_then(serde_json::Value::as_array)
                .map(Vec::len),
            Some(1)
        );
    }

    #[test]
    fn expand_recommendation_enforces_budget_and_only_aborts_on_session_expired() {
        let mut tree = serde_json::json!({
            "id": "rec-root",
            "relationships": {
                "contents": { "data": [{ "id": "a0" }], "next": "/v1/me/recommendations/root/contents?offset=1" },
                "recommendations": {
                    "data": [
                        { "id": "rec-c1", "relationships": { "contents": { "data": [], "next": "/v1/me/recommendations/c1/contents?offset=1" } } },
                        { "id": "rec-c2", "relationships": { "contents": { "data": [], "next": "/v1/me/recommendations/c2/contents?offset=1" } } }
                    ],
                    "next": "/v1/me/recommendations/root/recs?offset=2"
                }
            }
        });
        let mut budget = 3;
        let mut calls = 0usize;
        expand_recommendation_with(&mut tree, 0, 2, &mut budget, &mut |url| {
            calls += 1;
            if url.contains("/root/contents") {
                Ok(serde_json::json!({ "data": [{ "id": "a1" }], "next": format!("/v1/me/recommendations/root/contents?offset={}", calls + 1) }))
            } else {
                Err(lyra_core::Error::Network("HTTP 500".into()))
            }
        })
        .unwrap();
        assert_eq!(calls, 3);
        assert_eq!(budget, 0);
        assert_eq!(
            tree.pointer("/relationships/contents/data")
                .and_then(serde_json::Value::as_array)
                .map(Vec::len),
            Some(3)
        );

        let mut expired_rec = serde_json::json!({ "id": "rec-exp", "relationships": { "contents": { "next": "/v1/me/recommendations/exp/contents?offset=1" } } });
        let mut budget = 4;
        assert!(matches!(
            expand_recommendation_with(&mut expired_rec, 0, 2, &mut budget, &mut |_| Err(
                lyra_core::Error::SessionExpired
            )),
            Err(lyra_core::Error::SessionExpired)
        ));
    }
}

#[cfg(test)]
mod lyric_fetch_tests {
    use super::*;

    fn page(json: &str) -> ApiPage<RawLyricsItem> {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn prefers_syllables_and_falls_back_on_empty_resources() {
        for has_syllables in [true, false] {
            let mut calls = Vec::new();
            let got = fetch_lyrics(|kind| {
                calls.push(kind.to_string());
                if kind == "syllable-lyrics" && !has_syllables {
                    return Ok(page(r#"{"data":[]}"#));
                }
                Ok(page(
                    r#"{"data":[{"attributes":{"ttml":"<p begin='0s'>Hello</p>"}}]}"#,
                ))
            })
            .unwrap();
            assert_eq!(got.lines[0].text, "Hello");
            assert_eq!(calls[0], "syllable-lyrics");
            assert_eq!(calls.len(), if has_syllables { 1 } else { 2 });
        }
    }

    #[test]
    fn a_syllable_server_error_still_tries_line_lyrics() {
        let mut calls = Vec::new();
        let got = fetch_lyrics(|kind| {
            calls.push(kind.to_string());
            if kind == "syllable-lyrics" {
                return Err(lyra_core::Error::Network("HTTP 500".into()));
            }
            Ok(page(
                r#"{"data":[{"attributes":{"ttml":"<p begin='0s'>Hello</p>"}}]}"#,
            ))
        })
        .unwrap();
        assert_eq!(got.lines[0].text, "Hello");
        assert_eq!(calls, ["syllable-lyrics", "lyrics"]);

        for err_msg in ["HTTP 429; retry after 30s", "connection reset"] {
            let mut calls = Vec::new();
            assert!(
                fetch_lyrics(|kind| {
                    calls.push(kind.to_string());
                    Err(lyra_core::Error::Network(err_msg.into()))
                })
                .is_err()
            );
            assert_eq!(calls, ["syllable-lyrics"]);
        }
    }
}

#[cfg(test)]
mod network_and_cache_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Condvar;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread;

    /// Makes a [`FakeAmp`] hold each request until enough of them have arrived, which only
    /// happens when they are sent at the same time.
    struct Overlap {
        arrived: Mutex<usize>,
        more: Condvar,
        /// For each request, how many must have arrived before it is answered.
        needed: &'static [usize],
    }

    impl Overlap {
        fn new(needed: &'static [usize]) -> Self {
            Self {
                arrived: Mutex::new(0),
                more: Condvar::new(),
                needed,
            }
        }

        fn reached(&self, seq: usize) -> bool {
            let needed = self.needed.get(seq).copied().unwrap_or(0);
            let mut arrived = self.arrived.lock().unwrap();
            *arrived += 1;
            self.more.notify_all();
            let wait = Duration::from_secs(5);
            let (_arrived, wait) = self
                .more
                .wait_timeout_while(arrived, wait, |n| *n < needed)
                .unwrap();
            !wait.timed_out()
        }
    }

    struct FakeAmp {
        base: String,
        port: u16,
        paths: Arc<Mutex<Vec<(String, String)>>>,
        stop: Arc<AtomicBool>,
        join: Option<thread::JoinHandle<()>>,
    }

    impl FakeAmp {
        fn start(
            handler: impl Fn(&str, &str, usize) -> Option<(u16, String)> + Send + Sync + 'static,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let paths = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let counter = Arc::new(AtomicUsize::new(0));
            let handler = Arc::new(handler);
            let (paths_bg, stop_bg) = (Arc::clone(&paths), Arc::clone(&stop));
            let join = thread::spawn(move || {
                while !stop_bg.load(Ordering::Relaxed) {
                    let Ok((stream, _)) = listener.accept() else {
                        break;
                    };
                    if stop_bg.load(Ordering::Relaxed) {
                        break;
                    }
                    let (handler, paths, counter) = (
                        Arc::clone(&handler),
                        Arc::clone(&paths_bg),
                        Arc::clone(&counter),
                    );
                    thread::spawn(move || {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let Some((method, target)) = read_req(&stream) else {
                            return;
                        };
                        let seq = counter.fetch_add(1, Ordering::SeqCst);
                        paths.lock().unwrap().push((method.clone(), target.clone()));
                        if let Some((status, body)) = handler(&method, &target, seq) {
                            write_resp(&stream, status, &body);
                        }
                    });
                }
            });
            Self {
                base: format!("http://127.0.0.1:{port}"),
                port,
                paths,
                stop,
                join: Some(join),
            }
        }

        fn count_matching(&self, needle: &str) -> usize {
            self.paths
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, p)| p.contains(needle))
                .count()
        }

        fn total_requests(&self) -> usize {
            self.paths.lock().unwrap().len()
        }
        fn clear_requests(&self) {
            self.paths.lock().unwrap().clear();
        }
    }

    impl Drop for FakeAmp {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            let _ = TcpStream::connect(("127.0.0.1", self.port));
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }

    fn read_req(mut stream: &TcpStream) -> Option<(String, String)> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut chunk).ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let head = String::from_utf8_lossy(&buf[..header_end]);
        let mut lines = head.lines();
        let mut parts = lines.next()?.split_whitespace();
        let (method, target) = (parts.next()?.to_string(), parts.next()?.to_string());
        let content_len: usize = lines
            .filter_map(|l| l.split_once(':'))
            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, v)| v.trim().parse().ok())
            .unwrap_or(0);
        let mut have = buf.len() - header_end;
        while have < content_len {
            let n = stream.read(&mut chunk).ok()?;
            if n == 0 {
                break;
            }
            have += n;
        }
        Some((method, target))
    }

    fn write_resp(mut stream: &TcpStream, status: u16, body: &str) {
        let resp = format!(
            "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.flush();
    }

    fn test_agent(recv_timeout: Duration) -> ureq::Agent {
        ureq::Agent::config_builder()
            .timeout_resolve(Some(Duration::from_secs(2)))
            .timeout_connect(Some(Duration::from_secs(2)))
            .timeout_recv_response(Some(recv_timeout))
            .timeout_global(Some(Duration::from_secs(5)))
            .https_only(false)
            .http_status_as_error(false)
            .max_redirects(0)
            .build()
            .into()
    }

    fn test_client(base: &str, storefront: &str) -> AppleMusic {
        AppleMusic::with_test_base(
            Credentials {
                developer_token: "eyJhbGciOiJFUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJBTVBXZWJQbGF5IiwiZXhwIjoxOTk5OTk5OTk5fQ.sig".into(),
                media_user_token: "mut-test".into(),
                storefront: storefront.into(),
            },
            base.to_string(),
            test_agent(Duration::from_secs(2)),
        )
    }

    #[test]
    fn account_storefront_caches_language_and_skips_second_storefront_request() {
        let (sf_json, genres_json) = (fixture("storefront.json"), fixture("genres.json"));
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/me/storefront") {
                Some((200, sf_json.clone()))
            } else if path.contains("/genres") {
                Some((200, genres_json.clone()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "");
        let genres = client.genres().unwrap();
        assert_eq!(genres.len(), 3);
        assert_eq!(server.count_matching("/v1/me/storefront"), 1);
        assert_eq!(server.count_matching("/v1/storefronts/"), 0);
        assert_eq!(server.count_matching("/v1/catalog/in/genres"), 1);
        assert_eq!(client.genres().unwrap(), genres);
        assert_eq!(server.total_requests(), 2);
    }

    #[test]
    fn browse_runs_in_parallel_and_genre_detail_reuses_cached_genre() {
        let (sf_json, genres_json, charts_json) = (
            fixture("storefront.json"),
            fixture("genres.json"),
            fixture("charts_genre.json"),
        );
        // The storefront comes first, then the genres and charts together.
        let overlap = Overlap::new(&[1, 3, 3]);
        let server = FakeAmp::start(move |_, path, seq| {
            if !overlap.reached(seq) {
                return Some((500, "{}".into()));
            }
            if path.starts_with("/v1/storefronts/") {
                return Some((200, sf_json.clone()));
            }
            if path.contains("/charts") {
                Some((200, charts_json.clone()))
            } else if path.contains("/genres") {
                Some((200, genres_json.clone()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();

        let home = client.browse().unwrap();
        assert_eq!(home.genres.len(), 3);
        assert!(!home.charts.is_empty());
        assert_eq!(server.total_requests(), 2);

        server.clear_requests();
        let pop = client.genre("14").unwrap();
        assert_eq!(pop.genre.name, "Pop");
        assert_eq!(server.count_matching("/genres/14"), 0);
        assert_eq!(server.count_matching("/charts"), 1);
        assert_eq!(server.total_requests(), 1);
    }

    #[test]
    fn catalog_requests_keep_song_play_params() {
        let server = FakeAmp::start(|_, path, _| {
            let name = match path.split('?').next()? {
                "/v1/storefronts/us" => "storefront.json",
                "/v1/catalog/us/artists/5468295" => "artist_views.json",
                "/v1/catalog/us/albums/697194953" => "album_views.json",
                "/v1/catalog/us/search" => "search.json",
                "/v1/catalog/us/charts" => "charts_genre.json",
                _ => return Some((404, "{}".into())),
            };
            Some((200, fixture(name)))
        });
        let client = test_client(&server.base, "us");
        assert!(client.artist("5468295").unwrap().top_songs[0].playable());
        assert!(client.album("697194953").unwrap().tracks[0].playable());
        assert!(client.search("Discovery").unwrap().songs[0].playable());
        client.charts_home().unwrap();

        for (_, path) in server.paths.lock().unwrap().iter() {
            let Some((_, query)) = path.split_once('?') else {
                continue;
            };
            for field in query.split('&') {
                if let Some(fields) = field
                    .strip_prefix("fields[songs]=")
                    .or_else(|| field.strip_prefix("fields%5Bsongs%5D="))
                {
                    assert!(
                        fields
                            .replace("%2C", ",")
                            .split(',')
                            .any(|f| f == "playParams"),
                        "{path}"
                    );
                }
            }
        }
    }

    #[test]
    fn artist_populates_more_by_cache_for_subsequent_album_opens() {
        let (sf_json, artist_json, album_json) = (
            fixture("storefront.json"),
            fixture("artist_views.json"),
            fixture("album_views.json"),
        );
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.contains("/artists/5468295") {
                Some((200, artist_json.clone()))
            } else if path.contains("/albums/697194953") {
                Some((200, album_json.clone()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();

        assert_eq!(client.artist("5468295").unwrap().id, "5468295");
        assert_eq!(server.count_matching("/artists/5468295"), 1);

        server.clear_requests();
        let album = client.album("697194953").unwrap();
        assert_eq!(album.title, "Discovery");
        assert!(
            album.tracks.iter().all(|t| t.popular),
            "cached artist top-songs should mark popular tracks on album without extra RTT"
        );
        assert_eq!(server.count_matching("/artists/5468295"), 0);
        assert_eq!(server.total_requests(), 1);
    }

    #[test]
    fn direct_album_open_marks_popular_tracks_via_artist_context_without_extra_rtt() {
        let (sf_json, artist_json, album_json) = (
            fixture("storefront.json"),
            fixture("artist_views.json"),
            fixture("album_views.json"),
        );
        let saw_top_songs_view = Arc::new(AtomicBool::new(false));
        let saw_bg = Arc::clone(&saw_top_songs_view);
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.contains("/artists/5468295") {
                if path.contains("top-songs") {
                    saw_bg.store(true, Ordering::SeqCst);
                }
                Some((200, artist_json.clone()))
            } else if path.contains("/albums/697194953") {
                Some((200, album_json.clone()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();

        let album = client.album("697194953").unwrap();
        assert!(saw_top_songs_view.load(Ordering::SeqCst));
        assert_eq!(server.count_matching("/albums/697194953"), 1);
        assert_eq!(server.count_matching("/artists/5468295"), 1);
        assert_eq!(server.total_requests(), 2);
        assert!(album.tracks[0].popular);
        assert!(album.tracks[1].popular);
    }

    #[test]
    fn home_and_made_for_you_share_recommendations_cache() {
        let (sf_json, recs_json) = (
            fixture("storefront.json"),
            fixture("recommendations_made_for_you.json"),
        );
        let playlists_json = serde_json::json!({
            "data": [{ "id": "p.replay", "type": "library-playlists", "attributes": { "name": "Replay 2025", "canEdit": false } }]
        })
        .to_string();
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.starts_with("/v1/me/recommendations") {
                Some((200, recs_json.clone()))
            } else if path.starts_with("/v1/me/library/playlists") {
                Some((200, playlists_json.clone()))
            } else {
                Some((200, r#"{"data":[]}"#.into()))
            }
        });
        let client = test_client(&server.base, "us");
        assert!(!client.home().unwrap().is_empty());
        assert_eq!(server.count_matching("/v1/me/recommendations"), 1);

        server.clear_requests();
        let mixes = client.made_for_you().unwrap();
        assert!(mixes.iter().any(|p| p.title == "Favourites Mix"));
        assert!(mixes.iter().any(|p| p.title == "Replay 2025"));
        assert_eq!(server.count_matching("/v1/me/recommendations"), 0);
        assert_eq!(server.count_matching("/v1/me/library/playlists"), 1);
    }

    #[test]
    fn radio_runs_requests_in_parallel_and_caches_station_genres() {
        let live_json = r#"{"data":[{"id":"ra.live","type":"stations","attributes":{"name":"AM1","isLive":true,"playParams":{"format":"stream"}}}]}"#;
        let personal_json = r#"{"data":[{"id":"ra.p","type":"stations","attributes":{"name":"My Station","isLive":false,"playParams":{"format":"tracks"}}}]}"#;
        let genres_json = r#"{"data":[{"id":"sg.1","type":"station-genres","attributes":{"name":"Pop"}},{"id":"sg.2","type":"station-genres","attributes":{"name":"Rock"}}]}"#;
        let genre_stations_json = r#"{"data":[{"id":"ra.g","type":"stations","attributes":{"name":"Genre Radio","isLive":false,"playParams":{"format":"tracks"}}}]}"#;
        let overlap = Overlap::new(&[4, 4, 4, 4, 6, 6]);
        let server = FakeAmp::start(move |_, path, seq| {
            if !overlap.reached(seq) {
                return Some((500, "{}".into()));
            }
            if path.contains("apple-music-live-radio") {
                Some((200, live_json.into()))
            } else if path.contains("personal") {
                Some((200, personal_json.into()))
            } else if path.contains("/recent/radio-stations") {
                Some((200, r#"{"data":[]}"#.into()))
            } else if path.contains("/station-genres/") {
                Some((200, genre_stations_json.into()))
            } else if path.contains("/station-genres") {
                Some((200, genres_json.into()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let radio = client.radio().unwrap();
        assert_eq!(radio.live.len(), 1);
        assert!(radio.personal.is_some());
        assert_eq!(radio.genres.len(), 2);
        assert_eq!(radio.genres[0].stations.len(), 1);
        assert_eq!(radio.genres[1].stations.len(), 1);
        assert_eq!(server.total_requests(), 6);

        server.clear_requests();
        assert_eq!(client.radio().unwrap().genres.len(), 2);
        assert_eq!(server.total_requests(), 3);
        assert_eq!(server.count_matching("station-genres"), 0);
    }

    #[test]
    fn post_endpoints_drop_session_on_401() {
        let server = FakeAmp::start(|_, _, _| Some((401, "{}".into())));
        for call in [
            |c: &AppleMusic| c.add_to_library(lyra_core::LibraryAdd::Song, "123"),
            |c: &AppleMusic| c.create_library_playlist("Test", None, &[]).map(|_| ()),
            |c: &AppleMusic| c.station_tracks("ra.1", 0).map(|_| ()),
            |c: &AppleMusic| c.add_favorite_song("123"),
        ] {
            let client = test_client(&server.base, "us");
            assert!(matches!(
                call(&client),
                Err(lyra_core::Error::SessionExpired)
            ));
            assert!(client.credentials().media_user_token.is_empty());
        }
    }

    #[test]
    fn a_late_401_leaves_the_next_account_signed_in() {
        let client: Arc<Mutex<Option<AppleMusic>>> = Arc::default();
        let shared = Arc::clone(&client);
        // The account changes while Apple answers the first request.
        let server = FakeAmp::start(move |_, _, seq| {
            if seq == 0 {
                let client = shared.lock().unwrap().clone().unwrap();
                let creds = Credentials {
                    media_user_token: "next-account".into(),
                    ..client.credentials()
                };
                client.set_credentials(creds);
            }
            Some((401, "{}".into()))
        });
        let old = test_client(&server.base, "us");
        *client.lock().unwrap() = Some(old.clone());
        let late = old.add_favorite_song("123");
        assert!(matches!(late, Err(lyra_core::Error::Other(_))), "{late:?}");
        assert_eq!(old.credentials().media_user_token, "next-account");

        // A refusal of the account that is signed in still ends it.
        let refused = old.add_favorite_song("123");
        assert!(matches!(refused, Err(lyra_core::Error::SessionExpired)));
        assert!(old.credentials().media_user_token.is_empty());
    }

    #[test]
    fn stalled_response_times_out_and_retries_successfully() {
        let (genres_json, sf_json) = (fixture("genres.json"), fixture("storefront.json"));
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                return Some((200, sf_json.clone()));
            }
            if hits_bg.fetch_add(1, Ordering::SeqCst) == 0 {
                thread::sleep(Duration::from_millis(600));
                return None;
            }
            Some((200, genres_json.clone()))
        });
        let client = AppleMusic::with_test_base(
            Credentials {
                developer_token: "eyJhbGciOiJFUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJBTVBXZWJQbGF5IiwiZXhwIjoxOTk5OTk5OTk5fQ.sig".into(),
                media_user_token: "mut-test".into(),
                storefront: "us".into(),
            },
            server.base.clone(),
            test_agent(Duration::from_millis(200)),
        );
        assert_eq!(client.genres().unwrap().len(), 3);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn home_requests_listen_now_hydrates_resources_and_keeps_top_picks_first() {
        let sf_json = fixture("storefront.json");
        let listen_now_json = serde_json::json!({
            "data": [
                { "id": "rec-top", "type": "personal-recommendation" },
                { "id": "rec-mfy", "type": "personal-recommendation" }
            ],
            "resources": {
                "personal-recommendation": {
                    "rec-top": {
                        "id": "rec-top", "type": "personal-recommendation",
                        "attributes": { "title": { "stringForDisplay": "Ausgewählt für dich" }, "display": { "kind": "MusicNotesHeroShelf" } },
                        "relationships": { "contents": { "data": [{ "id": "100", "type": "albums" }, { "id": "pl.mix", "type": "playlists" }] } }
                    },
                    "rec-mfy": {
                        "id": "rec-mfy", "type": "personal-recommendation",
                        "attributes": { "title": { "stringForDisplay": "Made for You" } },
                        "relationships": { "contents": { "data": [{ "id": "pl.mix", "type": "playlists" }] } }
                    }
                },
                "albums": { "100": { "id": "100", "type": "albums", "attributes": { "name": "Discovery", "artistName": "Daft Punk" } } },
                "playlists": { "pl.mix": { "id": "pl.mix", "type": "playlists", "attributes": { "name": "Favorites Mix", "curatorName": "Apple Music" } } }
            }
        })
        .to_string();
        let recent_json = serde_json::json!({
            "data": [{ "id": "200", "type": "albums", "attributes": { "name": "Cross", "artistName": "Justice" } }]
        })
        .to_string();
        let seen = Arc::new(AtomicBool::new(false));
        let seen_bg = Arc::clone(&seen);
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.starts_with("/v1/me/recommendations") {
                if path.contains("name=listen-now") && path.contains("MusicNotesHeroShelf") {
                    seen_bg.store(true, Ordering::SeqCst);
                }
                Some((200, listen_now_json.clone()))
            } else if path.starts_with("/v1/me/recent/played") {
                Some((200, recent_json.clone()))
            } else {
                Some((200, r#"{"data":[]}"#.into()))
            }
        });
        let client = test_client(&server.base, "us");
        let shelves = client.home().unwrap();
        assert!(seen.load(Ordering::SeqCst));
        let titles: Vec<_> = shelves.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(
            titles,
            ["Ausgewählt für dich", "Recently Played", "Made for You"]
        );
        assert_eq!(shelves[0].items.len(), 2);
    }

    #[test]
    fn home_falls_back_to_plain_recommendations_when_listen_now_fails() {
        let (sf_json, plain_json) = (
            fixture("storefront.json"),
            fixture("recommendations_made_for_you.json"),
        );
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.starts_with("/v1/me/recommendations") {
                if path.contains("name=listen-now") {
                    Some((400, "{}".into()))
                } else {
                    Some((200, plain_json.clone()))
                }
            } else {
                Some((200, r#"{"data":[]}"#.into()))
            }
        });
        let client = test_client(&server.base, "us");
        assert!(
            client
                .home()
                .unwrap()
                .iter()
                .any(|s| s.title == "Made for You")
        );
        assert_eq!(server.count_matching("/v1/me/recommendations"), 2);

        let expired_server = FakeAmp::start(|_, path, _| {
            if path.starts_with("/v1/me/recommendations") {
                Some((401, "{}".into()))
            } else {
                Some((200, r#"{"data":[]}"#.into()))
            }
        });
        let expired_client = test_client(&expired_server.base, "us");
        assert!(matches!(
            expired_client.home(),
            Err(lyra_core::Error::SessionExpired)
        ));
        assert_eq!(expired_server.count_matching("/v1/me/recommendations"), 1);
    }

    #[test]
    fn missing_page_query_forwards_only_absent_non_offset_params() {
        let query = [
            ("limit", "100"),
            ("offset", "0"),
            ("include[library-songs]", "catalog,albums"),
            ("fields[library-albums]", "dateAdded"),
            ("sort", "-dateAdded"),
        ];
        let missing = missing_page_query(
            "https://amp-api.music.apple.com/v1/me/library/songs?offset=100",
            &query,
        );
        assert_eq!(
            missing,
            vec![
                ("limit", "100"),
                ("include[library-songs]", "catalog,albums"),
                ("fields[library-albums]", "dateAdded"),
                ("sort", "-dateAdded"),
            ]
        );
        let already = missing_page_query(
            "https://amp-api.music.apple.com/v1/me/library/songs?offset=100&limit=100&include%5Blibrary-songs%5D=catalog%2Calbums&sort=-dateAdded",
            &query,
        );
        assert_eq!(already, vec![("fields[library-albums]", "dateAdded")]);
    }

    #[test]
    fn library_songs_requests_date_added_sort_and_preserves_params_across_pages() {
        let page1 = serde_json::json!({
            "data": [{
                "id": "i.newest",
                "type": "library-songs",
                "attributes": {
                    "name": "Zebra",
                    "artistName": "Artist A",
                    "albumName": "Album New",
                    "playParams": { "id": "i.newest", "catalogId": "9001" }
                },
                "relationships": {
                    "albums": {
                        "data": [{
                            "id": "l.new",
                            "type": "library-albums",
                            "attributes": { "dateAdded": "2026-04-01T12:00:00Z" }
                        }]
                    }
                }
            }],
            "next": "/v1/me/library/songs?offset=100"
        })
        .to_string();
        let page2 = serde_json::json!({
            "data": [{
                "id": "i.oldest",
                "type": "library-songs",
                "attributes": {
                    "name": "Alpha",
                    "artistName": "Artist B",
                    "albumName": "Album Old",
                    "playParams": { "id": "i.oldest", "catalogId": "9002" }
                },
                "relationships": {
                    "albums": {
                        "data": [{
                            "id": "l.old",
                            "type": "library-albums",
                            "attributes": { "dateAdded": "2023-01-15T08:00:00Z" }
                        }]
                    }
                }
            }]
        })
        .to_string();
        let server = FakeAmp::start(move |_, path, _| {
            if !path.starts_with("/v1/me/library/songs") {
                return Some((404, "{}".into()));
            }
            if path.contains("offset=100") {
                Some((200, page2.clone()))
            } else {
                Some((200, page1.clone()))
            }
        });
        let client = test_client(&server.base, "us");
        let tracks = client.library_songs(0).unwrap();
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].id, "9001");
        assert_eq!(
            tracks[0].date_added.as_deref(),
            Some("2026-04-01T12:00:00Z")
        );
        assert_eq!(tracks[0].album_id, None);
        assert_eq!(tracks[1].id, "9002");
        assert_eq!(
            tracks[1].date_added.as_deref(),
            Some("2023-01-15T08:00:00Z")
        );
        assert_eq!(tracks[1].album_id, None);

        let recorded: Vec<String> = server
            .paths
            .lock()
            .unwrap()
            .iter()
            .map(|(_, p)| p.clone())
            .collect();
        assert_eq!(recorded.len(), 2);
        for req_path in &recorded {
            assert!(req_path.contains("sort=-dateAdded"), "{req_path}");
            assert!(req_path.contains("limit=100"), "{req_path}");
            assert!(
                req_path.contains("include%5Blibrary-songs%5D=catalog%2Calbums")
                    || req_path.contains("include[library-songs]=catalog,albums"),
                "{req_path}"
            );
            assert!(
                req_path.contains("fields%5Blibrary-albums%5D=dateAdded")
                    || req_path.contains("fields[library-albums]=dateAdded"),
                "{req_path}"
            );
        }
        assert!(recorded[0].contains("offset=0"), "{}", recorded[0]);
        assert!(recorded[1].contains("offset=100"), "{}", recorded[1]);
        assert_eq!(
            recorded[1].matches("offset=").count(),
            1,
            "next page must not duplicate offset: {}",
            recorded[1]
        );

        // By the page: each arrives on its own, and refusing one skips the pages after it.
        let mut pages = Vec::new();
        client
            .library_songs_paged(&mut |page| {
                pages.push(page.into_iter().map(|t| t.id).collect::<Vec<_>>());
                true
            })
            .unwrap();
        assert_eq!(pages, [["9001"], ["9002"]]);
        assert_eq!(server.count_matching("/v1/me/library/songs"), 4);
        client.library_songs_paged(&mut |_| false).unwrap();
        assert_eq!(server.count_matching("/v1/me/library/songs"), 5);
    }

    #[test]
    fn a_library_of_more_than_4100_songs_loads_to_the_end() {
        let server = FakeAmp::start(|_, path, _| {
            let offset: usize = path
                .split("offset=")
                .nth(1)?
                .split('&')
                .next()?
                .parse()
                .ok()?;
            let mut page = serde_json::json!({ "data": [{
                "id": format!("i.{offset}"),
                "type": "library-songs",
                "attributes": {
                    "name": "Song",
                    "artistName": "Artist",
                    "playParams": { "id": format!("i.{offset}"), "catalogId": offset.to_string() }
                }
            }] });
            if offset < 4_900 {
                page["next"] = format!("/v1/me/library/songs?offset={}", offset + 100).into();
            }
            Some((200, page.to_string()))
        });
        let client = test_client(&server.base, "us");
        assert_eq!(client.library_songs(0).unwrap().len(), 50);
    }

    #[test]
    fn many_songs_load_in_one_request_per_hundred() {
        let server = FakeAmp::start(|_, path, _| {
            let ids = path
                .split("ids=")
                .nth(1)
                .unwrap()
                .split('&')
                .next()
                .unwrap();
            let library = path.starts_with("/v1/me/library/songs");
            let data: Vec<_> = ids
                .replace("%2C", ",")
                .split(',')
                .map(|id| {
                    serde_json::json!({
                        "id": id,
                        "type": if library { "library-songs" } else { "songs" },
                        "attributes": { "name": id, "artistName": "A", "playParams": { "id": id } }
                    })
                })
                .collect();
            Some((200, serde_json::json!({ "data": data }).to_string()))
        });
        let client = test_client(&server.base, "us");
        let mut ids: Vec<String> = (1000..1150).map(|n| n.to_string()).collect();
        ids.push("i.upload".into());
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let songs = client.songs(&ids).unwrap();
        assert_eq!(songs.iter().map(|t| &*t.id).collect::<Vec<_>>(), ids);
        assert_eq!(server.count_matching("/v1/catalog/us/songs?"), 2);
        assert_eq!(server.count_matching("/v1/me/library/songs?"), 1);
    }

    #[test]
    fn library_songs_falls_back_cleanly_on_http_400() {
        let body = serde_json::json!({
            "data": [{
                "id": "i.song1",
                "type": "library-songs",
                "attributes": {
                    "name": "Fallback Track",
                    "artistName": "Artist",
                    "playParams": { "id": "i.song1", "catalogId": "555" }
                },
                "relationships": {
                    "albums": {
                        "data": [{
                            "id": "l.alb",
                            "type": "library-albums",
                            "attributes": { "dateAdded": "2025-07-01T00:00:00Z" }
                        }]
                    }
                }
            }]
        })
        .to_string();

        // Reject sort=-dateAdded with 400 -> falls back to include[library-songs]=catalog,albums
        let body_a = body.clone();
        let server_a = FakeAmp::start(move |_, path, _| {
            if path.contains("sort=-dateAdded") {
                Some((400, "{}".into()))
            } else {
                Some((200, body_a.clone()))
            }
        });
        let client_a = test_client(&server_a.base, "us");
        let tracks_a = client_a.library_songs(0).unwrap();
        assert_eq!(tracks_a.len(), 1);
        assert_eq!(tracks_a[0].id, "555");
        assert_eq!(
            tracks_a[0].date_added.as_deref(),
            Some("2025-07-01T00:00:00Z")
        );
        assert_eq!(server_a.count_matching("/v1/me/library/songs"), 2);

        // Reject typed include too -> falls back to plain include=catalog
        let body_b = body;
        let server_b = FakeAmp::start(move |_, path, _| {
            if path.contains("include=catalog") {
                Some((200, body_b.clone()))
            } else {
                Some((400, "{}".into()))
            }
        });
        let client_b = test_client(&server_b.base, "us");
        let tracks_b = client_b.library_songs(0).unwrap();
        assert_eq!(tracks_b.len(), 1);
        assert_eq!(tracks_b[0].id, "555");
        assert_eq!(server_b.count_matching("/v1/me/library/songs"), 3);

        // 401 SessionExpired must NOT retry fallback queries
        let server_401 = FakeAmp::start(|_, _, _| Some((401, "{}".into())));
        let client_401 = test_client(&server_401.base, "us");
        assert!(matches!(
            client_401.library_songs(0),
            Err(lyra_core::Error::SessionExpired)
        ));
        assert_eq!(server_401.count_matching("/v1/me/library/songs"), 1);
    }

    #[test]
    fn artist_top_songs_fetches_paginated_view_dedupes_populates_artist_id_and_caches() {
        let sf_json = fixture("storefront.json");
        let make_song = |id: &str, title: &str, with_artist_rel: bool| {
            let mut obj = serde_json::json!({
                "id": id,
                "type": "songs",
                "attributes": {
                    "name": title,
                    "artistName": "Daft Punk",
                    "albumName": "Discovery",
                    "durationInMillis": 210_000,
                    "playParams": { "id": id, "kind": "song" }
                }
            });
            if with_artist_rel {
                obj["relationships"] = serde_json::json!({
                    "artists": { "data": [{ "id": "5468295", "type": "artists" }] }
                });
            }
            obj
        };
        let page1 = serde_json::json!({
            "data": (0..30)
                .map(|i| make_song(&format!("s{i}"), &format!("Song {i}"), i == 0))
                .collect::<Vec<_>>(),
            "next": "/v1/catalog/us/artists/5468295/view/top-songs?offset=30"
        })
        .to_string();
        let mut page2_items = vec![make_song("s0", "Song 0 Duplicate", false)];
        page2_items
            .extend((30..55).map(|i| make_song(&format!("s{i}"), &format!("Song {i}"), false)));
        let page2 = serde_json::json!({
            "data": page2_items,
            "next": "/v1/catalog/us/artists/5468295/view/top-songs?offset=60"
        })
        .to_string();

        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.starts_with("/v1/catalog/us/artists/5468295/view/top-songs") {
                if path.contains("offset=30") {
                    Some((200, page2.clone()))
                } else {
                    Some((200, page1.clone()))
                }
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();

        let tracks = client.artist_top_songs("5468295").unwrap();
        assert_eq!(tracks.len(), ARTIST_TOP_SONGS_TRACK_LIMIT);
        assert_eq!(tracks[0].id, "s0");
        assert_eq!(tracks[29].id, "s29");
        assert_eq!(tracks[30].id, "s30");
        assert_eq!(tracks[49].id, "s49");
        assert!(
            tracks
                .iter()
                .all(|t| t.artist_id.as_deref() == Some("5468295"))
        );
        assert!(
            tracks
                .iter()
                .all(|t| t.source == Some(lyra_core::PlaySource::Artist) && t.popular)
        );
        // Should stop after page 2 once 50 tracks are collected (never requesting offset=60).
        assert_eq!(server.count_matching("/view/top-songs"), 2);
        let reqs: Vec<String> = server
            .paths
            .lock()
            .unwrap()
            .iter()
            .map(|(_, p)| p.clone())
            .collect();
        assert!(reqs.iter().all(|p| p.contains("limit=30")), "{reqs:?}");
        assert!(!reqs.iter().any(|p| p.contains("offset=60")), "{reqs:?}");

        // Second call hits in-memory cache with zero HTTP requests.
        server.clear_requests();
        let cached = client.artist_top_songs("5468295").unwrap();
        assert_eq!(cached, tracks);
        assert_eq!(server.total_requests(), 0);
    }

    #[test]
    fn artist_top_songs_handles_empty_library_ids_and_errors_gracefully() {
        let sf_json = fixture("storefront.json");
        let fail_first = Arc::new(AtomicBool::new(true));
        let fail_bg = Arc::clone(&fail_first);
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.starts_with("/v1/catalog/us/artists/empty-artist/view/top-songs") {
                Some((200, r#"{"data":[]}"#.into()))
            } else if path.starts_with("/v1/catalog/us/artists/flaky-artist/view/top-songs") {
                if fail_bg.swap(false, Ordering::SeqCst) {
                    Some((500, "{}".into()))
                } else {
                    Some((200, r#"{"data":[]}"#.into()))
                }
            } else if path.starts_with("/v1/catalog/us/artists/expired-artist/view/top-songs") {
                Some((401, "{}".into()))
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();

        // Library artist IDs and blank IDs return empty without making HTTP requests.
        assert!(client.artist_top_songs("r.12345").unwrap().is_empty());
        assert!(client.artist_top_songs("   ").unwrap().is_empty());
        assert_eq!(server.total_requests(), 0);

        // Empty data response succeeds and is cached.
        assert!(client.artist_top_songs("empty-artist").unwrap().is_empty());
        assert_eq!(server.count_matching("/empty-artist/view/top-songs"), 1);
        assert!(client.artist_top_songs("empty-artist").unwrap().is_empty());
        assert_eq!(server.count_matching("/empty-artist/view/top-songs"), 1);

        // Error response is surfaced and NOT cached so retry succeeds.
        forbid_retries_on_this_thread();
        assert!(client.artist_top_songs("flaky-artist").is_err());
        assert!(client.artist_top_songs("flaky-artist").unwrap().is_empty());
        assert_eq!(server.count_matching("/flaky-artist/view/top-songs"), 2);

        // 401 drops user session cleanly.
        assert!(matches!(
            client.artist_top_songs("expired-artist"),
            Err(lyra_core::Error::SessionExpired)
        ));
        assert!(client.credentials().media_user_token.is_empty());
    }

    #[test]
    fn artist_top_songs_does_not_cache_partial_results_when_subsequent_page_fails() {
        let sf_json = fixture("storefront.json");
        let make_song = |id: &str, title: &str| {
            serde_json::json!({
                "id": id,
                "type": "songs",
                "attributes": {
                    "name": title,
                    "artistName": "Daft Punk",
                    "albumName": "Discovery",
                    "durationInMillis": 210_000,
                    "playParams": { "id": id, "kind": "song" }
                }
            })
        };
        let page1 = serde_json::json!({
            "data": (0..30)
                .map(|i| make_song(&format!("p{i}"), &format!("Song {i}")))
                .collect::<Vec<_>>(),
            "next": "/v1/catalog/us/artists/partial-artist/view/top-songs?offset=30"
        })
        .to_string();
        let page2 = serde_json::json!({
            "data": (30..50)
                .map(|i| make_song(&format!("p{i}"), &format!("Song {i}")))
                .collect::<Vec<_>>()
        })
        .to_string();

        let fail_page2 = Arc::new(AtomicBool::new(true));
        let fail_page2_bg = Arc::clone(&fail_page2);
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.starts_with("/v1/catalog/us/artists/partial-artist/view/top-songs") {
                if path.contains("offset=30") {
                    if fail_page2_bg.swap(false, Ordering::SeqCst) {
                        Some((500, "{}".into()))
                    } else {
                        Some((200, page2.clone()))
                    }
                } else {
                    Some((200, page1.clone()))
                }
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();
        forbid_retries_on_this_thread();

        // Page 2 fails -> error is returned and partial page-1 tracks are NOT cached.
        assert!(client.artist_top_songs("partial-artist").is_err());

        // Subsequent call re-fetches both pages and returns all 50 tracks.
        let tracks = client.artist_top_songs("partial-artist").unwrap();
        assert_eq!(tracks.len(), 50);
        assert_eq!(tracks[0].id, "p0");
        assert_eq!(tracks[49].id, "p49");

        // Now that all pages succeeded, the complete list is cached.
        server.clear_requests();
        let cached = client.artist_top_songs("partial-artist").unwrap();
        assert_eq!(cached.len(), 50);
        assert_eq!(server.total_requests(), 0);
    }

    #[test]
    fn lyrics_cache_stores_not_found_negatively_without_caching_transient_errors() {
        let sf_json = fixture("storefront.json");
        let flaky_fail = Arc::new(AtomicBool::new(true));
        let flaky_bg = Arc::clone(&flaky_fail);
        let server = FakeAmp::start(move |_, path, _| {
            if path.starts_with("/v1/storefronts/") {
                Some((200, sf_json.clone()))
            } else if path.contains("/songs/missing-track/") {
                Some((404, "{}".into()))
            } else if path.contains("/songs/half-track/syllable") {
                Some((500, "{}".into()))
            } else if path.contains("/songs/flaky-track/") {
                if flaky_bg.load(Ordering::SeqCst) {
                    Some((500, "{}".into()))
                } else {
                    Some((
                        200,
                        r#"{"data":[{"attributes":{"ttml":"<p begin='0s'>Recovered</p>"}}]}"#
                            .into(),
                    ))
                }
            } else {
                Some((404, "{}".into()))
            }
        });
        let client = test_client(&server.base, "us");
        let _ = client.locale_tag().unwrap();
        server.clear_requests();
        forbid_retries_on_this_thread();

        // First lookup tries syllable-lyrics then lyrics -> 404 -> cached negatively.
        assert!(matches!(
            client.lyrics("missing-track"),
            Err(lyra_core::Error::NotFound)
        ));
        assert_eq!(server.count_matching("/songs/missing-track/"), 2);

        // Second lookup hits negative cache with ZERO HTTP requests.
        server.clear_requests();
        assert!(matches!(
            client.lyrics("missing-track"),
            Err(lyra_core::Error::NotFound)
        ));
        assert_eq!(server.total_requests(), 0);

        // One 404 after a failed request does not prove that there are no lyrics.
        for _ in 0..2 {
            server.clear_requests();
            assert!(matches!(
                client.lyrics("half-track"),
                Err(lyra_core::Error::NotFound)
            ));
            assert_eq!(server.count_matching("/songs/half-track/"), 2);
        }

        // Transient 500 error is returned and NOT negatively cached, so retry succeeds & caches.
        assert!(matches!(
            client.lyrics("flaky-track"),
            Err(lyra_core::Error::Network(_))
        ));
        flaky_fail.store(false, Ordering::SeqCst);
        let recovered = client.lyrics("flaky-track").unwrap();
        assert_eq!(recovered.lines[0].text, "Recovered");
        server.clear_requests();
        assert_eq!(
            client.lyrics("flaky-track").unwrap().lines[0].text,
            "Recovered"
        );
        assert_eq!(server.total_requests(), 0);
    }
}
