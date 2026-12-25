//! Native stereo playback. Decoding and PipeWire each have their own worker.
//! No Apple account, playback service, or desktop event loop is required.
#![cfg_attr(unix, forbid(unsafe_code))]
// Windows' audio interface is COM, which has no safe form. Only the two modules that use it may.
#![cfg_attr(windows, deny(unsafe_code))]

pub mod automix;
mod decode;
#[cfg_attr(windows, path = "devices_windows.rs", allow(unsafe_code))]
mod devices;
mod eac3;
mod eq;
mod limiter;
pub mod loudness;
pub mod mixer;
mod output;
mod overlap;
#[cfg(unix)]
mod rates;
pub mod sing_along;
mod volume;

pub use automix::{AutoMixPlan, IntroAnalysis, OutroAnalysis, TempoEstimate};
pub use decode::{Block, Decoder, Format, Handoff, PacketSource};
pub use devices::{DeviceKind, OutputDevice, output_devices, output_devices_cached};
pub use eac3::ChannelLayout;
pub use eq::{EQ_BANDS_HZ, EqFilter, Equalizer};
pub use loudness::{GainNormalizer, LoudnessMeter, compute_gain_db};
pub use lyra_core::{Blend, LoudnessSettings, SingAlongSettings, TransitionMode};
pub use mixer::{BassSwapFilter, MixedOverlap, equal_power_gains, mix_overlap, soft_clip_to_i32};
pub use sing_along::VocalReducer;
pub use volume::volume_gain;

impl<D: lyra_stream::SampleDecryptor + Send> PacketSource for lyra_stream::stream::AudioStream<D> {
    fn next_packet(
        &mut self,
    ) -> std::result::Result<Option<Vec<u8>>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(lyra_stream::stream::AudioStream::next_packet(self)?)
    }

    fn discard_frames(&self) -> u64 {
        lyra_stream::stream::AudioStream::discard_frames(self)
    }
}

impl Decoder {
    /// Decode a decrypted Apple Music stream (ALAC, AAC, or Dolby Atmos in stereo).
    pub fn apple<D: lyra_stream::SampleDecryptor + Send + 'static>(
        stream: lyra_stream::stream::AudioStream<D>,
    ) -> Result<Self> {
        Self::apple_with_layout(stream, ChannelLayout::Stereo)
    }

    /// Decode a decrypted Apple Music stream, rendering Dolby Atmos (`ec-3`) to `layout`.
    pub fn apple_with_layout<D: lyra_stream::SampleDecryptor + Send + 'static>(
        stream: lyra_stream::stream::AudioStream<D>,
        layout: ChannelLayout,
    ) -> Result<Self> {
        let config = stream.init().codec_config.clone();
        match stream.codec() {
            lyra_stream::stream::Codec::Atmos => Decoder::eac3(&config, layout, Box::new(stream)),
            lyra_stream::stream::Codec::Alac => Decoder::alac(&config, Box::new(stream)),
            lyra_stream::stream::Codec::Aac => Decoder::aac(&config, Box::new(stream)),
        }
    }

    /// Decodes a file from the user's library, from `start`.
    pub fn library(
        reader: lyra_stream::library::LibraryReader,
        start: std::time::Duration,
    ) -> Result<Self> {
        Decoder::media(Box::new(LibrarySource(reader)), start, true).map_err(|e| match e {
            Error::Decode(symphonia::core::errors::Error::IoError(e)) => Error::Io(e),
            other => other,
        })
    }
}

struct LibrarySource(lyra_stream::library::LibraryReader);

impl std::io::Read for LibrarySource {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(out)
    }
}

impl std::io::Seek for LibrarySource {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        self.0.seek(to)
    }
}

impl symphonia::core::io::MediaSource for LibrarySource {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.0.file_len())
    }
}

