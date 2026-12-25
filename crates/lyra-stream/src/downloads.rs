//! User-pinned media has its own store and lifetime. It contains no decrypted
//! FairPlay samples or FairPlay key material. HLS is stored in its parsed form,
//! while unencrypted personal library uploads (`i.*`) are stored as verified
//! plain audio files playable with zero network and no DRM.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{SystemTime, UNIX_EPOCH},
};

use lyra_core::{
    Artwork,
    downloads::{Collection, Pin, Progress},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

use crate::{
    Error, Result,
    cache::{asset_url, atomic_write, digest, hex_digest},
    catalog::Song,
    fmp4,
    hls::{self, CbcsMedia, Master},
    media::Source,
    stream::{Selected, Track},
};

const MEDIA: &str = "media.mp4";
const PLAIN_MEDIA: &str = "media.audio";
const LEASES_FILE: &str = "leases.json";
/// Upper bound on a pinned unencrypted library upload (matches `library::MAX_FILE_BYTES`).
const MAX_PLAIN_BYTES: u64 = 2 << 30;
/// How long a key kept for a download is relied on. Apple's library does not say when one
/// expires; this is a conservative guess.
pub const OFFLINE_LEASE_TTL_SECS: u64 = 4 * 60 * 60;
/// Maximum tolerated backward wall-clock skew when evaluating cached lease timestamps.
const MAX_CLOCK_SKEW_SECS: u64 = 300;

/// Offline playback readiness of a pinned track at a given timestamp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OfflineStatus {
    /// Unencrypted uploaded/library file on disk: plays with zero network and no DRM.
    Ready,
    /// FairPlay-protected catalog track whose key was kept within [`OFFLINE_LEASE_TTL_SECS`].
    LeaseCached {
        cached_at_unix: u64,
        expires_in_secs: u64,
    },
    /// FairPlay-protected catalog track with no cached key lease (or an expired lease);
    /// requires a brief online connection to authorize playback.
    NeedsOnlineKey,
}

impl OfflineStatus {
    pub fn is_playable_offline(self) -> bool {
        matches!(self, Self::Ready | Self::LeaseCached { .. })
    }
}

/// Per-track offline DRM lease metadata stored in `leases.json`.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct LeaseEntry {
    pub requires_drm: bool,
    /// When the track's keys were kept. Up to 0.6.5 this was recorded under the field's own
    /// name without keeping any, so those times do not count.
    #[serde(rename = "offline_keys_kept_at_unix")]
    pub offline_lease_cached_at_unix: Option<u64>,
}

impl LeaseEntry {
    pub fn status_at(&self, now_unix: u64) -> OfflineStatus {
        if !self.requires_drm {
            return OfflineStatus::Ready;
        }
        let Some(cached_at_unix) = self.offline_lease_cached_at_unix else {
            return OfflineStatus::NeedsOnlineKey;
        };
        if cached_at_unix > now_unix.saturating_add(MAX_CLOCK_SKEW_SECS) {
            return OfflineStatus::NeedsOnlineKey;
        }
        let age = now_unix.saturating_sub(cached_at_unix);
        if age < OFFLINE_LEASE_TTL_SECS {
            OfflineStatus::LeaseCached {
                cached_at_unix,
                expires_in_secs: OFFLINE_LEASE_TTL_SECS - age,
            }
        } else {
            OfflineStatus::NeedsOnlineKey
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct LeaseIndex {
    #[serde(default)]
    entries: BTreeMap<String, LeaseEntry>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
    #[cfg(unix)]
    ino: u64,
}

fn file_stamp(meta: &fs::Metadata) -> FileStamp {
    FileStamp {
        modified: meta.modified().ok(),
        len: meta.len(),
        #[cfg(unix)]
        ino: std::os::unix::fs::MetadataExt::ino(meta),
    }
}

type IndexCache = HashMap<PathBuf, (FileStamp, HashSet<String>)>;

fn lock_index_cache() -> std::sync::MutexGuard<'static, IndexCache> {
    static CACHE: OnceLock<Mutex<IndexCache>> = OnceLock::new();
    CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn store_index_cache(
    path: PathBuf,
    stamp: FileStamp,
    index: &[Collection],
    check_id: Option<&str>,
) -> bool {
    let ids: HashSet<String> = index
        .iter()
        .flat_map(|c| c.tracks.iter().map(|song| song.id.clone()))
        .collect();
    let found = check_id.is_some_and(|id| ids.contains(id));
    let mut cache = lock_index_cache();
    if cache.len() >= 8 && !cache.contains_key(&path) {
        cache.clear();
    }
    cache.insert(path, (stamp, ids));
    found
}

fn default_requires_drm() -> bool {
    true
}

#[derive(Deserialize, Serialize)]
struct Receipt {
    song: Song,
    variant: Selected,
    #[serde(default)]
    master: Option<Master>,
    #[serde(default)]
    media: Option<CbcsMedia>,
    #[serde(default)]
    filename: Option<String>,
    #[serde(default = "default_requires_drm")]
    requires_drm: bool,
    bytes: u64,
    checksum: String,
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(unix)]
fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let meta = fs::metadata(dir)?;
    if (meta.permissions().mode() & 0o777) != 0o700 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)
}

fn atomic_write_private(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let parent = path.parent().expect("path has a parent");
    ensure_private_dir(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    write(temp.as_file_mut())?;
    temp.as_file().sync_all()?;
    lyra_core::persist(temp, path)?;
    crate::folder::sync(parent)?;
    Ok(())
}

#[derive(Clone, Debug)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn system() -> Result<Self> {
        let root = dirs::data_dir()
            .ok_or_else(|| Error::Unavailable("The downloads folder is unavailable.".into()))?
            .join("lyra/downloads");
        Ok(Self { root })
    }

    pub fn in_dir(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn list(&self) -> Result<Vec<Collection>> {
        let path = self.root.join("collections.json");
        match File::open(path) {
            Ok(file) => read_json(file),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e.into()),
        }
    }

