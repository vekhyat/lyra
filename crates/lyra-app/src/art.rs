//! Artwork: fetched via a bounded worker pool over a shared pooled `ureq::Agent` (or local
//! downloads / mock catalog), decoded off the UI thread, and kept as Rune `Pixels` in a small
//! LRU with each image's dominant colours. Mock mode has no remote images; views draw a gradient
//! placeholder from `Artwork::bg_color` (see `ui::art`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use lyra_core::Artwork;
use rune::Pixels;
use sha2::{Digest, Sha256};

use crate::backend::Backend;
use crate::theme::Palette;

/// Compact list-row and sidebar thumbnails (22–48 pt logical, ~8× smaller than `SMALL`).
pub const THUMB: u32 = 128;
/// Card and medium artwork, in pixels (2× a 180 pt card).
pub const SMALL: u32 = 360;
/// Heroes and full-screen Now Playing.
pub const LARGE: u32 = 600;
const CAP: usize = 512;
/// A cover that failed to load is asked for again after this long. The network may be back.
const MISSING_RETRY: Duration = Duration::from_secs(30);
/// Upper bound on decoded RGBA pixel footprint tracked in RAM (~160 MiB).
const MAX_BYTES: usize = 160 * 1024 * 1024;
/// Upper bound on persistent on-disk encoded artwork cache (~256 MiB).
const DISK_CACHE_MAX_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum pending background disk-cache writes buffered before dropping new writes cleanly.
const MAX_QUEUED_DISK_WRITES: usize = 64;
/// Hard ceiling on concurrent artwork download & decode worker threads / HTTP sockets.
pub const MAX_CONCURRENT_FETCHES: usize = 8;
/// Maximum pending artwork requests buffered in the priority queue before oldest thumbnails drop.
pub const MAX_QUEUED_FETCHES: usize = 256;
/// Idle artwork worker threads retire after this window so an idle app holds zero worker threads.
const WORKER_IDLE_EXIT: Duration = Duration::from_secs(15);
/// Maximum encoded artwork payload accepted over HTTP (10 MiB, matching `lyra-apple`).
const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
/// Maximum manual HTTPS redirects followed per artwork request.
const MAX_REDIRECTS: usize = 4;
const ART_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// Maps a logical display side (in points) to the smallest decode bucket that keeps it sharp.
pub fn art_side(logical_px: f32) -> u32 {
    if logical_px >= 220.0 {
        LARGE
    } else if logical_px <= 48.0 {
        THUMB
    } else {
        SMALL
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum SizeTier {
    Thumb = 0,
    Small = 1,
    Large = 2,
}

fn tier_for(px: u32) -> SizeTier {
    if px >= LARGE {
        SizeTier::Large
    } else if px <= THUMB {
        SizeTier::Thumb
    } else {
        SizeTier::Small
    }
}

pub struct Art {
    pub px: Pixels,
    pub palette: Palette,
    palette_computed: bool,
    bytes: usize,
}

/// A decoded image built on a worker thread.
pub struct Decoded {
    px: Pixels,
    palette: Option<Palette>,
    bytes: usize,
}

/// One completed artwork decode delivered from a worker thread to the UI thread.
pub type ArtCompletion = (String, u32, Option<Decoded>);

#[derive(Default)]
struct DeliveryState {
    pending: Vec<ArtCompletion>,
    wake_scheduled: bool,
}

/// Thread-safe coalescing delivery queue so concurrent artwork worker completions can be
/// committed in a single UI pass via [`ArtCache::finish_batch`].
#[derive(Default)]
pub struct ArtDeliveryQueue {
    state: Mutex<DeliveryState>,
}

impl ArtDeliveryQueue {
    /// Enqueues one worker completion. Returns `true` only on the first completion since the
    /// last [`drain`](Self::drain), telling the caller to schedule one coalesced UI wakeup.
    pub fn push(&self, template: String, px: u32, decoded: Option<Decoded>) -> bool {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.pending.push((template, px, decoded));
        if s.wake_scheduled {
            false
        } else {
            s.wake_scheduled = true;
            true
        }
    }

    /// Drains every queued completion and re-arms the wake latch for future completions.
    pub fn drain(&self) -> Vec<ArtCompletion> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.wake_scheduled = false;
        std::mem::take(&mut s.pending)
    }
}

#[derive(Default)]
enum Slot {
    #[default]
    Empty,
    Loading,
    Ready(Box<Art>),
    /// The last load failed, at this time.
    Missing(Instant),
}

#[derive(Default)]
struct Entry {
    thumb: Slot,
    small: Slot,
    large: Slot,
    /// Generation stamp for O(1) lazy LRU eviction.
    stamp: u64,
    /// True while this entry is accounted for in `ArtCache::lru_entries`.
    in_lru: bool,
}

impl Entry {
    fn slot(&self, tier: SizeTier) -> &Slot {
        match tier {
            SizeTier::Thumb => &self.thumb,
            SizeTier::Small => &self.small,
            SizeTier::Large => &self.large,
        }
    }

    fn slot_mut(&mut self, tier: SizeTier) -> &mut Slot {
        match tier {
            SizeTier::Thumb => &mut self.thumb,
            SizeTier::Small => &mut self.small,
            SizeTier::Large => &mut self.large,
        }
    }

    fn highest_ready_tier(&self) -> Option<SizeTier> {
        if matches!(self.large, Slot::Ready(_)) {
            Some(SizeTier::Large)
        } else if matches!(self.small, Slot::Ready(_)) {
            Some(SizeTier::Small)
        } else if matches!(self.thumb, Slot::Ready(_)) {
            Some(SizeTier::Thumb)
        } else {
            None
        }
    }

    fn best(&self) -> Option<&Art> {
        for slot in [&self.large, &self.small, &self.thumb] {
            if let Slot::Ready(a) = slot {
                return Some(a);
            }
        }
        None
    }

    fn best_palette(&self) -> Option<Palette> {
        for slot in [&self.large, &self.small, &self.thumb] {
            if let Slot::Ready(a) = slot
                && a.palette_computed
            {
                return Some(a.palette);
            }
        }
        None
    }

    fn is_all_empty(&self) -> bool {
        matches!(
            (&self.thumb, &self.small, &self.large),
            (Slot::Empty, Slot::Empty, Slot::Empty)
        )
    }

    fn bytes(&self) -> usize {
        let size = |s: &Slot| match s {
            Slot::Ready(a) => a.bytes,
            _ => 0,
        };
        size(&self.thumb) + size(&self.small) + size(&self.large)
    }
}

#[derive(Default)]
pub struct ArtCache {
    /// Keyed by `Artwork::url_template` so lookups need zero string formatting or allocation.
    map: HashMap<String, Entry>,
    /// Lazy generation-stamped LRU queue: `(template, stamp)`. Stale stamps are skipped in O(1).
    lru: VecDeque<(String, u64)>,
    /// Monotonic stamp counter for O(1) LRU touch/insert.
    lru_seq: u64,
    /// Number of unique finished entries currently tracked in `lru`.
    lru_entries: usize,
    /// Total decoded RGBA footprint currently tracked across all entries.
    bytes: usize,
}

impl ArtCache {
    /// Marks `template` at size `px` as wanted. True when the caller should fetch it; a repeat
    /// request for a ready image only refreshes its place in the LRU in O(1).
    pub fn claim(&mut self, template: &str, px: u32) -> bool {
        let tier = tier_for(px);
        let mut compact = false;
        let existing = if let Some(entry) = self.map.get_mut(template) {
            // Never downgrade: if an equal or larger tier is already ready, satisfy this request.
            if entry
                .highest_ready_tier()
                .is_some_and(|ready| ready >= tier)
            {
                if entry.in_lru && entry.stamp != self.lru_seq {
                    self.lru_seq = self.lru_seq.wrapping_add(1);
                    let stamp = self.lru_seq;
                    entry.stamp = stamp;
                    self.lru.push_back((template.to_string(), stamp));
                    compact = true;
                }
                Some(false)
            } else {
                let needs_load = match entry.slot(tier) {
                    Slot::Empty => true,
                    Slot::Missing(at) => at.elapsed() >= MISSING_RETRY,
                    Slot::Loading | Slot::Ready(_) => false,
                };
                if needs_load {
                    *entry.slot_mut(tier) = Slot::Loading;
                }
                Some(needs_load)
            }
        } else {
            None
        };
        if compact {
            self.maybe_compact_lru();
        }
        if let Some(accepted) = existing {
            return accepted;
        }
        let mut entry = Entry::default();
        *entry.slot_mut(tier) = Slot::Loading;
        self.map.insert(template.to_string(), entry);
        true
    }

    pub fn finish(&mut self, template: String, px: u32, decoded: Option<Decoded>) {
        self.finish_inner(template, px, decoded);
    }

    /// Commits a batch of worker completions in one pass, returning how many entries updated.
    pub fn finish_batch(&mut self, items: impl IntoIterator<Item = ArtCompletion>) -> usize {
        let mut applied = 0usize;
        for (template, px, decoded) in items {
            if self.finish_inner(template, px, decoded) {
                applied += 1;
            }
        }
        applied
    }

    fn finish_inner(&mut self, template: String, px: u32, decoded: Option<Decoded>) -> bool {
        let tier = tier_for(px);
        // A slow smaller variant may finish after a larger replacement is already ready.
        if self
            .map
            .get(&template)
            .and_then(Entry::highest_ready_tier)
            .is_some_and(|ready| ready > tier)
        {
            return false;
        }
        let slot = decoded.map_or(Slot::Missing(Instant::now()), |d| {
            let (palette, palette_computed) = match d.palette {
                Some(p) => (p, true),
                None => (Palette::default(), false),
            };
            Slot::Ready(Box::new(Art {
                px: d.px,
                palette,
                palette_computed,
                bytes: d.bytes,
            }))
        });
        let is_ready = matches!(slot, Slot::Ready(_));
        let entry = self.map.entry(template.clone()).or_default();
        let before = entry.bytes();
        // Once a larger image is ready, release smaller buffers immediately.
        if is_ready {
            match tier {
                SizeTier::Large => {
                    entry.small = Slot::Empty;
                    entry.thumb = Slot::Empty;
                }
                SizeTier::Small => {
                    entry.thumb = Slot::Empty;
                }
                SizeTier::Thumb => {}
            }
        }
        *entry.slot_mut(tier) = slot;
        self.bytes = self.bytes.saturating_sub(before) + entry.bytes();

        // A failed fetch used to stay in the map forever and not count toward the cap.
        // Remembering it lets a later visit retry once the failure has been evicted,
        // and a second finish of the same cover cannot evict the image it just stored.
        let was_in_lru = entry.in_lru;
        self.lru_seq = self.lru_seq.wrapping_add(1);
        let stamp = self.lru_seq;
        entry.stamp = stamp;
        entry.in_lru = true;
        if !was_in_lru {
            self.lru_entries += 1;
        }
        self.lru.push_back((template, stamp));
        self.evict_if_needed();
        self.maybe_compact_lru();
        true
    }

    /// The best decoded image for `art`, largest tier first. Zero allocations.
    pub fn get(&self, art: Option<&Artwork>) -> Option<&Art> {
        let art = art.filter(|a| !a.url_template.is_empty())?;
        self.map.get(&art.url_template)?.best()
    }

    /// The palette to tint with: the image's own extracted colours once `LARGE` decoded,
    /// Apple's colour hints before (or for `THUMB` / `SMALL` covers where extraction is skipped).
    pub fn palette(&self, art: Option<&Artwork>) -> Palette {
        if let Some(a) = art.filter(|a| !a.url_template.is_empty())
            && let Some(p) = self.map.get(&a.url_template).and_then(Entry::best_palette)
        {
            return p;
        }
        Palette::from_artwork(art)
    }

    /// Clears cached `Missing` slots so artwork skipped while in Offline Mode can load online.
    pub fn clear_missing(&mut self) {
        let lru_entries = &mut self.lru_entries;
        self.map.retain(|_, entry| {
            if matches!(entry.thumb, Slot::Missing(_)) {
                entry.thumb = Slot::Empty;
            }
            if matches!(entry.small, Slot::Missing(_)) {
                entry.small = Slot::Empty;
            }
            if matches!(entry.large, Slot::Missing(_)) {
                entry.large = Slot::Empty;
            }
            if entry.is_all_empty() {
                if entry.in_lru {
                    *lru_entries = lru_entries.saturating_sub(1);
                }
                false
            } else {
                true
            }
        });
    }

    /// Releases a `Loading` slot back to `Empty` when its queued request was evicted or cancelled
    /// before starting, so a later visit can claim and fetch it again.
    pub fn cancel(&mut self, template: &str, px: u32) {
        let tier = tier_for(px);
        let remove = if let Some(entry) = self.map.get_mut(template) {
            if matches!(entry.slot(tier), Slot::Loading) {
                *entry.slot_mut(tier) = Slot::Empty;
            }
            entry.is_all_empty()
        } else {
            false
        };
        if remove && let Some(removed) = self.map.remove(template) {
            if removed.in_lru {
                self.lru_entries = self.lru_entries.saturating_sub(1);
            }
            self.bytes = self.bytes.saturating_sub(removed.bytes());
        }
    }

    fn evict_if_needed(&mut self) {
        while self.lru_entries > CAP || (self.lru_entries > 1 && self.bytes > MAX_BYTES) {
            let Some((old_key, old_stamp)) = self.lru.pop_front() else {
                break;
            };
            let is_current = self
                .map
                .get(&old_key)
                .is_some_and(|e| e.in_lru && e.stamp == old_stamp);
            if !is_current {
                continue;
            }
            if let Some(removed) = self.map.remove(&old_key) {
                self.bytes = self.bytes.saturating_sub(removed.bytes());
                self.lru_entries = self.lru_entries.saturating_sub(1);
            }
        }
    }

    fn maybe_compact_lru(&mut self) {
        if self.lru.len() > CAP * 4 {
            let map = &self.map;
            self.lru
                .retain(|(k, stamp)| map.get(k).is_some_and(|e| e.in_lru && e.stamp == *stamp));
        }
    }
}

// ── Bounded persistent disk artwork cache (~256 MiB LRU) ────────────────────

/// Default persistent artwork disk cache directory (`~/.cache/lyra/art/`).
pub fn disk_cache_dir() -> Option<PathBuf> {
    dirs::cache_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join(".cache")))
        .map(|d| d.join("lyra").join("art"))
}

