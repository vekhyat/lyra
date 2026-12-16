//! Quality that follows the network. A lossless play starts lossless unless the connection
//! measured lately is too slow for it (and its opening is not cached); then it starts on
//! AAC and switches up a few seconds in once the link allows. Mid-track it switches down
//! when its download falls behind, and back up once the connection recovers. While a track plays, the opening of
//! the next one downloads ahead so it starts without waiting on the network.
//!
//! Switches go through [`Handoff`]: the new rendition opens at the decoder's position and
//! takes over at a block boundary, seamlessly when both share a sample rate. Hi-Res
//! (88.2–192 kHz) and AAC (44.1 kHz) differ, so those switches reopen the output: a
//! short gap.

use crate::{Cancel, Cancels, Prefetched, lock, stream_quality};
use lyra_audio::{Decoder, Handoff};
use lyra_core::StreamQuality;
use lyra_fairplay::FairPlay;
use lyra_stream::{
    meter::{Estimate, Meter},
    stream::{AudioStream, Canceller, Codec, Download, Track as StreamTrack, Want},
};
use std::{
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

/// An estimate older than this says nothing about the network now.
const FRESH: Duration = Duration::from_secs(20);
/// Estimates up to this old still pick the rendition a track starts on.
const START_TTL: Duration = Duration::from_secs(300);
/// Lossless starts only with this headroom over its bitrate.
const START_HEADROOM: f64 = 1.25;
/// A download slower than this share of the lossless bitrate falls behind.
const DOWN_RATIO: f64 = 1.05;
/// Lossless comes back above this share.
const UP_RATIO: f64 = 1.6;
/// A download falling behind switches down while it has less than this ahead.
const DOWN_BUFFER: Duration = Duration::from_secs(20);
/// Any download this close to running dry switches down.
const STARVING: Duration = Duration::from_secs(3);
/// ...once its stream has run this long, so the first seconds can fill the buffer.
const SETTLE: Duration = Duration::from_secs(3);
/// AAC this far ahead (or complete) before lossless is tried again.
const UP_BUFFER: Duration = Duration::from_secs(10);
/// No switch this close to the end of a track.
const TAIL: Duration = Duration::from_secs(12);
/// The least time between switches up.
const COOLDOWN: Duration = Duration::from_secs(20);
/// How soon a play that started on AAC may first switch up.
const FIRST_UP: Duration = Duration::from_secs(4);
/// Waits before trying lossless again without a fresh estimate, doubling after each
/// failed try.
const PROBE_BACKOFF: Duration = Duration::from_secs(30);
const PROBE_BACKOFF_MAX: Duration = Duration::from_secs(240);
/// Lossless a try must buffer, at this share of its bitrate, within the wait.
const PROBE_BUFFER: Duration = Duration::from_secs(8);
const PROBE_RATIO: f64 = 1.3;
const PROBE_WAIT: Duration = Duration::from_secs(15);
/// How far ahead the AAC of a switch down gets before it takes over, and its longest wait.
const DOWN_AHEAD: Duration = Duration::from_secs(2);
const DOWN_WAIT: Duration = Duration::from_secs(10);
/// How long an offer may wait for the decoder.
const TAKE_WAIT: Duration = Duration::from_secs(15);
/// A try that could not start waits this long.
const RETRY: Duration = Duration::from_secs(5);
/// The next track's opening downloaded ahead.
const PREBUFFER: Duration = Duration::from_secs(5);
/// Keep the active stream well above the switch-down threshold while fetching the next.
const PREBUFFER_MARGIN: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(500);
/// Lossless a lossless play leads with: the new rendition opens a moment after the
/// decoder's position.
const UP_LEAD: Duration = Duration::from_secs(1);

/// The renditions one play can switch between.
#[derive(Clone, Debug)]
pub(crate) struct Renditions {
    /// What the quality setting asks for.
    pub desired: Want,
    /// The rendition the catalog lookup found: lossless, or AAC when that is all the
    /// song has or all the setting asks for.
    pub want: Want,
    pub track: StreamTrack,
    /// The AAC rendition of a lossless track, fetched on first need.
    pub aac: Option<StreamTrack>,
}

impl Renditions {
    pub fn new(desired: Want, want: Want, track: StreamTrack) -> Self {
        Self {
            desired,
            want,
            track,
            aac: None,
        }
    }

    fn is_lossless(&self) -> bool {
        matches!(self.want, Want::Alac { .. })
    }

    /// Whether this play can move between lossless and AAC.
    pub fn adaptive(&self) -> bool {
        self.is_lossless() && (self.track.aac.is_some() || self.aac.is_some())
    }

    pub fn lossless_bps(&self) -> f64 {
        bitrate(&self.track)
    }

    /// The AAC rendition: one media playlist request the first time.
    fn aac_track(&mut self, agent: &lyra_stream::Agent) -> lyra_stream::Result<StreamTrack> {
        if let Some(track) = &self.aac {
            return Ok(track.clone());
        }
        let track = self.track.aac_alternate(agent)?;
        self.aac = Some(track.clone());
        Ok(track)
    }

    /// The rendition to start on: AAC when the network measured lately cannot carry
    /// lossless and the lossless opening is not cached, else the one the lookup found.
    pub fn pick_start(
        &mut self,
        agent: &lyra_stream::Agent,
        estimate: Option<Estimate>,
    ) -> (Want, StreamTrack) {
        log::debug!(
            "start {}: adaptive={} estimate={:?} lossless={:.0} kbps",
            self.track.song.id,
            self.adaptive(),
            estimate,
            self.lossless_bps() / 1000.0
        );
        if self.adaptive()
            && start_on_aac(estimate, self.lossless_bps())
            && !self.track.is_opening_cached()
        {
            match self.aac_track(agent) {
                Ok(track) => {
                    log::info!(
                        "network at {:.0} kbps: starting {} on AAC",
                        estimate.map_or(0.0, |e| e.bits_per_sec / 1000.0),
                        self.track.song.id
                    );
                    return (Want::Aac, track);
                }
                Err(e) => log::debug!("no AAC to start {} on: {e}", self.track.song.id),
            }
        }
        (self.want, self.track.clone())
    }
}

/// Bits per second, from the file, else from its labelled format.
fn bitrate(track: &StreamTrack) -> f64 {
    if let Some(bps) = track.bits_per_sec() {
        return bps;
    }
    let format = track.format();
    match format.codec {
        Codec::Aac => f64::from(format.bitrate_kbps.unwrap_or(256)) * 1000.0,
        // ALAC compresses to roughly 60 % of PCM.
        Codec::Alac => {
            let rate = f64::from(format.sample_rate.unwrap_or(48_000));
            let bits = f64::from(format.bits.unwrap_or(24));
            rate * bits * 2.0 * 0.6
        }
    }
}

/// Whether a lossless play starts on AAC: only when measured lately as too slow.
pub(crate) fn start_on_aac(estimate: Option<Estimate>, lossless_bps: f64) -> bool {
    estimate.is_some_and(|e| e.age < START_TTL && e.bits_per_sec < lossless_bps * START_HEADROOM)
}

/// What the supervisor knows about the stream playing now.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Health {
    /// Audio downloaded ahead of the decoder. None once the whole file arrived.
    pub ahead: Option<Duration>,
    /// Time since the stream playing now started.
    pub running: Duration,
    /// Track left after the decoded position.
    pub left: Duration,
    pub since_switch: Duration,
    /// The least `since_switch` before a switch up.
    pub cooldown: Duration,
    pub estimate: Option<Estimate>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    Stay,
    /// Lossless to AAC.
    Down,
    /// AAC to lossless.
    Up,
}