    fn write_index(&self, index: &[Collection]) -> Result<()> {
        let path = self.root.join("collections.json");
        atomic_write(&path, |file| write_json(file, index))?;
        match fs::metadata(&path) {
            Ok(meta) => {
                store_index_cache(path, file_stamp(&meta), index, None);
            }
            Err(_) => {
                lock_index_cache().remove(&path);
            }
        }
        Ok(())
    }

    fn read_leases(&self) -> LeaseIndex {
        let path = self.root.join(LEASES_FILE);
        match File::open(path) {
            Ok(file) => read_json(file).unwrap_or_default(),
            Err(_) => LeaseIndex::default(),
        }
    }

    fn write_leases(&self, leases: &LeaseIndex) -> Result<()> {
        let path = self.root.join(LEASES_FILE);
        atomic_write_private(&path, |file| write_json(file, leases))?;
        Ok(())
    }

    fn lock_changes(&self) -> Result<File> {
        ensure_private_dir(&self.root)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.root.join(".lock"))?;
        lock.try_lock()
            .map_err(|_| Error::Unavailable("Another download operation is running.".into()))?;
        Ok(lock)
    }

    /// Short-lived lock exclusively protecting `leases.json` read-modify-write cycles so
    /// concurrent lease refreshes / evictions never fail or get dropped while a long download
    /// holds `.lock`.
    fn lock_leases(&self) -> Result<File> {
        ensure_private_dir(&self.root)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.root.join(".leases.lock"))?;
        lock.lock()?;
        Ok(lock)
    }

    fn update_leases(&self, mutate: impl FnOnce(&mut LeaseIndex) -> bool) -> Result<()> {
        let _lock = self.lock_leases()?;
        let mut leases = self.read_leases();
        if mutate(&mut leases) {
            self.write_leases(&leases)?;
        }
        Ok(())
    }

    fn pack(&self, id: &str) -> PathBuf {
        self.root.join("songs").join(digest(id.as_bytes()))
    }

    fn artwork_path(&self, art: &Artwork) -> PathBuf {
        self.root
            .join("artwork")
            .join(digest(art.url_template.as_bytes()))
    }

    pub fn artwork(&self, template: &str) -> Option<Vec<u8>> {
        fs::read(self.root.join("artwork").join(digest(template.as_bytes()))).ok()
    }

    pub fn contains(&self, id: &str) -> bool {
        let path = self.root.join("collections.json");
        let Ok(meta) = fs::metadata(&path) else {
            lock_index_cache().remove(&path);
            return false;
        };
        let stamp = file_stamp(&meta);
        if let Some((cached, ids)) = lock_index_cache().get(&path)
            && *cached == stamp
            && stamp.modified.is_some()
        {
            return ids.contains(id);
        }
        let Ok(list) = self.list() else {
            return false;
        };
        store_index_cache(path, stamp, &list, Some(id))
    }

    pub fn track(&self, id: &str) -> Result<Option<Track>> {
        if !self.contains(id) {
            return Ok(None);
        }
        let track = load_pack(&self.pack(id)).map_err(|_| {
            Error::Unavailable("This download is damaged. Remove it and download it again.".into())
        })?;
        Ok(Some(track))
    }

    /// Records or updates offline DRM lease metadata for `id` in `leases.json`.
    pub fn record_lease(&self, id: &str, requires_drm: bool, lease_cached: bool) -> Result<()> {
        let cached_at = (requires_drm && lease_cached).then(now_unix_secs);
        self.record_lease_at(id, requires_drm, cached_at)
    }

    /// Like [`Self::record_lease`], using an explicit Unix timestamp for deterministic tests.
    pub fn record_lease_at(
        &self,
        id: &str,
        requires_drm: bool,
        cached_at_unix: Option<u64>,
    ) -> Result<()> {
        let id = id.to_owned();
        self.update_leases(|leases| {
            leases.entries.insert(
                id,
                LeaseEntry {
                    requires_drm,
                    offline_lease_cached_at_unix: requires_drm.then_some(cached_at_unix).flatten(),
                },
            );
            true
        })
    }

    /// Clears cached FairPlay lease timestamps for all DRM tracks (when the keys kept
    /// for them were cleared). Unencrypted library tracks stay `Ready`.
    pub fn clear_drm_leases(&self) -> Result<()> {
        let path = self.root.join(LEASES_FILE);
        if !path.is_file() {
            return Ok(());
        }
        self.update_leases(|leases| {
            let mut changed = false;
            for entry in leases.entries.values_mut() {
                if entry.requires_drm && entry.offline_lease_cached_at_unix.is_some() {
                    entry.offline_lease_cached_at_unix = None;
                    changed = true;
                }
            }
            changed
        })
    }

    /// Evaluates offline playback readiness for `id` right now.
    pub fn offline_status(&self, id: &str) -> OfflineStatus {
        self.offline_status_at(id, now_unix_secs())
    }

    /// Evaluates offline playback readiness for `id` at `now_unix` seconds since Unix epoch.
    pub fn offline_status_at(&self, id: &str, now_unix: u64) -> OfflineStatus {
        let leases = self.read_leases();
        self.status_from_index(&leases, id, now_unix)
    }

    /// Batch offline readiness for every pinned track currently listed in `collections.json`.
    pub fn offline_statuses(&self) -> HashMap<String, OfflineStatus> {
        self.offline_statuses_at(now_unix_secs())
    }

    /// Batch offline readiness evaluated at `now_unix` seconds since Unix epoch.
    pub fn offline_statuses_at(&self, now_unix: u64) -> HashMap<String, OfflineStatus> {
        let leases = self.read_leases();
        let Ok(collections) = self.list() else {
            return HashMap::new();
        };
        let mut out = HashMap::new();
        for c in collections {
            for track in c.tracks {
                out.entry(track.id.clone())
                    .or_insert_with(|| self.status_from_index(&leases, &track.id, now_unix));
            }
        }
        out
    }

    /// The pinned FairPlay tracks no key is kept for, in no particular order.
    pub fn without_keys(&self) -> Vec<String> {
        let leases = self.read_leases();
        let kept = |id: &String| {
            let entry = leases.entries.get(id);
            entry.is_some_and(|e| e.offline_lease_cached_at_unix.is_some())
        };
        self.offline_statuses()
            .into_iter()
            .filter(|(id, status)| *status == OfflineStatus::NeedsOnlineKey && !kept(id))
            .map(|(id, _)| id)
            .collect()
    }

    /// True if at least one pinned FairPlay track has a non-expired cached key lease.
    pub fn has_fresh_drm_lease(&self) -> bool {
        self.has_fresh_drm_lease_at(now_unix_secs())
    }

    pub fn has_fresh_drm_lease_at(&self, now_unix: u64) -> bool {
        self.read_leases()
            .entries
            .values()
            .any(|entry| matches!(entry.status_at(now_unix), OfflineStatus::LeaseCached { .. }))
    }

    fn status_from_index(&self, leases: &LeaseIndex, id: &str, now_unix: u64) -> OfflineStatus {
        if let Some(entry) = leases.entries.get(id) {
            return entry.status_at(now_unix);
        }
        // Fallback for packs written before `leases.json` existed: inspect receipt metadata only.
        match read_receipt(&self.pack(id)) {
            Ok(receipt)
                if !receipt.requires_drm || matches!(receipt.variant, Selected::File { .. }) =>
            {
                OfflineStatus::Ready
            }
            _ => OfflineStatus::NeedsOnlineKey,
        }
    }

    /// Publish each completed song into the collection. Retrying a collection reuses
    /// its completed packs and fetches only tracks that are still missing.
    pub fn pin(
        &self,
        agent: &ureq::Agent,
        collection: Collection,
        resolve: impl FnMut(&str) -> Result<(Track, Option<Master>)>,
        fetch_art: impl FnMut(&Artwork) -> Option<Vec<u8>>,
        progress: impl FnMut(Progress),
    ) -> Result<()> {
        self.pin_with_lease(agent, collection, resolve, fetch_art, progress, |_| None)
    }

    /// Like [`Self::pin`], invoking `warm_lease` for each pinned FairPlay catalog track so
    /// the caller can keep its keys while online and return when the oldest was made
    /// (`Some(unix_secs)`) to stamp in `leases.json`.
    pub fn pin_with_lease(
        &self,
        agent: &ureq::Agent,
        collection: Collection,
        mut resolve: impl FnMut(&str) -> Result<(Track, Option<Master>)>,
        mut fetch_art: impl FnMut(&Artwork) -> Option<Vec<u8>>,
        mut progress: impl FnMut(Progress),
        mut warm_lease: impl FnMut(&Track) -> Option<u64>,
    ) -> Result<()> {
        let _lock = self.lock_changes()?;
        let mut index = self.list()?;
        self.prune_store(&index);
        let Collection {
            pin,
            title,
            artwork,
            tracks,
            ..
        } = collection;
        let expected = tracks.len();
        if expected == 0 {
            return Err(Error::Unavailable(
                "There are no downloadable songs here.".into(),
            ));
        }
        let is_collection = pin.kind != lyra_core::downloads::Kind::Song;
        let mut pinned = index
            .iter()
            .find(|c| c.pin == pin)
            .cloned()
            .unwrap_or_else(|| Collection {
                pin: pin.clone(),
                title: title.clone(),
                artwork: artwork.clone(),
                tracks: Vec::new(),
                expected,
            });
        pinned.title = title;
        pinned.artwork = artwork;
        pinned.expected = expected;
        if let Some(art) = &pinned.artwork {
            self.save_art(art, &mut fetch_art);
        }

        // Build the visible order from the original album or playlist, including repeats.
        pinned.tracks.clear();
        let mut skipped = 0usize;
        let mut first_unavailable: Option<Error> = None;
        for (done, song) in tracks.into_iter().enumerate() {
            progress(Progress {
                done,
                songs: expected,
                ..Progress::default()
            });
            if is_collection && !song.playable() {
                log::warn!(
                    "skipping unavailable song {} while downloading {:?} {}",
                    song.id,
                    pin.kind,
                    pin.id
                );
                skipped += 1;
                pinned.expected = expected.saturating_sub(skipped);
                continue;
            }
            if let Some(art) = &song.artwork {
                self.save_art(art, &mut fetch_art);
            }
            let target = self.pack(&song.id);
            let pinned_track = match load_pack(&target) {
                Ok(existing) => existing,
                Err(_) => {
                    let (mut track, master) = match resolve(&song.id) {
                        Ok(resolved) => resolved,
                        Err(e @ Error::SongUnavailable(_)) if is_collection => {
                            log::warn!(
                                "skipping unavailable song {} while downloading {:?} {}: {e}",
                                song.id,
                                pin.kind,
                                pin.id
                            );
                            first_unavailable.get_or_insert(e);
                            skipped += 1;
                            pinned.expected = expected.saturating_sub(skipped);
                            continue;
                        }
                        Err(e) => return Err(e),
                    };
                    fill_song_metadata(&mut track.song, &song);
                    save_pack(agent, &target, track, master, |bytes, total| {
                        progress(Progress {
                            done,
                            songs: expected,
                            bytes,
                            total,
                        });
                    })?;
                    load_pack(&target)?
                }
            };
            let requires_drm = !pinned_track.is_library_file();
            let now = now_unix_secs();
            let existing_fresh = if requires_drm {
                let leases = self.read_leases();
                leases
                    .entries
                    .get(&song.id)
                    .filter(|e| matches!(e.status_at(now), OfflineStatus::LeaseCached { .. }))
                    .and_then(|e| e.offline_lease_cached_at_unix)
            } else {
                None
            };
            let cached_at = if !requires_drm {
                None
            } else if existing_fresh.is_some() {
                existing_fresh
            } else {
                warm_lease(&pinned_track)
            };
            let song_id = song.id.clone();
            self.update_leases(|leases| {
                // Keep any fresher timestamp written concurrently while warming/downloading.
                let final_ts = if requires_drm {
                    let prev = leases
                        .entries
                        .get(&song_id)
                        .and_then(|e| e.offline_lease_cached_at_unix);
                    match (prev, cached_at) {
                        (Some(a), Some(b)) => Some(a.max(b)),
                        (a, b) => a.or(b),
                    }
                } else {
                    None
                };
                leases.entries.insert(
                    song_id,
                    LeaseEntry {
                        requires_drm,
                        offline_lease_cached_at_unix: final_ts,
                    },
                );
                true
            })?;

            pinned.tracks.push(song);
            // Keep the existing index until at least as much of this collection is ready.
            if let Some(existing) = index.iter_mut().find(|c| c.pin == pin) {
                if pinned.tracks.len() < existing.tracks.len()
                    && pinned.tracks.len() != pinned.expected
                {
                    continue;
                }
                existing.clone_from(&pinned);
            } else {
                index.push(pinned.clone());
            }
            self.write_index(&index)?;
        }
        if pinned.tracks.is_empty() {
            return Err(first_unavailable.unwrap_or_else(|| {
                Error::Unavailable("There are no downloadable songs here.".into())
            }));
        }
        if skipped > 0 {
            pinned.expected = pinned.tracks.len();
            if let Some(existing) = index.iter_mut().find(|c| c.pin == pin) {
                existing.clone_from(&pinned);
            } else {
                index.push(pinned);
            }
            self.write_index(&index)?;
        }
        progress(Progress {
            done: expected,
            songs: expected,
            ..Progress::default()
        });
        self.prune_store(&index);
        Ok(())
    }

    pub fn remove(&self, pin: &Pin) -> Result<()> {
        let _lock = self.lock_changes()?;
        let mut index = self.list()?;
        index.retain(|collection| &collection.pin != pin);
        self.write_index(&index)?;
        self.prune_store(&index);
        Ok(())
    }

    fn save_art(&self, artwork: &Artwork, fetch: &mut impl FnMut(&Artwork) -> Option<Vec<u8>>) {
        let path = self.artwork_path(artwork);
        if !path.is_file()
            && !artwork.url_template.is_empty()
            && let Some(bytes) = fetch(artwork)
            && let Some(parent) = path.parent()
            && fs::create_dir_all(parent).is_ok()
        {
            let _ = atomic_write(&path, |file| file.write_all(&bytes));
        }
    }

    fn prune_store(&self, index: &[Collection]) {
        let mut songs = HashSet::new();
        let mut song_ids = HashSet::new();
        let mut artwork = HashSet::new();
        for c in index {
            if let Some(art) = &c.artwork {
                artwork.insert(self.artwork_path(art));
            }
            for track in &c.tracks {
                songs.insert(self.pack(&track.id));
                song_ids.insert(track.id.clone());
                if let Some(art) = &track.artwork {
                    artwork.insert(self.artwork_path(art));
                }
            }
        }
        remove_unreferenced(&self.root.join("songs"), &songs);
        remove_unreferenced(&self.root.join("artwork"), &artwork);
        if self.root.join(LEASES_FILE).is_file() {
            let _ = self.update_leases(|leases| {
                let before = leases.entries.len();
                leases.entries.retain(|id, _| song_ids.contains(id));
                leases.entries.len() != before
            });
        }
    }
}