fn disk_cache_filename(template: &str, side: u32) -> String {
    let digest = Sha256::digest(template.as_bytes());
    let hex = crate::setup::hex(digest.as_slice());
    format!("{hex}_{side}.img")
}

struct DiskArtCache {
    dir: PathBuf,
    max_bytes: u64,
}

impl DiskArtCache {
    fn new(dir: PathBuf, max_bytes: u64) -> Self {
        Self { dir, max_bytes }
    }

    fn entry_path(&self, template: &str, side: u32) -> PathBuf {
        self.dir.join(disk_cache_filename(template, side))
    }

    fn read(&self, template: &str, side: u32) -> Option<Vec<u8>> {
        read_cached_image_file(&self.entry_path(template, side))
    }

    fn enqueue_write(&self, template: &str, side: u32, bytes: Vec<u8>) {
        if bytes.is_empty() || (bytes.len() as u64) > MAX_IMAGE_BYTES {
            return;
        }
        let path = self.entry_path(template, side);
        disk_cache_writer().enqueue(DiskWriteJob {
            dir: self.dir.clone(),
            dest: path,
            max_bytes: self.max_bytes,
            bytes,
        });
    }

    #[cfg(test)]
    fn write_sync(&self, template: &str, side: u32, bytes: &[u8]) -> io::Result<PathBuf> {
        let dest = self.entry_path(template, side);
        write_cached_image_atomic(&self.dir, &dest, bytes)?;
        prune_disk_cache_dir(&self.dir, self.max_bytes);
        Ok(dest)
    }
}

fn default_disk_cache() -> Option<&'static DiskArtCache> {
    if cfg!(test) || rune::is_headless() {
        return None;
    }
    static CACHE: OnceLock<Option<DiskArtCache>> = OnceLock::new();
    CACHE
        .get_or_init(|| disk_cache_dir().map(|dir| DiskArtCache::new(dir, DISK_CACHE_MAX_BYTES)))
        .as_ref()
}

fn read_cached_image_file(path: &Path) -> Option<Vec<u8>> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let len = meta.len();
    if len == 0 || len > MAX_IMAGE_BYTES {
        return None;
    }
    let file = File::open(path).ok()?;
    let mut buf = Vec::with_capacity(len as usize);
    file.take(MAX_IMAGE_BYTES + 1).read_to_end(&mut buf).ok()?;
    if buf.is_empty() || (buf.len() as u64) > MAX_IMAGE_BYTES {
        return None;
    }
    // Lazily bump mtime on older cache hits (> 1 hour) to keep LRU recency accurate without
    // incurring an extra write syscall on every frame/visit.
    if let Ok(modified) = meta.modified()
        && SystemTime::now()
            .duration_since(modified)
            .is_ok_and(|age| age >= Duration::from_secs(3600))
        && let Ok(w) = OpenOptions::new().write(true).open(path)
    {
        let _ = w.set_modified(SystemTime::now());
    }
    Some(buf)
}

fn create_private_cache_temp(dir: &Path) -> io::Result<(PathBuf, File)> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    for _ in 0..32 {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(".art.{pid}.{seq}.tmp"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&tmp) {
            Ok(file) => return Ok((tmp, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate unique artwork cache temp file",
    ))
}

fn write_cached_image_atomic(dir: &Path, dest: &Path, bytes: &[u8]) -> io::Result<()> {
    crate::account::ensure_private_dir(dir)?;
    let (tmp, mut file) = create_private_cache_temp(dir)?;
    let res = (|| -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(bytes)?;
        drop(file);
        fs::rename(&tmp, dest)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

fn prune_disk_cache_dir(dir: &Path, max_bytes: u64) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    let mut total = 0u64;
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.ends_with(".tmp") {
            if let Ok(modified) = meta.modified()
                && now
                    .duration_since(modified)
                    .is_ok_and(|age| age >= Duration::from_secs(600))
            {
                let _ = fs::remove_file(&path);
            }
            continue;
        }
        if !name_str.ends_with(".img") {
            continue;
        }
        let len = meta.len();
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        total = total.saturating_add(len);
        files.push((path, len, mtime));
    }
    if total <= max_bytes {
        return;
    }
    // Evict oldest `.img` entries down to ~87.5% watermark so pruning stays infrequent.
    let target = max_bytes.saturating_mul(7) / 8;
    files.sort_unstable_by_key(|(_, _, mtime)| *mtime);
    for (path, len, _) in files {
        if total <= target {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

struct DiskWriteJob {
    dir: PathBuf,
    dest: PathBuf,
    max_bytes: u64,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct DiskWriterState {
    queue: VecDeque<DiskWriteJob>,
    worker_running: bool,
    /// Something was written, so what earlier runs left was checked against the limit too.
    checked: bool,
}

struct DiskCacheWriter {
    state: Mutex<DiskWriterState>,
    cond: Condvar,
    idle_exit: Duration,
}

fn disk_cache_writer() -> &'static Arc<DiskCacheWriter> {
    static WRITER: OnceLock<Arc<DiskCacheWriter>> = OnceLock::new();
    WRITER.get_or_init(|| DiskCacheWriter::new(WORKER_IDLE_EXIT))
}

impl DiskCacheWriter {
    fn new(idle_exit: Duration) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(DiskWriterState::default()),
            cond: Condvar::new(),
            idle_exit,
        })
    }

    fn enqueue(self: &Arc<Self>, job: DiskWriteJob) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.queue.len() >= MAX_QUEUED_DISK_WRITES {
            s.queue.pop_front();
        }
        s.queue.push_back(job);
        if !s.worker_running {
            let writer = Arc::clone(self);
            if std::thread::Builder::new()
                .name("lyra-art-disk".into())
                .spawn(move || disk_writer_loop(writer))
                .is_ok()
            {
                s.worker_running = true;
            }
        }
        self.cond.notify_one();
    }
}