/// The switch to make, if any. `probe_due`: no fresh estimate has said lossless would
/// fail since the last try.
pub(crate) fn step(on_lossless: bool, h: &Health, lossless_bps: f64, probe_due: bool) -> Step {
    if h.left < TAIL {
        return Step::Stay;
    }
    let fresh = h.estimate.filter(|e| e.age < FRESH);
    if on_lossless {
        let Some(ahead) = h.ahead else {
            return Step::Stay;
        };
        if ahead >= h.left {
            return Step::Stay;
        }
        let behind = fresh.is_some_and(|e| e.bits_per_sec < lossless_bps * DOWN_RATIO);
        let starving = ahead < STARVING && h.running >= SETTLE;
        if (behind && ahead < DOWN_BUFFER) || starving {
            Step::Down
        } else {
            Step::Stay
        }
    } else {
        if h.since_switch < h.cooldown || h.ahead.is_some_and(|a| a < UP_BUFFER) {
            return Step::Stay;
        }
        match fresh {
            Some(e) if e.bits_per_sec > lossless_bps * UP_RATIO => Step::Up,
            None if probe_due => Step::Up,
            _ => Step::Stay,
        }
    }
}

/// The rendition playing now, which the supervisor changes.
pub(crate) struct Live {
    pub want: Want,
    pub track: StreamTrack,
    pub quality: StreamQuality,
    pub renditions: Renditions,
}