fn fill_song_metadata(song: &mut Song, meta: &lyra_core::Track) {
    if song.id.is_empty() {
        song.id = meta.id.clone();
    }
    if song.name.is_empty() {
        song.name = meta.title.clone();
    }
    if song.artist.is_empty() {
        song.artist = meta.artist.clone();
    }
    if song.album.is_empty() {
        song.album = meta.album.clone();
    }
    if song.duration_ms == 0 {
        song.duration_ms = meta.duration_ms;
    }
}

fn remove_unreferenced(dir: &Path, keep: &HashSet<PathBuf>) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !keep.contains(&path) {
                let _ = if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    fs::remove_dir_all(path)
                } else {
                    fs::remove_file(path)
                };
            }
        }
    }
}

fn save_pack(
    agent: &ureq::Agent,
    target: &Path,
    track: Track,
    master: Option<Master>,
    progress: impl FnMut(u64, u64),
) -> Result<()> {
    if track.is_library_file() {
        save_plain_pack(agent, target, track, progress)
    } else {
        let master = master.ok_or_else(|| {
            Error::Unavailable("Missing master playlist for catalog download.".into())
        })?;
        save_stream_pack(agent, target, track, master, progress)
    }
}

fn save_plain_pack(
    agent: &ureq::Agent,
    target: &Path,
    track: Track,
    mut progress: impl FnMut(u64, u64),
) -> Result<()> {
    let Selected::File { url } = &track.variant else {
        return Err(Error::Unavailable(
            "Expected an unencrypted library file.".into(),
        ));
    };
    let dir = target.parent().expect("song pack has a parent");
    fs::create_dir_all(dir)?;
    let staging = tempfile::tempdir_in(dir)?;
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(staging.path().join(PLAIN_MEDIA))?;
    let source = Source::new(url.clone(), 1, true)?;
    let mut offset = 0u64;
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; 64 << 10];
    let mut known_total: Option<u64> = None;
    loop {
        let mut piece = crate::retry("download library file", || {
            if offset == 0 {
                source.open_file_range(agent, 0, u64::MAX, true, false)
            } else {
                source.open_file_range(agent, offset, known_total.unwrap_or(u64::MAX), false, false)
            }
        })?;
        if let Some(total) = piece.total {
            if total == 0 || total > MAX_PLAIN_BYTES {
                return Err(Error::Unavailable(
                    "Uploaded song has an unusable file size.".into(),
                ));
            }
            if known_total.is_some_and(|prior| prior != total) {
                return Err(Error::Http(
                    "download has no consistent media length".into(),
                ));
            }
            known_total = Some(total);
        }
        // If the server ignored Range on a retry and resent the full file, restart cleanly.
        if piece.whole_file && offset > 0 {
            file.seek(SeekFrom::Start(0))?;
            file.set_len(0)?;
            hash = Sha256::new();
            offset = 0;
        }
        let mut failures = 0u32;
        loop {
            let n = match piece.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    failures += 1;
                    if failures == 3 {
                        return Err(e.into());
                    }
                    drop(piece);
                    piece = crate::retry("resume library file download", || {
                        source.open_file_range(
                            agent,
                            offset,
                            known_total.unwrap_or(u64::MAX),
                            false,
                            false,
                        )
                    })?;
                    if piece.whole_file && offset > 0 {
                        file.seek(SeekFrom::Start(0))?;
                        file.set_len(0)?;
                        hash = Sha256::new();
                        offset = 0;
                    }
                    continue;
                }
            };
            offset = offset
                .checked_add(n as u64)
                .filter(|&len| len <= MAX_PLAIN_BYTES)
                .ok_or_else(|| Error::Unavailable("Uploaded song exceeds maximum size.".into()))?;
            file.write_all(&buf[..n])?;
            hash.update(&buf[..n]);
            progress(offset, known_total.unwrap_or(offset));
        }
        match known_total {
            Some(total) if offset == total => break,
            Some(_) => continue,
            None if offset > 0 => break,
            None => {
                return Err(Error::Unavailable(
                    "Uploaded song download was empty.".into(),
                ));
            }
        }
    }
    file.sync_all()?;
    // Windows renames no folder that has an open file in it.
    drop(file);
    let mut song = track.song;
    song.enhanced_hls = None;
    let receipt = Receipt {
        song,
        variant: Selected::File {
            url: sanitized_url(url),
        },
        master: None,
        media: None,
        filename: Some(PLAIN_MEDIA.to_owned()),
        requires_drm: false,
        bytes: offset,
        checksum: hex_digest(hash.finalize().as_slice()),
    };
    atomic_write(&staging.path().join("song.json"), |file| {
        write_json(file, &receipt)
    })?;
    if target.is_dir() {
        fs::remove_dir_all(target)?;
    }
    fs::rename(staging.path(), target)?;
    crate::folder::sync(dir)?;
    Ok(())
}