fn disk_writer_loop(writer: Arc<DiskCacheWriter>) {
    let mut writes_since_prune = 0usize;
    let mut bytes_since_prune = 0u64;
    let mut written: Option<(PathBuf, u64)> = None;
    let mut s = writer.state.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if let Some(job) = s.queue.pop_front() {
            let checked = std::mem::replace(&mut s.checked, true);
            drop(s);
            let len = job.bytes.len() as u64;
            if write_cached_image_atomic(&job.dir, &job.dest, &job.bytes).is_ok() {
                writes_since_prune += 1;
                bytes_since_prune = bytes_since_prune.saturating_add(len);
                if !checked || writes_since_prune >= 64 || bytes_since_prune >= 16 * 1024 * 1024 {
                    prune_disk_cache_dir(&job.dir, job.max_bytes);
                    writes_since_prune = 0;
                    bytes_since_prune = 0;
                    written = None;
                } else {
                    written = Some((job.dir, job.max_bytes));
                }
            }
            s = writer.state.lock().unwrap_or_else(|e| e.into_inner());
            continue;
        }
        let (next_s, wait) = writer
            .cond
            .wait_timeout(s, writer.idle_exit)
            .unwrap_or_else(|e| e.into_inner());
        s = next_s;
        if wait.timed_out() && s.queue.is_empty() {
            // The next writer starts counting from zero, so check what this one added.
            if let Some((dir, max_bytes)) = written.take() {
                drop(s);
                prune_disk_cache_dir(&dir, max_bytes);
                writes_since_prune = 0;
                bytes_since_prune = 0;
                s = writer.state.lock().unwrap_or_else(|e| e.into_inner());
                continue;
            }
            s.worker_running = false;
            return;
        }
    }
}

// ── Shared HTTP agent & bounded artwork download pool ───────────────────────

fn build_agent(https_only: bool) -> ureq::Agent {
    let mut cfg = ureq::Agent::config_builder()
        .https_only(https_only)
        .http_status_as_error(false)
        .max_redirects(0)
        .max_idle_connections(16)
        .max_idle_connections_per_host(MAX_CONCURRENT_FETCHES)
        .max_idle_age(Duration::from_secs(30))
        .timeout_resolve(Some(Duration::from_secs(4)))
        .timeout_connect(Some(Duration::from_secs(5)))
        .timeout_send_request(Some(Duration::from_secs(10)))
        .timeout_recv_response(Some(Duration::from_secs(12)))
        .timeout_global(Some(Duration::from_secs(20)));
    if https_only {
        cfg = cfg.proxy(crate::setup::env_proxy());
    }
    cfg.build().into()
}

/// Process-wide HTTP agent dedicated to artwork downloads so TCP+TLS connections to Apple's CDN
/// (`is1-ssl.mzstatic.com`, `store-*.blobstore.apple.com`) are reused across workers without
/// competing with `lyra-apple`'s API connection pool.
fn artwork_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| build_agent(true))
}

fn is_safe_https_url(url: &str) -> bool {
    let url = url.trim();
    if url.is_empty() || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let Ok(uri) = url.parse::<ureq::http::Uri>() else {
        return false;
    };
    if uri.scheme_str() != Some("https") {
        return false;
    }
    let Some(authority) = uri.authority() else {
        return false;
    };
    !authority.as_str().contains('@') && !authority.host().is_empty()
}

fn resolve_redirect(base: &str, location: &str) -> Option<String> {
    let location = location.trim();
    if location.is_empty()
        || location
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    if location.starts_with("https://") || location.starts_with("http://") {
        return Some(location.to_string());
    }
    let base_uri = base.parse::<ureq::http::Uri>().ok()?;
    let scheme = base_uri.scheme_str()?;
    let authority = base_uri.authority()?;
    if location.starts_with("//") {
        return Some(format!("{scheme}:{location}"));
    }
    if location.starts_with('/') {
        return Some(format!("{scheme}://{authority}{location}"));
    }
    let base_path = base_uri.path();
    let dir = match base_path.rfind('/') {
        Some(idx) => &base_path[..=idx],
        None => "/",
    };
    Some(format!("{scheme}://{authority}{dir}{location}"))
}

fn fetch_http_bytes(
    agent: &ureq::Agent,
    start_url: &str,
    allow: impl Fn(&str) -> bool,
) -> Option<Vec<u8>> {
    if !allow(start_url) {
        return None;
    }
    let mut url = start_url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        let mut response = agent
            .get(&url)
            .header("User-Agent", ART_USER_AGENT)
            .call()
            .ok()?;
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
            let next = resolve_redirect(&url, &location)?;
            if !allow(&next) {
                return None;
            }
            url = next;
            continue;
        }
        if !(200..300).contains(&status) {
            let _ = response
                .body_mut()
                .with_config()
                .limit(16 * 1024)
                .read_to_vec();
            return None;
        }
        return response
            .body_mut()
            .with_config()
            .limit(MAX_IMAGE_BYTES)
            .read_to_vec()
            .ok();
    }
    None
}

fn local_artwork_bytes(be: &Backend, template: &str, check_downloads: bool) -> Option<Vec<u8>> {
    #[cfg(feature = "real")]
    if check_downloads && !be.mock {
        return lyra_player::download_store()
            .ok()
            .and_then(|store| store.artwork(template));
    }
    let _ = (be, template, check_downloads);
    None
}

/// Parameters for one queued artwork download & decode job.
pub struct ArtRequest {
    pub template: String,
    pub url: String,
    pub px: u32,
    pub check_downloads: bool,
    pub offline_mode: bool,
}

/// Result of submitting a job to [`ArtLoader::enqueue`].
#[derive(Debug, Default)]
pub struct EnqueueOutcome {
    /// True when the job entered the pending queue; false when deduplicated against an existing
    /// queued/in-flight job or rejected because the pool is closing/full of higher-priority work.
    pub accepted: bool,
    /// Pending `(template, px)` jobs evicted from the queue (capacity overflow or `SMALL` ->
    /// `LARGE` upgrade) whose `Loading` slots should be released via [`ArtCache::cancel`].
    pub evicted: Vec<(String, u32)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct FetchKey {
    template: String,
    tier: SizeTier,
}

type DoneCallback = Box<dyn FnOnce(String, u32, Option<Decoded>) + Send>;
type FetchRunner =
    Arc<dyn Fn(&ArtRequest, Option<&Backend>, bool) -> Option<Decoded> + Send + Sync>;

struct QueuedJob {
    key: FetchKey,
    req: ArtRequest,
    be: Option<Backend>,
    on_done: DoneCallback,
}

struct PoolState {
    /// High-priority queue (`px >= LARGE`: Now Playing and page heroes). Popped LIFO first.
    high: VecDeque<QueuedJob>,
    /// Normal-priority queue (`px < LARGE`: cards, rows, sidebar icons). Popped LIFO when `high`
    /// is empty so currently visible covers load ahead of scrolled-past rows.
    normal: VecDeque<QueuedJob>,
    /// Keys currently waiting in `high` or `normal` for O(1) deduplication.
    queued: HashSet<FetchKey>,
    /// Keys currently executing on a worker thread for O(1) deduplication.
    in_flight: HashSet<FetchKey>,
    workers: usize,
    idle: usize,
    closed: bool,
}

struct ArtPool {
    state: Mutex<PoolState>,
    cond: Condvar,
    max_workers: usize,
    max_queued: usize,
    idle_exit: Duration,
    offline: AtomicBool,
    runner: FetchRunner,
}

impl ArtPool {
    fn lock(&self) -> MutexGuard<'_, PoolState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Bounded artwork download pool with a two-tier priority LIFO queue, deduplication across
/// queued and in-flight requests, and lazy worker retirement.
///
/// Caps concurrent worker threads and HTTP sockets to [`MAX_CONCURRENT_FETCHES`] regardless of
/// how many covers the UI requests in a single frame or rapid scroll burst.
pub struct ArtLoader {
    pool: Arc<ArtPool>,
}

impl Default for ArtLoader {
    fn default() -> Self {
        Self::new(false)
    }
}

impl ArtLoader {
    pub fn new(offline_mode: bool) -> Self {
        Self::with_runner(
            MAX_CONCURRENT_FETCHES,
            MAX_QUEUED_FETCHES,
            WORKER_IDLE_EXIT,
            offline_mode,
            Arc::new(|req, be, offline| match be {
                Some(be) => fetch(
                    be,
                    &req.template,
                    &req.url,
                    req.px,
                    req.check_downloads,
                    offline,
                ),
                None => fetch_with(
                    |_| None,
                    |remote| fetch_http_bytes(artwork_agent(), remote, is_safe_https_url),
                    &req.template,
                    &req.url,
                    req.px,
                    offline,
                ),
            }),
        )
    }

    fn with_runner(
        max_workers: usize,
        max_queued: usize,
        idle_exit: Duration,
        offline_mode: bool,
        runner: FetchRunner,
    ) -> Self {
        Self {
            pool: Arc::new(ArtPool {
                state: Mutex::new(PoolState {
                    high: VecDeque::new(),
                    normal: VecDeque::new(),
                    queued: HashSet::new(),
                    in_flight: HashSet::new(),
                    workers: 0,
                    idle: 0,
                    closed: false,
                }),
                cond: Condvar::new(),
                max_workers: max_workers.max(1),
                max_queued: max_queued.max(1),
                idle_exit,
                offline: AtomicBool::new(offline_mode),
                runner,
            }),
        }
    }

    /// Updates live offline suppression so queued remote requests also skip HTTP when toggled on.
    pub fn set_offline_mode(&self, offline: bool) {
        self.pool.offline.store(offline, Ordering::Relaxed);
    }

    /// Number of normal-priority (`SMALL`) requests currently sitting in the queue.
    pub fn queued_normal_count(&self) -> usize {
        self.pool.lock().normal.len()
    }