/// The opening of the next track, downloading ahead.
pub(crate) struct Head {
    pub id: String,
    pub desired: Want,
    pub want: Want,
    pub track: StreamTrack,
    pub renditions: Renditions,
    pub download: Download,
    _warmup: Cancel,
}

/// Takes the head downloaded for `id`, when it was downloaded for the same setting.
/// Any other head is dropped, stopping its download.
pub(crate) fn take_head(prefetched: &Mutex<Prefetched>, id: &str, desired: Want) -> Option<Head> {
    lock(prefetched)
        .head
        .take()
        .filter(|h| h.id == id && h.desired == desired)
}

/// Watches one player's stream on its own thread (see the module docs).
pub(crate) struct Supervisor {
    pub agent: lyra_stream::Agent,
    pub fairplay: Arc<FairPlay>,
    pub live: Arc<Mutex<Live>>,
    pub handoff: Handoff,
    pub cancels: Arc<Cancels>,
    /// Where the player's first frame sits in the track.
    pub offset: Duration,
    pub duration: Duration,
    /// The download of the stream playing now.
    pub download: Canceller,
    pub prefetched: Arc<Mutex<Prefetched>>,
}

impl Supervisor {
    pub fn spawn(self) {
        if let Err(e) = thread::Builder::new()
            .name("lyra-adapt".into())
            .spawn(move || self.run())
        {
            log::warn!("could not start the stream supervisor: {e}");
        }
    }

    fn run(mut self) {
        let started = Instant::now();
        let mut last_switch = started;
        let mut retry_at = started;
        let mut backoff = PROBE_BACKOFF;
        let mut next_probe = started + backoff;
        let mut prebuffered = None;
        // A play that started on AAC goes up as soon as the link allows.
        let mut cooldown = FIRST_UP;
        while !self.cancels.is_stopped() {
            thread::sleep(POLL);
            if self.cancels.is_stopped() {
                break;
            }
            let (on_lossless, bps_now, lossless_bps, adaptive) = {
                let live = lock(&self.live);
                (
                    matches!(live.want, Want::Alac { .. }),
                    bitrate(&live.track),
                    live.renditions.lossless_bps(),
                    live.renditions.adaptive(),
                )
            };
            let decoded = self.handoff.decoded();
            let ahead = (!self.download.is_complete())
                .then(|| secs(self.download.buffered() as f64 * 8.0 / bps_now));
            if ahead.is_none_or(|d| d >= PREBUFFER_MARGIN)
                && decoded >= SETTLE.min(self.duration.saturating_sub(self.offset))
            {
                self.prebuffer_next(&mut prebuffered);
            }
            let now = Instant::now();
            if !adaptive || now < retry_at {
                continue;
            }
            let health = Health {
                ahead,
                running: last_switch.elapsed(),
                left: self.duration.saturating_sub(self.offset + decoded),
                since_switch: last_switch.elapsed(),
                cooldown,
                estimate: Meter::global().estimate(),
            };
            match step(on_lossless, &health, lossless_bps, now >= next_probe) {
                Step::Stay => {}
                Step::Down => {
                    if self.switch(false) {
                        last_switch = Instant::now();
                        cooldown = COOLDOWN;
                        // Lossless waits for a fresh estimate or a full backoff.
                        next_probe = last_switch + backoff;
                    } else {
                        retry_at = Instant::now() + RETRY;
                    }
                }
                Step::Up => {
                    if self.switch(true) {
                        last_switch = Instant::now();
                        cooldown = COOLDOWN;
                        backoff = PROBE_BACKOFF;
                    } else {
                        backoff = (backoff * 2).min(PROBE_BACKOFF_MAX);
                    }
                    next_probe = Instant::now() + backoff;
                }
            }
        }
    }