fn save_stream_pack(
    agent: &ureq::Agent,
    target: &Path,
    track: Track,
    mut master: Master,
    mut progress: impl FnMut(u64, u64),
) -> Result<()> {
    let dir = target.parent().expect("song pack has a parent");
    fs::create_dir_all(dir)?;
    let staging = tempfile::tempdir_in(dir)?;
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(staging.path().join(MEDIA))?;
    let Some((media, codec)) = track.media.as_ref().zip(track.codec()) else {
        return Err(Error::Unavailable(
            "Only catalog streams support downloads.".into(),
        ));
    };
    if !media.key_uris.iter().any(|key| hls::is_fairplay_key(key)) {
        return Err(Error::Unavailable(
            "This rendition has no FairPlay key.".into(),
        ));
    }
    let source = Source::media(media)?;
    let mut offset = 0;
    let mut hash = Sha256::new();
    let mut buf = vec![0; 64 << 10];
    let mut known_total = None;
    loop {
        let mut piece = crate::retry("download range request", || {
            source.open(agent, offset, None)
        })?;
        let total = piece
            .total
            .filter(|total| *total != 0 && known_total.is_none_or(|prior| prior == *total))
            .ok_or_else(|| Error::Http("download has no consistent media length".into()))?;
        known_total = Some(total);
        let mut failures = 0;
        loop {
            let n = match piece.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    failures += 1;
                    if failures == 3 {
                        return Err(e.into());
                    }
                    drop(piece);
                    piece =
                        crate::retry("resume download range", || source.open(agent, offset, None))?;
                    if piece.total != Some(total) {
                        return Err(Error::Http("download length changed while resuming".into()));
                    }
                    continue;
                }
            };
            file.write_all(&buf[..n])?;
            hash.update(&buf[..n]);
            offset += n as u64;
            progress(offset, total);
        }
        if offset == total {
            break;
        }
    }
    file.rewind()?;
    let (_, init) = fmp4::Reader::new(&mut file)?;
    if init.tenc.is_none() || init.codec != codec.fourcc() {
        return Err(Error::Unavailable(
            "This download is not a supported encrypted rendition.".into(),
        ));
    }
    file.sync_all()?;
    // Windows renames no folder that has an open file in it.
    drop(file);
    let Track {
        mut song,
        mut variant,
        media,
        ..
    } = track;
    let mut media = media.expect("checked stream media");
    song.enhanced_hls = None;
    for entry in &mut master.variants {
        entry.url = sanitized_url(&entry.url);
    }
    match &mut variant {
        Selected::Atmos(a) => a.url = sanitized_url(&a.url),
        Selected::Alac(a) => a.url = sanitized_url(&a.url),
        Selected::Aac(a) => a.url = sanitized_url(&a.url),
        Selected::File { .. } => unreachable!("checked stream codec"),
    }
    media.file_url = sanitized_url(&media.file_url);
    let receipt = Receipt {
        song,
        variant,
        master: Some(master),
        media: Some(media),
        filename: Some(MEDIA.to_owned()),
        requires_drm: true,
        bytes: offset,
        checksum: hex_digest(hash.finalize().as_slice()),
    };
    atomic_write(&staging.path().join("song.json"), |file| {
        write_json(file, &receipt)
    })?;
    if target.is_dir() {
        fs::remove_dir_all(target)?;
    }
    fs::rename(staging.path(), target)?;
    crate::folder::sync(dir)?;
    Ok(())
}