use automix::plan::{Decision, MixPlan};
use lyra_core::SongAnalysis;
use overlap::{Overlap, Overlaps};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("file: {0}")]
    Io(#[from] std::io::Error),
    #[error("decode: {0}")]
    Decode(#[from] symphonia::core::errors::Error),
    #[error("eac3: {0}")]
    Eac3(String),
    #[error("unsupported source: {0}")]
    Source(&'static str),
    #[cfg(unix)]
    #[error("PipeWire: {0}")]
    PipeWire(#[from] pipewire::Error),
    #[error("output: {0}")]
    Output(String),
    #[error("audio worker panicked")]
    Worker,
    /// The [`PacketSource`] failed (network, decryption, container).
    #[error("stream: {0}")]
    Stream(Box<dyn std::error::Error + Send + Sync>),
}

pub type Result<T> = std::result::Result<T, Error>;

pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn frames_time(frames: u64, rate: u32) -> std::time::Duration {
    let nanos = u128::from(frames) * 1_000_000_000 / u128::from(rate.max(1));
    std::time::Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}

#[derive(Debug, Clone)]
pub struct Output {
    /// PipeWire node name ([`OutputDevice::node_name`]) or object serial.
    /// None follows the system default throughout playback.
    pub target: Option<String>,
    /// Request an exclusive link. Implies `strict_rate`. Neither this nor matching
    /// rates proves bit identity.
    pub exclusive: bool,
    /// Disable PipeWire stream resampling and fail if the graph clock rate differs
    /// from the source rate. When false (the default), the stream still requests
    /// the native `node.rate` so capable sinks switch cleanly without resampling,
    /// while fixed-rate devices (e.g. 48 kHz laptop speakers) or shared sinks fall
    /// back to resampling instead of refusing playback.
    pub strict_rate: bool,
    /// Initial volume slider position, 0.0..=1.0 (see [`volume_gain`]).
    /// 1.0, the default, leaves samples untouched.
    pub volume: f32,
    /// Initial equalizer. None, the default, is an exact bypass.
    pub equalizer: Option<Equalizer>,
    /// Initial Sound Check / loudness normalisation settings.
    pub loudness_norm: LoudnessSettings,
    /// Initial known loudness gain in dB (from cache or `iTunNORM`) for the starting track.
    pub loudness_gain_db: Option<f32>,
    /// Initial Sing-Along real-time vocal reduction settings.
    pub sing_along: SingAlongSettings,
    /// For 5.1 output: label the surround pair `RL`/`RR` instead of `SL`/`SR`
    /// to match standard Linux ALSA/PipeWire `surround51` sinks.
    pub surround_rear_51: bool,
    /// Initial playback start offset inside the opening track (used to tag loudness measurements
    /// so seeks/partial snippets never poison persistent Sound Check caches).
    pub start_offset: Duration,
}

impl Default for Output {
    fn default() -> Self {
        Self {
            target: None,
            exclusive: false,
            strict_rate: false,
            volume: 1.0,
            equalizer: None,
            loudness_norm: LoudnessSettings::default(),
            loudness_gain_db: None,
            sing_along: SingAlongSettings::default(),
            surround_rear_51: true,
            start_offset: Duration::ZERO,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlayerState {
    /// Buffering and connecting; nothing has reached PipeWire yet.
    Starting,
    Playing,
    /// Paused by the user or because the playing output disappeared.
    Paused,
    /// The workers ended without error: the track drained to the device, or
    /// [`Player::stop`] was called.
    Finished,
    Failed(String),
}

const RUNNING: u8 = 0;
const FINISHED: u8 = 1;
const FAILED: u8 = 2;

/// A prepared next track queued onto an active [`Player`] for gapless, crossfade,
/// or AutoMix playback.
pub struct QueuedTrack {
    pub track_id: String,
    pub decoder: Decoder,
    pub mode: TransitionMode,
    /// True when this track is the sequential next song on the same album.
    pub same_album: bool,
    /// Known total duration of the next track, if available.
    pub duration: Option<Duration>,
    /// Known Sound Check / cached loudness gain in dB for Track B, if available.
    pub loudness_gain_db: Option<f32>,
    /// Apple's analysis of the playing song and of this one, for AutoMix. Without it the
    /// transition is planned from the last and first seconds of audio.
    pub analyses: Option<(Arc<SongAnalysis>, Arc<SongAnalysis>)>,
}

/// How a queued track joins on to the playing one.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Join {
    /// Right behind its last frame.
    Gapless,
    /// Over its last frames, this many at most.
    Tail(usize),
    /// Where Apple's analysis of both songs says.
    Planned(MixPlan),
    /// As the plan's ending dies away, without overlap: the output has to stop for a moment to
    /// change to this track's sample rate.
    Apart(MixPlan),
}

/// A queued track, and how it joins once that is decided.
struct Queued {
    track: QueuedTrack,
    planned: Option<Decision>,
}

impl Queued {
    /// `position` is how far into the playing song the decode thread is, in seconds.
    fn join(&mut self, rate: u32, channels: u8, position: f64) -> Join {
        let track = &self.track;
        let format = track.decoder.format();
        let secs = mixer::lookahead_secs(
            track.mode,
            track.same_album,
            rate,
            format.rate,
            channels,
            format.channels,
        );
        let apart = format.rate != rate
            && format.channels == channels
            && track.mode == TransitionMode::AutoMix
            && !track.same_album;
        if secs == 0.0 && !apart {
            return Join::Gapless;
        }
        if track.mode == TransitionMode::AutoMix
            && let Some((from, to)) = &track.analyses
        {
            let decision = self
                .planned
                .get_or_insert_with(|| automix::plan::decide(from, to, position, apart));
            match decision {
                Decision::LeaveWhole => return Join::Gapless,
                Decision::Mix(plan) if apart => return Join::Apart(plan.clone()),
                Decision::Mix(plan) => return Join::Planned(plan.clone()),
                Decision::Unknown => {}
            }
        }
        if apart {
            return Join::Gapless;
        }
        Join::Tail((secs * f64::from(rate)).round() as usize)
    }
}

/// Completed online EBU R128 loudness measurement for a track that finished decoding
/// during seamless playback.
#[derive(Clone, Debug, PartialEq)]
pub struct CompletedMeasurement {
    pub track_id: String,
    pub integrated_lufs: f32,
    pub peak: f32,
    pub measured_secs: f32,
    /// Where playback started inside this track (non-zero on seeks).
    pub start_offset: Duration,
    /// Known total duration of this track, if available.
    pub duration: Option<Duration>,
}

#[derive(Clone, Copy, Debug)]
struct LiveMeasurement {
    integrated_lufs: f32,
    peak: f32,
    measured_secs: f32,
}

/// Audible track transition point inside the current PipeWire format segment.
pub(crate) struct TrackBoundary {
    /// Segment frame count at which Track B becomes the active track.
    pub at_frame: u64,
    /// Elapsed position inside Track B at `at_frame` (zero for gapless;
    /// overlap midpoint + intro skip for crossfade/AutoMix).
    pub b_offset: Duration,
    pub track_id: String,
    pub format: Format,
    pub duration: Option<Duration>,
    /// Track B's known loudness gain in dB (or `None` to rely on online adaptive measurement).
    pub loudness_gain_db: Option<f32>,
    /// Segment frame index at which any crossfade overlap finishes (`0` when gapless).
    pub overlap_end_frame: u64,
    /// True when the RT callback already received a frame-accurate `ScheduledGain` for this boundary.
    pub rt_gain_scheduled: bool,
}

struct TrackClock {
    track_id: Option<String>,
    format: Format,
    duration: Option<Duration>,
    /// Audio played for the active track before `segment_start_frame` (across rate changes
    /// or before a crossfade flip point).
    played_before: Duration,
    /// Segment frame count corresponding to `played_before`.
    segment_start_frame: u64,
    /// Pending audible track boundaries in monotonic `at_frame` order.
    boundaries: VecDeque<TrackBoundary>,
    /// Mixed overlaps in this segment that have not finished playing.
    overlaps: Overlaps,
}

/// Shared between the handle, the PipeWire thread and the decode thread.
/// Locks for settings, track transitions, and disconnects are only taken off the realtime thread.
struct Controls {
    paused: AtomicBool,
    disconnected: Mutex<Option<String>>,
    notify: Box<dyn Fn() + Send + Sync>,
    stopped: AtomicBool,
    waiting: AtomicBool,
    /// Written by the realtime callback as it plays.
    submitted: Arc<AtomicU64>,
    /// f32 bits of the volume slider.
    volume: AtomicU32,
    equalizer: Mutex<Option<Equalizer>>,
    equalizer_version: AtomicU64,
    loudness_norm: Mutex<LoudnessSettings>,
    /// Known static gain in dB for the active track (from cache or `iTunNORM`), or `None` when
    /// measuring online.
    loudness_gain_db: Mutex<Option<f32>>,
    /// Conservative online adaptive gain in dB used when `loudness_gain_db` is `None`.
    adaptive_gain_db: Mutex<f32>,
    loudness_version: AtomicU64,
    sing_along: Mutex<SingAlongSettings>,
    sing_along_version: AtomicU64,
    /// True when Sing-Along is enabled by the user yet bypassed by the audio engine (mono or unsupported layout).
    sing_along_bypassed: Arc<AtomicBool>,
    /// Latest online EBU R128 measurement for the currently audible track.
    measured: Mutex<Option<LiveMeasurement>>,
    /// Staged online measurements for upcoming tracks decoded ahead in the ring buffer (keyed by track_gen).
    staged_measurements: Mutex<HashMap<u64, LiveMeasurement>>,
    /// Segment frame index at which an active crossfade overlap ends (prevents premature adaptive gain bumps).
    overlap_end_frame: AtomicU64,
    /// Finalized measurements for tracks that completed via seamless transitions.
    completed_measurements: Mutex<Vec<CompletedMeasurement>>,
    outcome: AtomicU8,
    failure: Mutex<Option<String>>,
    /// Active track identity, format, duration, and segment-relative clock.
    clock: Mutex<TrackClock>,
    /// Lock-free frame where a mixed overlap next starts or ends (`u64::MAX` when none).
    overlap_edge: AtomicU64,
    /// Lock-free earliest pending boundary frame (`u64::MAX` when none).
    next_boundary_frame: AtomicU64,
    /// Number of audible track transitions completed on this player.
    transitions: AtomicU64,
    /// Fast lock-free flag indicating whether `next_track` holds a queued track.
    has_next: AtomicBool,
    /// Prepared next track awaiting transition at Track A's tail.
    next_track: Mutex<Option<Queued>>,
    /// The rate `submitted` counts at.
    rate: AtomicU32,
    /// PipeWire main-loop wakeup channel for instant control response (stop/pause/volume/EQ).
    #[cfg(unix)]
    wake_tx: Mutex<Option<pipewire::channel::Sender<()>>>,
    #[cfg(windows)]
    wake_tx: Mutex<Option<output::Waker>>,
    /// Active decode thread, unparked on resume/stop/queue changes instead of waiting out a park timeout.
    decode_thread: Mutex<Option<thread::Thread>>,
}

impl Controls {
    fn new(
        output: &Output,
        format: Format,
        track_id: Option<String>,
        duration: Option<Duration>,
    ) -> Self {
        Self {
            paused: AtomicBool::new(false),
            disconnected: Mutex::new(None),
            notify: Box::new(|| {}),
            stopped: AtomicBool::new(false),
            waiting: AtomicBool::new(false),
            submitted: Arc::new(AtomicU64::new(0)),
            volume: AtomicU32::new(volume::slider(output.volume).unwrap_or(1.0).to_bits()),
            equalizer: Mutex::new(output.equalizer),
            equalizer_version: AtomicU64::new(0),
            loudness_norm: Mutex::new(output.loudness_norm.normalized()),
            loudness_gain_db: Mutex::new(output.loudness_gain_db.filter(|g| g.is_finite())),
            adaptive_gain_db: Mutex::new(0.0),
            loudness_version: AtomicU64::new(0),
            sing_along: Mutex::new(output.sing_along.normalized()),
            sing_along_version: AtomicU64::new(0),
            sing_along_bypassed: Arc::new(AtomicBool::new(
                output.sing_along.enabled
                    && !VocalReducer::supports_channels(usize::from(format.channels)),
            )),
            measured: Mutex::new(None),
            staged_measurements: Mutex::new(HashMap::new()),
            overlap_end_frame: AtomicU64::new(0),
            completed_measurements: Mutex::new(Vec::new()),
            outcome: AtomicU8::new(RUNNING),
            failure: Mutex::new(None),
            clock: Mutex::new(TrackClock {
                track_id,
                format,
                duration,
                played_before: Duration::ZERO,
                segment_start_frame: 0,
                boundaries: VecDeque::new(),
                overlaps: Overlaps::default(),
            }),
            overlap_edge: AtomicU64::new(u64::MAX),
            next_boundary_frame: AtomicU64::new(u64::MAX),
            transitions: AtomicU64::new(0),
            has_next: AtomicBool::new(false),
            next_track: Mutex::new(None),
            rate: AtomicU32::new(format.rate),
            wake_tx: Mutex::new(None),
            decode_thread: Mutex::new(None),
        }
    }

    pub(crate) fn wake(&self) {
        if let Some(tx) = lock(&self.wake_tx).as_ref() {
            let _ = tx.send(());
        }
        if let Some(t) = lock(&self.decode_thread).as_ref() {
            t.unpark();
        }
    }

    pub(crate) fn push_boundary(&self, boundary: TrackBoundary) {
        let mut clock = lock(&self.clock);
        clock.boundaries.push_back(boundary);
        let next = clock.boundaries.front().map_or(u64::MAX, |b| b.at_frame);
        self.next_boundary_frame.store(next, Ordering::Release);
    }

    /// Registers a mixed overlap the decode thread is about to queue in this segment.
    pub(crate) fn push_overlap(&self, overlap: Overlap) {
        let mut clock = lock(&self.clock);
        clock.overlaps.push(overlap);
        let edge = clock
            .overlaps
            .next_edge(self.submitted.load(Ordering::Acquire));
        self.overlap_edge.store(edge, Ordering::Release);
    }

    /// Called by the output loop with the frames played. Notifies when an overlap starts or
    /// ends, so the app does not wait for its next poll.
    pub(crate) fn announce_overlap(&self, frames: u64) {
        if frames < self.overlap_edge.load(Ordering::Acquire) {
            return;
        }
        {
            let mut clock = lock(&self.clock);
            let edge = clock.overlaps.next_edge(frames);
            self.overlap_edge.store(edge, Ordering::Release);
        }
        if !self.stopped.load(Ordering::Acquire) {
            (self.notify)();
        }
    }

    /// The overlap being heard at the frames PipeWire has played.
    pub(crate) fn blend(&self) -> Option<Blend> {
        if self.stopped.load(Ordering::Acquire) {
            return None;
        }
        // Read under the lock: a new segment restarts the frame count while holding it.
        let clock = lock(&self.clock);
        clock.overlaps.heard(
            self.submitted.load(Ordering::Acquire),
            self.rate.load(Ordering::Acquire),
        )
    }

    /// Advances active track metadata when PipeWire's consumed frame count crosses any
    /// queued [`TrackBoundary`]. Returns true if at least one transition occurred.
    pub(crate) fn advance_boundaries(&self, frames: u64) -> bool {
        if frames < self.next_boundary_frame.load(Ordering::Acquire) {
            return false;
        }
        let mut flipped = false;
        let mut last_boundary: Option<(u64, Option<f32>, u64, bool)> = None;
        {
            let mut clock = lock(&self.clock);
            while clock
                .boundaries
                .front()
                .is_some_and(|b| frames >= b.at_frame)
            {
                let b = clock.boundaries.pop_front().expect("checked front");
                clock.track_id = (!b.track_id.is_empty()).then_some(b.track_id);
                clock.format = b.format;
                clock.duration = b.duration;
                clock.played_before = b.b_offset;
                clock.segment_start_frame = b.at_frame;
                let new_gen = self.transitions.fetch_add(1, Ordering::AcqRel) + 1;
                last_boundary = Some((
                    new_gen,
                    b.loudness_gain_db,
                    b.overlap_end_frame,
                    b.rt_gain_scheduled,
                ));
                flipped = true;
            }
            let next = clock.boundaries.front().map_or(u64::MAX, |b| b.at_frame);
            self.next_boundary_frame.store(next, Ordering::Release);
        }
        if let Some((new_gen, gain_db, overlap_end_frame, rt_scheduled)) = last_boundary {
            self.activate_track_loudness(
                new_gen,
                gain_db,
                overlap_end_frame,
                rt_scheduled,
                frames >= overlap_end_frame,
            );
        }
        flipped
    }

    /// Folds the frames played so far into the earlier audio before the output reopens
    /// at `(rate, channels)` for the same active track (quality handoff or post-crossfade
    /// rate switch to Track B's native rate).
    pub(crate) fn next_segment(&self, rate: u32, channels: u8) {
        let mut flipped = self.advance_boundaries(self.submitted.load(Ordering::Acquire));
        let mut last_boundary: Option<(u64, Option<f32>)> = None;
        {
            let mut clock = lock(&self.clock);
            let frames = self.submitted.swap(0, Ordering::AcqRel);
            let old = self.rate.swap(rate, Ordering::AcqRel);
            if let Some(last) = clock.boundaries.pop_back() {
                // Segment drained completely: apply any boundary sitting right on the end.
                let count = (clock.boundaries.len() + 1) as u64;
                clock.boundaries.clear();
                clock.track_id = (!last.track_id.is_empty()).then_some(last.track_id);
                clock.format = last.format;
                clock.duration = last.duration;
                clock.played_before =
                    last.b_offset + frames_time(frames.saturating_sub(last.at_frame), old);
                clock.segment_start_frame = 0;
                let new_gen = self.transitions.fetch_add(count, Ordering::AcqRel) + count;
                last_boundary = Some((new_gen, last.loudness_gain_db));
                flipped = true;
            } else {
                let delta = frames.saturating_sub(clock.segment_start_frame);
                clock.played_before += frames_time(delta, old);
                clock.segment_start_frame = 0;
            }
            self.next_boundary_frame.store(u64::MAX, Ordering::Release);
            self.overlap_end_frame.store(0, Ordering::Release);
            flipped |= clock.overlaps.clear();
            self.overlap_edge.store(u64::MAX, Ordering::Release);
            clock.format.rate = rate;
            clock.format.channels = channels;
        }
        if let Some((new_gen, gain_db)) = last_boundary {
            self.activate_track_loudness(new_gen, gain_db, 0, false, true);
        }
        if flipped && !self.stopped.load(Ordering::Acquire) {
            (self.notify)();
        }
    }

    /// Flips directly to Track B when reopening PipeWire at a different format after
    /// Track A drained cleanly without overlap.
    pub(crate) fn flip_to_next_segment(
        &self,
        track_id: String,
        format: Format,
        duration: Option<Duration>,
        b_offset: Duration,
        loudness_gain_db: Option<f32>,
    ) {
        let new_gen = {
            let mut clock = lock(&self.clock);
            self.submitted.store(0, Ordering::Release);
            self.rate.store(format.rate, Ordering::Release);
            clock.boundaries.clear();
            self.next_boundary_frame.store(u64::MAX, Ordering::Release);
            self.overlap_end_frame.store(0, Ordering::Release);
            clock.overlaps.clear();
            self.overlap_edge.store(u64::MAX, Ordering::Release);
            clock.track_id = (!track_id.is_empty()).then_some(track_id);
            clock.format = format;
            clock.duration = duration;
            clock.played_before = b_offset;
            clock.segment_start_frame = 0;
            self.transitions.fetch_add(1, Ordering::AcqRel) + 1
        };
        self.activate_track_loudness(new_gen, loudness_gain_db, 0, false, true);
        if !self.stopped.load(Ordering::Acquire) {
            (self.notify)();
        }
    }

    /// Whether a song change is queued up ahead of what is playing.
    #[cfg(unix)]
    pub(crate) fn has_pending_boundary(&self) -> bool {
        self.next_boundary_frame.load(Ordering::Acquire) != u64::MAX
    }

    /// Advances any crossed boundaries up to `submitted` and returns the monotonic transition count.
    pub(crate) fn transition_seq(&self) -> u64 {
        let frames = self.submitted.load(Ordering::Acquire);
        if self.advance_boundaries(frames) && !self.stopped.load(Ordering::Acquire) {
            (self.notify)();
        }
        self.transitions.load(Ordering::Acquire)
    }

    /// Promotes any staged measurement for `new_gen` into active state and updates Sound Check gain
    /// without clobbering a frame-accurate crossfade overlap gain that is still playing out.
    fn activate_track_loudness(
        &self,
        new_gen: u64,
        gain_db: Option<f32>,
        overlap_end_frame: u64,
        rt_scheduled: bool,
        past_overlap: bool,
    ) {
        let staged = {
            let mut map = lock(&self.staged_measurements);
            map.retain(|&g, _| g >= new_gen);
            map.remove(&new_gen)
        };
        *lock(&self.measured) = staged;
        self.overlap_end_frame.store(
            if past_overlap { 0 } else { overlap_end_frame },
            Ordering::Release,
        );

        let clean_gain = gain_db.filter(|g| g.is_finite());
        *lock(&self.loudness_gain_db) = clean_gain;
        let adaptive = if clean_gain.is_some() {
            0.0
        } else if let Some(m) = staged {
            let settings = *lock(&self.loudness_norm);
            Self::adaptive_gain(
                m.integrated_lufs,
                m.peak,
                m.measured_secs,
                settings.target_lufs,
            )
        } else {
            0.0
        };
        *lock(&self.adaptive_gain_db) = adaptive;

        // If the RT callback did not already receive a frame-accurate ScheduledGain (or the
        // overlap already finished and an uncached Track B has a non-zero staged adaptive gain),
        // push the updated loudness now.
        if !rt_scheduled || (past_overlap && clean_gain.is_none() && adaptive.abs() > 0.15) {
            self.loudness_version.fetch_add(1, Ordering::Release);
            self.wake();
        }
    }

    /// Called by the output loop once `frames` advances past `overlap_end_frame` so any staged
    /// adaptive loudness for an uncached Track B takes effect right after the overlap finishes.
    pub(crate) fn finish_overlap_if_reached(&self, frames: u64) {
        let end = self.overlap_end_frame.load(Ordering::Acquire);
        if end == 0 || frames < end {
            return;
        }
        if self
            .overlap_end_frame
            .compare_exchange(end, 0, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
            && lock(&self.loudness_gain_db).is_none()
            && lock(&self.adaptive_gain_db).abs() > 0.15
        {
            self.loudness_version.fetch_add(1, Ordering::Release);
            self.wake();
        }
    }

    /// Audio handed to PipeWire so far for the active track, across rates.
    fn played(&self) -> Duration {
        let frames = self.submitted.load(Ordering::Acquire);
        let flipped = self.advance_boundaries(frames);
        let pos = {
            let clock = lock(&self.clock);
            let rate = self.rate.load(Ordering::Acquire);
            let delta = frames.saturating_sub(clock.segment_start_frame);
            clock.played_before + frames_time(delta, rate)
        };
        if flipped && !self.stopped.load(Ordering::Acquire) {
            (self.notify)();
        }
        pos
    }

    pub(crate) fn queue_next(&self, mut next: QueuedTrack) {
        next.mode = next.mode.normalized();
        *lock(&self.next_track) = Some(Queued {
            track: next,
            planned: None,
        });
        self.has_next.store(true, Ordering::Release);
        self.wake();
    }

    pub(crate) fn clear_next(&self) -> bool {
        let removed = lock(&self.next_track).take().is_some();
        self.has_next.store(false, Ordering::Release);
        if removed {
            self.wake();
        }
        removed
    }

    pub(crate) fn set_transition_mode(&self, mode: TransitionMode) {
        let mode = mode.normalized();
        if let Some(next) = lock(&self.next_track).as_mut() {
            next.track.mode = mode;
            next.planned = None;
            self.wake();
        }
    }

    /// How the queued next track joins the playing one, `None` without one. `position` is how far
    /// into the playing song the decode thread is, in seconds.
    pub(crate) fn peek_join(&self, rate: u32, channels: u8, position: f64) -> Option<Join> {
        if !self.has_next.load(Ordering::Acquire) {
            return None;
        }
        let mut slot = lock(&self.next_track);
        Some(slot.as_mut()?.join(rate, channels, position))
    }

    /// Gives up on a blend whose start has passed, for one over the song's last seconds.
    pub(crate) fn drop_plan(&self) {
        if let Some(next) = lock(&self.next_track).as_mut() {
            next.planned = Some(Decision::Unknown);
        }
    }

    /// Consumes the queued next track on the decode thread.
    pub(crate) fn take_next(&self) -> Option<QueuedTrack> {
        self.take_next_if(|_| true)
    }

    /// Consumes the queued next track if it still joins with `plan`.
    pub(crate) fn take_planned(&self, plan: &MixPlan) -> Option<QueuedTrack> {
        self.take_next_if(|next| matches!(&next.planned, Some(Decision::Mix(p)) if p == plan))
    }

    fn take_next_if(&self, wanted: impl FnOnce(&Queued) -> bool) -> Option<QueuedTrack> {
        if !self.has_next.load(Ordering::Acquire) {
            return None;
        }
        let mut slot = lock(&self.next_track);
        if !slot.as_ref().is_some_and(wanted) {
            return None;
        }
        let taken = slot.take();
        self.has_next.store(false, Ordering::Release);
        taken.map(|next| next.track)
    }

    fn active_track_id(&self) -> Option<String> {
        let frames = self.submitted.load(Ordering::Acquire);
        let flipped = self.advance_boundaries(frames);
        let id = lock(&self.clock).track_id.clone();
        if flipped && !self.stopped.load(Ordering::Acquire) {
            (self.notify)();
        }
        id
    }

    fn active_duration(&self) -> Option<Duration> {
        let frames = self.submitted.load(Ordering::Acquire);
        let flipped = self.advance_boundaries(frames);
        let dur = lock(&self.clock).duration;
        if flipped && !self.stopped.load(Ordering::Acquire) {
            (self.notify)();
        }
        dur
    }

    fn volume(&self) -> f32 {
        f32::from_bits(self.volume.load(Ordering::Relaxed))
    }

    fn equalizer(&self) -> Option<Equalizer> {
        *lock(&self.equalizer)
    }

    pub(crate) fn effective_loudness(&self) -> (bool, f32) {
        let settings = *lock(&self.loudness_norm);
        if !settings.enabled {
            return (false, 0.0);
        }
        let gain_db = match *lock(&self.loudness_gain_db) {
            Some(db) => db,
            None => *lock(&self.adaptive_gain_db),
        };
        (true, gain_db)
    }

    pub(crate) fn sing_along(&self) -> SingAlongSettings {
        *lock(&self.sing_along)
    }

    fn apply_track_loudness_gain(&self, gain_db: Option<f32>) {
        *lock(&self.loudness_gain_db) = gain_db.filter(|g| g.is_finite());
        if gain_db.is_some() {
            *lock(&self.adaptive_gain_db) = 0.0;
        }
        self.loudness_version.fetch_add(1, Ordering::Release);
        self.wake();
    }

    pub(crate) fn set_loudness_gain_db(&self, gain_db: Option<f32>) {
        self.apply_track_loudness_gain(gain_db);
    }

    pub(crate) fn set_loudness_norm(&self, enabled: bool, target_lufs: f32) {
        let settings = LoudnessSettings {
            enabled,
            target_lufs,
        }
        .normalized();
        *lock(&self.loudness_norm) = settings;
        // Recompute adaptive gain immediately if no static gain is set and we already have a reading.
        if lock(&self.loudness_gain_db).is_none()
            && let Some(m) = *lock(&self.measured)
        {
            *lock(&self.adaptive_gain_db) = Self::adaptive_gain(
                m.integrated_lufs,
                m.peak,
                m.measured_secs,
                settings.target_lufs,
            );
        }
        self.loudness_version.fetch_add(1, Ordering::Release);
        self.wake();
    }

    pub(crate) fn set_sing_along(&self, settings: SingAlongSettings) {
        let settings = settings.normalized();
        *lock(&self.sing_along) = settings;
        if !settings.enabled {
            self.sing_along_bypassed.store(false, Ordering::Release);
        } else {
            let ch = usize::from(lock(&self.clock).format.channels);
            if !VocalReducer::supports_channels(ch) {
                self.sing_along_bypassed.store(true, Ordering::Release);
            }
        }
        self.sing_along_version.fetch_add(1, Ordering::Release);
        self.wake();
    }

    pub(crate) fn sing_along_bypassed(&self) -> bool {
        self.sing_along_bypassed.load(Ordering::Acquire)
    }

    fn adaptive_gain(lufs: f32, peak: f32, secs: f32, target_lufs: f32) -> f32 {
        let raw = loudness::compute_gain_db(lufs, Some(peak), target_lufs);
        if secs < 3.0 {
            // Conservative zero-boost during opening seconds so quiet intros never jump.
            raw.min(0.0)
        } else {
            // Gentle boost ceiling on first uncached play until full measurement is cached.
            raw.min(4.0)
        }
    }

    pub(crate) fn update_measurement(
        &self,
        track_gen: u64,
        integrated_lufs: f32,
        peak: f32,
        measured_secs: f32,
    ) {
        if !integrated_lufs.is_finite() || !peak.is_finite() {
            return;
        }
        let reading = LiveMeasurement {
            integrated_lufs,
            peak,
            measured_secs,
        };
        let audible_gen = self.transitions.load(Ordering::Acquire);
        if track_gen > audible_gen {
            // Track B decoded ahead inside the ring buffer: stage its measurement without
            // mutating the currently audible Track A's gain or active measurement!
            lock(&self.staged_measurements).insert(track_gen, reading);
            return;
        }
        if track_gen < audible_gen {
            return;
        }
        *lock(&self.measured) = Some(reading);
        if lock(&self.loudness_gain_db).is_none() {
            let settings = *lock(&self.loudness_norm);
            let adaptive =
                Self::adaptive_gain(integrated_lufs, peak, measured_secs, settings.target_lufs);
            let mut slot = lock(&self.adaptive_gain_db);
            if (*slot - adaptive).abs() > 0.15 {
                *slot = adaptive;
                drop(slot);
                let frames = self.submitted.load(Ordering::Acquire);
                if frames >= self.overlap_end_frame.load(Ordering::Acquire) {
                    self.loudness_version.fetch_add(1, Ordering::Release);
                    self.wake();
                }
            }
        }
    }

    pub(crate) fn record_completed_measurement(
        &self,
        track_id: Option<&str>,
        meter: &LoudnessMeter,
        start_offset: Duration,
        duration: Option<Duration>,
    ) {
        let Some(id) = track_id.filter(|id| !id.is_empty()) else {
            return;
        };
        let Some(integrated_lufs) = meter.integrated_lufs() else {
            return;
        };
        let measured_secs = meter.measured_secs();
        if measured_secs < 0.4 {
            return;
        }
        lock(&self.completed_measurements).push(CompletedMeasurement {
            track_id: id.to_owned(),
            integrated_lufs,
            peak: meter.peak(),
            measured_secs,
            start_offset,
            duration,
        });
    }

    pub(crate) fn update_queued_loudness_gain(&self, gain_db: Option<f32>) {
        if let Some(next) = lock(&self.next_track).as_mut() {
            next.track.loudness_gain_db = gain_db.filter(|g| g.is_finite());
        }
    }

    pub(crate) fn take_completed_measurements(&self) -> Vec<CompletedMeasurement> {
        std::mem::take(&mut *lock(&self.completed_measurements))
    }

    fn finish(&self, result: &Result<()>) {
        match result {
            Ok(()) => self.outcome.store(FINISHED, Ordering::Release),
            Err(e) => {
                *lock(&self.failure) = Some(e.to_string());
                self.outcome.store(FAILED, Ordering::Release);
            }
        }
    }
}

/// Lightweight cloneable handle for queuing upcoming tracks and observing seamless
/// transitions on a running [`Player`] from background monitor threads without holding
/// the player handle itself.
#[derive(Clone)]
pub struct QueueHandle {
    controls: Arc<Controls>,
}

impl QueueHandle {
    pub fn queue_next(&self, next: QueuedTrack) {
        self.controls.queue_next(next);
    }

    pub fn clear_next(&self) -> bool {
        self.controls.clear_next()
    }

    pub fn set_transition_mode(&self, mode: TransitionMode) {
        self.controls.set_transition_mode(mode);
    }

    pub fn active_track_id(&self) -> Option<String> {
        self.controls.active_track_id()
    }

    pub fn active_duration(&self) -> Option<Duration> {
        self.controls.active_duration()
    }

    pub fn transitions(&self) -> u64 {
        self.controls.transition_seq()
    }

    pub fn transition_seq(&self) -> u64 {
        self.controls.transition_seq()
    }

    pub fn sing_along_bypassed(&self) -> bool {
        self.controls.sing_along_bypassed()
    }

    pub fn position(&self) -> Duration {
        self.controls.played()
    }

    pub fn take_completed_measurements(&self) -> Vec<CompletedMeasurement> {
        self.controls.take_completed_measurements()
    }

    pub fn update_queued_loudness_gain(&self, gain_db: Option<f32>) {
        self.controls.update_queued_loudness_gain(gain_db);
    }
}

/// Owns a single track. Dropping the handle cancels playback and joins both workers.
/// Every method may be called from any thread while the track plays.
pub struct Player {
    pub format: Format,
    controls: Arc<Controls>,
    worker: Option<JoinHandle<Result<()>>>,
}

impl Player {
    pub fn open(path: impl AsRef<Path>, output: Output) -> Result<Self> {
        Self::open_decoder(Decoder::open(path)?, output)
    }

    /// Plays an already opened decoder, such as [`Decoder::alac`] over a stream.
    pub fn open_decoder(decoder: Decoder, output: Output) -> Result<Self> {
        Self::open_decoder_with_pause(decoder, output, false)
    }

    /// Applies the initial pause before the audio worker can submit samples.
    pub fn open_decoder_with_pause(decoder: Decoder, output: Output, paused: bool) -> Result<Self> {
        Self::open_notifying(decoder, output, paused, || {})
    }

    /// Like [`Self::open_decoder_with_pause`], notifying the caller when the
    /// output worker pauses on device loss, transitions tracks, finishes naturally or fails.
    /// The callback runs off the realtime thread, after publishing the outcome. It must not join the player.
    pub fn open_notifying(
        decoder: Decoder,
        output: Output,
        paused: bool,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        Self::open_track_notifying(None, None, decoder, output, paused, notify)
    }

    /// Like [`Self::open_notifying`], attaching initial `track_id` and `duration` metadata
    /// for seamless track-transition tracking.
    pub fn open_track_notifying(
        track_id: Option<String>,
        duration: Option<Duration>,
        decoder: Decoder,
        output: Output,
        paused: bool,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        let format = decoder.format();
        let track_id = track_id.filter(|id| !id.is_empty());
        let controls = Arc::new(Controls {
            notify: Box::new(notify),
            ..Controls::new(&output, format, track_id, duration)
        });
        controls.paused.store(paused, Ordering::Relaxed);
        controls.rate.store(format.rate, Ordering::Relaxed);
        let state = controls.clone();
        let worker = thread::Builder::new()
            .name("lyra-pipewire".into())
            .spawn(move || {
                let result = output::play(decoder, output, &state);
                state.finish(&result);
                if !state.stopped.load(Ordering::Acquire) {
                    (state.notify)();
                }
                result
            })?;
        Ok(Self {
            format,
            controls,
            worker: Some(worker),
        })
    }

    /// Queues a prepared next track to play after the current track via gapless,
    /// crossfade, or AutoMix transition. Replaces any unconsumed queued track.
    pub fn queue_next(&self, next: QueuedTrack) {
        self.controls.queue_next(next);
    }

    /// Removes a pending queued next track if the transition has not started yet.
    /// Returns true if a pending track was removed.
    pub fn clear_next(&self) -> bool {
        self.controls.clear_next()
    }

    /// Updates the transition mode on any pending queued next track.
    pub fn set_transition_mode(&self, mode: TransitionMode) {
        self.controls.set_transition_mode(mode);
    }

    /// Returns a cloneable [`QueueHandle`] for background monitor threads.
    pub fn queue_handle(&self) -> QueueHandle {
        QueueHandle {
            controls: self.controls.clone(),
        }
    }

    /// Track ID currently audible on this player (updates atomically across seamless transitions).
    pub fn active_track_id(&self) -> Option<String> {
        self.controls.active_track_id()
    }

    /// Known duration of the active track, if provided.
    pub fn active_duration(&self) -> Option<Duration> {
        self.controls.active_duration()
    }

    /// Number of audible seamless track transitions completed on this player.
    pub fn track_transitions(&self) -> u64 {
        self.controls.transition_seq()
    }

    /// Monotonic counter incremented whenever this player seamlessly advances across a track boundary.
    pub fn transition_seq(&self) -> u64 {
        self.controls.transition_seq()
    }

    /// The overlap between two songs being heard right now, `None` outside one. Follows the
    /// frames played, so it stands still while paused. Its `transition_seq` counts as
    /// [`Self::transition_seq`] does.
    pub fn blend(&self) -> Option<Blend> {
        self.controls.blend()
    }

    /// True when Sing-Along is enabled by the user, yet currently bypassed because the active
    /// stream is mono/near-mono or an unsupported channel layout.
    pub fn sing_along_bypassed(&self) -> bool {
        self.controls.sing_along_bypassed()
    }

    pub fn pause(&self) {
        self.controls.paused.store(true, Ordering::Release);
        self.controls.wake();
    }

    /// The description of the lost output until the user resumes playback.
    pub fn disconnected_output(&self) -> Option<String> {
        lock(&self.controls.disconnected).clone()
    }

    fn wake_worker(&self) {
        self.controls.wake();
        if let Some(worker) = &self.worker {
            worker.thread().unpark();
        }
    }

    pub fn resume(&self) {
        *lock(&self.controls.disconnected) = None;
        self.controls.paused.store(false, Ordering::Release);
        self.wake_worker();
    }

    pub fn is_paused(&self) -> bool {
        self.controls.paused.load(Ordering::Acquire)
    }

    pub fn stop(&self) {
        self.controls.stopped.store(true, Ordering::Release);
        self.wake_worker();
    }

    /// Whether a stop was requested, even if the workers are still exiting.
    pub fn is_stopped(&self) -> bool {
        self.controls.stopped.load(Ordering::Acquire)
    }

    /// Volume slider position, 0.0..=1.0, applied as the PipeWire stream's
    /// channel volumes through [`volume_gain`] within one loop cycle (≤ 20 ms).
    /// Out-of-range values are clamped; NaN and infinities are ignored.
    pub fn set_volume(&self, volume: f32) {
        if let Some(volume) = volume::slider(volume) {
            self.controls
                .volume
                .store(volume.to_bits(), Ordering::Relaxed);
            self.controls.wake();
        }
    }

    pub fn volume(&self) -> f32 {
        self.controls.volume()
    }

    /// Glides to the new settings from the next PipeWire buffer. None (or a flat equalizer)
    /// ends in an exact bypass. Boosts that would clip are limited instead.
    pub fn set_equalizer(&self, eq: Option<Equalizer>) {
        *lock(&self.controls.equalizer) = eq;
        self.controls
            .equalizer_version
            .fetch_add(1, Ordering::Release);
        self.controls.wake();
    }

    /// Sets or clears the known Sound Check / cached loudness gain (in dB) for the active track.
    /// `None` switches back to conservative online adaptive measurement.
    pub fn set_loudness_gain_db(&self, gain_db: Option<f32>) {
        self.controls.set_loudness_gain_db(gain_db);
    }

    /// Enables or disables loudness normalisation and updates the target loudness in LUFS.
    pub fn set_loudness_norm(&self, enabled: bool, target_lufs: f32) {
        self.controls.set_loudness_norm(enabled, target_lufs);
    }

    /// Enables, disables, or updates the vocal level for real-time Sing-Along vocal reduction.
    pub fn set_sing_along(&self, settings: SingAlongSettings) {
        self.controls.set_sing_along(settings);
    }

    /// Returns the online EBU R128 measured `(integrated_lufs, sample_peak)` for the active track,
    /// once at least one gated 400 ms block has been measured.
    pub fn measured_lufs(&self) -> Option<(f32, f32)> {
        lock(&self.controls.measured).map(|m| (m.integrated_lufs, m.peak))
    }

    /// Duration in seconds of the active track measured so far by the online EBU R128 meter.
    pub fn measured_secs(&self) -> f32 {
        lock(&self.controls.measured).map_or(0.0, |m| m.measured_secs)
    }

    /// Drains any finalized measurements from tracks that finished via seamless transitions.
    pub fn take_completed_measurements(&self) -> Vec<CompletedMeasurement> {
        self.controls.take_completed_measurements()
    }

    /// Source frames handed to PipeWire since open. Updated once per graph
    /// cycle; it leads what is audible by the device latency (a quantum or two).
    /// Frozen while paused. Equals the track's frames once finished.
    pub fn position_frames(&self) -> u64 {
        self.controls.submitted.load(Ordering::Relaxed)
    }

    /// Same as [`Player::position_frames`].
    pub fn submitted_frames(&self) -> u64 {
        self.position_frames()
    }

    /// Audio handed to PipeWire since open, across the rates a [`Handoff`] may switch
    /// between ([`Player::position_frames`] counts at the current rate only). Leads what is
    /// audible by the device latency.
    pub fn position(&self) -> std::time::Duration {
        self.controls.played()
    }

    pub fn state(&self) -> PlayerState {
        // Checked before the outcome: a worker records it before exiting.
        let exited = self.worker.as_ref().is_none_or(|w| w.is_finished());
        match self.controls.outcome.load(Ordering::Acquire) {
            FINISHED => PlayerState::Finished,
            FAILED => PlayerState::Failed(lock(&self.controls.failure).clone().unwrap_or_default()),
            // A panicking worker never records an outcome.
            _ if exited => PlayerState::Failed(Error::Worker.to_string()),
            _ if self.is_paused() => PlayerState::Paused,
            _ if self.position_frames() > 0 || self.track_transitions() > 0 => PlayerState::Playing,
            _ => PlayerState::Starting,
        }
    }

    /// Consume the controls. On output loss there is no one left to resume,
    /// so return the number of frames submitted before the pause.
    pub fn wait(mut self) -> Result<u64> {
        self.controls.waiting.store(true, Ordering::Release);
        self.wake_worker();
        self.join()?;
        Ok(self.submitted_frames())
    }

    fn join(&mut self) -> Result<()> {
        if let Some(worker) = self.worker.take() {
            worker.join().map_err(|_| Error::Worker)??;
        }
        Ok(())
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop();
        let _ = self.join();
    }
}
