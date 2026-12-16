//! A decrypted ALAC or AAC packet stream for one Apple Music track.
//!
//! The fMP4 downloads ahead on its own thread to absorb brief CDN stalls.
//! A dropped connection resumes with a range request from the next byte.

use crate::{
    Error, Result, SampleDecryptor,
    catalog::{self, Song},
    cbcs,
    fmp4::{self, Init},
    hls::{self, AacVariant, AlacVariant, CbcsMedia},
    media::Source,
    meter::{Meter, Window},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    io::{self, Read},
    sync::{Arc, Condvar, Mutex, MutexGuard, Weak},
    thread,
    time::{Duration, Instant},
};

/// Which rendition of a song to stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Want {
    /// Lossless. `hi_res` false caps the variant at 48 kHz.
    Alac { hi_res: bool },
    /// Stereo AAC-LC, 256 kbps on Apple Music.
    Aac,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Codec {
    Alac,
    Aac,
}

impl Codec {
    /// "alac" / "aac".
    pub fn as_str(self) -> &'static str {
        match self {
            Codec::Alac => "alac",
            Codec::Aac => "aac",
        }
    }

    /// The fMP4 sample entry format ('frma' original format when encrypted).
    pub fn fourcc(self) -> [u8; 4] {
        match self {
            Codec::Alac => *b"alac",
            Codec::Aac => *b"mp4a",
        }
    }
}

/// The variant [`Track::resolve`] picked from the master playlist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Selected {
    Alac(AlacVariant),
    Aac(AacVariant),
}

impl Selected {
    pub fn url(&self) -> &str {
        match self {
            Selected::Alac(v) => &v.url,
            Selected::Aac(v) => &v.url,
        }
    }

    pub fn codec(&self) -> Codec {
        match self {
            Selected::Alac(_) => Codec::Alac,
            Selected::Aac(_) => Codec::Aac,
        }
    }
}

/// What a track will play as, from the master playlist labels alone (no media
/// bytes needed). Mirrors the quality badge fields: ALAC has rate and bits,
/// AAC a bitrate. `None` = the master does not say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackFormat {
    pub codec: Codec,
    pub sample_rate: Option<u32>,
    pub bits: Option<u8>,
    pub bitrate_kbps: Option<u32>,
}

/// What to play, before any media bytes are fetched.
#[derive(Debug, Clone)]
pub struct Track {
    pub song: Song,
    pub variant: Selected,
    pub media: CbcsMedia,
    /// The master's stereo AAC variant when `variant` is lossless: what
    /// [`Track::aac_alternate`] plays when the network cannot carry lossless.
    pub aac: Option<AacVariant>,
}

impl Track {
    /// Catalog → master playlist → ALAC or AAC variant → media playlist.
    /// [`Want::Alac`] on a song without lossless is [`Error::Unavailable`]; ask
    /// again with [`Want::Aac`] to fall back.
    pub fn resolve(
        agent: &ureq::Agent,
        developer_token: &str,
        media_user_token: &str,
        storefront: &str,
        id: &str,
        want: Want,
    ) -> Result<Track> {
        Self::resolve_with_device_hls(
            agent,
            developer_token,
            media_user_token,
            storefront,
            id,
            want,
            |_| None,
        )
    }

    /// Like [`Self::resolve`], but asks `device_hls` (FairPlay lease manager) for
    /// the device-authenticated master playlist when `Want::Alac { hi_res: true }`
    /// is requested on a `hi-res-lossless` song whose public catalog `enhancedHls`
    /// only lists ≤48 kHz ALAC (or when `enhancedHls` is absent).
    pub fn resolve_with_device_hls(
        agent: &ureq::Agent,
        developer_token: &str,
        media_user_token: &str,
        storefront: &str,
        id: &str,
        want: Want,
        device_hls: impl FnOnce(&str) -> Option<String>,
    ) -> Result<Track> {
        Self::resolve_with_playlists(
            agent,
            developer_token,
            media_user_token,
            storefront,
            id,
            want,
            device_hls,
        )
        .map(|(track, _)| track)
    }

