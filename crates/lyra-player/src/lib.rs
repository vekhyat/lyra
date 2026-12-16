//! Lyra's playback service, entirely in this process: [`lyra_core::Playback`] over
//! `lyra-stream` (catalog, HLS, fMP4, CBCS), `lyra-fairplay` (keys and the Apple ID
//! session) and `lyra-audio` (decoding and PipeWire).
//!
//! FairPlay's native libraries cannot run their exit handlers cleanly, so the app ends
//! with [`exit`] instead of returning from `main`.
#![forbid(unsafe_code)]

mod adapt;
mod downloads;

use adapt::{Live, Renditions, Supervisor};
pub use downloads::{download_store, media_cache};
use lyra_audio::{Decoder, Equalizer, Output, Player, PlayerState as AudioState};
use lyra_core::{
    AudioOutputDevice, Credentials, DrmAccount, DrmAuthStep, EqualizerSettings, Error,
    LosslessStatus, OutputKind, Playback, PlayerState, PlayerStatus, QualityPref, Result,
    StreamQuality, Track,
};
use lyra_fairplay::{Account, Decryptor, FairPlay, Paths};
use lyra_stream::{
    meter::Meter,
    stream::{AudioStream, Codec, Track as StreamTrack, Want, WeakCanceller},
};
use std::{
    collections::HashMap,
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

/// End the process without running the FairPlay libraries' exit handlers.
pub fn exit(code: i32) -> ! {
    lyra_fairplay::exit(code)
}

/// How long `play` waits for a saved session that is still starting. FairPlay
/// usually starts in ~3 s but can take 25 s or more on a lossy network.
const RESTORE_WAIT: Duration = Duration::from_secs(60);
/// Resolved upcoming tracks kept for a quick start.
const PREFETCH_TRACKS: usize = 3;
/// How often work waiting on a worker or a retiring player checks for a newer command.
const POLL: Duration = Duration::from_millis(20);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Ends a track's waits on the network and on FairPlay key retries when it stops or is
/// dropped, so its threads exit at once rather than after a stall timeout or retry budget.
struct Cancel {
    keys: lyra_fairplay::Canceller,
    /// Set once the stream opened. Weak, so a retired stream's buffer is freed with it.
    download: Option<WeakCanceller>,
}

impl Cancel {
    fn cancel(&self) {
        self.keys.cancel();
        if let Some(download) = &self.download {
            download.cancel();
        }
    }
}

impl Drop for Cancel {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// The [`Cancel`]s of every stream one player opened: its own, and those its supervisor
/// opened to switch renditions. Cancelling also stops the supervisor.
#[derive(Default)]
struct Cancels {
    stopped: AtomicBool,
    list: Mutex<Vec<Cancel>>,
}

impl Cancels {
    fn with(cancel: Cancel) -> Arc<Self> {
        let cancels = Arc::new(Self::default());
        cancels.add(cancel);
        cancels
    }

    /// Keeps `cancel` for [`cancel`](Self::cancel), or cancels it at once after that.
    /// Entries whose stream is gone are dropped, so a long track that switches renditions
    /// many times keeps only the live ones.
    fn add(&self, cancel: Cancel) {
        let mut list = lock(&self.list);
        if self.is_stopped() {
            cancel.cancel();
            return;
        }
        list.retain(|c| !c.download.as_ref().is_some_and(WeakCanceller::is_gone));
        list.push(cancel);
    }

    fn cancel(&self) {
        let list = lock(&self.list);
        self.stopped.store(true, Ordering::Release);
        for cancel in list.iter() {
            cancel.cancel();
        }
    }

    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
}

/// Cancels a player's streams when dropped.
struct CancelOnDrop(Arc<Cancels>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

struct Current {
    id: String,
    /// The rendition playing, which the supervisor may change.
    live: Arc<Mutex<Live>>,
    /// Declared before `player` so it drops first: dropping the player joins its decode
    /// thread, which may be waiting on a stalled download or retrying a key.
    cancel: CancelOnDrop,
    player: Player,
    /// Where this player's first frame sits in the track.
    offset: Duration,
    duration: Duration,
}

impl Current {
    /// Stops the player and ends its decode thread's waits (see [`Cancel`]).
    fn stop(&self) {
        self.player.stop();
        self.cancel.0.cancel();
    }

    fn position(&self) -> Duration {
        (self.offset + self.player.position()).min(self.duration)
    }

    fn quality(&self) -> StreamQuality {
        lock(&self.live).quality.clone()
    }
}

/// A track whose stream is currently opening (after `play` resolved it, a seek, or a
/// device change). Kept so `status()` shows Loading at the
/// target position rather than flashing Idle at 0, and so `pause`/`resume` or a
/// follow-up `seek` still knows the track and desired pause state.
struct Opening {
    id: String,
    renditions: Renditions,
    offset: Duration,
    quality: StreamQuality,
    duration: Duration,
    paused: bool,
}

impl Opening {
    fn status(&self) -> PlayerStatus {
        PlayerStatus {
            state: if self.paused {
                PlayerState::Paused
            } else {
                PlayerState::Loading
            },
            position: self.offset,
            duration: self.duration,
            quality: Some(self.quality.clone()),
        }
    }
}

enum PlaybackState {
    Idle,
    /// `play` is looking the track up. A seek meanwhile moves `status.position`, where
    /// the stream then opens.
    Resolving {
        status: PlayerStatus,
    },
    Opening(Opening),
    Ended(Opening),
    Active(Current),
}

impl PlaybackState {
    fn status(&self) -> PlayerStatus {
        match self {
            PlaybackState::Idle => PlayerStatus::default(),
            PlaybackState::Resolving { status, .. } => status.clone(),
            PlaybackState::Opening(o) => o.status(),
            PlaybackState::Ended(o) => PlayerStatus {
                state: if o.paused {
                    PlayerState::Paused
                } else {
                    PlayerState::Ended
                },
                position: o.duration,
                ..o.status()
            },
            PlaybackState::Active(c) => {
                let state = match c.player.state() {
                    _ if c.player.is_stopped() => PlayerState::Loading,
                    AudioState::Starting => PlayerState::Loading,
                    AudioState::Playing => PlayerState::Playing,
                    AudioState::Paused => PlayerState::Paused,
                    AudioState::Finished => PlayerState::Ended,
                    AudioState::Failed(e) => {
                        log::warn!("playback failed: {e}");
                        PlayerState::Error
                    }
                };
                let position = if state == PlayerState::Ended {
                    c.duration
                } else {
                    c.position()
                };
                PlayerStatus {
                    state,
                    position,
                    duration: c.duration,
                    quality: Some(c.quality()),
                }
            }
        }
    }

    fn pause(&mut self) {
        match self {
            PlaybackState::Idle => {}
            PlaybackState::Resolving { status, .. } => status.state = PlayerState::Paused,
            PlaybackState::Opening(o) | PlaybackState::Ended(o) => o.paused = true,
            PlaybackState::Active(c) => c.player.pause(),
        }
    }

    fn resume(&mut self) {
        match self {
            PlaybackState::Idle => {}
            PlaybackState::Resolving { status, .. } => status.state = PlayerState::Loading,
            PlaybackState::Opening(o) | PlaybackState::Ended(o) => o.paused = false,
            PlaybackState::Active(c) => c.player.resume(),
        }
    }

    fn signal_stop(&self) {
        if let PlaybackState::Active(c) = self {
            c.stop();
        }
    }

    fn is_paused(&self) -> bool {
        match self {
            Self::Idle => false,
            Self::Resolving { status, .. } => status.state == PlayerState::Paused,
            Self::Opening(o) | Self::Ended(o) => o.paused,
            Self::Active(c) => c.player.is_paused(),
        }
    }
}

/// Upcoming tracks resolved ahead of time.
#[derive(Default)]
struct Prefetched {
    /// Bumped by every prefetch and whenever the account or credentials change. A
    /// prefetch stores its tracks only if nothing bumped it after it started.
    generation: u64,
    tracks: HashMap<(String, Want), StreamTrack>,
    /// The track the newest prefetch said plays next.
    next: Option<String>,
    /// Its opening, downloading while the current track plays.
    head: Option<adapt::Head>,
}

#[derive(Default)]
struct Settings {
    volume: f32,
    equalizer: Option<Equalizer>,
    device: Option<String>,
    end_waker: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// Players shutting down on their own threads (see [`NativePlayback::retire`]).
#[derive(Default)]
struct Retiring {
    count: Mutex<usize>,
    done: Condvar,
}

/// A player on its way out. Dropping it drops the player, then counts it as gone.
struct Retiree {
    current: Option<Current>,
    retiring: Arc<Retiring>,
}

impl Drop for Retiree {
    fn drop(&mut self) {
        drop(self.current.take());
        *lock(&self.retiring.count) -= 1;
        self.retiring.done.notify_all();
    }
}

/// Transport commands never wait on the work they replace. Each bumps `track_gen` and/or
/// `seek_gen` under the `state` lock and returns; slow catalog, FairPlay and stream work
/// runs without a lock held, and an opener whose stamp is superseded gives up instead of
/// installing a player. Only the newest opener can start a player, and only after every
/// retired one has shut down: one PipeWire stream and one decrypting thread at a time.
pub struct NativePlayback {
    account: Arc<Mutex<Option<Arc<Account>>>>,
    agent: lyra_stream::Agent,
    creds: Mutex<Credentials>,
    state: Mutex<PlaybackState>,
    retiring: Arc<Retiring>,
    /// Incremented on `play`, `stop`, and `drm_sign_out` to cancel older track opens.
    track_gen: AtomicU64,
    /// Incremented on `play`, `seek`, `set_output_device`, `stop`, and `drm_sign_out`
    /// to skip superseded stream opens during rapid scrubbing.
    seek_gen: AtomicU64,
    settings: Mutex<Settings>,
    resolved: Arc<Mutex<Prefetched>>,
}

impl Default for NativePlayback {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy)]
struct OpenStamp {
    track: u64,
    seek: u64,
}

impl NativePlayback {
    fn is_superseded(&self, stamp: OpenStamp) -> bool {
        self.track_gen.load(Ordering::Acquire) != stamp.track
            || self.seek_gen.load(Ordering::Acquire) != stamp.seek
    }

    /// Finds the installed FairPlay files and starts restoring a saved session in the
    /// background. Cheap; never blocks on the network.
    pub fn new() -> Self {
        let account = Paths::discover().map(Account::new);
        if let Some(account) = &account {
            account.restore();
        }
        Self::with_account(account)
    }

    fn with_account(account: Option<Arc<Account>>) -> Self {
        Self {
            account: Arc::new(Mutex::new(account)),
            agent: lyra_stream::agent(),
            creds: Mutex::new(Credentials::default()),
            state: Mutex::new(PlaybackState::Idle),
            retiring: Arc::default(),
            track_gen: AtomicU64::new(0),
            seek_gen: AtomicU64::new(0),
            settings: Mutex::new(Settings {
                volume: 1.0,
                ..Settings::default()
            }),
            resolved: Arc::default(),
        }
    }

    fn account_opt(&self) -> Option<Arc<Account>> {
        discover_account(&self.account)
    }

    fn account(&self) -> Result<Arc<Account>> {
        installed(self.account_opt())
    }

    /// Developer token, media-user token and two-letter storefront for catalog calls.
    fn tokens(&self) -> Result<(String, String, String)> {
        let creds = lock(&self.creds).clone();
        tokens(creds, &self.account)
    }

    /// A catalog lookup that can run off the caller's thread.
    fn resolver(&self) -> Resolver {
        Resolver {
            agent: self.agent.clone(),
            creds: lock(&self.creds).clone(),
            account: self.account.clone(),
            resolved: self.resolved.clone(),
        }
    }

    /// Wake the UI to check status as soon as a new player's output drains.
    pub fn set_end_waker(&self, wake: impl Fn() + Send + Sync + 'static) {
        lock(&self.settings).end_waker = Some(Arc::new(wake));
    }

    fn output(&self) -> Output {
        let s = lock(&self.settings);
        Output {
            target: s.device.clone(),
            volume: s.volume,
            equalizer: s.equalizer,
            ..Output::default()
        }
    }

    /// The chosen device, or the system default while it is unplugged or gone: a stream
    /// pinned to it would never play. Asks PipeWire only when a device is chosen.
    fn playable_target(&self) -> Option<String> {
        let target = lock(&self.settings).device.clone()?;
        let devices = lyra_audio::output_devices().ok();
        if target_playable(&target, devices.as_deref()) {
            Some(target)
        } else {
            log::warn!("audio output {target} is not connected; playing on the system default");
            None
        }
    }

    /// Hands the player in `old`, if any, to its own thread to shut down: dropping a player
    /// joins its decode thread, which may be inside FairPlay or waiting on a stalled
    /// download. Call with the `state` lock held, so a starting player cannot miss it.
    fn retire(&self, old: PlaybackState) {
        let PlaybackState::Active(current) = old else {
            return;
        };
        current.stop();
        *lock(&self.retiring.count) += 1;
        let retiree = Retiree {
            current: Some(current),
            retiring: self.retiring.clone(),
        };
        // If no thread can start, the closure and the player drop here instead.
        let _ = thread::Builder::new()
            .name("lyra-player-retire".into())
            .spawn(move || drop(retiree));
    }

    /// Opens `renditions` at `start` and replaces whatever was playing. When `play`
    /// resolved the track, the start and seek generation come from the `Resolving` state
    /// instead, so a seek made meanwhile is honoured.
    fn open(
        &self,
        id: &str,
        renditions: Renditions,
        start: Duration,
        stamp: OpenStamp,
    ) -> Result<StreamQuality> {
        let duration = Duration::from_millis(renditions.track.duration_ms());
        let estimated = track_quality(&renditions.track);
        let mut state = lock(&self.state);
        let (start, stamp) = match &*state {
            PlaybackState::Resolving { status }
                if self.track_gen.load(Ordering::Acquire) == stamp.track =>
            {
                let seek = self.seek_gen.load(Ordering::Acquire);
                (status.position, OpenStamp { seek, ..stamp })
            }
            // A newer play, stop, seek or device change owns the state.
            _ if self.is_superseded(stamp) => return Ok(estimated),
            _ => (start, stamp),
        };
        let at_end = renditions.track.is_at_end(start.as_secs_f64());
        let opening = Opening {
            id: id.to_owned(),
            renditions: renditions.clone(),
            offset: start.min(duration),
            quality: estimated.clone(),
            duration,
            paused: state.is_paused(),
        };
        // Move into Opening and retire any old player before opening the next stream:
        // one PipeWire stream and one decrypting thread at a time.
        let old = std::mem::replace(
            &mut *state,
            if at_end {
                PlaybackState::Ended(opening)
            } else {
                PlaybackState::Opening(opening)
            },
        );
        self.retire(old);
        drop(state);

        if at_end {
            return Ok(estimated);
        }
        let superseded = || self.is_superseded(stamp);
        let fairplay = match self.account().and_then(|a| wait_fairplay(&a, superseded)) {
            Ok(Some(fp)) => fp,
            Ok(None) => return Ok(estimated),
            Err(e) => {
                self.clear_opening(stamp);
                return Err(if renditions.track.is_downloaded() {
                    stream_err(lyra_stream::Error::DownloadKey)
                } else {
                    playback_open_error(e)
                });
            }
        };
        let agent = self.agent.clone();
        let decryptor = fairplay.decryptor();
        // Every early return below drops this, ending the abandoned open's key warm-ups.
        let mut cancel = Cancel {
            keys: decryptor.canceller(),
            download: None,
        };
        let start_secs = start.as_secs_f64();
        // The next track's opening, downloaded while the last one played.
        let head = start
            .is_zero()
            .then(|| adapt::take_head(&self.resolved, id, renditions.desired))
            .flatten();
        // Warming the FairPlay track key enters libCoreFP.so, hence the FFI stack. A newer
        // command abandons the wait; the worker then drops the stream when it returns.
        let opened = off_thread(
            "lyra-stream-open",
            Some(lyra_fairplay::FFI_STACK_SIZE),
            superseded,
            move |_| {
                let (want, track, renditions, head) = match head {
                    Some(h) => (h.want, h.track, h.renditions, Some(h.download)),
                    None => {
                        let mut renditions = renditions;
                        let (want, track) =
                            renditions.pick_start(&agent, Meter::global().estimate());
                        (want, track, renditions, None)
                    }
                };
                let stream = AudioStream::open_with(&agent, &track, decryptor, start_secs, head);
                (want, track, renditions, stream)
            },
        );
        let (want, track, renditions, stream) = match opened {
            None => return Ok(estimated),
            Some(Ok((want, track, renditions, Ok(stream)))) => (want, track, renditions, stream),
            Some(Ok((.., Err(e)))) => {
                self.clear_opening(stamp);
                return Err(stream_err(e));
            }
            Some(Err(e)) => {
                self.clear_opening(stamp);
                return Err(Error::Engine(e));
            }
        };
        let quality = stream_quality(&track, &stream);
        let download = stream.canceller();
        cancel.download = Some(download.downgrade());

        if superseded() {
            return Ok(quality);
        }

        let mut decoder = match Decoder::apple(stream) {
            Ok(d) => d,
            Err(e) => {
                self.clear_opening(stamp);
                return Err(audio_err(e));
            }
        };
        let handoff = decoder.handoff();
        let target = self.playable_target();
        // Start only once every retired player is gone. New players retire only under the
        // state lock, so none can start retiring while this one starts.
        let mut state = loop {
            let state = lock(&self.state);
            if superseded() {
                return Ok(quality);
            }
            let retiring = lock(&self.retiring.count);
            if *retiring == 0 {
                break state;
            }
            drop(state);
            drop(self.retiring.done.wait_timeout(retiring, POLL));
        };
        let output = Output {
            target,
            ..self.output()
        };
        let wake = lock(&self.settings).end_waker.clone();
        let player = match Player::open_notifying(decoder, output, state.is_paused(), move || {
            if let Some(wake) = wake {
                wake();
            }
        }) {
            Ok(p) => p,
            Err(e) => {
                *state = PlaybackState::Idle;
                return Err(audio_err(e));
            }
        };
        let cancels = Cancels::with(cancel);
        let live = Arc::new(Mutex::new(Live {
            want,
            track,
            quality: quality.clone(),
            renditions,
        }));
        Supervisor {
            agent: self.agent.clone(),
            fairplay,
            live: live.clone(),
            handoff,
            cancels: cancels.clone(),
            offset: start,
            duration,
            download,
            prefetched: self.resolved.clone(),
        }
        .spawn();
        *state = PlaybackState::Active(Current {
            id: id.to_owned(),
            live,
            cancel: CancelOnDrop(cancels),
            player,
            offset: start,
            duration,
        });
        Ok(quality)
    }

    fn clear_opening(&self, stamp: OpenStamp) {
        let mut state = lock(&self.state);
        if !self.is_superseded(stamp) && matches!(*state, PlaybackState::Opening(_)) {
            *state = PlaybackState::Idle;
        }
    }

    /// Reopens the current track at `at` for seek generation `seek`, keeping its pause
    /// state (seek, device change). Takes the `state` lock the caller bumped `seek` under,
    /// so the track and the stamp match.
    fn reopen(&self, state: MutexGuard<'_, PlaybackState>, at: Duration, seek: u64) -> Result<()> {
        let stamp = OpenStamp {
            track: self.track_gen.load(Ordering::Acquire),
            seek,
        };
        let (id, renditions) = match &*state {
            PlaybackState::Active(c) => (c.id.clone(), lock(&c.live).renditions.clone()),
            PlaybackState::Opening(o) | PlaybackState::Ended(o) => {
                (o.id.clone(), o.renditions.clone())
            }
            PlaybackState::Idle | PlaybackState::Resolving { .. } => {
                return Err(Error::Engine("nothing is playing".into()));
            }
        };
        drop(state);
        self.open(&id, renditions, at, stamp).map(|_| ())
    }
}

/// Everything a catalog lookup needs, owned so it can run on its own thread.
struct Resolver {
    agent: lyra_stream::Agent,
    creds: Credentials,
    account: Arc<Mutex<Option<Arc<Account>>>>,
    resolved: Arc<Mutex<Prefetched>>,
}

impl Resolver {
    /// A prefetched track, or catalog → HLS (and FairPlay's device HLS for Hi-Res). Once
    /// `abandoned`, it stops waiting for a FairPlay session that is still starting.
    fn resolve(&self, id: &str, want: Want, abandoned: &AtomicBool) -> Result<StreamTrack> {
        if let Some(track) = downloads::pinned_track(id)? {
            return Ok(track);
        }
        if let Some(track) = lock(&self.resolved).tracks.remove(&(id.to_owned(), want)) {
            return Ok(track);
        }
        let (dev, mut_, storefront) = tokens(self.creds.clone(), &self.account)?;
        StreamTrack::resolve_with_device_hls(
            &self.agent,
            &dev,
            &mut_,
            &storefront,
            id,
            want,
            |song_id| {
                let account = discover_account(&self.account)?;
                wait_fairplay(&account, || abandoned.load(Ordering::Acquire))
                    .ok()??
                    .hls_url(song_id)
            },
        )
        .map_err(stream_err)
    }
}

fn discover_account(slot: &Mutex<Option<Arc<Account>>>) -> Option<Arc<Account>> {
    let mut slot = lock(slot);
    if slot.is_none()
        && let Some(paths) = Paths::discover()
    {
        let account = Account::new(paths);
        account.restore();
        *slot = Some(account);
    }
    slot.clone()
}

fn installed(account: Option<Arc<Account>>) -> Result<Arc<Account>> {
    account.ok_or_else(|| {
        Error::Engine("Lyra's FairPlay files are not installed; reinstall Lyra".into())
    })
}

/// FairPlay, waiting for a saved session that is still starting. None once `cancelled`.
fn wait_fairplay(account: &Account, cancelled: impl Fn() -> bool) -> Result<Option<Arc<FairPlay>>> {
    let started = Instant::now();
    loop {
        if let Some(fairplay) = account.fairplay() {
            return Ok(Some(fairplay));
        }
        if cancelled() {
            return Ok(None);
        }
        let status = account.status();
        if !status.restoring || started.elapsed() > RESTORE_WAIT {
            return Err(Error::Unauthorized);
        }
        thread::sleep(Duration::from_millis(200));
    }
}

/// Developer token, media-user token and two-letter storefront for catalog calls.
fn tokens(
    creds: Credentials,
    account: &Mutex<Option<Arc<Account>>>,
) -> Result<(String, String, String)> {
    let mut media_user_token = creds.media_user_token;
    if media_user_token.is_empty() {
        media_user_token = installed(discover_account(account))?
            .account()
            .map(|a| a.media_user_token)
            .map_err(|_| Error::Unauthorized)?;
    }
    if creds.developer_token.is_empty() {
        return Err(Error::Unauthorized);
    }
    let storefront = if creds.storefront.is_empty() {
        "us".to_owned()
    } else {
        creds.storefront
    };
    Ok((creds.developer_token, media_user_token, storefront))
}

/// Runs `job` on its own thread and waits for it until `superseded()`. A superseded wait
/// returns None at once instead of joining: the worker sees `abandoned` set, finishes the
/// network or native call it is in, and drops its result when it returns. Err if the
/// thread could not start or panicked.
fn off_thread<T: Send + 'static>(
    name: &str,
    stack_size: Option<usize>,
    superseded: impl Fn() -> bool,
    job: impl FnOnce(&AtomicBool) -> T + Send + 'static,
) -> Option<std::result::Result<T, String>> {
    let (tx, rx) = mpsc::sync_channel(1);
    let abandoned = Arc::new(AtomicBool::new(false));
    let flag = abandoned.clone();
    let mut builder = thread::Builder::new().name(name.into());
    if let Some(size) = stack_size {
        builder = builder.stack_size(size);
    }
    if let Err(e) = builder.spawn(move || {
        let _ = tx.send(job(&flag));
    }) {
        return Some(Err(format!("{name}: {e}")));
    }
    loop {
        match rx.recv_timeout(POLL) {
            Ok(out) => return Some(Ok(out)),
            Err(RecvTimeoutError::Disconnected) => return Some(Err(format!("{name} panicked"))),
            Err(RecvTimeoutError::Timeout) if superseded() => {
                abandoned.store(true, Ordering::Release);
                return None;
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

fn track_quality(track: &StreamTrack) -> StreamQuality {
    let f = track.format();
    StreamQuality {
        codec: f.codec.as_str().into(),
        sample_rate: f.sample_rate,
        bit_depth: f.bits.map(u32::from),
        bitrate_kbps: f.bitrate_kbps,
    }
}

fn stream_quality(track: &StreamTrack, stream: &AudioStream<Decryptor>) -> StreamQuality {
    let format = track.format();
    StreamQuality {
        codec: match stream.codec() {
            Codec::Alac => "alac".into(),
            Codec::Aac => "aac".into(),
        },
        sample_rate: Some(stream.init().sample_rate),
        bit_depth: match stream.codec() {
            Codec::Alac => Some(u32::from(stream.init().bits)),
            Codec::Aac => None,
        },
        bitrate_kbps: format.bitrate_kbps,
    }
}

fn want_for(quality: QualityPref) -> Want {
    match quality {
        QualityPref::High => Want::Aac,
        QualityPref::Lossless => Want::Alac { hi_res: false },
        QualityPref::HiResLossless => Want::Alac { hi_res: true },
    }
}

fn stream_err(e: lyra_stream::Error) -> Error {
    match e {
        lyra_stream::Error::Status(401 | 403) => Error::Unauthorized,
        lyra_stream::Error::DownloadKey => Error::DownloadKey,
        lyra_stream::Error::Unavailable(m) => Error::Engine(m),
        e => Error::Engine(e.to_string()),
    }
}

fn audio_err(e: lyra_audio::Error) -> Error {
    Error::Engine(e.to_string())
}

/// Playback needs FairPlay keys even for AAC, so a library session alone cannot start a
/// stream. Say what to do instead of the generic "not signed in" error.
fn playback_open_error(e: Error) -> Error {
    match e {
        Error::Unauthorized => {
            Error::Other("Sign in with your Apple ID in Settings to play music.".into())
        }
        e => e,
    }
}

/// Same slider law as the app's other platforms: linear 0–100 in, PipeWire's cubic curve applied by lyra-audio.
fn volume_of(volume: u8) -> f32 {
    f32::from(volume.min(100)) / 100.0
}

fn equalizer_of(eq: &EqualizerSettings) -> Option<Equalizer> {
    eq.enabled.then_some(Equalizer {
        preamp_db: eq.preamp,
        bands_db: eq.bands,
    })
}

/// The sinks that can play. The active one is the chosen sink, or the system default when
/// none is chosen or the chosen one is unplugged or gone (playback falls back the same way).
fn map_output_devices(
    devices: Vec<lyra_audio::OutputDevice>,
    chosen: Option<&str>,
) -> Vec<AudioOutputDevice> {
    let playing_on = chosen
        .filter(|c| target_playable(c, Some(&devices)))
        .map(str::to_owned)
        .or_else(|| {
            devices
                .iter()
                .find(|d| d.is_default && d.available)
                .map(|d| d.node_name.clone())
        });
    devices
        .into_iter()
        .filter(|d| d.available)
        .map(|d| AudioOutputDevice {
            active: playing_on.as_deref() == Some(d.node_name.as_str()),
            kind: output_kind(d.kind),
            system_default: d.is_default,
            id: d.node_name,
            name: d.description,
            detail: String::new(),
        })
        .collect()
}

fn output_kind(kind: lyra_audio::DeviceKind) -> OutputKind {
    match kind {
        lyra_audio::DeviceKind::Speaker => OutputKind::Speaker,
        lyra_audio::DeviceKind::Headphones => OutputKind::Headphones,
        lyra_audio::DeviceKind::Display => OutputKind::Display,
        lyra_audio::DeviceKind::Usb => OutputKind::Usb,
        lyra_audio::DeviceKind::Bluetooth => OutputKind::Bluetooth,
    }
}

/// Whether a stream sent to `target` can play: it exists and something is plugged into it.
/// Unknown (PipeWire did not answer) counts as playable.
fn target_playable(target: &str, devices: Option<&[lyra_audio::OutputDevice]>) -> bool {
    devices.is_none_or(|devices| devices.iter().any(|d| d.node_name == target && d.available))
}

impl NativePlayback {
    /// `play` with the catalog lookup injected. `resolve` runs on its own thread; a newer
    /// play, stop or sign-out abandons it (a seek only moves the start).
    fn play_resolving(
        &self,
        track: &Track,
        quality: QualityPref,
        start_ms: u64,
        resolve: impl Fn(&str, Want, &AtomicBool) -> Result<StreamTrack> + Send + 'static,
    ) -> Result<StreamQuality> {
        let stamp = {
            let mut state = lock(&self.state);
            let stamp = OpenStamp {
                track: self.track_gen.fetch_add(1, Ordering::AcqRel) + 1,
                seek: self.seek_gen.fetch_add(1, Ordering::AcqRel) + 1,
            };
            let old = std::mem::replace(
                &mut *state,
                PlaybackState::Resolving {
                    status: PlayerStatus {
                        state: PlayerState::Loading,
                        position: Duration::from_millis(start_ms),
                        duration: Duration::from_millis(track.duration_ms),
                        quality: None,
                    },
                },
            );
            self.retire(old);
            stamp
        };
        let want = want_for(quality);
        let id = track.id.clone();
        let resolved = off_thread(
            "lyra-resolve",
            None,
            || self.track_gen.load(Ordering::Acquire) != stamp.track,
            move |abandoned| match resolve(&id, want, abandoned) {
                Ok(t) => Ok((want, t)),
                Err(e)
                    if want != Want::Aac
                        && !matches!(e, Error::Unauthorized)
                        && !abandoned.load(Ordering::Acquire) =>
                {
                    log::info!("lossless unavailable for {id} ({e}); playing AAC");
                    resolve(&id, Want::Aac, abandoned).map(|t| (Want::Aac, t))
                }
                Err(e) => Err(e),
            },
        );
        let (want, resolved) = match resolved.map(|r| r.map_err(Error::Engine).and_then(|r| r)) {
            None => return Ok(StreamQuality::default()),
            Some(Ok(resolved)) => resolved,
            Some(Err(e)) => {
                let mut state = lock(&self.state);
                if self.track_gen.load(Ordering::Acquire) == stamp.track {
                    *state = PlaybackState::Idle;
                }
                return Err(e);
            }
        };
        let renditions = Renditions::new(want_for(quality), want, resolved);
        self.open(
            &track.id,
            renditions,
            Duration::from_millis(start_ms),
            stamp,
        )
    }

    /// `prefetch` with the catalog lookup injected.
    #[cfg(test)]
    fn prefetch_with(
        &self,
        upcoming: &[Track],
        want: Want,
        resolve: impl Fn(&str, Want) -> Result<StreamTrack> + Send + 'static,
    ) -> Result<()> {
        let claim = self.claim_prefetch();
        self.spawn_prefetch(claim, upcoming, want, resolve)
    }

    /// Supersedes every earlier prefetch: only the newest one stores its tracks.
    fn claim_prefetch(&self) -> u64 {
        let mut cache = lock(&self.resolved);
        cache.generation += 1;
        cache.generation
    }

    /// Resolves `upcoming` on its own thread and replaces the prefetched tracks with them,
    /// unless prefetch `claim` was superseded meanwhile.
    fn spawn_prefetch(
        &self,
        claim: u64,
        upcoming: &[Track],
        want: Want,
        resolve: impl Fn(&str, Want) -> Result<StreamTrack> + Send + 'static,
    ) -> Result<()> {
        let ids: Vec<String> = upcoming
            .iter()
            .filter(|t| !t.id.is_empty() && !t.is_music_video)
            .take(PREFETCH_TRACKS)
            .map(|t| t.id.clone())
            .collect();
        {
            let mut cache = lock(&self.resolved);
            if cache.generation != claim {
                return Ok(());
            }
            cache.next = ids.first().cloned();
            cache
                .tracks
                .retain(|(id, quality), _| *quality == want && ids.contains(id));
            if cache
                .head
                .as_ref()
                .is_some_and(|h| cache.next.as_ref() != Some(&h.id) || h.desired != want)
            {
                cache.head = None;
            }
            if ids
                .iter()
                .all(|id| cache.tracks.contains_key(&(id.clone(), want)))
            {
                return Ok(());
            }
        }
        let resolved = self.resolved.clone();
        thread::Builder::new()
            .name("lyra-prefetch".into())
            .spawn(move || {
                for id in ids {
                    let key = (id.clone(), want);
                    {
                        let cache = lock(&resolved);
                        if cache.generation != claim {
                            return;
                        }
                        if cache.tracks.contains_key(&key) {
                            continue;
                        }
                    }
                    match resolve(&id, want) {
                        Ok(t) => {
                            // A skip can consume this result while later lookups are
                            // still on the network. Never put consumed tracks back.
                            let mut cache = lock(&resolved);
                            if cache.generation != claim {
                                return;
                            }
                            cache.tracks.insert(key, t);
                        }
                        Err(e) => log::debug!("prefetch {id}: {e}"),
                    }
                }
            })
            .map_err(|e| Error::Engine(e.to_string()))?;
        Ok(())
    }

    /// Drops the prefetched tracks and makes any prefetch still running discard its own.
    fn forget_resolved(&self) {
        let mut cache = lock(&self.resolved);
        cache.generation += 1;
        cache.tracks.clear();
        cache.next = None;
        cache.head = None;
    }
}

impl Playback for NativePlayback {
    fn play(&self, track: &Track, quality: QualityPref, start_ms: u64) -> Result<StreamQuality> {
        let resolver = self.resolver();
        self.play_resolving(track, quality, start_ms, move |id, want, abandoned| {
            resolver.resolve(id, want, abandoned)
        })
    }

    fn pause(&self) -> Result<()> {
        lock(&self.state).pause();
        Ok(())
    }

    fn resume(&self) -> Result<()> {
        lock(&self.state).resume();
        Ok(())
    }

    fn stop(&self) -> Result<()> {
        let mut state = lock(&self.state);
        self.seek_gen.fetch_add(1, Ordering::AcqRel);
        self.track_gen.fetch_add(1, Ordering::AcqRel);
        let old = std::mem::replace(&mut *state, PlaybackState::Idle);
        self.retire(old);
        Ok(())
    }

    fn seek(&self, position_ms: u64) -> Result<()> {
        let at = Duration::from_millis(position_ms);
        let mut state = lock(&self.state);
        state.signal_stop();
        let seek = self.seek_gen.fetch_add(1, Ordering::AcqRel) + 1;
        if let PlaybackState::Resolving { status } = &mut *state {
            // `play` opens here once the track is resolved.
            status.position = at;
            return Ok(());
        }
        self.reopen(state, at, seek)
    }

    fn set_volume(&self, volume: u8) -> Result<()> {
        let volume = volume_of(volume);
        let state = lock(&self.state);
        lock(&self.settings).volume = volume;
        if let PlaybackState::Active(current) = &*state {
            current.player.set_volume(volume);
        }
        Ok(())
    }

    fn status(&self) -> Result<PlayerStatus> {
        let state = lock(&self.state);
        if let PlaybackState::Active(current) = &*state
            && lock(&current.live).track.is_downloaded()
            && let AudioState::Failed(message) = current.player.state()
            && message.contains(lyra_core::downloads::KEY_MESSAGE)
        {
            return Err(Error::DownloadKey);
        }
        Ok(state.status())
    }

    fn prefetch(&self, upcoming: &[Track], quality: QualityPref) -> Result<()> {
        // Claim before reading the tokens, so changing them later supersedes this prefetch.
        let claim = self.claim_prefetch();
        let Ok((dev, mut_, storefront)) = self.tokens() else {
            return Ok(());
        };
        let agent = self.agent.clone();
        let fairplay = self.account_opt().and_then(|a| a.fairplay());
        self.spawn_prefetch(claim, upcoming, want_for(quality), move |id, want| {
            if let Some(track) = downloads::pinned_track(id)? {
                return Ok(track);
            }
            StreamTrack::resolve_with_device_hls(
                &agent,
                &dev,
                &mut_,
                &storefront,
                id,
                want,
                |song_id| fairplay.as_ref().and_then(|fp| fp.hls_url(song_id)),
            )
            .map_err(stream_err)
        })
    }

    fn lossless_status(&self) -> Result<LosslessStatus> {
        Ok(match self.account_opt() {
            Some(account) => account.status(),
            None => LosslessStatus {
                detail: "Lyra's FairPlay files are not installed".into(),
                ..LosslessStatus::default()
            },
        })
    }

    fn drm_sign_in(&self, apple_id: &str, password: &str) -> Result<DrmAuthStep> {
        // Apple's native sign-in has not been exercised alongside live decryption.
        self.stop()?;
        // Tracks resolved for another account must not play after this one signs in.
        self.forget_resolved();
        Ok(self.account()?.sign_in(apple_id, password))
    }

    fn drm_submit_code(&self, code: &str) -> Result<DrmAuthStep> {
        Ok(self.account()?.submit_code(code))
    }

    fn drm_resend_code(&self) -> Result<DrmAuthStep> {
        Ok(self.account()?.resend_code())
    }

    fn drm_cancel_sign_in(&self) -> Result<()> {
        self.account()?.cancel_sign_in();
        Ok(())
    }

    fn drm_sign_out(&self) -> Result<()> {
        self.stop()?;
        self.forget_resolved();
        let signed_out = self.account()?.sign_out();
        // Also cancel anything played or prefetched while the account was signing out.
        self.stop()?;
        self.forget_resolved();
        signed_out
    }

    fn drm_account(&self) -> Result<DrmAccount> {
        self.account()?.account()
    }

    fn set_credentials(&self, creds: &Credentials) -> Result<()> {
        {
            let mut current = lock(&self.creds);
            if *current == *creds {
                return Ok(());
            }
            *current = creds.clone();
        }
        // Tracks resolved with other tokens or for another storefront must not come back.
        self.forget_resolved();
        Ok(())
    }

    fn output_devices(&self) -> Result<Vec<AudioOutputDevice>> {
        let chosen = lock(&self.settings).device.clone();
        let devices = lyra_audio::output_devices().map_err(audio_err)?;
        Ok(map_output_devices(devices, chosen.as_deref()))
    }

    fn set_output_device(&self, device_id: &str) -> Result<()> {
        let device = (!device_id.is_empty()).then(|| device_id.to_owned());
        let state = lock(&self.state);
        {
            let mut settings = lock(&self.settings);
            if settings.device == device {
                return Ok(());
            }
            settings.device = device;
        }
        // Pending opens read the latest target before starting the player.
        // An active stream keeps its target and needs to move.
        let PlaybackState::Active(c) = &*state else {
            return Ok(());
        };
        if c.player.is_stopped() || c.player.state() == AudioState::Finished {
            return Ok(());
        }
        let at = c.position();
        c.stop();
        let seek = self.seek_gen.fetch_add(1, Ordering::AcqRel) + 1;
        self.reopen(state, at, seek)
    }

    fn set_equalizer(&self, eq: &EqualizerSettings) -> Result<()> {
        let equalizer = equalizer_of(eq);
        let state = lock(&self.state);
        lock(&self.settings).equalizer = equalizer;
        if let PlaybackState::Active(current) = &*state {
            current.player.set_equalizer(equalizer);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_during_catalog_resolution_is_carried_to_stream_open() {
        let playback = Arc::new(NativePlayback::with_account(None));
        let p = playback.clone();
        // Opening past the end exercises the handoff without FairPlay or PipeWire.
        let result =
            playback.play_resolving(&song(), QualityPref::High, 130_000, move |_, _, _| {
                assert_eq!(p.status().unwrap().state, PlayerState::Loading);
                p.pause().unwrap();
                assert_eq!(p.status().unwrap().state, PlayerState::Paused);
                p.resume().unwrap();
                assert_eq!(p.status().unwrap().state, PlayerState::Loading);
                p.pause().unwrap();
                Ok(resolved_track())
            });
        assert!(result.is_ok());
        assert!(matches!(&*lock(&playback.state), PlaybackState::Ended(o) if o.paused));
        let status = playback.status().unwrap();
        assert_eq!(status.state, PlayerState::Paused);
        assert_eq!(status.position, Duration::from_secs(120));
    }

    #[test]
    fn catalog_failure_clears_the_loading_state() {
        let playback = NativePlayback::with_account(None);
        let result = playback.play_resolving(&Track::default(), QualityPref::High, 0, |_, _, _| {
            Err(Error::Engine("catalog failed".into()))
        });
        assert!(result.is_err());
        assert_eq!(playback.status().unwrap().state, PlayerState::Idle);
    }

    #[test]
    fn unauthorized_lossless_does_not_retry_as_aac() {
        let playback = NativePlayback::with_account(None);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        let result = playback.play_resolving(
            &song(),
            QualityPref::HiResLossless,
            130_000,
            move |_, want, _| {
                seen.fetch_add(1, Ordering::SeqCst);
                assert_eq!(want, Want::Alac { hi_res: true });
                Err(Error::Unauthorized)
            },
        );
        assert!(matches!(result, Err(Error::Unauthorized)));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn unavailable_lossless_still_retries_as_aac() {
        let playback = NativePlayback::with_account(None);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        let result = playback.play_resolving(
            &song(),
            QualityPref::HiResLossless,
            130_000,
            move |_, want, _| {
                seen.fetch_add(1, Ordering::SeqCst);
                match want {
                    Want::Aac => Ok(resolved_track()),
                    _ => Err(Error::Engine("no lossless version".into())),
                }
            },
        );
        assert!(result.is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn signed_out_account_points_to_apple_id_sign_in() {
        let dir = std::env::temp_dir().join(format!(
            "lyra-player-test-{}-{:?}",
            std::process::id(),
            thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let account = Account::new(Paths {
            library: dir.join("libhybris-core.so"),
            linker_dir: dir.clone(),
            lib64_dir: dir.clone(),
            base_dir: dir.clone(),
        });
        let playback = NativePlayback::with_account(Some(account));
        let result =
            playback.play_resolving(
                &song(),
                QualityPref::High,
                0,
                |_, _, _| Ok(resolved_track()),
            );
        let _ = std::fs::remove_dir_all(&dir);
        match result {
            Err(Error::Other(msg)) => {
                assert!(msg.contains("Apple ID in Settings"), "{msg}");
            }
            other => panic!("expected a sign-in hint, got {other:?}"),
        }
        assert_eq!(playback.status().unwrap().state, PlayerState::Idle);
    }

    #[test]
    fn quality_pref_maps_to_stream_want() {
        assert_eq!(want_for(QualityPref::High), Want::Aac);
        assert_eq!(
            want_for(QualityPref::Lossless),
            Want::Alac { hi_res: false }
        );
        assert_eq!(
            want_for(QualityPref::HiResLossless),
            Want::Alac { hi_res: true }
        );
    }

    #[test]
    fn volume_and_equalizer_conversion() {
        assert_eq!(volume_of(0), 0.0);
        assert_eq!(volume_of(50), 0.5);
        assert_eq!(volume_of(100), 1.0);
        assert_eq!(volume_of(200), 1.0);

        let off = EqualizerSettings {
            enabled: false,
            preamp: 3.0,
            bands: [2.0; 10],
            ..EqualizerSettings::default()
        };
        assert_eq!(equalizer_of(&off), None);
        let on = EqualizerSettings {
            enabled: true,
            ..off
        };
        assert_eq!(
            equalizer_of(&on),
            Some(Equalizer {
                preamp_db: 3.0,
                bands_db: [2.0; 10],
            })
        );
    }

    #[test]
    fn stream_auth_errors_map_to_unauthorized() {
        assert!(matches!(
            stream_err(lyra_stream::Error::Status(401)),
            Error::Unauthorized
        ));
        assert!(matches!(
            stream_err(lyra_stream::Error::Status(403)),
            Error::Unauthorized
        ));
        assert!(matches!(
            stream_err(lyra_stream::Error::Status(500)),
            Error::Engine(_)
        ));
        assert!(matches!(
            stream_err(lyra_stream::Error::Unavailable("none".into())),
            Error::Engine(_)
        ));
    }

    fn resolved_track() -> StreamTrack {
        StreamTrack {
            song: lyra_stream::catalog::Song {
                id: "1".into(),
                name: "Song".into(),
                artist: "Artist".into(),
                album: "Album".into(),
                duration_ms: 120_000,
                audio_traits: vec!["lossless".into()],
                enhanced_hls: None,
            },
            variant: lyra_stream::stream::Selected::Alac(lyra_stream::hls::AlacVariant {
                url: String::new(),
                rate: 96_000,
                bits: 24,
            }),
            media: lyra_stream::hls::CbcsMedia {
                file_url: String::new(),
                init_range: None,
                ranges: Vec::new(),
                durations: Vec::new(),
                key_uris: Vec::new(),
            },
            aac: None,
        }
    }

    #[test]
    fn opening_state_reports_loading_and_tracks_pause() {
        let track = resolved_track();
        let mut state = PlaybackState::Opening(Opening {
            id: "1".into(),
            renditions: Renditions::new(
                Want::Alac { hi_res: true },
                Want::Alac { hi_res: true },
                track,
            ),
            offset: Duration::from_secs(42),
            quality: StreamQuality {
                codec: "alac".into(),
                sample_rate: Some(96_000),
                bit_depth: Some(24),
                bitrate_kbps: None,
            },
            duration: Duration::from_secs(120),
            paused: false,
        });
        let st = state.status();
        assert_eq!(st.state, PlayerState::Loading);
        assert_eq!(st.position, Duration::from_secs(42));
        assert_eq!(st.duration, Duration::from_secs(120));
        assert_eq!(st.quality.as_ref().unwrap().sample_rate, Some(96_000));

        state.pause();
        assert!(matches!(&state, PlaybackState::Opening(o) if o.paused));
        state.resume();
        assert!(matches!(&state, PlaybackState::Opening(o) if !o.paused));
    }

    #[test]
    fn seeking_to_the_end_finishes_without_a_stream() {
        let playback = NativePlayback::with_account(None);
        lock(&playback.resolved).tracks.insert(
            ("1".to_owned(), Want::Alac { hi_res: false }),
            resolved_track(),
        );
        let track = Track {
            id: "1".into(),
            ..Track::default()
        };
        playback
            .play(&track, QualityPref::Lossless, 130_000)
            .unwrap();
        let ended = playback.status().unwrap();
        assert_eq!(ended.position, Duration::from_secs(120));
        assert_eq!(ended.state, PlayerState::Ended);
        playback.pause().unwrap();
        playback.seek(120_000).unwrap();
        assert_eq!(playback.status().unwrap().state, PlayerState::Paused);
        playback.resume().unwrap();
        assert_eq!(playback.status().unwrap().state, PlayerState::Ended);
    }

    /// How long a transport command may take while older work is stuck.
    const PROMPT: Duration = Duration::from_secs(2);

    /// Runs `f` on its own thread; its result if it finishes within [`PROMPT`].
    fn within<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(PROMPT).ok()
    }

    fn song() -> Track {
        Track {
            id: "1".into(),
            duration_ms: 120_000,
            ..Track::default()
        }
    }

    /// A catalog resolve that hangs until released, as on a lossy network.
    struct SlowResolve {
        started: std::sync::mpsc::Receiver<()>,
        release: std::sync::mpsc::Sender<()>,
        /// Held by the resolve closure: the count drops back to 1 once it is gone.
        alive: Arc<()>,
    }

    impl SlowResolve {
        /// Starts `play_resolving` at `start_ms` on its own thread with a hanging resolve
        /// and waits until the resolve is running.
        fn play(
            playback: &Arc<NativePlayback>,
            start_ms: u64,
        ) -> (
            SlowResolve,
            std::sync::mpsc::Receiver<Result<StreamQuality>>,
        ) {
            let (started_tx, started) = std::sync::mpsc::channel();
            let (release, release_rx) = std::sync::mpsc::channel::<()>();
            let alive = Arc::new(());
            let held = alive.clone();
            let resolve = move |_: &str, _: Want, _: &AtomicBool| {
                let _held = &held;
                let _ = started_tx.send(());
                let _ = release_rx.recv();
                Ok(resolved_track())
            };
            let (done_tx, done) = std::sync::mpsc::channel();
            let p = playback.clone();
            thread::spawn(move || {
                let _ =
                    done_tx.send(p.play_resolving(&song(), QualityPref::High, start_ms, resolve));
            });
            started.recv_timeout(PROMPT).expect("resolve started");
            (
                SlowResolve {
                    started,
                    release,
                    alive,
                },
                done,
            )
        }

        /// Lets the resolve finish and waits until its closure has been dropped.
        fn finish(self) {
            let _ = self.release.send(());
            drop(self.started);
            let deadline = Instant::now() + PROMPT;
            while Arc::strong_count(&self.alive) > 1 {
                assert!(
                    Instant::now() < deadline,
                    "the abandoned resolve never exited"
                );
                thread::sleep(Duration::from_millis(10));
            }
        }
    }

    #[test]
    fn stop_does_not_wait_for_a_slow_resolve() {
        let playback = Arc::new(NativePlayback::with_account(None));
        let (slow, old_play) = SlowResolve::play(&playback, 0);
        let p = playback.clone();
        let stopped = within(move || p.stop());
        assert!(
            matches!(stopped, Some(Ok(()))),
            "stop waited for the resolve"
        );
        assert_eq!(playback.status().unwrap().state, PlayerState::Idle);
        assert!(
            matches!(old_play.recv_timeout(PROMPT), Ok(Ok(_))),
            "the superseded play kept waiting for its resolve"
        );
        slow.finish();
        // The late resolve result is dropped, not opened.
        assert_eq!(playback.status().unwrap().state, PlayerState::Idle);
    }

    #[test]
    fn newer_play_does_not_wait_for_an_older_resolve() {
        let playback = Arc::new(NativePlayback::with_account(None));
        let (slow, old_play) = SlowResolve::play(&playback, 0);
        let p = playback.clone();
        // Starting past the end finishes without FairPlay or PipeWire.
        let newer = within(move || {
            p.play_resolving(&song(), QualityPref::High, 130_000, |_, _, _| {
                Ok(resolved_track())
            })
        });
        assert!(
            matches!(newer, Some(Ok(_))),
            "the newer play waited for the older resolve"
        );
        assert_eq!(playback.status().unwrap().state, PlayerState::Ended);
        assert!(
            matches!(old_play.recv_timeout(PROMPT), Ok(Ok(_))),
            "the superseded play kept waiting for its resolve"
        );
        slow.finish();
        let status = playback.status().unwrap();
        assert_eq!(status.state, PlayerState::Ended);
        assert_eq!(status.position, Duration::from_secs(120));
    }

    #[test]
    fn seek_during_a_slow_resolve_moves_the_start() {
        let playback = Arc::new(NativePlayback::with_account(None));
        let (slow, play) = SlowResolve::play(&playback, 0);
        let p = playback.clone();
        let sought = within(move || p.seek(130_000));
        assert!(
            matches!(sought, Some(Ok(()))),
            "seek waited for the resolve"
        );
        let status = playback.status().unwrap();
        assert_eq!(status.state, PlayerState::Loading);
        assert_eq!(status.position, Duration::from_secs(130));
        slow.finish();
        assert!(matches!(play.recv_timeout(PROMPT), Ok(Ok(_))));
        // The play opened at the sought position: past the end, so it finished.
        let status = playback.status().unwrap();
        assert_eq!(status.state, PlayerState::Ended);
        assert_eq!(status.position, Duration::from_secs(120));
    }

    #[test]
    fn superseded_wait_abandons_the_worker_which_drops_its_result() {
        struct Dropped(Arc<AtomicBool>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let dropped = Arc::new(AtomicBool::new(false));
        let flag = dropped.clone();
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let (saw_tx, saw) = std::sync::mpsc::channel();
        let started = Instant::now();
        // Stands in for AudioStream::open stuck in FFI or on the network.
        let out = off_thread(
            "lyra-test",
            None,
            || true,
            move |abandoned| {
                let _ = gate.recv();
                let _ = saw_tx.send(abandoned.load(Ordering::Acquire));
                Dropped(flag)
            },
        );
        assert!(out.is_none());
        assert!(started.elapsed() < PROMPT);
        assert!(!dropped.load(Ordering::Acquire));
        release.send(()).unwrap();
        assert_eq!(saw.recv_timeout(PROMPT), Ok(true));
        let deadline = Instant::now() + PROMPT;
        while !dropped.load(Ordering::Acquire) {
            assert!(
                Instant::now() < deadline,
                "the late result was never dropped"
            );
            thread::sleep(Duration::from_millis(10));
        }

        let done = off_thread("lyra-test", None, || false, |_| 7);
        assert!(matches!(done, Some(Ok(7))));
    }

    /// Controls for a [`gated_resolve`].
    struct Gate {
        started: std::sync::mpsc::Receiver<()>,
        release: std::sync::mpsc::Sender<()>,
        /// Held by the lookup closure: the count drops back to 1 once it is gone.
        alive: Arc<()>,
    }

    /// A prefetch lookup that hangs until released.
    fn gated_resolve() -> (
        impl Fn(&str, Want) -> Result<StreamTrack> + Send + 'static,
        Gate,
    ) {
        let (started_tx, started) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel::<()>();
        let alive = Arc::new(());
        let held = alive.clone();
        let resolve = move |_: &str, _: Want| {
            let _held = &held;
            let _ = started_tx.send(());
            let _ = release_rx.recv();
            Ok(resolved_track())
        };
        (
            resolve,
            Gate {
                started,
                release,
                alive,
            },
        )
    }

    /// Waits until the closure counted by `alive` is gone, i.e. its prefetch thread ended.
    fn wait_finished(alive: &Arc<()>) {
        let deadline = Instant::now() + PROMPT;
        while Arc::strong_count(alive) > 1 {
            assert!(Instant::now() < deadline, "the prefetch never finished");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn queue(ids: &[&str]) -> Vec<Track> {
        ids.iter()
            .map(|id| Track {
                id: (*id).into(),
                ..Track::default()
            })
            .collect()
    }

    fn cached(playback: &NativePlayback) -> Vec<(String, Want)> {
        let mut keys: Vec<_> = lock(&playback.resolved).tracks.keys().cloned().collect();
        keys.sort_by(|a, b| a.0.cmp(&b.0));
        keys
    }

    #[test]
    fn a_skip_can_use_the_first_track_while_the_second_is_resolving() {
        let playback = NativePlayback::with_account(None);
        let (slow, gate) = gated_resolve();
        playback
            .prefetch_with(&queue(&["a", "b"]), Want::Aac, move |id, want| {
                if id == "a" {
                    Ok(resolved_track())
                } else {
                    slow(id, want)
                }
            })
            .unwrap();
        gate.started.recv_timeout(PROMPT).unwrap();
        assert!(
            lock(&playback.resolved)
                .tracks
                .remove(&("a".into(), Want::Aac))
                .is_some()
        );
        gate.release.send(()).unwrap();
        wait_finished(&gate.alive);
        assert_eq!(cached(&playback), [("b".into(), Want::Aac)]);
    }

    #[test]
    fn prebuffer_waits_for_resolution_and_rearms_on_queue_change() {
        let mut cache = Prefetched {
            next: Some("a".into()),
            ..Default::default()
        };
        assert!(adapt::next_to_buffer(&cache, Want::Aac, None).is_none());
        cache
            .tracks
            .insert(("a".into(), Want::Aac), resolved_track());
        let (generation, id, _) = adapt::next_to_buffer(&cache, Want::Aac, None).unwrap();
        assert_eq!(id, "a");
        assert!(adapt::next_to_buffer(&cache, Want::Aac, Some(generation)).is_none());
        cache.generation += 1;
        cache.next = Some("b".into());
        cache
            .tracks
            .insert(("b".into(), Want::Aac), resolved_track());
        assert_eq!(
            adapt::next_to_buffer(&cache, Want::Aac, Some(generation))
                .unwrap()
                .1,
            "b"
        );
    }

    #[test]
    fn late_prefetch_claim_cannot_change_the_next_track() {
        let playback = NativePlayback::with_account(None);
        let old = playback.claim_prefetch();
        playback
            .prefetch_with(&queue(&["new"]), Want::Aac, |_, _| Ok(resolved_track()))
            .unwrap();
        playback
            .spawn_prefetch(old, &queue(&["old"]), Want::Aac, |_, _| unreachable!())
            .unwrap();
        assert_eq!(lock(&playback.resolved).next.as_deref(), Some("new"));
    }

    #[test]
    fn prefetch_finishing_after_sign_out_leaves_the_cache_empty() {
        let playback = NativePlayback::with_account(None);
        let (resolve, gate) = gated_resolve();
        playback
            .prefetch_with(&queue(&["a"]), Want::Aac, resolve)
            .unwrap();
        gate.started.recv_timeout(PROMPT).unwrap();
        // What drm_sign_out does to the cache (without touching a real FairPlay session).
        playback.forget_resolved();
        gate.release.send(()).unwrap();
        wait_finished(&gate.alive);
        assert!(cached(&playback).is_empty(), "stale prefetch came back");
    }

    #[test]
    fn prefetch_finishing_after_new_credentials_is_dropped() {
        let playback = NativePlayback::with_account(None);
        let old = Credentials {
            developer_token: "dev".into(),
            media_user_token: "old account".into(),
            storefront: "us".into(),
        };
        playback.set_credentials(&old).unwrap();
        let (resolve, gate) = gated_resolve();
        playback
            .prefetch_with(&queue(&["a"]), Want::Aac, resolve)
            .unwrap();
        gate.started.recv_timeout(PROMPT).unwrap();
        playback
            .set_credentials(&Credentials {
                media_user_token: "new account".into(),
                ..old.clone()
            })
            .unwrap();
        gate.release.send(()).unwrap();
        wait_finished(&gate.alive);
        assert!(cached(&playback).is_empty(), "stale prefetch came back");
    }

    #[test]
    fn unchanged_credentials_keep_the_prefetched_tracks() {
        let playback = NativePlayback::with_account(None);
        let creds = Credentials {
            developer_token: "dev".into(),
            media_user_token: "mut".into(),
            storefront: "us".into(),
        };
        playback.set_credentials(&creds).unwrap();
        lock(&playback.resolved)
            .tracks
            .insert(("a".into(), Want::Aac), resolved_track());
        playback.set_credentials(&creds).unwrap();
        assert_eq!(cached(&playback), [("a".to_owned(), Want::Aac)]);
    }

    #[test]
    fn newer_prefetch_wins_over_an_older_one() {
        let playback = NativePlayback::with_account(None);
        let (slow, gate) = gated_resolve();
        playback
            .prefetch_with(&queue(&["a"]), Want::Aac, slow)
            .unwrap();
        gate.started.recv_timeout(PROMPT).unwrap();
        // The quality changed: the newer prefetch looks up lossless and finishes first.
        let new_alive = Arc::new(());
        let held = new_alive.clone();
        playback
            .prefetch_with(&queue(&["b"]), Want::Alac { hi_res: false }, move |_, _| {
                let _held = &held;
                Ok(resolved_track())
            })
            .unwrap();
        wait_finished(&new_alive);
        let newer = [("b".to_owned(), Want::Alac { hi_res: false })];
        assert_eq!(cached(&playback), newer);
        gate.release.send(()).unwrap();
        wait_finished(&gate.alive);
        assert_eq!(cached(&playback), newer);
    }

    #[test]
    fn output_devices_list_playable_sinks() {
        let sink =
            |name: &str, description: &str, kind, available, is_default| lyra_audio::OutputDevice {
                node_name: name.into(),
                description: description.into(),
                is_default,
                kind,
                available,
            };
        let raw = vec![
            sink(
                "sink.speakers",
                "Built-in Speaker",
                lyra_audio::DeviceKind::Speaker,
                true,
                true,
            ),
            sink(
                "sink.dac",
                "USB DAC",
                lyra_audio::DeviceKind::Usb,
                true,
                false,
            ),
            sink(
                "sink.hdmi",
                "HDMI / DisplayPort 1",
                lyra_audio::DeviceKind::Display,
                false,
                false,
            ),
        ];
        let def = map_output_devices(raw.clone(), None);
        let ids: Vec<_> = def.iter().map(|d| d.id.as_str()).collect();
        // The unplugged HDMI port is left out.
        assert_eq!(ids, ["sink.speakers", "sink.dac"]);
        assert!(def[0].system_default && def[0].active);
        assert_eq!(def[0].kind, OutputKind::Speaker);
        assert!(!def[1].system_default && !def[1].active);
        assert_eq!(def[1].kind, OutputKind::Usb);

        let pinned = map_output_devices(raw.clone(), Some("sink.dac"));
        assert!(!pinned[0].active);
        assert!(pinned[1].active);

        // A chosen device that is unplugged or gone plays on, and shows, the default.
        for gone in ["sink.hdmi", "sink.gone"] {
            let fallback = map_output_devices(raw.clone(), Some(gone));
            assert_eq!(fallback.len(), 2);
            assert!(fallback[0].active && !fallback[1].active);
        }

        assert!(target_playable("sink.dac", Some(&raw)));
        assert!(!target_playable("sink.hdmi", Some(&raw)));
        assert!(!target_playable("sink.gone", Some(&raw)));
        assert!(target_playable("sink.gone", None));
    }
}