    /// Enqueues an artwork fetch into the bounded priority pool.
    ///
    /// - Deduplicates against both in-flight and queued requests (re-requesting a queued item
    ///   refreshes its LIFO recency).
    /// - `LARGE` requests jump ahead of `SMALL` requests and supersede any still-queued `SMALL`
    ///   request for the same template.
    /// - Excess requests beyond `max_queued` evict the oldest `SMALL` request cleanly.
    pub fn enqueue(
        &self,
        req: ArtRequest,
        be: Option<Backend>,
        on_done: impl FnOnce(String, u32, Option<Decoded>) + Send + 'static,
    ) -> EnqueueOutcome {
        let tier = tier_for(req.px);
        let large = tier == SizeTier::Large;
        let key = FetchKey {
            template: req.template.clone(),
            tier,
        };
        let mut evicted = Vec::new();
        let mut dropped_jobs: Vec<QueuedJob> = Vec::new();
        let accepted = {
            let mut s = self.pool.lock();
            let superseded = |pool_state: &PoolState| -> bool {
                let higher_tiers: &[SizeTier] = match tier {
                    SizeTier::Thumb => &[SizeTier::Small, SizeTier::Large],
                    SizeTier::Small => &[SizeTier::Large],
                    SizeTier::Large => &[],
                };
                higher_tiers.iter().any(|&hi| {
                    let hi_key = FetchKey {
                        template: req.template.clone(),
                        tier: hi,
                    };
                    pool_state.in_flight.contains(&hi_key) || pool_state.queued.contains(&hi_key)
                })
            };
            if s.closed || s.in_flight.contains(&key) || superseded(&s) {
                // Pool closing, key already in-flight, or a higher-resolution fetch for the same
                // template is already queued/running (which satisfies lower tiers once decoded).
                false
            } else if s.queued.contains(&key) {
                let queue = if large { &mut s.high } else { &mut s.normal };
                if let Some(pos) = queue.iter().position(|j| j.key == key)
                    && let Some(existing) = queue.remove(pos)
                {
                    queue.push_back(existing);
                }
                false
            } else {
                // If a higher-tier request arrives while any lower-tier counterpart is still
                // waiting in `normal`, drop the redundant lower-tier job(s) so only the larger
                // cover downloads.
                let lower_tiers: &[SizeTier] = match tier {
                    SizeTier::Large => &[SizeTier::Small, SizeTier::Thumb],
                    SizeTier::Small => &[SizeTier::Thumb],
                    SizeTier::Thumb => &[],
                };
                for &lo in lower_tiers {
                    let lo_key = FetchKey {
                        template: req.template.clone(),
                        tier: lo,
                    };
                    if s.queued.remove(&lo_key)
                        && let Some(pos) = s.normal.iter().position(|j| j.key == lo_key)
                        && let Some(old) = s.normal.remove(pos)
                    {
                        evicted.push((old.req.template.clone(), old.req.px));
                        dropped_jobs.push(old);
                    }
                }

                // Enforce the bounded queue cap: evict oldest `SMALL` first, never evicting a
                // `LARGE` hero on behalf of a `SMALL` thumbnail.
                let mut reject_incoming = false;
                while s.high.len() + s.normal.len() >= self.pool.max_queued {
                    if let Some(old) = s.normal.pop_front() {
                        s.queued.remove(&old.key);
                        evicted.push((old.req.template.clone(), old.req.px));
                        dropped_jobs.push(old);
                    } else if large {
                        if let Some(old) = s.high.pop_front() {
                            s.queued.remove(&old.key);
                            evicted.push((old.req.template.clone(), old.req.px));
                            dropped_jobs.push(old);
                        } else {
                            break;
                        }
                    } else {
                        reject_incoming = true;
                        break;
                    }
                }

                if reject_incoming {
                    false
                } else {
                    s.queued.insert(key.clone());
                    let job = QueuedJob {
                        key,
                        req,
                        be,
                        on_done: Box::new(on_done),
                    };
                    if large {
                        s.high.push_back(job);
                    } else {
                        s.normal.push_back(job);
                    }

                    let pending = s.high.len() + s.normal.len();
                    let mut started = true;
                    if s.workers < self.pool.max_workers && s.idle < pending {
                        match spawn_worker(&self.pool) {
                            Ok(()) => s.workers += 1,
                            Err(err) => {
                                log::warn!("could not start artwork worker: {err}");
                                if s.workers == 0 {
                                    // No workers exist to drain the job: pop it back out so the
                                    // caller releases `Slot::Loading`.
                                    let popped = if large {
                                        s.high.pop_back()
                                    } else {
                                        s.normal.pop_back()
                                    };
                                    if let Some(job) = popped {
                                        s.queued.remove(&job.key);
                                        dropped_jobs.push(job);
                                    }
                                    started = false;
                                }
                            }
                        }
                    }
                    if started {
                        self.pool.cond.notify_one();
                    }
                    started
                }
            }
        };
        drop(dropped_jobs);
        EnqueueOutcome { accepted, evicted }
    }

    /// Drops queued normal-priority (`SMALL`) requests whose template is not accepted by `keep`,
    /// returning their `(template, px)` pairs so [`ArtCache::cancel`] can reset `Slot::Loading`.
    /// High-priority (`LARGE`) and already in-flight requests are left untouched.
    pub fn cancel_normal_except(&self, keep: impl Fn(&str) -> bool) -> Vec<(String, u32)> {
        let mut dropped_jobs = Vec::new();
        let mut cancelled = Vec::new();
        {
            let mut s = self.pool.lock();
            let mut retained = VecDeque::with_capacity(s.normal.len().min(32));
            while let Some(job) = s.normal.pop_front() {
                if keep(&job.req.template) {
                    retained.push_back(job);
                } else {
                    s.queued.remove(&job.key);
                    cancelled.push((job.req.template.clone(), job.req.px));
                    dropped_jobs.push(job);
                }
            }
            s.normal = retained;
        }
        drop(dropped_jobs);
        cancelled
    }

    /// Drops all pending requests across both priority tiers (e.g. on account switch), returning
    /// their `(template, px)` pairs for [`ArtCache::cancel`].
    pub fn cancel_all_queued(&self) -> Vec<(String, u32)> {
        let mut dropped_jobs = Vec::new();
        let mut cancelled = Vec::new();
        {
            let mut s = self.pool.lock();
            while let Some(job) = s.high.pop_front() {
                s.queued.remove(&job.key);
                cancelled.push((job.req.template.clone(), job.req.px));
                dropped_jobs.push(job);
            }
            while let Some(job) = s.normal.pop_front() {
                s.queued.remove(&job.key);
                cancelled.push((job.req.template.clone(), job.req.px));
                dropped_jobs.push(job);
            }
        }
        drop(dropped_jobs);
        cancelled
    }
}

impl Drop for ArtLoader {
    fn drop(&mut self) {
        let mut dropped = Vec::new();
        {
            let mut s = self.pool.lock();
            s.closed = true;
            dropped.extend(s.high.drain(..));
            dropped.extend(s.normal.drain(..));
            s.queued.clear();
            self.pool.cond.notify_all();
        }
        drop(dropped);
    }
}

fn spawn_worker(pool: &Arc<ArtPool>) -> std::io::Result<()> {
    let pool = Arc::clone(pool);
    std::thread::Builder::new()
        .name("lyra-art".into())
        .spawn(move || worker_loop(pool))
        .map(drop)
}

fn worker_loop(pool: Arc<ArtPool>) {
    struct WorkerGuard(Arc<ArtPool>, bool);
    impl Drop for WorkerGuard {
        fn drop(&mut self) {
            if !self.1 {
                return;
            }
            let mut s = self.0.lock();
            s.workers = s.workers.saturating_sub(1);
            if !s.closed
                && (!s.high.is_empty() || !s.normal.is_empty())
                && s.workers == 0
                && spawn_worker(&self.0).is_ok()
            {
                s.workers += 1;
            }
        }
    }

    let mut guard = WorkerGuard(Arc::clone(&pool), true);
    let mut s = pool.lock();
    loop {
        if s.closed {
            s.workers = s.workers.saturating_sub(1);
            guard.1 = false;
            return;
        }
        // High-priority (`LARGE`) artwork always jumps ahead of queued `SMALL` thumbnails.
        let next = s.high.pop_back().or_else(|| s.normal.pop_back());
        if let Some(job) = next {
            s.queued.remove(&job.key);
            s.in_flight.insert(job.key.clone());
            drop(s);

            let offline = job.req.offline_mode || pool.offline.load(Ordering::Relaxed);
            let decoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                (pool.runner)(&job.req, job.be.as_ref(), offline)
            }))
            .unwrap_or_else(|_| {
                log::error!(
                    "artwork worker panicked while fetching {}",
                    job.req.template
                );
                None
            });

            {
                let mut state = pool.lock();
                state.in_flight.remove(&job.key);
            }

            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                (job.on_done)(job.req.template, job.req.px, decoded);
            }));

            s = pool.lock();
            continue;
        }

        s.idle += 1;
        let (next_s, wait) = pool
            .cond
            .wait_timeout(s, pool.idle_exit)
            .unwrap_or_else(|e| e.into_inner());
        s = next_s;
        s.idle = s.idle.saturating_sub(1);

        if s.closed || (wait.timed_out() && s.high.is_empty() && s.normal.is_empty()) {
            s.workers = s.workers.saturating_sub(1);
            guard.1 = false;
            return;
        }
    }
}

/// Worker side: local download store first, then bounded persistent disk cache (`~/.cache/lyra/art/`),
/// then remote HTTP unless `offline_mode` is on. Uses the shared pooled [`artwork_agent`] for real
/// HTTP fetches (and `be.catalog.image` in mock mode so synthetic covers stay in-memory).
pub fn fetch(
    be: &Backend,
    template: &str,
    url: &str,
    side: u32,
    check_downloads: bool,
    offline_mode: bool,
) -> Option<Decoded> {
    fetch_inner(
        be,
        template,
        url,
        side,
        check_downloads,
        offline_mode,
        side >= LARGE,
    )
}

fn fetch_inner(
    be: &Backend,
    template: &str,
    url: &str,
    side: u32,
    check_downloads: bool,
    offline_mode: bool,
    compute_palette: bool,
) -> Option<Decoded> {
    if be.mock {
        return fetch_with_palette(
            |_| None,
            |remote| be.catalog.image(remote).ok(),
            template,
            url,
            side,
            offline_mode,
            compute_palette,
        );
    }
    if let Some(bytes) = local_artwork_bytes(be, template, check_downloads)
        && let Some(decoded) = decode_with_options(&bytes, side, compute_palette)
    {
        return Some(decoded);
    }
    let disk = default_disk_cache();
    if let Some(cache) = disk
        && let Some(bytes) = cache.read(template, side)
        && let Some(decoded) = decode_with_options(&bytes, side, compute_palette)
    {
        return Some(decoded);
    }
    if offline_mode {
        return None;
    }
    let bytes = fetch_http_bytes(artwork_agent(), url, is_safe_https_url)?;
    let decoded = decode_with_options(&bytes, side, compute_palette)?;
    if let Some(cache) = disk {
        cache.enqueue_write(template, side, bytes);
    }
    Some(decoded)
}

pub(crate) fn fetch_with(
    local_bytes: impl FnOnce(&str) -> Option<Vec<u8>>,
    remote_bytes: impl FnOnce(&str) -> Option<Vec<u8>>,
    template: &str,
    url: &str,
    side: u32,
    offline_only: bool,
) -> Option<Decoded> {
    fetch_with_palette(
        local_bytes,
        remote_bytes,
        template,
        url,
        side,
        offline_only,
        side >= LARGE,
    )
}