    /// Opens the other rendition at the decoder's position and hands over to it once it
    /// is far enough ahead. `up`: AAC to lossless, a try that gives up on a slow network.
    fn switch(&mut self, up: bool) -> bool {
        let (want, track) = if up {
            let live = lock(&self.live);
            (live.renditions.want, live.renditions.track.clone())
        } else {
            let mut renditions = lock(&self.live).renditions.clone();
            match renditions.aac_track(&self.agent) {
                Ok(track) => {
                    lock(&self.live).renditions.aac = Some(track.clone());
                    (Want::Aac, track)
                }
                Err(e) => {
                    log::warn!("cannot switch to AAC: {e}");
                    return false;
                }
            }
        };
        let starts_at = self.handoff.decoded() + if up { UP_LEAD } else { Duration::ZERO };
        let at = self.offset + starts_at;
        if at + TAIL >= self.duration {
            return false;
        }
        let decryptor = self.fairplay.decryptor();
        self.cancels.add(Cancel {
            keys: decryptor.canceller(),
            download: None,
        });
        let stream = match AudioStream::open(&self.agent, &track, decryptor, at.as_secs_f64()) {
            Ok(stream) => stream,
            Err(e) => {
                log::warn!("cannot open the {} stream: {e}", codec_name(want));
                return false;
            }
        };
        let download = stream.canceller();
        self.cancels.add(Cancel {
            keys: lyra_fairplay::Canceller::default(),
            download: Some(download.downgrade()),
        });
        let quality = stream_quality(&track, &stream);
        if !self.wait_ahead(&download, &track, starts_at, up) {
            return false;
        }
        let decoder = match Decoder::apple(stream) {
            Ok(decoder) => decoder,
            Err(e) => {
                log::warn!("cannot decode the {} stream: {e}", codec_name(want));
                return false;
            }
        };
        let before = self.handoff.switches();
        self.handoff.offer(decoder, starts_at);
        let offered = Instant::now();
        while self.handoff.switches() == before {
            if self.cancels.is_stopped() || offered.elapsed() > TAKE_WAIT {
                self.handoff.withdraw();
                return false;
            }
            // A download that ran dry holds the decoder in its read: end it, and the
            // decoder hands over on the failed read.
            if !up
                && offered.elapsed() > Duration::from_millis(300)
                && self.download.buffered() == 0
                && !self.download.is_complete()
            {
                self.download.cancel();
            }
            thread::sleep(Duration::from_millis(20));
        }
        log::info!(
            "switched {} to {} at {:.0} s",
            track.song.id,
            codec_name(want),
            at.as_secs_f64()
        );
        let mut live = lock(&self.live);
        live.want = want;
        live.track = track;
        live.quality = quality;
        drop(live);
        self.download = download;
        true
    }