    pub fn resolve_with_playlists(
        agent: &ureq::Agent,
        developer_token: &str,
        media_user_token: &str,
        storefront: &str,
        id: &str,
        want: Want,
        device_hls: impl FnOnce(&str) -> Option<String>,
    ) -> Result<(Track, hls::Master)> {
        let song = catalog::song(agent, developer_token, media_user_token, storefront, id)?;
        if matches!(want, Want::Alac { .. }) && !song.lossless() {
            return Err(Error::Unavailable(
                "this song has no lossless version".into(),
            ));
        }
        let mut aac = None;
        let mut chosen = match song.enhanced_hls.as_deref() {
            Some(master_url) => {
                let master = hls::fetch_master(agent, master_url)?;
                aac = master.select_aac();
                select_variant(&master, want).map(|variant| (variant, master))
            }
            None => None,
        };
        let needs_device_hires = match (&want, chosen.as_ref().map(|(variant, _)| variant)) {
            (Want::Alac { hi_res: true }, Some(Selected::Alac(v))) => {
                song.hi_res() && v.rate <= 48_000
            }
            (_, None) => true,
            _ => false,
        };
        if needs_device_hires && let Some(dev_url) = device_hls(&song.id) {
            match hls::fetch_master(agent, &dev_url) {
                Ok(dev_master) => {
                    if aac.is_none() {
                        aac = dev_master.select_aac();
                    }
                    if let Some(dev_var) = select_variant(&dev_master, want)
                        && is_better_variant(&dev_var, chosen.as_ref().map(|(variant, _)| variant))
                    {
                        log::info!(
                            "upgraded {} via device HLS master ({:?} → {:?})",
                            song.id,
                            chosen.as_ref().map(|(variant, _)| variant.codec()),
                            dev_var.codec()
                        );
                        chosen = Some((dev_var, dev_master));
                    }
                }
                Err(e) => {
                    log::warn!(
                        "device HLS master for {} failed ({e}); keeping catalog",
                        song.id
                    );
                }
            }
        }
        let (variant, master) = chosen.ok_or_else(|| {
            Error::Unavailable(match want {
                Want::Alac { .. } => "no ALAC variant in the master playlist".into(),
                Want::Aac => "no stereo AAC variant in the master playlist".into(),
            })
        })?;
        let media = hls::fetch_media(agent, variant.url())?;
        let aac = aac.filter(|_| variant.codec() == Codec::Alac);
        Ok((
            Track {
                song,
                variant,
                media,
                aac,
            },
            master,
        ))
    }

    /// The same song as stereo AAC, from the master this lossless track came from:
    /// one media playlist request. [`Error::Unavailable`] without an AAC variant.
    pub fn aac_alternate(&self, agent: &ureq::Agent) -> Result<Track> {
        let variant = self.aac.clone().ok_or_else(|| {
            Error::Unavailable("no stereo AAC variant in the master playlist".into())
        })?;
        let media = hls::fetch_media(agent, &variant.url)?;
        Ok(Track {
            song: self.song.clone(),
            variant: Selected::Aac(variant),
            media,
            aac: None,
        })
    }

    /// Whether this track plays from a pinned download on disk.
    pub fn is_downloaded(&self) -> bool {
        self.media.file_url.starts_with("file:")
    }

    /// Whether the opening of the file (from byte 0) plays without the network: a pinned
    /// download, or bytes in the media cache.
    pub fn is_opening_cached(&self) -> bool {
        Source::media(&self.media).is_ok_and(|source| source.is_stored_at(0))
    }

    /// Average media bitrate in bits per second, from the file's byte ranges and
    /// declared duration. None when the playlist does not say.
    pub fn bits_per_sec(&self) -> Option<f64> {
        let secs = self
            .media
            .durations
            .iter()
            .filter(|d| **d > 0.0)
            .sum::<f64>();
        let first = self.media.ranges.first()?.0;
        let &(last, len) = self.media.ranges.last()?;
        let bytes = (last + len).checked_sub(first)?;
        (secs > 0.0 && bytes > 0).then(|| bytes as f64 * 8.0 / secs)
    }

    /// Opens the track's FairPlay key in the background (see [`SampleDecryptor::warm_key`]),
    /// so its first encrypted segment decrypts without waiting on the key server.
    pub fn warm_key<D: SampleDecryptor>(&self, decryptor: &D) {
        warm_track_key(decryptor, &self.media, &self.song.id);
    }

    pub fn codec(&self) -> Codec {
        self.variant.codec()
    }

    /// Codec and labelled format of the chosen variant.
    pub fn format(&self) -> TrackFormat {
        let nonzero = |v: u32| (v != 0).then_some(v);
        match &self.variant {
            Selected::Alac(v) => TrackFormat {
                codec: Codec::Alac,
                sample_rate: nonzero(v.rate),
                bits: (v.bits != 0).then_some(v.bits),
                bitrate_kbps: None,
            },
            Selected::Aac(v) => TrackFormat {
                codec: Codec::Aac,
                sample_rate: None,
                bits: None,
                bitrate_kbps: nonzero(v.bitrate_kbps),
            },
        }
    }

    /// The file's own length wins over the catalog's: it is where the stream ends.
    pub fn duration_ms(&self) -> u64 {
        match self.media.duration_ms() {
            0 => self.song.duration_ms,
            ms => ms,
        }
    }

    /// Whether the requested position is at or past the advertised end.
    pub fn is_at_end(&self, secs: f64) -> bool {
        let duration = self.duration_ms();
        duration != 0 && secs >= duration as f64 / 1000.0
    }
}

const STALL: Duration = Duration::from_secs(30);
const ATTEMPTS: u32 = 3;
const CHUNK: usize = 64 << 10;
/// Compressed bytes kept ahead of the decoder. Bounds memory while paused, yet
/// covers ~50 s of 192 kHz ALAC (~600 KB/s) so connection stalls of several
/// seconds never reach the 4 s PCM ring buffer.
const MAX_READ_AHEAD: usize = 32 << 20;

/// Keep about a minute of compressed audio ahead. A fixed 32 MiB budget
/// otherwise buffers over 17 minutes at 256 kbps. Round up to the next
/// allocation size and preserve the old ceiling for Hi-Res or unknown rates.
fn playback_read_ahead(bits_per_sec: Option<f64>) -> usize {
    let Some(rate) = bits_per_sec else {
        return MAX_READ_AHEAD;
    };
    ((rate * 60.0 / 8.0) as usize)
        .clamp(2 << 20, MAX_READ_AHEAD)
        .next_power_of_two()
}