fn sanitized_url(url: &str) -> String {
    asset_url(url)
        .map(|mut safe| {
            // Offline playback never opens these URLs. No query or credentials need to survive.
            safe.set_query(None);
            safe.into()
        })
        .unwrap_or_default()
}

fn read_receipt(path: &Path) -> Result<Receipt> {
    read_json(File::open(path.join("song.json"))?)
}

fn verify_file_checksum(mut file: File, expected_len: u64, expected_hex: &str) -> Result<()> {
    if file.metadata()?.len() != expected_len {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
    }
    let mut hash = Sha256::new();
    let mut buffer = [0; 64 << 10];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    if hex_digest(hash.finalize().as_slice()) != expected_hex {
        return Err(io::Error::other("checksum mismatch").into());
    }
    Ok(())
}

fn load_pack(path: &Path) -> Result<Track> {
    let receipt = read_receipt(path)?;
    if matches!(receipt.variant, Selected::File { .. }) {
        let filename = receipt.filename.as_deref().unwrap_or(PLAIN_MEDIA);
        if filename != PLAIN_MEDIA && filename != MEDIA {
            return Err(
                io::Error::new(io::ErrorKind::InvalidData, "invalid media filename").into(),
            );
        }
        if receipt.bytes == 0 || receipt.bytes > MAX_PLAIN_BYTES {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
        }
        let media_path = path.join(filename);
        let file = File::open(&media_path)?;
        verify_file_checksum(file, receipt.bytes, &receipt.checksum)?;
        let url: String = Url::from_file_path(&media_path)
            .map_err(|_| io::Error::other("invalid download path"))?
            .into();
        return Ok(Track {
            song: receipt.song,
            variant: Selected::File { url },
            media: None,
            aac: None,
        });
    }

    let Some(mut media) = receipt.media else {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "missing stream metadata").into());
    };
    let media_path = path.join(MEDIA);
    let file = File::open(&media_path)?;
    if receipt.variant.codec().is_none()
        || media.key_uris.len() != media.ranges.len()
        || !media.key_uris.iter().any(|key| hls::is_fairplay_key(key))
        || media.durations.len() != media.ranges.len()
        || receipt.bytes < crate::media::expected_minimum(&media)?
    {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
    }
    verify_file_checksum(file, receipt.bytes, &receipt.checksum)?;
    media.file_url = Url::from_file_path(media_path)
        .map_err(|_| io::Error::other("invalid download path"))?
        .into();
    Ok(Track {
        song: receipt.song,
        variant: receipt.variant,
        media: Some(media),
        // A download plays as it was saved: no lighter rendition to fall back to.
        aac: None,
    })
}