    /// Waits until the new rendition has downloaded past where the decoder is by enough to
    /// take over. A try up gives up when the network cannot carry it; a switch down hands
    /// over after its longest wait anyway, as the old stream is running dry.
    fn wait_ahead(
        &self,
        download: &Canceller,
        track: &StreamTrack,
        starts_at: Duration,
        up: bool,
    ) -> bool {
        let bps = bitrate(track);
        let began = Instant::now();
        let (margin, wait) = if up {
            (PROBE_BUFFER, PROBE_WAIT)
        } else {
            (DOWN_AHEAD, DOWN_WAIT)
        };
        loop {
            if self.cancels.is_stopped() {
                return false;
            }
            let bytes = download.buffered() as f64;
            let got = secs(bytes * 8.0 / bps);
            let behind = self.handoff.decoded().saturating_sub(starts_at);
            if download.is_complete() || got >= behind + margin {
                let rate = bytes * 8.0 / began.elapsed().as_secs_f64().max(0.001);
                if up && !download.is_complete() && rate < bps * PROBE_RATIO {
                    log::info!(
                        "lossless try at {:.0} kbps is too slow for {:.0} kbps",
                        rate / 1000.0,
                        bps / 1000.0
                    );
                    return false;
                }
                return true;
            }
            if began.elapsed() > wait {
                if up {
                    log::info!("lossless try did not buffer in {wait:?}");
                }
                return !up;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// Starts downloading the opening of the track `prefetch` said plays next, in the
    /// rendition it would start on, and opens its key.
    fn prebuffer_next(&self, attempted: &mut Option<u64>) {
        let desired = lock(&self.live).renditions.desired;
        let (generation, id, track) = {
            let cache = lock(&self.prefetched);
            let Some(next) = next_to_buffer(&cache, desired, *attempted) else {
                return;
            };
            next
        };
        *attempted = Some(generation);
        let mut renditions = Renditions::new(desired, desired, track);
        let (want, track) = renditions.pick_start(&self.agent, Meter::global().estimate());
        if self.cancels.is_stopped() || lock(&self.prefetched).generation != generation {
            return;
        }
        let init = track.media.ranges.first().map_or(0, |r| r.0);
        let ahead = bitrate(&track) / 8.0 * PREBUFFER.as_secs_f64();
        let cap = usize::try_from(init)
            .unwrap_or(0)
            .saturating_add(ahead as usize);
        let download = match Download::start_media(self.agent.clone(), &track.media, 0, cap) {
            Ok(download) => download,
            Err(e) => {
                log::debug!("cannot download {id} ahead: {e}");
                return;
            }
        };
        let decryptor = self.fairplay.decryptor();
        let warmup = Cancel {
            keys: decryptor.canceller(),
            download: None,
        };
        track.warm_key(&decryptor);
        log::debug!("downloading the opening of {id} ahead");
        let mut cache = lock(&self.prefetched);
        if cache.generation == generation && !self.cancels.is_stopped() && cache.head.is_none() {
            cache.head = Some(Head {
                _warmup: warmup,
                id,
                desired,
                want,
                track,
                renditions,
                download,
            });
        }
    }
}

/// Only mark a generation attempted once the next song has resolved. Its
/// catalog request may finish long after a cached current song downloads.
pub(super) fn next_to_buffer(
    cache: &Prefetched,
    desired: Want,
    attempted: Option<u64>,
) -> Option<(u64, String, StreamTrack)> {
    if attempted == Some(cache.generation) || cache.head.is_some() {
        return None;
    }
    let id = cache.next.as_ref()?;
    let track = cache.tracks.get(&(id.clone(), desired))?;
    Some((cache.generation, id.clone(), track.clone()))
}

fn secs(s: f64) -> Duration {
    Duration::try_from_secs_f64(s).unwrap_or(Duration::MAX)
}

fn codec_name(want: Want) -> &'static str {
    match want {
        Want::Alac { .. } => "lossless",
        Want::Aac => "AAC",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOSSLESS: f64 = 1_000_000.0;

    fn estimate(kbps: f64, age: u64) -> Option<Estimate> {
        Some(Estimate {
            bits_per_sec: kbps * 1000.0,
            age: Duration::from_secs(age),
        })
    }

    fn health(ahead: Option<u64>, decoded: u64, estimate: Option<Estimate>) -> Health {
        Health {
            ahead: ahead.map(Duration::from_secs),
            running: Duration::from_secs(decoded),
            left: Duration::from_secs(120),
            since_switch: Duration::from_secs(decoded),
            cooldown: COOLDOWN,
            estimate,
        }
    }

    #[test]
    fn lossless_starts_on_aac_only_on_a_measured_slow_network() {
        assert!(
            !start_on_aac(None, LOSSLESS),
            "unmeasured networks get lossless"
        );
        assert!(start_on_aac(estimate(900.0, 1), LOSSLESS));
        assert!(
            start_on_aac(estimate(1200.0, 1), LOSSLESS),
            "too little headroom"
        );
        assert!(!start_on_aac(estimate(1300.0, 1), LOSSLESS));
        assert!(!start_on_aac(estimate(100.0, 600), LOSSLESS), "stale");
    }

    #[test]
    fn an_aac_start_goes_up_after_the_first_cooldown() {
        let fast = estimate(2000.0, 1);
        let mut h = health(None, 5, fast);
        assert_eq!(step(false, &h, LOSSLESS, false), Step::Stay);
        h.cooldown = FIRST_UP;
        assert_eq!(step(false, &h, LOSSLESS, false), Step::Up);
    }

    #[test]
    fn a_falling_behind_download_switches_down() {
        let slow = estimate(800.0, 1);
        assert_eq!(
            step(true, &health(Some(10), 8, slow), LOSSLESS, false),
            Step::Down
        );
        // Plenty buffered: ride it out.
        assert_eq!(
            step(true, &health(Some(40), 8, slow), LOSSLESS, false),
            Step::Stay
        );
        // Fast network: stay even while the buffer is still filling.
        let fast = estimate(5000.0, 1);
        assert_eq!(
            step(true, &health(Some(1), 2, fast), LOSSLESS, false),
            Step::Stay
        );
        // The whole file is here.
        assert_eq!(
            step(true, &health(None, 8, slow), LOSSLESS, false),
            Step::Stay
        );
    }

    #[test]
    fn a_starving_download_switches_down_without_an_estimate() {
        assert_eq!(
            step(true, &health(Some(1), 10, None), LOSSLESS, false),
            Step::Down
        );
        // Its first seconds may still be filling the buffer.
        assert_eq!(
            step(true, &health(Some(1), 2, None), LOSSLESS, false),
            Step::Stay
        );
    }

    #[test]
    fn no_switch_near_the_end() {
        let mut h = health(Some(1), 100, estimate(100.0, 1));
        h.left = Duration::from_secs(5);
        assert_eq!(step(true, &h, LOSSLESS, false), Step::Stay);
        assert_eq!(step(false, &h, LOSSLESS, true), Step::Stay);
        // Everything left is already downloaded.
        let mut h = health(Some(30), 100, estimate(100.0, 1));
        h.left = Duration::from_secs(25);
        assert_eq!(step(true, &h, LOSSLESS, false), Step::Stay);
    }

    #[test]
    fn aac_goes_back_up_on_a_fast_network_or_a_due_try() {
        let fast = estimate(2000.0, 1);
        assert_eq!(
            step(false, &health(None, 60, fast), LOSSLESS, false),
            Step::Up
        );
        // Too soon after the last switch.
        let mut h = health(None, 60, fast);
        h.since_switch = Duration::from_secs(5);
        assert_eq!(step(false, &h, LOSSLESS, false), Step::Stay);
        // AAC itself is not far enough ahead.
        assert_eq!(
            step(false, &health(Some(4), 60, fast), LOSSLESS, false),
            Step::Stay
        );
        // A fresh estimate that lossless would not keep up with.
        let weak = estimate(1200.0, 1);
        assert_eq!(
            step(false, &health(None, 60, weak), LOSSLESS, true),
            Step::Stay
        );
        // Nothing measured lately: try when the backoff says so.
        let stale = estimate(1200.0, 60);
        assert_eq!(
            step(false, &health(None, 60, stale), LOSSLESS, true),
            Step::Up
        );
        assert_eq!(
            step(false, &health(None, 60, stale), LOSSLESS, false),
            Step::Stay
        );
    }
}