fn fetch_with_palette(
    local_bytes: impl FnOnce(&str) -> Option<Vec<u8>>,
    remote_bytes: impl FnOnce(&str) -> Option<Vec<u8>>,
    template: &str,
    url: &str,
    side: u32,
    offline_only: bool,
    compute_palette: bool,
) -> Option<Decoded> {
    if let Some(bytes) = local_bytes(template)
        && let Some(decoded) = decode_with_options(&bytes, side, compute_palette)
    {
        return Some(decoded);
    }
    if offline_only {
        return None;
    }
    let bytes = remote_bytes(url)?;
    decode_with_options(&bytes, side, compute_palette)
}

fn decode_with_options(bytes: &[u8], side: u32, compute_palette: bool) -> Option<Decoded> {
    let rgba =
        rune::image::raster_rgba_cover(bytes, side, rune::image::ImageLimits::default()).ok()?;
    let byte_len = rgba.len();
    let palette = compute_palette.then(|| dominant(&rgba));
    Some(Decoded {
        // Rune drops covers from the graphics card at any time, even visible ones. It can only
        // put them back in the same frame if the pixels are still here.
        px: Pixels::from_rgba(side, side, rgba),
        palette,
        bytes: byte_len,
    })
}

/// Dominant colours: the mean colour (background) and the strongest hue bucket weighted by
/// chroma and brightness (accent).
pub fn dominant(rgba: &[u8]) -> Palette {
    const INV_255: f32 = 1.0 / 255.0;
    let pixels = rgba.as_chunks::<4>().0;
    // Cap sampled pixels at ~2,048 with an odd stride so large 600×600 covers stay sub-millisecond.
    let step = ((pixels.len() / 2048) | 1).max(7);
    let mut mean = [0u64; 3];
    let mut n = 0u64;
    let mut buckets = [[0f32; 4]; 12];
    for &[r, g, b, a] in pixels.iter().step_by(step) {
        if a < 128 {
            continue;
        }
        mean[0] += r as u64;
        mean[1] += g as u64;
        mean[2] += b as u64;
        n += 1;
        let (rf, gf, bf) = (r as f32 * INV_255, g as f32 * INV_255, b as f32 * INV_255);
        let max = rf.max(gf).max(bf);
        let min = rf.min(gf).min(bf);
        let chroma = max - min;
        if chroma < 0.12 || max < 0.18 {
            continue;
        }
        let hue = if max == rf {
            ((gf - bf) / chroma).rem_euclid(6.0)
        } else if max == gf {
            (bf - rf) / chroma + 2.0
        } else {
            (rf - gf) / chroma + 4.0
        } * 60.0;
        let w = chroma * chroma * max;
        let bin = &mut buckets[((hue / 30.0) as usize).min(11)];
        bin[0] += rf * w;
        bin[1] += gf * w;
        bin[2] += bf * w;
        bin[3] += w;
    }
    if n == 0 {
        return Palette::default();
    }
    let bg = mean.map(|c| (c / n) as u8);
    let best = buckets
        .iter()
        .max_by(|a, b| a[3].total_cmp(&b[3]))
        .copied()
        .unwrap_or_default();
    let accent = if best[3] > 0.0 {
        [0, 1, 2].map(|i| (best[i] / best[3] * 255.0) as u8)
    } else {
        bg
    };
    Palette::from_rgb(bg, accent)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::Duration;

    use lyra_core::Artwork;
    use rune::Pixels;

    use super::{
        ArtCache, ArtDeliveryQueue, CAP, Decoded, DiskArtCache, LARGE, SMALL, Slot, THUMB, art_side,
    };
    use crate::theme::Palette;

    #[test]
    fn a_failed_fetch_is_not_retried_until_it_is_evicted() {
        let mut cache = ArtCache::default();
        assert!(cache.claim("https://example.test/miss/{w}x{h}.jpg", SMALL));
        assert!(!cache.claim("https://example.test/miss/{w}x{h}.jpg", SMALL));
        cache.finish("https://example.test/miss/{w}x{h}.jpg".into(), SMALL, None);
        assert!(
            !cache.claim("https://example.test/miss/{w}x{h}.jpg", SMALL),
            "a miss must not refetch on every claim"
        );
        // The network may be back later.
        let url = "https://example.test/later/{w}x{h}.jpg";
        assert!(cache.claim(url, SMALL));
        cache.finish(url.into(), SMALL, None);
        cache.map.get_mut(url).unwrap().small =
            Slot::Missing(std::time::Instant::now() - super::MISSING_RETRY);
        assert!(cache.claim(url, SMALL));
        for i in 0..CAP {
            let tpl = format!("https://example.test/{i}/{{w}}x{{h}}.jpg");
            assert!(cache.claim(&tpl, SMALL));
            cache.finish(tpl, SMALL, None);
        }
        assert!(
            cache.claim("https://example.test/miss/{w}x{h}.jpg", SMALL),
            "an evicted miss should be fetched again"
        );
    }

    #[test]
    fn finishing_the_same_url_twice_does_not_drop_it_early() {
        let mut cache = ArtCache::default();
        let url_a = "https://example.test/a.jpg";
        cache.finish(url_a.into(), SMALL, None);
        cache.finish(url_a.into(), SMALL, None);
        assert_eq!(cache.lru_entries, 1);
        for i in 0..CAP - 1 {
            let url = format!("https://example.test/{i}.jpg");
            cache.finish(url, SMALL, None);
        }
        assert!(
            cache.map.contains_key(url_a),
            "the refreshed url should survive until it is actually the oldest"
        );
        cache.finish("https://example.test/overflow.jpg".into(), SMALL, None);
        assert!(
            !cache.map.contains_key(url_a),
            "once CAP newer items arrive, the oldest url should evict"
        );
    }

    fn dummy(side: u32) -> Option<Decoded> {
        let rgba = vec![255u8; (side as usize) * (side as usize) * 4];
        let bytes = rgba.len();
        let large = side >= LARGE;
        Some(Decoded {
            px: Pixels::from_rgba(side, side, rgba),
            palette: large.then(Palette::default),
            bytes,
        })
    }

    /// Rune drops covers from the graphics card when the window goes still, some of them on
    /// screen, and draws nothing for a cover until its pixels are there again.
    #[test]
    fn a_visible_cover_never_goes_blank_when_the_window_goes_still() {
        use rune::image::pixels::{Backing, ImageAtlas};

        const SIDE: f32 = SMALL as f32;
        let png = test_png_1x1([9, 9, 9]);
        let covers: Vec<Decoded> = (0..4)
            .map(|_| super::decode_with_options(&png, SMALL, false).unwrap())
            .collect();
        let mut gpu = ImageAtlas::default();
        gpu.set_backing(Backing::Gpu);
        let show = |gpu: &mut ImageAtlas, covers: &[Decoded]| {
            let drawn: Vec<bool> = covers
                .iter()
                .map(|cover| match gpu.place(&cover.px, [SIDE, SIDE]) {
                    Some(at) => {
                        gpu.drain_page_uploads(at.page, false, |_, _, _, _, _| {});
                        true
                    }
                    None => false,
                })
                .collect();
            gpu.end_frame();
            drawn
        };
        assert_eq!(show(&mut gpu, &covers), [true; 4]);
        // The first covers scroll away, the last one stays, and the window goes still.
        assert_eq!(show(&mut gpu, &covers[3..]), [true]);
        gpu.rest();
        assert_eq!(show(&mut gpu, &covers), [true; 4]);
    }

    #[test]
    fn byte_budget_evicts_oldest_large_covers_before_entry_cap() {
        let mut cache = ArtCache::default();
        // Each 600×600 cover is ~1.37 MiB; ~117 covers exceed the 160 MiB
        // budget well below CAP=512.
        let count = super::MAX_BYTES / ((LARGE as usize) * (LARGE as usize) * 4) + 12;
        assert!(count < CAP);
        for i in 0..count {
            let tpl = format!("https://example.test/large-{i}/{{w}}x{{h}}.jpg");
            assert!(cache.claim(&tpl, LARGE));
            cache.finish(tpl, LARGE, dummy(LARGE));
        }
        assert!(cache.bytes <= super::MAX_BYTES);
        assert!(
            !cache
                .map
                .contains_key("https://example.test/large-0/{w}x{h}.jpg")
        );
        let last = format!("https://example.test/large-{}/{{w}}x{{h}}.jpg", count - 1);
        assert!(cache.map.contains_key(&last));
    }

    #[test]
    fn a_larger_cover_replaces_the_smaller_ones() {
        assert_eq!(art_side(22.0), THUMB);
        assert_eq!(art_side(44.0), THUMB);
        assert_eq!(art_side(48.0), THUMB);
        assert_eq!(art_side(160.0), SMALL);
        assert_eq!(art_side(220.0), LARGE);
        assert_eq!(art_side(320.0), LARGE);

        let mut cache = ArtCache::default();
        let tpl = "https://example.test/tiers/{w}x{h}.jpg";
        let art = Artwork {
            url_template: tpl.into(),
            bg_color: Some("112233".into()),
            ..Artwork::default()
        };

        // 1. THUMB finishes: skips dominant() so palette() falls back to hints.
        assert!(cache.claim(tpl, THUMB));
        cache.finish(tpl.into(), THUMB, dummy(THUMB));
        assert!(cache.get(Some(&art)).is_some());
        assert_eq!(cache.palette(Some(&art)), Palette::from_artwork(Some(&art)));
        assert!(!cache.claim(tpl, THUMB));

        // 2. SMALL upgrade releases THUMB slot and satisfies THUMB claims.
        assert!(cache.claim(tpl, SMALL));
        cache.finish(tpl.into(), SMALL, dummy(SMALL));
        assert!(matches!(cache.map[tpl].thumb, Slot::Empty));
        assert!(matches!(cache.map[tpl].small, Slot::Ready(_)));
        assert!(!cache.claim(tpl, THUMB));

        // 3. LARGE upgrade releases SMALL slot.
        assert!(cache.claim(tpl, LARGE));
        cache.finish(tpl.into(), LARGE, dummy(LARGE));
        assert!(matches!(cache.map[tpl].small, Slot::Empty));
        assert!(matches!(cache.map[tpl].large, Slot::Ready(_)));
        assert!(!cache.claim(tpl, THUMB));
        assert!(!cache.claim(tpl, SMALL));
    }

    #[test]
    fn delivery_queue_and_finish_batch_coalesce_completions() {
        let queue = ArtDeliveryQueue::default();
        assert!(queue.push("tpl-0".into(), THUMB, dummy(8)));
        for i in 1..8 {
            assert!(
                !queue.push(format!("tpl-{i}"), THUMB, dummy(8)),
                "subsequent pushes before drain must coalesce into one wake"
            );
        }
        let batch = queue.drain();
        assert_eq!(batch.len(), 8);
        assert!(queue.drain().is_empty());
        // After drain, the next push re-arms the wakeup latch.
        assert!(queue.push("tpl-next".into(), SMALL, dummy(8)));
        assert_eq!(queue.drain().len(), 1);

        let mut cache = ArtCache::default();
        let applied = cache.finish_batch(batch);
        assert_eq!(applied, 8);
        assert!(cache.map.contains_key("tpl-0"));
        assert!(cache.map.contains_key("tpl-7"));
    }

    #[test]
    fn a_few_covers_at_a_time_still_respect_the_disk_limit() {
        let root = tempfile::tempdir().unwrap();
        let png = test_png_1x1([1, 2, 3]);
        let writer = super::DiskCacheWriter::new(Duration::from_millis(20));
        for i in 0..6 {
            writer.enqueue(super::DiskWriteJob {
                dir: root.path().to_owned(),
                dest: root.path().join(format!("{i}.img")),
                max_bytes: png.len() as u64 * 2,
                bytes: png.clone(),
            });
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while writer.state.lock().unwrap().worker_running {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(std::fs::read_dir(root.path()).unwrap().count() <= 2);
    }

    #[test]
    fn disk_art_cache_writes_reads_sanitizes_sha256_and_evicts_lru_over_cap() {
        let root = tempfile::tempdir().unwrap();
        let cache_dir = root.path().join("art");
        let png = test_png_1x1([120, 40, 200]);
        let item_len = png.len() as u64;
        // Cap allows 2 images; writing a 3rd evicts the oldest down to the target watermark.
        let cache = DiskArtCache::new(cache_dir.clone(), item_len * 2);

        let p1 = cache
            .write_sync("https://example.test/one/{w}x{h}.jpg?token=x", THUMB, &png)
            .unwrap();
        let file_name = p1.file_name().unwrap().to_str().unwrap();
        assert!(file_name.ends_with(&format!("_{THUMB}.img")));
        assert_eq!(file_name.len(), 64 + 1 + 3 + 4);
        assert!(!file_name.contains('/') && !file_name.contains('?'));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = std::fs::metadata(&cache_dir).unwrap().permissions().mode() & 0o777;
            let file_mode = std::fs::metadata(&p1).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(file_mode, 0o600);
        }

        assert_eq!(
            cache.read("https://example.test/one/{w}x{h}.jpg?token=x", THUMB),
            Some(png.clone())
        );

        // Give p1 and p2 deterministic older mtimes so eviction order (p1 < p2 < p3) never flakes
        // on coarse filesystem clocks.
        let t1 = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let f1 = std::fs::OpenOptions::new().write(true).open(&p1).unwrap();
        let _ = f1.set_modified(t1);
        drop(f1);

        let p2 = cache
            .write_sync("https://example.test/two/{w}x{h}.jpg", THUMB, &png)
            .unwrap();
        let t2 = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_100);
        let f2 = std::fs::OpenOptions::new().write(true).open(&p2).unwrap();
        let _ = f2.set_modified(t2);
        drop(f2);

        let p3 = cache
            .write_sync("https://example.test/three/{w}x{h}.jpg", THUMB, &png)
            .unwrap();

        assert!(
            !p1.exists(),
            "oldest cached image should be evicted over cap"
        );
        assert!(p3.exists(), "most recent image must remain cached");
        // No lingering `.tmp` files left behind.
        for entry in std::fs::read_dir(&cache_dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.ends_with(".tmp"), "unexpected temp file: {name}");
        }
    }

    #[test]
    fn late_thumbnail_does_not_repopulate_a_replaced_buffer() {
        let mut cache = ArtCache::default();
        assert!(cache.claim("cover", SMALL));
        assert!(cache.claim("cover", LARGE));
        cache.finish("cover".into(), LARGE, dummy(1));
        cache.finish("cover".into(), SMALL, dummy(1));
        assert!(matches!(cache.map["cover"].small, Slot::Empty));
        assert!(matches!(cache.map["cover"].large, Slot::Ready(_)));
    }

    #[test]
    fn large_upgrade_releases_small_buffer_and_serves_both_sizes() {
        let mut cache = ArtCache::default();
        let tpl = "https://example.test/cover/{w}x{h}.jpg";
        assert!(cache.claim(tpl, SMALL));
        cache.finish(tpl.into(), SMALL, dummy(4));
        assert!(matches!(cache.map[tpl].small, Slot::Ready(_)));

        assert!(cache.claim(tpl, LARGE));
        cache.finish(tpl.into(), LARGE, dummy(8));
        assert!(matches!(cache.map[tpl].large, Slot::Ready(_)));
        assert!(
            matches!(cache.map[tpl].small, Slot::Empty),
            "small buffer should be released once large is ready"
        );
        assert!(
            !cache.claim(tpl, SMALL),
            "ready large image satisfies subsequent small claims"
        );
    }

    fn test_png_1x1(rgb: [u8; 3]) -> Vec<u8> {
        use flate2::{Compression, Crc, write::ZlibEncoder};
        use std::io::Write;

        fn chunk(kind: &[u8; 4], data: &[u8], out: &mut Vec<u8>) {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            let mut crc = Crc::new();
            crc.update(kind);
            crc.update(data);
            out.extend_from_slice(&crc.sum().to_be_bytes());
        }

        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&1u32.to_be_bytes());
        ihdr.extend_from_slice(&1u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        chunk(b"IHDR", &ihdr, &mut png);

        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&[0, rgb[0], rgb[1], rgb[2]]).unwrap();
        let idat = enc.finish().unwrap();
        chunk(b"IDAT", &idat, &mut png);
        chunk(b"IEND", &[], &mut png);
        png
    }

    #[test]
    fn local_download_artwork_takes_precedence_and_offline_mode_skips_http() {
        let local_png = test_png_1x1([220, 40, 60]);
        let remote_png = test_png_1x1([40, 120, 220]);
        let tpl = "https://example.test/cover/{w}x{h}.jpg";
        let url = "https://example.test/cover/360x360.jpg";

        // 1. Local download store artwork hits with zero remote HTTP call (even offline).
        let decoded = super::fetch_with(
            |t| {
                assert_eq!(t, tpl);
                Some(local_png.clone())
            },
            |_| panic!("must not fetch remotely when local download artwork exists"),
            tpl,
            url,
            16,
            true,
        )
        .expect("local PNG decodes");
        assert_eq!(decoded.px.size(), (16, 16));

        // 2. Missing local artwork in Offline Mode skips HTTP cleanly.
        let offline_miss = super::fetch_with(
            |_| None,
            |_| panic!("must not hit HTTP in offline mode"),
            tpl,
            url,
            16,
            true,
        );
        assert!(offline_miss.is_none());

        // 3. Missing local artwork while online falls back to remote HTTP.
        let remote_hit = super::fetch_with(
            |_| None,
            |u| {
                assert_eq!(u, url);
                Some(remote_png.clone())
            },
            tpl,
            url,
            16,
            false,
        )
        .expect("remote fallback decodes");
        assert_eq!(remote_hit.px.size(), (16, 16));

        // 4. Clearing missing slots lets offline misses retry once back online.
        let mut cache = ArtCache::default();
        assert!(cache.claim("miss", SMALL));
        cache.finish("miss".into(), SMALL, None);
        assert!(cache.claim("hit", SMALL));
        cache.finish("hit".into(), SMALL, dummy(4));
        assert!(!cache.claim("miss", SMALL));
        cache.clear_missing();
        assert!(cache.claim("miss", SMALL));
        assert!(!cache.claim("hit", SMALL));
    }

    // ── Local HTTP/1.1 keep-alive mock server & ArtLoader concurrency tests ──

    struct Gate {
        released: Mutex<bool>,
        cond: Condvar,
    }

    impl Gate {
        fn closed() -> Arc<Self> {
            Arc::new(Self {
                released: Mutex::new(false),
                cond: Condvar::new(),
            })
        }

        fn wait(&self) {
            let mut g = self.released.lock().unwrap();
            while !*g {
                g = self.cond.wait(g).unwrap();
            }
        }

        fn release(&self) {
            *self.released.lock().unwrap() = true;
            self.cond.notify_all();
        }
    }

    struct ServerState {
        png: Vec<u8>,
        active: AtomicUsize,
        peak_active: AtomicUsize,
        total_requests: AtomicUsize,
        tcp_connections: AtomicUsize,
        shutdown: AtomicBool,
        order: Mutex<Vec<String>>,
        active_cond: Condvar,
        active_lock: Mutex<usize>,
        delay: Duration,
        hero_delay: Duration,
        blocker_gate: Option<Arc<Gate>>,
    }

    struct MockArtServer {
        addr: std::net::SocketAddr,
        state: Arc<ServerState>,
        accept_thread: Option<std::thread::JoinHandle<()>>,
    }

    impl MockArtServer {
        fn start(delay: Duration, hero_delay: Duration, blocker_gate: Option<Arc<Gate>>) -> Self {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
            let addr = listener.local_addr().unwrap();
            let state = Arc::new(ServerState {
                png: test_png_1x1([42, 160, 230]),
                active: AtomicUsize::new(0),
                peak_active: AtomicUsize::new(0),
                total_requests: AtomicUsize::new(0),
                tcp_connections: AtomicUsize::new(0),
                shutdown: AtomicBool::new(false),
                order: Mutex::new(Vec::new()),
                active_cond: Condvar::new(),
                active_lock: Mutex::new(0),
                delay,
                hero_delay,
                blocker_gate,
            });
            let accept_state = Arc::clone(&state);
            let accept_thread = std::thread::spawn(move || {
                let mut handlers = Vec::new();
                for stream in listener.incoming() {
                    if accept_state.shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(stream) = stream else {
                        break;
                    };
                    accept_state.tcp_connections.fetch_add(1, Ordering::Relaxed);
                    let conn_state = Arc::clone(&accept_state);
                    handlers.push(std::thread::spawn(move || {
                        serve_keep_alive(stream, conn_state);
                    }));
                }
                for h in handlers {
                    let _ = h.join();
                }
            });
            Self {
                addr,
                state,
                accept_thread: Some(accept_thread),
            }
        }

        fn url(&self, path: &str) -> String {
            format!("http://{}{path}", self.addr)
        }

        fn peak_concurrent(&self) -> usize {
            self.state.peak_active.load(Ordering::SeqCst)
        }

        fn total_requests(&self) -> usize {
            self.state.total_requests.load(Ordering::SeqCst)
        }

        fn tcp_connections(&self) -> usize {
            self.state.tcp_connections.load(Ordering::SeqCst)
        }

        fn request_order(&self) -> Vec<String> {
            self.state.order.lock().unwrap().clone()
        }

        fn wait_for_active(&self, target: usize, timeout: Duration) {
            let deadline = std::time::Instant::now() + timeout;
            let mut g = self.state.active_lock.lock().unwrap();
            while *g < target {
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                assert!(
                    !rem.is_zero(),
                    "timed out waiting for {target} active requests (saw {})",
                    *g
                );
                g = self.state.active_cond.wait_timeout(g, rem).unwrap().0;
            }
        }
    }

    impl Drop for MockArtServer {
        fn drop(&mut self) {
            self.state.shutdown.store(true, Ordering::Release);
            if let Some(gate) = &self.state.blocker_gate {
                gate.release();
            }
            // Wake the blocking `listener.accept()` call cleanly.
            let _ = std::net::TcpStream::connect(self.addr);
            if let Some(handle) = self.accept_thread.take() {
                let _ = handle.join();
            }
        }
    }

    fn read_http_request_path(
        stream: &mut std::net::TcpStream,
        shutdown: &AtomicBool,
    ) -> Option<String> {
        use std::io::Read;
        let mut buf = Vec::with_capacity(512);
        let mut chunk = [0u8; 512];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => return None,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                    if buf.len() > 16 * 1024 {
                        return None;
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    if shutdown.load(Ordering::Acquire) {
                        return None;
                    }
                }
                Err(_) => return None,
            }
        }
        let head = std::str::from_utf8(&buf).ok()?;
        let line = head.lines().next()?;
        let path = line.split_whitespace().nth(1)?;
        Some(path.to_string())
    }

    fn serve_keep_alive(mut stream: std::net::TcpStream, state: Arc<ServerState>) {
        use std::io::Write;
        let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
        let _ = stream.set_nodelay(true);
        let response_header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
            state.png.len()
        );
        while let Some(path) = read_http_request_path(&mut stream, &state.shutdown) {
            let cur = state.active.fetch_add(1, Ordering::SeqCst) + 1;
            state.peak_active.fetch_max(cur, Ordering::SeqCst);
            state.total_requests.fetch_add(1, Ordering::SeqCst);
            {
                let mut g = state.active_lock.lock().unwrap();
                *g += 1;
                state.active_cond.notify_all();
            }
            state.order.lock().unwrap().push(path.clone());

            if path.starts_with("/blocker")
                && let Some(gate) = &state.blocker_gate
            {
                gate.wait();
            } else if path.starts_with("/hero") && !state.hero_delay.is_zero() {
                std::thread::sleep(state.hero_delay);
            } else if !state.delay.is_zero() {
                std::thread::sleep(state.delay);
            }

            let write_ok = stream.write_all(response_header.as_bytes()).is_ok()
                && stream.write_all(&state.png).is_ok()
                && stream.flush().is_ok();

            state.active.fetch_sub(1, Ordering::SeqCst);
            {
                let mut g = state.active_lock.lock().unwrap();
                *g = g.saturating_sub(1);
                state.active_cond.notify_all();
            }
            if !write_ok {
                break;
            }
        }
    }

    fn loopback_test_loader(
        max_workers: usize,
        max_queued: usize,
        offline_mode: bool,
    ) -> super::ArtLoader {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .https_only(false)
            .proxy(None)
            .http_status_as_error(false)
            .max_redirects(0)
            .max_idle_connections(16)
            .max_idle_connections_per_host(max_workers)
            .max_idle_age(Duration::from_secs(30))
            .timeout_connect(Some(Duration::from_secs(5)))
            .timeout_recv_response(Some(Duration::from_secs(10)))
            .timeout_global(Some(Duration::from_secs(15)))
            .build()
            .into();
        super::ArtLoader::with_runner(
            max_workers,
            max_queued,
            Duration::from_secs(2),
            offline_mode,
            Arc::new(move |req, _be, offline| {
                super::fetch_with(
                    |_| None,
                    |remote| {
                        super::fetch_http_bytes(&agent, remote, |u| {
                            u.starts_with("http://127.0.0.1:")
                        })
                    },
                    &req.template,
                    &req.url,
                    req.px,
                    offline,
                )
            }),
        )
    }

    type DoneLog = (Mutex<Vec<(String, u32, bool)>>, Condvar);

    fn wait_until_count(
        done: &DoneLog,
        expected: usize,
        timeout: Duration,
    ) -> Vec<(String, u32, bool)> {
        let deadline = std::time::Instant::now() + timeout;
        let mut g = done.0.lock().unwrap();
        while g.len() < expected {
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(
                !rem.is_zero(),
                "timed out waiting for {expected} artwork completions (got {})",
                g.len()
            );
            g = done.1.wait_timeout(g, rem).unwrap().0;
        }
        g.clone()
    }

    #[test]
    fn bounded_pool_caps_concurrent_http_requests_and_reuses_connections_across_240_artworks() {
        let server = MockArtServer::start(Duration::from_millis(2), Duration::ZERO, None);
        let loader = loopback_test_loader(
            super::MAX_CONCURRENT_FETCHES,
            super::MAX_QUEUED_FETCHES,
            false,
        );
        let done = Arc::new((Mutex::new(Vec::new()), Condvar::new()));

        const COUNT: usize = 240;
        for i in 0..COUNT {
            let tpl = format!("cover-{i}");
            let url = server.url(&format!("/cover-{i}/360x360.png"));
            let done_cb = Arc::clone(&done);
            let outcome = loader.enqueue(
                super::ArtRequest {
                    template: tpl,
                    url,
                    px: 16,
                    check_downloads: false,
                    offline_mode: false,
                },
                None,
                move |template, side, decoded| {
                    let mut g = done_cb.0.lock().unwrap();
                    g.push((template, side, decoded.is_some()));
                    done_cb.1.notify_all();
                },
            );
            assert!(outcome.accepted);
            assert!(outcome.evicted.is_empty());
        }

        let results = wait_until_count(&done, COUNT, Duration::from_secs(15));
        assert_eq!(results.len(), COUNT);
        assert!(
            results.iter().all(|(_, _, ok)| *ok),
            "every queued artwork should decode cleanly"
        );
        assert_eq!(server.total_requests(), COUNT);
        let peak = server.peak_concurrent();
        assert!(
            peak <= super::MAX_CONCURRENT_FETCHES,
            "peak concurrent HTTP requests ({peak}) exceeded cap ({})",
            super::MAX_CONCURRENT_FETCHES
        );
        assert!(
            peak >= 2,
            "expected parallel worker execution, saw peak {peak}"
        );
        let conns = server.tcp_connections();
        assert!(
            conns <= super::MAX_CONCURRENT_FETCHES * 2,
            "shared ureq::Agent should reuse keep-alive TCP sockets across {COUNT} requests (opened {conns})"
        );
    }

    #[test]
    fn duplicate_urls_enqueued_simultaneously_are_deduplicated_to_single_http_fetch() {
        let gate = Gate::closed();
        let server = MockArtServer::start(Duration::ZERO, Duration::ZERO, Some(Arc::clone(&gate)));
        let loader = loopback_test_loader(1, 64, false);
        let done = Arc::new((Mutex::new(Vec::new()), Condvar::new()));

        // Enqueue one gated blocker so it stays in-flight on the sole worker.
        let done_cb = Arc::clone(&done);
        let first = loader.enqueue(
            super::ArtRequest {
                template: "inflight-dup".into(),
                url: server.url("/blocker-dup"),
                px: 16,
                check_downloads: false,
                offline_mode: false,
            },
            None,
            move |template, side, decoded| {
                let mut g = done_cb.0.lock().unwrap();
                g.push((template, side, decoded.is_some()));
                done_cb.1.notify_all();
            },
        );
        assert!(first.accepted);
        server.wait_for_active(1, Duration::from_secs(5));

        // 20 duplicates of the in-flight key must all be deduplicated.
        for _ in 0..20 {
            let dup = loader.enqueue(
                super::ArtRequest {
                    template: "inflight-dup".into(),
                    url: server.url("/blocker-dup"),
                    px: 16,
                    check_downloads: false,
                    offline_mode: false,
                },
                None,
                |_, _, _| panic!("deduplicated in-flight callback must not fire"),
            );
            assert!(!dup.accepted);
        }

        // Enqueue one queued key, then 20 duplicates of that queued key.
        let done_cb = Arc::clone(&done);
        let queued = loader.enqueue(
            super::ArtRequest {
                template: "queued-dup".into(),
                url: server.url("/queued-dup"),
                px: 16,
                check_downloads: false,
                offline_mode: false,
            },
            None,
            move |template, side, decoded| {
                let mut g = done_cb.0.lock().unwrap();
                g.push((template, side, decoded.is_some()));
                done_cb.1.notify_all();
            },
        );
        assert!(queued.accepted);
        for _ in 0..20 {
            let dup = loader.enqueue(
                super::ArtRequest {
                    template: "queued-dup".into(),
                    url: server.url("/queued-dup"),
                    px: 16,
                    check_downloads: false,
                    offline_mode: false,
                },
                None,
                |_, _, _| panic!("deduplicated queued callback must not fire"),
            );
            assert!(!dup.accepted);
        }

        gate.release();
        let results = wait_until_count(&done, 2, Duration::from_secs(5));
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|(_, _, ok)| *ok));
        assert_eq!(
            server.total_requests(),
            2,
            "duplicates must coalesce to a single HTTP fetch per unique key"
        );
    }

    #[test]
    fn high_priority_large_artwork_jumps_ahead_of_queued_small_thumbnails() {
        let gate = Gate::closed();
        let server = MockArtServer::start(
            Duration::ZERO,
            Duration::from_millis(20),
            Some(Arc::clone(&gate)),
        );
        let loader = loopback_test_loader(2, 64, false);
        let done = Arc::new((Mutex::new(Vec::new()), Condvar::new()));

        // Occupy both workers with gated blockers.
        for i in 0..2 {
            let done_cb = Arc::clone(&done);
            let out = loader.enqueue(
                super::ArtRequest {
                    template: format!("blocker-{i}"),
                    url: server.url(&format!("/blocker-{i}")),
                    px: SMALL,
                    check_downloads: false,
                    offline_mode: false,
                },
                None,
                move |template, side, decoded| {
                    let mut g = done_cb.0.lock().unwrap();
                    g.push((template, side, decoded.is_some()));
                    done_cb.1.notify_all();
                },
            );
            assert!(out.accepted);
        }
        server.wait_for_active(2, Duration::from_secs(5));

        // Queue 30 SMALL thumbnails first.
        for i in 0..30 {
            let done_cb = Arc::clone(&done);
            let out = loader.enqueue(
                super::ArtRequest {
                    template: format!("small-{i}"),
                    url: server.url(&format!("/small-{i}")),
                    px: SMALL,
                    check_downloads: false,
                    offline_mode: false,
                },
                None,
                move |template, side, decoded| {
                    let mut g = done_cb.0.lock().unwrap();
                    g.push((template, side, decoded.is_some()));
                    done_cb.1.notify_all();
                },
            );
            assert!(out.accepted);
        }

        // Enqueue 2 LARGE hero covers AFTER all 30 SMALL thumbnails.
        for i in 0..2 {
            let done_cb = Arc::clone(&done);
            let out = loader.enqueue(
                super::ArtRequest {
                    template: format!("hero-{i}"),
                    url: server.url(&format!("/hero-{i}")),
                    px: LARGE,
                    check_downloads: false,
                    offline_mode: false,
                },
                None,
                move |template, side, decoded| {
                    let mut g = done_cb.0.lock().unwrap();
                    g.push((template, side, decoded.is_some()));
                    done_cb.1.notify_all();
                },
            );
            assert!(out.accepted);
        }

        gate.release();
        let results = wait_until_count(&done, 34, Duration::from_secs(15));
        assert_eq!(results.len(), 34);
        assert!(results.iter().all(|(_, _, ok)| *ok));

        let order = server.request_order();
        assert_eq!(order.len(), 34);
        assert!(order[0].starts_with("/blocker-"));
        assert!(order[1].starts_with("/blocker-"));
        assert!(
            order[2].starts_with("/hero-") && order[3].starts_with("/hero-"),
            "LARGE artwork must jump ahead of all queued SMALL thumbnails; got {:?}",
            &order[..6]
        );
    }

    #[test]
    fn offline_mode_suppresses_http_in_loader_and_live_toggle_blocks_queued_requests() {
        // 1. Offline from the start: zero HTTP requests even when 20 artworks are enqueued.
        let server = MockArtServer::start(Duration::ZERO, Duration::ZERO, None);
        let loader = loopback_test_loader(4, 64, true);
        let done = Arc::new((Mutex::new(Vec::new()), Condvar::new()));

        for i in 0..20 {
            let done_cb = Arc::clone(&done);
            let out = loader.enqueue(
                super::ArtRequest {
                    template: format!("offline-{i}"),
                    url: server.url(&format!("/offline-{i}")),
                    px: 16,
                    check_downloads: false,
                    offline_mode: true,
                },
                None,
                move |template, side, decoded| {
                    let mut g = done_cb.0.lock().unwrap();
                    g.push((template, side, decoded.is_some()));
                    done_cb.1.notify_all();
                },
            );
            assert!(out.accepted);
        }
        let results = wait_until_count(&done, 20, Duration::from_secs(5));
        assert!(results.iter().all(|(_, _, ok)| !*ok));
        assert_eq!(server.total_requests(), 0);

        // 2. Live Offline Mode toggle suppresses already-queued remote requests before they fire.
        let gate = Gate::closed();
        let live_server =
            MockArtServer::start(Duration::ZERO, Duration::ZERO, Some(Arc::clone(&gate)));
        let live_loader = loopback_test_loader(1, 64, false);
        let live_done = Arc::new((Mutex::new(Vec::new()), Condvar::new()));

        let done_cb = Arc::clone(&live_done);
        live_loader.enqueue(
            super::ArtRequest {
                template: "pre-offline".into(),
                url: live_server.url("/blocker-pre"),
                px: 16,
                check_downloads: false,
                offline_mode: false,
            },
            None,
            move |template, side, decoded| {
                let mut g = done_cb.0.lock().unwrap();
                g.push((template, side, decoded.is_some()));
                done_cb.1.notify_all();
            },
        );
        live_server.wait_for_active(1, Duration::from_secs(5));

        for i in 0..10 {
            let done_cb = Arc::clone(&live_done);
            live_loader.enqueue(
                super::ArtRequest {
                    template: format!("queued-before-offline-{i}"),
                    url: live_server.url(&format!("/queued-{i}")),
                    px: 16,
                    check_downloads: false,
                    offline_mode: false,
                },
                None,
                move |template, side, decoded| {
                    let mut g = done_cb.0.lock().unwrap();
                    g.push((template, side, decoded.is_some()));
                    done_cb.1.notify_all();
                },
            );
        }

        live_loader.set_offline_mode(true);
        gate.release();

        let live_results = wait_until_count(&live_done, 11, Duration::from_secs(5));
        assert_eq!(live_results.len(), 11);
        assert_eq!(
            live_server.total_requests(),
            1,
            "only the already-in-flight pre-toggle request should have hit HTTP"
        );
    }

    #[test]
    fn queue_eviction_upgrade_and_navigation_cancellation_release_loading_slots() {
        let gate = Gate::closed();
        let server = MockArtServer::start(Duration::ZERO, Duration::ZERO, Some(Arc::clone(&gate)));
        let loader = loopback_test_loader(1, 4, false);
        let mut cache = ArtCache::default();
        let done = Arc::new((Mutex::new(Vec::new()), Condvar::new()));

        // Occupy the single worker so queued items stay pending while we inspect eviction/cancel.
        assert!(cache.claim("blocker", 16));
        let done_cb = Arc::clone(&done);
        loader.enqueue(
            super::ArtRequest {
                template: "blocker".into(),
                url: server.url("/blocker-evict"),
                px: 16,
                check_downloads: false,
                offline_mode: false,
            },
            None,
            move |template, side, decoded| {
                let mut g = done_cb.0.lock().unwrap();
                g.push((template, side, decoded.is_some()));
                done_cb.1.notify_all();
            },
        );
        server.wait_for_active(1, Duration::from_secs(5));

        // Enqueue 6 SMALL items into a queue capped at 4 -> oldest 2 ("s-0", "s-1") must evict.
        let mut evicted_all = Vec::new();
        for i in 0..6 {
            let tpl = format!("s-{i}");
            assert!(cache.claim(&tpl, 16));
            let done_cb = Arc::clone(&done);
            let out = loader.enqueue(
                super::ArtRequest {
                    template: tpl.clone(),
                    url: server.url(&format!("/s-{i}")),
                    px: 16,
                    check_downloads: false,
                    offline_mode: false,
                },
                None,
                move |template, side, decoded| {
                    let mut g = done_cb.0.lock().unwrap();
                    g.push((template, side, decoded.is_some()));
                    done_cb.1.notify_all();
                },
            );
            assert!(out.accepted);
            for (ev_tpl, ev_px) in out.evicted {
                cache.cancel(&ev_tpl, ev_px);
                evicted_all.push(ev_tpl);
            }
        }
        assert_eq!(evicted_all, ["s-0", "s-1"]);
        // Cancelled/evicted entries must be re-claimable instead of stuck in Slot::Loading.
        assert!(cache.claim("s-0", 16));
        cache.cancel("s-0", 16);

        // Upgrading a queued SMALL ("s-5") to LARGE drops the redundant SMALL job cleanly.
        assert!(cache.claim("s-5", LARGE));
        let done_cb = Arc::clone(&done);
        let upgrade = loader.enqueue(
            super::ArtRequest {
                template: "s-5".into(),
                url: server.url("/s-5-large"),
                px: LARGE,
                check_downloads: false,
                offline_mode: false,
            },
            None,
            move |template, side, decoded| {
                let mut g = done_cb.0.lock().unwrap();
                g.push((template, side, decoded.is_some()));
                done_cb.1.notify_all();
            },
        );
        assert!(upgrade.accepted);
        assert_eq!(upgrade.evicted, vec![("s-5".to_string(), 16)]);
        for (ev_tpl, ev_px) in upgrade.evicted {
            cache.cancel(&ev_tpl, ev_px);
        }

        // Navigating away drops stale SMALL items ("s-2", "s-3") while keeping persistent ("s-4")
        // and high-priority LARGE ("s-5").
        let cancelled = loader.cancel_normal_except(|tpl| tpl == "s-4");
        let cancelled_names: Vec<_> = cancelled.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(cancelled_names, ["s-2", "s-3"]);
        for (tpl, px) in cancelled {
            cache.cancel(&tpl, px);
        }
        assert!(cache.claim("s-2", 16));

        gate.release();
        // Remaining completions: blocker + s-5 (LARGE) + s-4 (kept SMALL) = 3.
        let results = wait_until_count(&done, 3, Duration::from_secs(5));
        assert_eq!(results.len(), 3);
        assert_eq!(server.total_requests(), 3);
        let order = server.request_order();
        assert_eq!(order, ["/blocker-evict", "/s-5-large", "/s-4"]);
    }

    #[test]
    fn safe_https_url_and_redirect_resolution() {
        assert!(super::is_safe_https_url(
            "https://is1-ssl.mzstatic.com/image/thumb/Music/360x360bb.jpg"
        ));
        assert!(!super::is_safe_https_url(
            "http://is1-ssl.mzstatic.com/image/thumb/Music/360x360bb.jpg"
        ));
        assert!(!super::is_safe_https_url(
            "https://user:pass@is1-ssl.mzstatic.com/a.jpg"
        ));
        assert!(!super::is_safe_https_url(
            "https://is1-ssl.mzstatic.com/a\nb.jpg"
        ));
        assert_eq!(
            super::resolve_redirect("https://cdn.example.test/a/b.jpg", "/c/d.jpg").as_deref(),
            Some("https://cdn.example.test/c/d.jpg")
        );
        assert_eq!(
            super::resolve_redirect("https://cdn.example.test/a/b.jpg", "next.jpg").as_deref(),
            Some("https://cdn.example.test/a/next.jpg")
        );
        assert_eq!(
            super::resolve_redirect(
                "https://cdn.example.test/a/b.jpg",
                "//other.example.test/x.jpg"
            )
            .as_deref(),
            Some("https://other.example.test/x.jpg")
        );
    }
}