#[derive(Default)]
struct Shared {
    buf: VecDeque<u8>,
    received: u64,
    /// Set once the body ended, cleanly (None) or not.
    end: Option<Option<String>>,
    progress: Option<Instant>,
    cancelled: bool,
    /// Maximum unread bytes for the selected rendition or prefetched opening.
    read_ahead: usize,
}

/// A body downloaded ahead on a worker thread. Dropping it stops the worker
/// at its next chunk.
pub struct Download {
    shared: Arc<(Mutex<Shared>, Condvar)>,
}

/// A [`Canceller`] for a download that may already be gone.
#[derive(Clone)]
pub struct WeakCanceller(Weak<(Mutex<Shared>, Condvar)>);

impl WeakCanceller {
    pub fn cancel(&self) {
        if let Some(shared) = self.0.upgrade() {
            Canceller(shared).cancel();
        }
    }

    /// The download was dropped: nothing is left to cancel.
    pub fn is_gone(&self) -> bool {
        self.0.strong_count() == 0
    }
}

/// Cancels a [`Download`] from any thread: a read waiting on it, or any later one,
/// fails at once instead of waiting up to [`STALL`] for bytes. The worker stops at
/// its next chunk.
#[derive(Clone)]
pub struct Canceller(Arc<(Mutex<Shared>, Condvar)>);

impl Canceller {
    pub fn cancel(&self) {
        let (lock, ready) = &*self.0;
        guard(lock).cancelled = true;
        ready.notify_all();
    }

    /// A canceller that does not keep the download (and its buffer) alive.
    pub fn downgrade(&self) -> WeakCanceller {
        WeakCanceller(Arc::downgrade(&self.0))
    }

    /// Downloaded bytes the reader has not taken yet.
    pub fn buffered(&self) -> usize {
        guard(&self.0.0).buf.len()
    }

    /// Whether the whole body arrived.
    pub fn is_complete(&self) -> bool {
        matches!(guard(&self.0.0).end, Some(None))
    }
}