fn read_json<T: serde::de::DeserializeOwned>(file: File) -> Result<T> {
    serde_json::from_reader(io::BufReader::new(file))
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid download metadata").into())
}

fn write_json<T: Serialize + ?Sized>(file: &mut File, value: &T) -> io::Result<()> {
    serde_json::to_writer(file, value).map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hls::{AacVariant, PREFETCH_KEY};
    use lyra_core::downloads::Kind;

    fn fixture() -> (tempfile::TempDir, Store, lyra_core::Track) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store {
            root: dir.path().to_owned(),
        };
        let core = lyra_core::Track {
            id: "42".into(),
            title: "Song".into(),
            ..Default::default()
        };
        let pack = store.pack("42");
        fs::create_dir_all(&pack).unwrap();
        let bytes = b"encrypted media fixture";
        fs::write(pack.join(MEDIA), bytes).unwrap();
        let receipt = Receipt {
            song: Song {
                id: "42".into(),
                name: "Song".into(),
                artist: String::new(),
                album: String::new(),
                duration_ms: 4000,
                enhanced_hls: None,
                audio_traits: Vec::new(),
            },
            variant: Selected::Aac(AacVariant {
                url: "https://example.com/media.m3u8".into(),
                bitrate_kbps: 256,
            }),
            master: Some(Master {
                variants: Vec::new(),
            }),
            media: Some(CbcsMedia {
                file_url: "https://example.com/media.mp4".into(),
                key_uris: vec![PREFETCH_KEY.into()],
                durations: vec![4.0],
                ranges: vec![(0, bytes.len() as u64)],
                init_range: None,
            }),
            filename: Some(MEDIA.into()),
            requires_drm: true,
            bytes: bytes.len() as u64,
            checksum: digest(bytes),
        };
        atomic_write(&pack.join("song.json"), |file| write_json(file, &receipt)).unwrap();
        (dir, store, core)
    }

    fn collection(kind: Kind, id: &str, songs: Vec<lyra_core::Track>) -> Collection {
        Collection {
            pin: Pin {
                kind,
                id: id.into(),
            },
            title: "A title".into(),
            artwork: None,
            expected: songs.len(),
            tracks: songs,
        }
    }

    #[test]
    fn shared_pins_survive_reopen_and_remove_only_unreferenced_media() {
        let (_dir, store, song) = fixture();
        let single = collection(Kind::Song, &song.id, vec![song.clone()]);
        store.write_index(std::slice::from_ref(&single)).unwrap();
        let playlist = collection(Kind::Playlist, "p.1", vec![song.clone(), song]);
        let mut status = Progress::default();
        store
            .pin(
                &crate::agent(),
                playlist.clone(),
                |_| panic!("already pinned"),
                |_| panic!("no artwork"),
                |p| status = p,
            )
            .unwrap();

        let reopened = Store {
            root: store.root.clone(),
        };
        let groups = reopened.list().unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[1].tracks.len(), 2);
        assert!(groups.iter().all(Collection::complete));
        assert_eq!(status.done, 2);
        assert!(reopened.contains("42") && !reopened.contains("99"));
        assert!(reopened.track("42").unwrap().unwrap().is_downloaded());
        reopened.remove(&single.pin).unwrap();
        assert!(reopened.contains("42"));
        assert!(reopened.track("42").unwrap().is_some());
        reopened.remove(&playlist.pin).unwrap();
        assert!(!reopened.contains("42"));
        assert!(!reopened.pack("42").exists());
        assert!(reopened.list().unwrap().is_empty());
    }

    #[test]
    fn interrupted_collection_keeps_completed_tracks_but_corrupt_packs_cannot_play() {
        let (_dir, store, song) = fixture();
        let single = collection(Kind::Song, "42", vec![song.clone()]);
        store.write_index(std::slice::from_ref(&single)).unwrap();
        let other = lyra_core::Track {
            id: "43".into(),
            ..song.clone()
        };
        let album = collection(Kind::Album, "100", vec![song, other]);
        let result = store.pin(
            &crate::agent(),
            album,
            |_| Err(Error::Unavailable("fixture stopped".into())),
            |_| None,
            |_| {},
        );
        assert!(result.is_err());
        let saved = store.list().unwrap();
        assert_eq!(saved[1].tracks.len(), 1);
        assert!(!saved[1].complete());
        let path = store.pack("42").join(MEDIA);
        let mut bytes = fs::read(&path).unwrap();
        bytes[0] ^= 1;
        fs::write(path, bytes).unwrap();
        assert!(store.track("42").is_err());
    }

    #[test]
    fn unencrypted_library_upload_pins_verifies_sha256_and_cleans_up_on_remove() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::in_dir(dir.path().join("downloads"));
        let source_path = dir.path().join("upload-source.m4a");
        let audio_bytes = b"ftypM4A unencrypted personal library audio bytes";
        fs::write(&source_path, audio_bytes).unwrap();
        let source_url: String = Url::from_file_path(&source_path).unwrap().into();

        let uploaded = lyra_core::Track {
            id: "i.AbCd1234".into(),
            title: "Demo Tape".into(),
            artist: "Home Studio".into(),
            album: "Demos".into(),
            duration_ms: 185_000,
            artwork: Some(Artwork {
                url_template: "https://example.test/demo/{w}x{h}.jpg".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let pin_group = collection(Kind::Song, &uploaded.id, vec![uploaded.clone()]);
        let art_bytes = b"fake-jpeg-cover";
        store
            .pin(
                &crate::agent(),
                pin_group.clone(),
                |id| {
                    assert_eq!(id, "i.AbCd1234");
                    Ok((
                        Track {
                            song: Song {
                                id: id.to_owned(),
                                name: String::new(),
                                artist: String::new(),
                                album: String::new(),
                                duration_ms: 0,
                                enhanced_hls: None,
                                audio_traits: Vec::new(),
                            },
                            variant: Selected::File {
                                url: source_url.clone(),
                            },
                            media: None,
                            aac: None,
                        },
                        None,
                    ))
                },
                |_| Some(art_bytes.to_vec()),
                |_| {},
            )
            .unwrap();

        // Remove the original source so reading proves zero reliance on the source or network.
        fs::remove_file(&source_path).unwrap();

        let loaded = store.track("i.AbCd1234").unwrap().unwrap();
        assert!(loaded.is_library_file());
        assert!(loaded.is_downloaded());
        assert_eq!(loaded.song.name, "Demo Tape");
        assert_eq!(loaded.song.artist, "Home Studio");
        assert_eq!(loaded.song.duration_ms, 185_000);
        let local_path = loaded.local_file_path().expect("local file path");
        assert_eq!(fs::read(&local_path).unwrap(), audio_bytes);
        assert_eq!(
            store
                .artwork("https://example.test/demo/{w}x{h}.jpg")
                .as_deref(),
            Some(art_bytes.as_slice())
        );
        assert_eq!(store.offline_status("i.AbCd1234"), OfflineStatus::Ready);

        // Corrupting the stored plain file fails SHA-256 verification on read.
        let mut tampered = fs::read(&local_path).unwrap();
        tampered[0] ^= 0xff;
        fs::write(&local_path, &tampered).unwrap();
        assert!(store.track("i.AbCd1234").is_err());

        // Removing the pin deletes both the pack, artwork, and lease metadata.
        store.remove(&pin_group.pin).unwrap();
        assert!(!store.contains("i.AbCd1234"));
        assert!(!store.pack("i.AbCd1234").exists());
        assert!(
            store
                .artwork("https://example.test/demo/{w}x{h}.jpg")
                .is_none()
        );
        assert!(store.read_leases().entries.is_empty());
    }

    #[test]
    fn offline_lease_status_persists_with_private_modes_and_computes_expiry() {
        let (_dir, store, song) = fixture();
        let single = collection(Kind::Song, "42", vec![song]);
        store.write_index(std::slice::from_ref(&single)).unwrap();

        // Legacy receipt without leases.json reports NeedsOnlineKey.
        assert_eq!(
            store.offline_status_at("42", 1_000),
            OfflineStatus::NeedsOnlineKey
        );
        assert!(!store.has_fresh_drm_lease_at(1_000));

        // Record a cached FairPlay lease at t=1000 and an unencrypted track.
        store.record_lease_at("42", true, Some(1_000)).unwrap();
        store.record_lease_at("i.Upload1", false, None).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&store.root).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(store.root.join(LEASES_FILE))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }

        // Fresh 1 hour later: LeaseCached with remaining TTL.
        assert_eq!(
            store.offline_status_at("42", 1_000 + 3_600),
            OfflineStatus::LeaseCached {
                cached_at_unix: 1_000,
                expires_in_secs: OFFLINE_LEASE_TTL_SECS - 3_600,
            }
        );
        assert!(store.has_fresh_drm_lease_at(1_000 + 3_600));
        assert_eq!(
            store.offline_status_at("i.Upload1", 1_000 + 1_000_000),
            OfflineStatus::Ready
        );

        // At and past OFFLINE_LEASE_TTL_SECS: expired -> NeedsOnlineKey.
        assert_eq!(
            store.offline_status_at("42", 1_000 + OFFLINE_LEASE_TTL_SECS),
            OfflineStatus::NeedsOnlineKey
        );
        assert!(!store.has_fresh_drm_lease_at(1_000 + OFFLINE_LEASE_TTL_SECS));

        // Clearing DRM leases drops cached timestamps for DRM tracks while preserving unencrypted Ready.
        store.clear_drm_leases().unwrap();
        assert_eq!(
            store.offline_status_at("42", 1_000 + 10),
            OfflineStatus::NeedsOnlineKey
        );
        assert_eq!(
            store.offline_status_at("i.Upload1", 1_000 + 10),
            OfflineStatus::Ready
        );
    }

    #[test]
    fn pin_with_lease_warms_drm_tracks_and_marks_uploads_ready_without_warming() {
        let (_dir, store, catalog_song) = fixture();
        let existing = collection(Kind::Song, "42", vec![catalog_song.clone()]);
        store.write_index(std::slice::from_ref(&existing)).unwrap();
        let src_dir = tempfile::tempdir().unwrap();
        let src = src_dir.path().join("plain.mp3");
        fs::write(&src, b"ID3 plain mp3 data").unwrap();
        let src_url: String = Url::from_file_path(&src).unwrap().into();

        let upload_song = lyra_core::Track {
            id: "i.Plain1".into(),
            title: "Plain".into(),
            duration_ms: 90_000,
            ..Default::default()
        };
        let mixed = collection(
            Kind::Playlist,
            "p.mix",
            vec![catalog_song.clone(), upload_song.clone()],
        );
        let mut warmed_ids = Vec::new();
        store
            .pin_with_lease(
                &crate::agent(),
                mixed,
                |id| {
                    assert_eq!(id, "i.Plain1");
                    Ok((
                        Track {
                            song: Song {
                                id: id.to_owned(),
                                name: String::new(),
                                artist: String::new(),
                                album: String::new(),
                                duration_ms: 0,
                                enhanced_hls: None,
                                audio_traits: Vec::new(),
                            },
                            variant: Selected::File {
                                url: src_url.clone(),
                            },
                            media: None,
                            aac: None,
                        },
                        None,
                    ))
                },
                |_| None,
                |_| {},
                |track| {
                    warmed_ids.push(track.song.id.clone());
                    Some(now_unix_secs())
                },
            )
            .unwrap();

        assert_eq!(warmed_ids, vec!["42".to_string()]);
        let statuses = store.offline_statuses();
        assert_eq!(statuses.get("i.Plain1"), Some(&OfflineStatus::Ready));
        assert!(matches!(
            statuses.get("42"),
            Some(OfflineStatus::LeaseCached { .. })
        ));
    }

    #[test]
    fn collection_download_skips_individual_unavailable_songs_instead_of_aborting() {
        let (_dir, store, existing_song) = fixture();
        let single = collection(Kind::Song, "42", vec![existing_song.clone()]);
        store.write_index(std::slice::from_ref(&single)).unwrap();
        let src_dir = tempfile::tempdir().unwrap();
        let src = src_dir.path().join("track3.mp3");
        fs::write(&src, b"ID3 track 3 bytes").unwrap();
        let src_url: String = Url::from_file_path(&src).unwrap().into();

        let unavailable_meta = lyra_core::Track {
            id: "404-meta".into(),
            title: "Delisted".into(),
            availability: lyra_core::Availability::Unavailable,
            ..Default::default()
        };
        let unavailable_catalog = lyra_core::Track {
            id: "404-catalog".into(),
            title: "Region Locked".into(),
            ..Default::default()
        };
        let upload_song = lyra_core::Track {
            id: "i.Available3".into(),
            title: "Available 3".into(),
            duration_ms: 60_000,
            ..Default::default()
        };
        let album = collection(
            Kind::Album,
            "alb-partial",
            vec![
                existing_song.clone(),
                unavailable_meta,
                unavailable_catalog,
                upload_song.clone(),
            ],
        );

        store
            .pin(
                &crate::agent(),
                album,
                |id| {
                    if id == "404-catalog" {
                        return Err(Error::SongUnavailable(id.to_owned()));
                    }
                    assert_eq!(id, "i.Available3");
                    Ok((
                        Track {
                            song: Song {
                                id: id.to_owned(),
                                name: String::new(),
                                artist: String::new(),
                                album: String::new(),
                                duration_ms: 0,
                                enhanced_hls: None,
                                audio_traits: Vec::new(),
                            },
                            variant: Selected::File {
                                url: src_url.clone(),
                            },
                            media: None,
                            aac: None,
                        },
                        None,
                    ))
                },
                |_| None,
                |_| {},
            )
            .expect("album download should skip unavailable songs and complete");

        let saved = store.list().unwrap();
        assert_eq!(saved.len(), 2);
        let saved_album = saved.iter().find(|c| c.pin.id == "alb-partial").unwrap();
        assert_eq!(saved_album.tracks.len(), 2);
        assert_eq!(saved_album.expected, 2);
        assert!(saved_album.complete());
        assert_eq!(saved_album.tracks[0].id, "42");
        assert_eq!(saved_album.tracks[1].id, "i.Available3");

        // A single-song download that is unavailable still returns SongUnavailable.
        let single_missing = collection(
            Kind::Song,
            "404-single",
            vec![lyra_core::Track {
                id: "404-single".into(),
                ..Default::default()
            }],
        );
        assert!(matches!(
            store.pin(
                &crate::agent(),
                single_missing,
                |id| Err(Error::SongUnavailable(id.to_owned())),
                |_| None,
                |_| {},
            ),
            Err(Error::SongUnavailable(_))
        ));
    }

    #[test]
    fn lease_updates_are_decoupled_from_long_download_lock() {
        let (_dir, store, _song) = fixture();
        // Hold the main download `.lock` (simulating a long-running album download).
        let _download_guard = store.lock_changes().unwrap();
        // Concurrent second download lock still fails fast.
        assert!(store.lock_changes().is_err());

        // Lease updates and DRM lease clears MUST still succeed immediately!
        store.record_lease_at("42", true, Some(5_000)).unwrap();
        assert_eq!(
            store.offline_status_at("42", 5_100),
            OfflineStatus::LeaseCached {
                cached_at_unix: 5_000,
                expires_in_secs: OFFLINE_LEASE_TTL_SECS - 100,
            }
        );
        store.clear_drm_leases().unwrap();
        assert_eq!(
            store.offline_status_at("42", 5_100),
            OfflineStatus::NeedsOnlineKey
        );
    }
}
