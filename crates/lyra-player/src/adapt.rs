//! Quality that follows the network. A lossless play starts lossless unless the connection
//! measured lately is too slow for it (and its opening is not cached); then it starts on
//! AAC and switches up a few seconds in once the link allows. Mid-track it switches down
//! when its download falls behind, and back up once the connection recovers.
//!
//! Switches go through [`Handoff`]: the new rendition opens at the decoder's position and
//! takes over at a block boundary, seamlessly when both share a sample rate. Hi-Res
//! (88.2–192 kHz) and AAC (44.1 kHz) differ, so those switches reopen the output: a
//! short gap.

use crate::{Cancel, lock, prebuffer::Prebuffer, stream_quality};
use lyra_audio::{ChannelLayout, Decoder};
use lyra_core::{PlaybackPref, StreamQuality};
use lyra_stream::{
    meter::{Estimate, Meter},
    stream::{AudioStream, Canceller, Codec, Track as StreamTrack, Want},
};
use std::{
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
const POLL: Duration = Duration::from_millis(500);
/// Lossless a lossless play leads with: the new rendition opens a moment after the
/// decoder's position.
const UP_LEAD: Duration = Duration::from_secs(1);

/// The renditions one play can switch between.
#[derive(Clone, Debug)]
pub(crate) struct Renditions {
    /// The settings when this play was asked for.
    pub request: PlaybackPref,
    /// What `request` asks for on the output the song was opened on.
    pub desired: PlaybackPref,
    /// The rendition the catalog lookup found: Atmos, lossless, or AAC when that is all the
    /// song has or all the setting asks for.
    pub want: Want,
    pub track: StreamTrack,
    /// The AAC rendition of an Atmos or lossless track, fetched on first need.
    pub aac: Option<StreamTrack>,
}

impl Renditions {
    pub fn new(desired: PlaybackPref, want: Want, track: StreamTrack) -> Self {
        Self {
            request: desired,
            desired,
            want,
            track,
            aac: None,
        }
    }

    pub fn for_request(self, request: PlaybackPref) -> Self {
        Self { request, ..self }
    }

    fn is_high_bitrate(&self) -> bool {
        matches!(self.want, Want::Alac { .. } | Want::Atmos)
    }

    /// Whether this play can move between lossless/Atmos and AAC.
    pub fn adaptive(&self) -> bool {
        self.is_high_bitrate() && (self.track.aac.is_some() || self.aac.is_some())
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
pub(super) fn bitrate(track: &StreamTrack) -> f64 {
    if let Some(bps) = track.bits_per_sec() {
        return bps;
    }
    let Some(format) = track.format() else {
        return 0.0;
    };
    match format.codec {
        Codec::Atmos => f64::from(format.bitrate_kbps.unwrap_or(768)) * 1000.0,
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
    pub quality: StreamQuality,
    pub renditions: Renditions,
    pub download: Option<Canceller>,
}

impl Live {
    pub fn track(&self) -> &StreamTrack {
        if self.want == Want::Aac && self.renditions.want != Want::Aac {
            self.renditions
                .aac
                .as_ref()
                .unwrap_or(&self.renditions.track)
        } else {
            &self.renditions.track
        }
    }
}

/// Adaptive-quality state driven inside the track's single monitor thread.
pub(crate) struct Supervisor {
    /// Where the player's first frame sits in the track.
    offset: Duration,
    duration: Duration,
    /// The download of the stream playing now.
    download: Canceller,
    /// Output channel layout for Dolby Atmos (`ec-3`) streams.
    layout: ChannelLayout,
    last_switch: Instant,
    retry_at: Instant,
    backoff: Duration,
    next_probe: Instant,
    cooldown: Duration,
}

/// Runs adaptive quality supervision, next-track prebuffering, and seamless next-track
/// promotion on one event-driven monitor thread. Parks with zero periodic wakeups once
/// all tasks are idle, waking at once on queue/prefetch updates, track transitions, or stop.
pub(crate) fn spawn_monitor(mut prebuffer: Prebuffer, mut supervisor: Option<Supervisor>) {
    let cancels = prebuffer.cancels.clone();
    if let Err(e) = thread::Builder::new()
        .name("lyra-monitor".into())
        .spawn(move || {
            let mut attempted = None;
            let mut failed_promote = None;
            let mut analysis_wait_since = None;
            let mut monitor_transitions = 0u64;
            while !cancels.is_stopped() {
                let seen = cancels.wake.stamp();
                if prebuffer.sync_transition(
                    &mut supervisor,
                    &mut attempted,
                    &mut failed_promote,
                    &mut monitor_transitions,
                ) {
                    analysis_wait_since = None;
                }
                let prebuf_poll = prebuffer.prepare_next(&mut attempted);
                let promote_wait = prebuffer.promote_next(
                    monitor_transitions,
                    &mut failed_promote,
                    &mut analysis_wait_since,
                );
                let adapt_poll = supervisor.as_mut().is_some_and(|s| s.tick(&prebuffer));
                if cancels.is_stopped() {
                    break;
                }
                let base_poll = (prebuf_poll || adapt_poll).then_some(POLL);
                let timeout = match (base_poll, promote_wait) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                cancels.wake.wait_since(seen, timeout);
            }
        })
    {
        log::warn!("could not start the playback monitor: {e}");
    }
}

impl Supervisor {
    pub fn new(
        offset: Duration,
        duration: Duration,
        download: Canceller,
        layout: ChannelLayout,
    ) -> Self {
        let started = Instant::now();
        Self {
            offset,
            duration,
            download,
            layout,
            last_switch: started,
            retry_at: started,
            backoff: PROBE_BACKOFF,
            next_probe: started + PROBE_BACKOFF,
            // A play that started on AAC goes up as soon as the link allows.
            cooldown: FIRST_UP,
        }
    }

    /// Evaluates one adaptive step. Returns `false` once no future switch is possible
    /// (non-adaptive track, or lossless/Atmos track whose whole file finished downloading).
    fn tick(&mut self, ctx: &Prebuffer) -> bool {
        let (on_primary, bps_now, lossless_bps, adaptive) = {
            let live = lock(&ctx.live);
            (
                matches!(live.want, Want::Alac { .. } | Want::Atmos),
                bitrate(live.track()),
                live.renditions.lossless_bps(),
                live.renditions.adaptive(),
            )
        };
        let complete = self.download.is_complete();
        if !adaptive || (on_primary && complete) {
            return false;
        }
        let now = Instant::now();
        if now < self.retry_at {
            return true;
        }
        let decoded = ctx.decoded.decoded();
        let ahead = (!complete).then(|| secs(self.download.buffered() as f64 * 8.0 / bps_now));
        let health = Health {
            ahead,
            running: self.last_switch.elapsed(),
            left: self.duration.saturating_sub(self.offset + decoded),
            since_switch: self.last_switch.elapsed(),
            cooldown: self.cooldown,
            estimate: Meter::global().estimate(),
        };
        match step(on_primary, &health, lossless_bps, now >= self.next_probe) {
            Step::Stay => {}
            Step::Down => {
                if self.switch(ctx, false) {
                    self.last_switch = Instant::now();
                    self.cooldown = COOLDOWN;
                    // Lossless waits for a fresh estimate or a full backoff.
                    self.next_probe = self.last_switch + self.backoff;
                } else {
                    self.retry_at = Instant::now() + RETRY;
                }
            }
            Step::Up => {
                if self.switch(ctx, true) {
                    self.last_switch = Instant::now();
                    self.cooldown = COOLDOWN;
                    self.backoff = PROBE_BACKOFF;
                } else {
                    self.backoff = (self.backoff * 2).min(PROBE_BACKOFF_MAX);
                }
                self.next_probe = Instant::now() + self.backoff;
            }
        }
        true
    }

    /// Opens the other rendition at the decoder's position and hands over to it once it
    /// is far enough ahead. `up`: AAC to lossless, a try that gives up on a slow network.
    fn switch(&mut self, ctx: &Prebuffer, up: bool) -> bool {
        let Some(fairplay) = &ctx.fairplay else {
            return false;
        };
        let (want, track) = if up {
            let live = lock(&ctx.live);
            (live.renditions.want, live.renditions.track.clone())
        } else {
            let mut renditions = lock(&ctx.live).renditions.clone();
            match renditions.aac_track(&ctx.resolver.agent) {
                Ok(track) => {
                    lock(&ctx.live).renditions.aac = Some(track.clone());
                    (Want::Aac, track)
                }
                Err(e) => {
                    log::warn!("cannot switch to AAC: {e}");
                    return false;
                }
            }
        };
        let starts_at = ctx.decoded.decoded() + if up { UP_LEAD } else { Duration::ZERO };
        let at = self.offset + starts_at;
        if at + TAIL >= self.duration {
            return false;
        }
        let decryptor = fairplay.decryptor();
        ctx.cancels.add(Cancel::keys(decryptor.canceller()));
        let stream =
            match AudioStream::open(&ctx.resolver.agent, &track, decryptor, at.as_secs_f64()) {
                Ok(stream) => stream,
                Err(e) => {
                    log::warn!("cannot open the {} stream: {e}", codec_name(want));
                    return false;
                }
            };
        let download = stream.canceller();
        ctx.cancels.add(Cancel {
            keys: lyra_fairplay::Canceller::default(),
            download: Some(download.downgrade()),
        });
        let quality = stream_quality(&track, &stream, self.layout);
        if !self.wait_ahead(ctx, &download, &track, starts_at, up) {
            return false;
        }
        let decoder = match Decoder::apple_with_layout(stream, self.layout) {
            Ok(decoder) => decoder,
            Err(e) => {
                log::warn!("cannot decode the {} stream: {e}", codec_name(want));
                return false;
            }
        };
        let before = ctx.decoded.switches();
        ctx.decoded.offer(decoder, starts_at);
        let offered = Instant::now();
        while ctx.decoded.switches() == before {
            if ctx.cancels.is_stopped() || offered.elapsed() > TAKE_WAIT {
                ctx.decoded.withdraw();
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
            ctx.cancels.wait(Duration::from_millis(20));
        }
        log::info!(
            "switched {} to {} at {:.0} s",
            track.song.id,
            codec_name(want),
            at.as_secs_f64()
        );
        let mut live = lock(&ctx.live);
        live.want = want;
        live.quality = quality;
        live.download = Some(download.clone());
        drop(live);
        self.download = download;
        true
    }

    /// Waits until the new rendition has downloaded past where the decoder is by enough to
    /// take over. A try up gives up when the network cannot carry it; a switch down hands
    /// over after its longest wait anyway, as the old stream is running dry.
    fn wait_ahead(
        &self,
        ctx: &Prebuffer,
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
            if ctx.cancels.is_stopped() {
                return false;
            }
            let bytes = download.buffered() as f64;
            let got = secs(bytes * 8.0 / bps);
            let behind = ctx.decoded.decoded().saturating_sub(starts_at);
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
            ctx.cancels.wait(Duration::from_millis(100));
        }
    }
}

fn secs(s: f64) -> Duration {
    Duration::try_from_secs_f64(s).unwrap_or(Duration::MAX)
}

fn codec_name(want: Want) -> &'static str {
    match want {
        Want::Atmos => "Dolby Atmos",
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

    fn check(
        on_lossless: bool,
        ahead: Option<u64>,
        decoded: u64,
        est: Option<Estimate>,
        due: bool,
    ) -> Step {
        step(on_lossless, &health(ahead, decoded, est), LOSSLESS, due)
    }

    #[test]
    fn lossless_starts_on_aac_only_on_a_measured_slow_network() {
        assert!(!start_on_aac(None, LOSSLESS));
        assert!(start_on_aac(estimate(900.0, 1), LOSSLESS));
        assert!(start_on_aac(estimate(1200.0, 1), LOSSLESS));
        assert!(!start_on_aac(estimate(1300.0, 1), LOSSLESS));
        assert!(!start_on_aac(estimate(100.0, 600), LOSSLESS));
    }

    #[test]
    fn an_aac_start_goes_up_after_the_first_cooldown() {
        let mut h = health(None, 5, estimate(2000.0, 1));
        assert_eq!(step(false, &h, LOSSLESS, false), Step::Stay);
        h.cooldown = FIRST_UP;
        assert_eq!(step(false, &h, LOSSLESS, false), Step::Up);
    }

    #[test]
    fn a_falling_behind_download_switches_down() {
        let (slow, fast) = (estimate(800.0, 1), estimate(5000.0, 1));
        assert_eq!(check(true, Some(10), 8, slow, false), Step::Down);
        assert_eq!(check(true, Some(40), 8, slow, false), Step::Stay);
        assert_eq!(check(true, Some(1), 2, fast, false), Step::Stay);
        assert_eq!(check(true, None, 8, slow, false), Step::Stay);
    }

    #[test]
    fn a_starving_download_switches_down_without_an_estimate() {
        assert_eq!(check(true, Some(1), 10, None, false), Step::Down);
        assert_eq!(check(true, Some(1), 2, None, false), Step::Stay);
    }

    #[test]
    fn no_switch_near_the_end() {
        let mut h = health(Some(1), 100, estimate(100.0, 1));
        h.left = Duration::from_secs(5);
        assert_eq!(step(true, &h, LOSSLESS, false), Step::Stay);
        assert_eq!(step(false, &h, LOSSLESS, true), Step::Stay);
        let mut h = health(Some(30), 100, estimate(100.0, 1));
        h.left = Duration::from_secs(25);
        assert_eq!(step(true, &h, LOSSLESS, false), Step::Stay);
    }

    #[test]
    fn aac_goes_back_up_on_a_fast_network_or_a_due_try() {
        let (fast, weak, stale) = (
            estimate(2000.0, 1),
            estimate(1200.0, 1),
            estimate(1200.0, 60),
        );
        assert_eq!(check(false, None, 60, fast, false), Step::Up);
        let mut h = health(None, 60, fast);
        h.since_switch = Duration::from_secs(5);
        assert_eq!(step(false, &h, LOSSLESS, false), Step::Stay);
        assert_eq!(check(false, Some(4), 60, fast, false), Step::Stay);
        assert_eq!(check(false, None, 60, weak, true), Step::Stay);
        assert_eq!(check(false, None, 60, stale, true), Step::Up);
        assert_eq!(check(false, None, 60, stale, false), Step::Stay);
    }
}