fn guard(m: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Download {
    /// Fetch `url` from byte `start` to the end of the file.
    pub fn start(agent: ureq::Agent, url: String, start: u64) -> Result<Download> {
        Self::start_capped(agent, url, start, MAX_READ_AHEAD)
    }

    /// Like [`start`](Self::start), but keeps at most `read_ahead` bytes unread until
    /// [`uncap`](Self::uncap): the opening of a track that plays next.
    pub fn start_capped(
        agent: ureq::Agent,
        url: String,
        start: u64,
        read_ahead: usize,
    ) -> Result<Download> {
        Self::start_source(agent, Source::new(url, 0, false)?, start, read_ahead)
    }

    /// Like [`start_capped`](Self::start_capped) for a track's media file: served from
    /// a pinned download or the media cache when they hold it.
    pub fn start_media(
        agent: ureq::Agent,
        media: &CbcsMedia,
        start: u64,
        read_ahead: usize,
    ) -> Result<Download> {
        Self::start_source(agent, Source::media(media)?, start, read_ahead)
    }

    pub(crate) fn start_source(
        agent: ureq::Agent,
        source: Source,
        start: u64,
        read_ahead: usize,
    ) -> Result<Download> {
        let shared = Arc::new((
            Mutex::new(Shared {
                read_ahead: read_ahead.clamp(CHUNK, MAX_READ_AHEAD),
                ..Shared::default()
            }),
            Condvar::new(),
        ));
        let worker_shared = shared.clone();
        thread::Builder::new()
            .name("lyra-download".into())
            .spawn(move || {
                let result = fetch(&agent, &source, start, &worker_shared);
                let (lock, ready) = &*worker_shared;
                guard(lock).end = Some(result.err().map(|e| e.to_string()));
                ready.notify_all();
            })?;
        Ok(Download { shared })
    }

    /// Bytes downloaded so far, including those already read.
    pub fn received(&self) -> u64 {
        guard(&self.shared.0).received
    }

    pub fn canceller(&self) -> Canceller {
        Canceller(self.shared.clone())
    }

    /// Lets the download run [`MAX_READ_AHEAD`] ahead again.
    pub fn uncap(&self) {
        self.set_read_ahead(MAX_READ_AHEAD);
    }

    fn set_read_ahead(&self, bytes: usize) {
        let (lock, ready) = &*self.shared;
        guard(lock).read_ahead = bytes;
        ready.notify_all();
    }
}

fn fetch(
    agent: &ureq::Agent,
    source: &Source,
    start: u64,
    shared: &(Mutex<Shared>, Condvar),
) -> Result<()> {
    let (lock, ready) = shared;
    let mut offset = start;
    let mut failures = 0;
    let mut window = Window::default();
    loop {
        if guard(lock).cancelled {
            return Ok(());
        }
        match fetch_from(agent, source, &mut offset, shared, &mut window) {
            Ok(true) => return Ok(()),
            Ok(false) => failures = 0,
            Err(e) => {
                failures += 1;
                if failures >= ATTEMPTS {
                    return Err(e);
                }
                log::warn!("download interrupted at byte {offset} ({e}), resuming");
                let _ = ready.wait_timeout_while(
                    guard(lock),
                    Duration::from_secs(1 << (failures - 1)),
                    |s| !s.cancelled,
                );
            }
        }
    }
}

fn fetch_from(
    agent: &ureq::Agent,
    source: &Source,
    offset: &mut u64,
    (lock, ready): &(Mutex<Shared>, Condvar),
    window: &mut Window,
) -> Result<bool> {
    let mut body = source.open(agent, *offset, None)?;
    let mut chunk = vec![0u8; CHUNK];
    loop {
        let remaining = {
            let s = ready
                .wait_while(guard(lock), |s| !s.cancelled && s.buf.len() >= s.read_ahead)
                .unwrap_or_else(|e| e.into_inner());
            if s.cancelled {
                return Ok(true);
            }
            (s.read_ahead - s.buf.len()).min(CHUNK)
        };
        let began = Instant::now();
        let read = body.read(&mut chunk[..remaining]);
        let got = match &read {
            Ok(n) => *n as u64,
            Err(_) => 0,
        };
        // Bytes from the cache or a download say nothing about the network.
        if body.is_network() {
            if let Some(limit) = net_limit_bps() {
                let due = Duration::from_secs_f64(got as f64 * 8.0 / limit);
                if let Some(wait) = due.checked_sub(began.elapsed()) {
                    thread::sleep(wait);
                }
            }
            window.add(Meter::global(), got, began.elapsed());
        }
        let n = match read {
            Ok(0) => return Ok(body.is_last()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        *offset += n as u64;
        let mut s = guard(lock);
        let was_empty = s.buf.is_empty();
        s.buf.extend(&chunk[..n]);
        s.received += n as u64;
        s.progress = Some(Instant::now());
        drop(s);
        if was_empty {
            ready.notify_all();
        }
    }
}

/// A development knob for trying adaptive quality on a fast connection:
/// `LYRA_NET_LIMIT=<file>` caps every media download at the kbps written in the file,
/// read again each second (empty, 0 or missing: no cap).
fn net_limit_bps() -> Option<f64> {
    static PATH: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    static LIMIT: Mutex<Option<(Instant, Option<f64>)>> = Mutex::new(None);
    let path = PATH
        .get_or_init(|| std::env::var_os("LYRA_NET_LIMIT").map(Into::into))
        .as_ref()?;
    let mut cached = LIMIT.lock().unwrap_or_else(|e| e.into_inner());
    match *cached {
        Some((at, limit)) if at.elapsed() < Duration::from_secs(1) => limit,
        _ => {
            let limit = std::fs::read_to_string(path)
                .ok()
                .and_then(|s| s.trim().parse::<f64>().ok())
                .filter(|kbps| *kbps > 0.0)
                .map(|kbps| kbps * 1000.0);
            *cached = Some((Instant::now(), limit));
            limit
        }
    }
}

impl Read for Download {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let (lock, ready) = &*self.shared;
        let mut s = guard(lock);
        let waiting = Instant::now();
        loop {
            if s.cancelled {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "the download was cancelled",
                ));
            }
            let available = s.buf.len();
            if available > 0 {
                let n = available.min(out.len());
                let (first, second) = s.buf.as_slices();
                let head = n.min(first.len());
                out[..head].copy_from_slice(&first[..head]);
                out[head..n].copy_from_slice(&second[..n - head]);
                s.buf.drain(..n);
                let was_full = available >= s.read_ahead;
                drop(s);
                if was_full {
                    ready.notify_all();
                }
                return Ok(n);
            }
            match &s.end {
                Some(None) => return Ok(0),
                Some(Some(e)) => return Err(io::Error::other(e.clone())),
                None => {}
            }
            let since = s.progress.unwrap_or(waiting).max(waiting);
            if since.elapsed() >= STALL {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the download stalled",
                ));
            }
            s = ready
                .wait_timeout(s, Duration::from_millis(500))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

impl Drop for Download {
    fn drop(&mut self) {
        self.canceller().cancel();
    }
}

/// Decrypted ALAC or AAC packets of one track, in order.
pub struct AudioStream<D: SampleDecryptor> {
    reader: fmp4::Reader<Download>,
    canceller: Canceller,
    init: Init,
    codec: Codec,
    media: CbcsMedia,
    adam_id: String,
    decryptor: D,
    armed: Option<String>,
    defer_warmup: bool,
    segment: usize,
    pending: Option<(fmp4::Fragment, usize)>,
    cut: Cut,
}

/// Which samples of the downloaded fragments become packets.
#[derive(Debug)]
struct Cut {
    /// Start position in timescale units from the first downloaded fragment.
    skip: u64,
    base: Option<u64>,
    started: bool,
    /// AAC seek: feed the last dropped sample before the first kept one and
    /// discard its output, so the decoder's overlap-add starts primed (an MDCT
    /// roll of 1 packet).
    preroll: bool,
    dropped: Option<(Vec<u8>, u32)>,
    /// PCM frames the decoder must drop from the start of its output.
    discard_frames: u64,
    sample_rate: u32,
    timescale: u32,
}

impl Cut {
    fn first_packet(&mut self, fragment: &fmp4::Fragment) -> Option<usize> {
        if self.started {
            return Some(0);
        }
        // tfdt may be absolute or, without one, count from the first fragment read.
        let base = *self.base.get_or_insert(fragment.decode_time);
        let mut time = fragment.decode_time;
        for (index, sample) in fragment.samples.iter().enumerate() {
            let at = time.saturating_sub(base);
            time = time.saturating_add(u64::from(sample.duration));
            if at < self.skip && time.saturating_sub(base) <= self.skip {
                continue;
            }

            self.started = true;
            let mut discard = self.skip.saturating_sub(at);
            let mut first = index;
            if self.preroll && index > 0 {
                first -= 1;
                discard = discard.saturating_add(u64::from(fragment.samples[first].duration));
                self.dropped = None;
            } else if let Some((_, duration)) = &self.dropped {
                discard = discard.saturating_add(u64::from(*duration));
            }
            self.discard_frames = self.frames(discard);
            return Some(first);
        }
        // Preserve only one pre-roll packet if the seek passes this whole fragment.
        if self.preroll
            && let Some(last) = fragment.samples.last()
        {
            self.dropped = Some((fragment.data[last.range.clone()].to_vec(), last.duration));
        }
        None
    }

    /// Timescale units → PCM frames.
    fn frames(&self, units: u64) -> u64 {
        units.saturating_mul(u64::from(self.sample_rate)) / u64::from(self.timescale.max(1))
    }
}

/// The phase-2 name, kept for callers that only stream ALAC.
pub type AlacStream<D> = AudioStream<D>;

impl<D: SampleDecryptor> AudioStream<D> {
    /// Start at `start_secs`. A seek downloads the init section and then the
    /// file from the segment that holds that time; packets before it are dropped.
    pub fn open(
        agent: &ureq::Agent,
        track: &Track,
        decryptor: D,
        start_secs: f64,
    ) -> Result<AudioStream<D>> {
        Self::open_with(agent, track, decryptor, start_secs, None)
    }

    /// Like [`open`](Self::open). `head`, a download of this track's file from byte 0
    /// started ahead of time, is used when the stream starts at the top.
    pub fn open_with(
        agent: &ureq::Agent,
        track: &Track,
        decryptor: D,
        start_secs: f64,
        head: Option<Download>,
    ) -> Result<AudioStream<D>> {
        let media = track.media.clone();
        let source = Source::media(&media)?;
        let adam_id = track.song.id.clone();
        let codec = track.codec();
        let read_ahead = playback_read_ahead(track.bits_per_sec());
        let (mut segment, mut segment_start) = media.segment_for(start_secs);
        // Opening a license and decrypting a packet use the same native lock.
        // Give the decoder a head start on the shared key before the track
        // license can hold that lock. Short openings and seeks warm immediately.
        let defer_warmup = start_secs == 0.0
            && media.durations.first().is_some_and(|&d| d >= 6.0)
            && media
                .key_for(0)
                .is_some_and(|k| k.eq_ignore_ascii_case(hls::PREFETCH_KEY));
        let canceller;
        let (reader, init) = if segment == 0 {
            let download = match head {
                Some(head) => {
                    head.set_read_ahead(read_ahead);
                    head
                }
                None => Download::start_source(agent.clone(), source, 0, read_ahead)?,
            };
            canceller = download.canceller();
            if !defer_warmup {
                warm_track_key(&decryptor, &media, &adam_id);
            }
            fmp4::Reader::new(download)?
        } else {
            let (init_at, init_len) = media
                .init_range
                .ok_or_else(|| Error::Playlist("no init byte range to seek with".into()))?;
            // Opens the key while the init section and the first fragment download.
            warm_track_key(&decryptor, &media, &adam_id);
            let init = fetch_init(agent, &source, init_at, init_len)?;
            // The overlap for the first AAC access unit of a segment lives
            // in the preceding segment. Fetch it for seeks near the boundary.
            if codec == Codec::Aac
                && start_secs - segment_start < 1024.0 / f64::from(init.sample_rate)
            {
                segment -= 1;
                segment_start -= media.durations[segment];
            }
            let at = media.ranges[segment].0;
            let download = Download::start_source(agent.clone(), source, at, read_ahead)?;
            canceller = download.canceller();
            (fmp4::Reader::resume(download, init.clone(), at), init)
        };
        if init.codec != codec.fourcc() {
            return Err(Error::Unavailable(format!(
                "the media is not {}",
                codec.as_str().to_ascii_uppercase()
            )));
        }
        let skip = ((start_secs - segment_start).max(0.0) * f64::from(init.timescale)) as u64;
        let priming = if codec == Codec::Aac && segment == 0 {
            init.priming
        } else {
            0
        };
        let mut cut = Cut {
            skip: skip.saturating_add(priming),
            base: None,
            started: false,
            preroll: codec == Codec::Aac,
            dropped: None,
            discard_frames: 0,
            sample_rate: init.sample_rate,
            timescale: init.timescale,
        };
        if start_secs == 0.0 {
            cut.discard_frames = cut.frames(priming);
        }
        Ok(AudioStream {
            reader,
            canceller,
            init,
            codec,
            media,
            adam_id,
            decryptor,
            armed: None,
            defer_warmup,
            segment,
            pending: None,
            cut,
        })
    }

    pub fn init(&self) -> &Init {
        &self.init
    }

    /// Stops the download from another thread, e.g. while the decoder waits on a
    /// stalled connection; [`next_packet`](Self::next_packet) then fails at once.
    pub fn canceller(&self) -> Canceller {
        self.canceller.clone()
    }

    pub fn codec(&self) -> Codec {
        self.codec
    }

    /// PCM frames to drop from the start of the decoded output: the AAC
    /// encoder delay when starting at 0, or the pre-roll packet after an AAC
    /// seek. Final once [`next_packet`](Self::next_packet) returned a packet.
    pub fn discard_frames(&self) -> u64 {
        self.cut.discard_frames
    }

    /// The next ALAC frame or AAC access unit, or None at the end of the track.
    pub fn next_packet(&mut self) -> Result<Option<Vec<u8>>> {
        loop {
            if let Some((fragment, index)) = &mut self.pending {
                if let Some((packet, _)) = self.cut.dropped.take() {
                    return Ok(Some(packet));
                }
                if let Some(sample) = fragment.samples.get(*index) {
                    let packet = fragment.data[sample.range.clone()].to_vec();
                    *index += 1;
                    if *index == fragment.samples.len() {
                        self.pending = None;
                    }
                    return Ok(Some(packet));
                }
                self.pending = None;
            }
            let Some((mut fragment, first)) = self.reader.next_batch()? else {
                return Ok(None);
            };
            if first {
                if self.init.tenc.is_some() {
                    self.select_key(fragment.sample_description_index)?;
                }
                self.segment += 1;
            }
            self.decrypt(&mut fragment)?;
            // Three seconds fit inside the four-second PCM ring. On a fast
            // connection this is decoded long before the listener reaches it.
            if self.defer_warmup
                && self.cut.base.is_some_and(|base| {
                    fragment.decode_time.saturating_sub(base) >= 3 * u64::from(self.init.timescale)
                })
            {
                self.defer_warmup = false;
                warm_track_key(&self.decryptor, &self.media, &self.adam_id);
            }
            if let Some(index) = self.cut.first_packet(&fragment) {
                self.pending = Some((fragment, index));
            }
        }
    }

    fn select_key(&mut self, description: u32) -> Result<()> {
        let key = self
            .media
            .key_for_description(description)
            .or_else(|| self.media.key_for(self.segment))
            .ok_or_else(|| Error::Playlist("no FairPlay key for this segment".into()))?
            .to_owned();
        if self.armed.as_deref() != Some(&key) {
            self.open_key(&key)?;
        }
        Ok(())
    }

    fn decrypt(&mut self, fragment: &mut fmp4::Fragment) -> Result<()> {
        match cbcs::decrypt_fragment(&mut self.decryptor, &self.init, fragment) {
            Err(Error::StaleKey) => {
                // A lease refresh freed the context; the library opens a fresh one.
                log::info!("FairPlay key refreshed during playback");
                let key = self.armed.take().ok_or(Error::StaleKey)?;
                self.open_key(&key)?;
                cbcs::decrypt_fragment(&mut self.decryptor, &self.init, fragment)
            }
            other => other,
        }
    }

    fn open_key(&mut self, key: &str) -> Result<()> {
        self.armed = None;
        self.decryptor
            .open_key(hls::key_adam_id(&self.adam_id, key), key)
            .map_err(|e| {
                if self.media.file_url.starts_with("file:") {
                    Error::DownloadKey
                } else {
                    e
                }
            })?;
        self.armed = Some(key.to_owned());
        Ok(())
    }
}

/// Hint the decryptor to warm the track key in the background while segment 0
/// downloads and plays (Go's `go fairplay.WarmCBCSKey`). Never blocks stream open.
fn warm_track_key<D: SampleDecryptor>(decryptor: &D, media: &CbcsMedia, adam_id: &str) {
    let Some(key) = media
        .keys()
        .into_iter()
        .find(|k| !k.eq_ignore_ascii_case(hls::PREFETCH_KEY))
    else {
        return;
    };
    decryptor.warm_key(hls::key_adam_id(adam_id, key), key);
}

fn select_variant(master: &hls::Master, want: Want) -> Option<Selected> {
    match want {
        Want::Alac { hi_res } => master.select_alac(hi_res).map(Selected::Alac),
        Want::Aac => master.select_aac().map(Selected::Aac),
    }
}

fn is_better_variant(candidate: &Selected, current: Option<&Selected>) -> bool {
    match (candidate, current) {
        (_, None) => true,
        (Selected::Alac(c), Some(Selected::Alac(cur))) => (c.rate, c.bits) > (cur.rate, cur.bits),
        (Selected::Aac(c), Some(Selected::Aac(cur))) => c.bitrate_kbps > cur.bitrate_kbps,
        _ => false,
    }
}

fn fetch_init(agent: &ureq::Agent, source: &Source, at: u64, len: u64) -> Result<Init> {
    let end = at
        .checked_add(len)
        .filter(|_| (1..=4 << 20).contains(&len))
        .ok_or_else(|| Error::Playlist("init section size is out of range".into()))?;
    crate::retry("init section request", || {
        let mut bytes = Vec::with_capacity(len as usize);
        while bytes.len() < len as usize {
            let offset = at + bytes.len() as u64;
            let count = source
                .open(agent, offset, Some(end))?
                .read_to_end(&mut bytes)?;
            if count == 0 {
                return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
            }
        }
        Ok(fmp4::Reader::new(bytes.as_slice())?.1)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use fmp4::{Fragment, Sample};
    use std::{io::Write, net::TcpListener};

    fn local_server(
        serve: impl FnOnce(TcpListener) + Send + 'static,
    ) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/media", listener.local_addr().unwrap());
        (url, thread::spawn(move || serve(listener)))
    }

    fn read_request(socket: &mut std::net::TcpStream) -> String {
        let mut request = Vec::new();
        let mut byte = [0; 1];
        while !request.ends_with(b"\r\n\r\n") {
            socket.read_exact(&mut byte).unwrap();
            request.push(byte[0]);
        }
        String::from_utf8(request).unwrap().to_ascii_lowercase()
    }

    #[test]
    fn playback_read_ahead_scales_with_the_rendition() {
        assert_eq!(playback_read_ahead(Some(256_000.0)), 2 << 20);
        assert_eq!(playback_read_ahead(Some(1_000_000.0)), 8 << 20);
        assert_eq!(playback_read_ahead(Some(6_000_000.0)), MAX_READ_AHEAD);
        assert_eq!(playback_read_ahead(None), MAX_READ_AHEAD);
    }

    #[test]
    fn download_limits_read_ahead() {
        const BODY: usize = MAX_READ_AHEAD + (4 << 20);
        let (url, worker) = local_server(|listener| {
            let (mut socket, _) = listener.accept().unwrap();
            read_request(&mut socket);
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {BODY}\r\n\r\n").unwrap();
            socket.write_all(&vec![42; BODY]).unwrap();
        });
        let mut download = Download::start(ureq::Agent::new_with_defaults(), url, 0).unwrap();
        let (state, ready) = &*download.shared;
        let (state, _) = ready
            .wait_timeout_while(guard(state), Duration::from_secs(1), |s| s.end.is_none())
            .unwrap();
        let read_ahead = state.buf.len();
        drop(state);
        let mut body = Vec::new();
        download.read_to_end(&mut body).unwrap();
        worker.join().unwrap();
        assert_eq!(body, vec![42; BODY]);
        assert!(
            read_ahead <= MAX_READ_AHEAD,
            "buffered {read_ahead} bytes without a reader"
        );
        assert_eq!(download.received(), BODY as u64);
    }

    #[test]
    fn a_capped_download_waits_until_uncapped() {
        const BODY: usize = 4 << 20;
        const CAP: usize = 1 << 20;
        let (url, worker) = local_server(|listener| {
            let (mut socket, _) = listener.accept().unwrap();
            read_request(&mut socket);
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {BODY}\r\n\r\n").unwrap();
            socket.write_all(&vec![7; BODY]).unwrap();
        });
        let mut download =
            Download::start_capped(ureq::Agent::new_with_defaults(), url, 0, CAP).unwrap();
        let handle = download.canceller();
        let deadline = Instant::now() + Duration::from_secs(5);
        while handle.buffered() < CAP {
            assert!(
                Instant::now() < deadline,
                "the capped download never filled"
            );
            thread::sleep(Duration::from_millis(10));
        }
        thread::sleep(Duration::from_millis(100));
        assert_eq!(handle.buffered(), CAP, "read past its cap");
        assert!(!handle.is_complete());
        download.uncap();
        let mut body = Vec::new();
        download.read_to_end(&mut body).unwrap();
        worker.join().unwrap();
        assert_eq!(body.len(), BODY);
        assert!(handle.is_complete());
    }

    #[test]
    fn cancel_ends_a_read_waiting_on_a_stalled_download() {
        let (release, released) = std::sync::mpsc::channel::<()>();
        let (url, worker) = local_server(move |listener| {
            let (mut socket, _) = listener.accept().unwrap();
            read_request(&mut socket);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nab")
                .unwrap();
            // Stall with the body unfinished until the test is done.
            let _ = released.recv();
        });
        let mut download = Download::start(ureq::Agent::new_with_defaults(), url, 0).unwrap();
        let mut first = [0; 2];
        download.read_exact(&mut first).unwrap();
        assert_eq!(&first, b"ab");
        let canceller = download.canceller();
        let reader = thread::spawn(move || {
            let started = Instant::now();
            let result = download.read(&mut [0; 8]);
            (result.map_err(|e| e.kind()), started.elapsed())
        });
        thread::sleep(Duration::from_millis(200));
        canceller.cancel();
        let (result, waited) = reader.join().unwrap();
        assert_eq!(result, Err(io::ErrorKind::ConnectionAborted));
        assert!(waited < Duration::from_secs(2), "read waited {waited:?}");
        drop(release);
        worker.join().unwrap();
    }

    #[test]
    fn download_resumes_at_the_next_byte_after_a_partial_body() {
        let (url, worker) = local_server(|listener| {
            listener.set_nonblocking(true).unwrap();
            let accept = || {
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    match listener.accept() {
                        Ok((socket, _)) => return Some(socket),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            if Instant::now() >= deadline {
                                return None;
                            }
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(e) => panic!("accept: {e}"),
                    }
                }
            };
            let mut first = accept().unwrap();
            read_request(&mut first);
            first
                .write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 5-7/12\r\nConnection: close\r\n\r\nabc")
                .unwrap();
            drop(first);
            if let Some(mut resumed) = accept() {
                assert!(read_request(&mut resumed).contains("range: bytes=8-\r\n"));
                resumed
                    .write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 4\r\nContent-Range: bytes 8-11/12\r\n\r\ndefg")
                    .unwrap();
            }
        });
        let mut download = Download::start(ureq::Agent::new_with_defaults(), url, 5).unwrap();
        let mut body = Vec::new();
        download.read_to_end(&mut body).unwrap();
        assert_eq!(body, b"abcdefg");
        worker.join().unwrap();
    }

    fn fragment(decode_time: u64, first: u8, n: u8) -> Fragment {
        Fragment {
            sequence: 0,
            decode_time,
            sample_description_index: 1,
            data: (first..first + n).collect(),
            samples: (0..usize::from(n))
                .map(|i| Sample {
                    range: i..i + 1,
                    duration: 1024,
                    iv: Vec::new(),
                    subsamples: Vec::new(),
                })
                .collect(),
        }
    }

    fn cut(skip: u64, preroll: bool) -> Cut {
        Cut {
            skip,
            base: None,
            started: false,
            preroll,
            dropped: None,
            discard_frames: 0,
            sample_rate: 44100,
            timescale: 44100,
        }
    }

    fn run(c: &mut Cut, frags: &[Fragment]) -> Vec<u8> {
        let mut out = Vec::new();
        for f in frags {
            if let Some(index) = c.first_packet(f) {
                if let Some((packet, _)) = c.dropped.take() {
                    out.extend(packet);
                }
                for sample in &f.samples[index..] {
                    out.extend_from_slice(&f.data[sample.range.clone()]);
                }
            }
        }
        out
    }

    #[test]
    fn no_skip_keeps_everything() {
        // Playing from the top: no pre-roll (the edit list priming is set by open).
        let mut c = cut(0, false);
        assert_eq!(
            run(&mut c, &[fragment(0, 0, 3), fragment(3072, 3, 2)]),
            [0, 1, 2, 3, 4]
        );
        assert_eq!(c.discard_frames, 0);
    }

    #[test]
    fn alac_seek_keeps_the_playable_part_of_the_target_packet() {
        let mut c = cut(2500, false);
        assert_eq!(
            run(&mut c, &[fragment(90_000, 10, 4), fragment(94_096, 14, 2)]),
            [12, 13, 14, 15]
        );
        assert_eq!(c.discard_frames, 452);
    }

    #[test]
    fn aac_seek_feeds_one_preroll_packet_and_discards_its_frames() {
        let mut c = cut(2500, true);
        assert_eq!(
            run(&mut c, &[fragment(0, 10, 2), fragment(2048, 12, 3)]),
            [11, 12, 13, 14]
        );
        assert_eq!(c.discard_frames, 1024 + 452);
        // A closer pre-roll in the kept fragment replaces the prior fragment's.
        let mut c = cut(3500, true);
        assert_eq!(
            run(&mut c, &[fragment(0, 10, 2), fragment(2048, 12, 3)]),
            [12, 13, 14]
        );
        assert_eq!(c.discard_frames, 1024 + 428);
        // Beginning of the track: keep the part after the cut.
        let mut c = cut(500, true);
        assert_eq!(run(&mut c, &[fragment(0, 0, 3)]), [0, 1, 2]);
        assert_eq!(c.discard_frames, 500);
        // At a segment boundary a packet from the preceding fragment primes the decoder.
        let mut c = cut(2048, true);
        assert_eq!(
            run(&mut c, &[fragment(0, 0, 2), fragment(2048, 2, 2)]),
            [1, 2, 3]
        );
        assert_eq!(c.discard_frames, 1024);
        // Past the end: nothing kept, nothing to discard.
        let mut c = cut(1024, true);
        assert_eq!(run(&mut c, &[fragment(7, 0, 1)]), [] as [u8; 0]);
        assert_eq!(c.discard_frames, 0);
    }

    #[test]
    fn discard_converts_timescale_to_frames() {
        let mut c = cut(0, true);
        c.timescale = 90_000;
        assert_eq!(c.frames(4320), 2116);
        c.timescale = 0;
        assert_eq!(c.frames(10), 441_000);
    }

    #[test]
    fn device_hires_variant_upgrades_catalog_48k() {
        let cat48 = Selected::Alac(AlacVariant {
            url: "https://cat/48.m3u8".into(),
            rate: 48_000,
            bits: 24,
        });
        let dev192 = Selected::Alac(AlacVariant {
            url: "https://dev/192.m3u8".into(),
            rate: 192_000,
            bits: 24,
        });
        let dev48 = Selected::Alac(AlacVariant {
            url: "https://dev/48.m3u8".into(),
            rate: 48_000,
            bits: 24,
        });
        assert!(is_better_variant(&dev192, Some(&cat48)));
        assert!(!is_better_variant(&dev48, Some(&cat48)));
        assert!(is_better_variant(&cat48, None));
    }
}
