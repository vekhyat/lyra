//! Prepare the next queue entry while the current player has audio to spare,
//! and promote it into `lyra-audio`'s seamless transition queue before Track A ends.

use crate::{
    Cancel, Cancels, CheckedDevices, DEVICE_CACHE_TTL, LiveUpdate, Prefetched, PromotedCurrent,
    PromotedMonitor, Resolver, Settings, TrackMeta, TransitionBridge,
    adapt::{Live, Renditions, Supervisor, bitrate},
    analysis::Lookup,
    lock,
    loudness_cache::{CacheSaver, LoudnessCache},
    record_completed_if_eligible, resolve_known_loudness, stream_quality, track_want,
};
use lyra_audio::{ChannelLayout, Decoder, Handoff, QueuedTrack};
use lyra_core::{PlaybackPref, StreamQuality, TransitionMode};
use lyra_fairplay::FairPlay;
use lyra_stream::{
    fmp4::SoundCheck,
    meter::Meter,
    stream::{AudioStream, Codec, Download, Track, Want},
};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};

const SETTLE: Duration = Duration::from_secs(3);
const STREAM_MARGIN: Duration = Duration::from_secs(30);
const STREAM_LEAD: Duration = Duration::from_secs(5);
const FILE_LEAD: Duration = Duration::from_millis(125);
const PROMOTE_FLOOR_SECS: f32 = 15.0;
const PROMOTE_EXTRA_SECS: f32 = 6.0;
/// AutoMix waits for Apple's analysis of both songs until at least this much of the current
/// track remains, capped by [`ANALYSIS_WAIT_MAX`] so a slow API never blocks promotion.
const ANALYSIS_PATIENCE: Duration = Duration::from_secs(8);
const ANALYSIS_WAIT_MAX: Duration = Duration::from_secs(4);

/// The opening of an encrypted track, kept for the next player to consume.
pub(crate) struct Head {
    pub id: String,
    pub desired: PlaybackPref,
    pub want: Want,
    pub track: Track,
    pub renditions: Renditions,
    pub download: Download,
    pub warmup: Option<Cancel>,
}

impl Head {
    /// True when the init section is already buffered in memory (or the file finished),
    /// so `AudioStream::open_with` can parse `moov` synchronously without spawning a thread.
    pub(crate) fn init_ready(&self) -> bool {
        let dl = self.download.canceller();
        if dl.is_complete() {
            return true;
        }
        let init_end = self
            .track
            .media
            .as_ref()
            .and_then(|m| {
                m.init_range
                    .map(|(at, len)| at.saturating_add(len))
                    .or_else(|| m.ranges.first().map(|r| r.0))
            })
            .unwrap_or(0);
        init_end > 0 && (dl.buffered() as u64) >= init_end
    }
}

/// Takes the head for the same entry and quality setting. A head that does not match, that failed
/// or whose address expired is dropped, stopping its download.
pub(crate) fn take_head(
    prefetched: &Mutex<Prefetched>,
    id: &str,
    desired: PlaybackPref,
) -> Option<Head> {
    lock(prefetched)
        .head
        .take()
        .filter(|h| h.id == id && h.desired == desired)
        .filter(|h| !h.track.is_expired() && !h.download.canceller().is_failed())
}

pub(crate) struct Prebuffer {
    pub resolver: Resolver,
    pub fairplay: Option<Arc<FairPlay>>,
    pub live: Arc<Mutex<Live>>,
    pub decoded: Handoff,
    pub cancels: Arc<Cancels>,
    pub remaining: Duration,
    pub offset: Duration,
    pub duration: Duration,
    pub current_meta: TrackMeta,
    pub settings: Arc<Mutex<Settings>>,
    pub loudness_cache: Arc<Mutex<LoudnessCache>>,
    pub loudness_saver: Arc<CacheSaver>,
    pub bridge: Option<Arc<TransitionBridge>>,
}

impl Prebuffer {
    /// Advances monitor and adaptive-supervisor tracking whenever `lyra-audio` crosses an
    /// audible seamless transition boundary into the next track.
    pub(crate) fn sync_transition(
        &mut self,
        supervisor: &mut Option<Supervisor>,
        attempted: &mut Option<u64>,
        failed_promote: &mut Option<u64>,
        monitor_transitions: &mut u64,
    ) -> bool {
        let Some(bridge) = self.bridge.clone() else {
            return false;
        };
        let seen = bridge.queue.transitions();
        if seen <= *monitor_transitions {
            return false;
        }
        bridge.sync_live(&self.live);
        let completed = bridge.queue.take_completed_measurements();
        if !completed.is_empty() {
            let mut changed = false;
            for m in completed {
                let has_sc = bridge.take_sound_check_flag(&m.track_id);
                if record_completed_if_eligible(&self.loudness_cache, &m, has_sc) {
                    changed = true;
                }
            }
            if changed && let Err(e) = self.loudness_saver.save_sync(&self.loudness_cache) {
                log::warn!("loudness cache save failed: {e}");
            }
        }
        let mut switched = false;
        while *monitor_transitions < seen {
            *monitor_transitions += 1;
            let next = {
                let mut st = lock(&bridge.state);
                if let Some(cancel) = st.next_cancel.take() {
                    st.active_cancels.push(cancel);
                    if st.active_cancels.len() > 2 {
                        st.active_cancels.remove(0);
                    }
                }
                st.queued_id = None;
                st.queued_generation = None;
                st.queued_known_loudness = None;
                st.for_monitor.pop_front()
            };
            if let Some(next) = next {
                // Consume `cache.next` only once Track B actually becomes audible (not when
                // queued earlier in `promote_next`): seeking / Previous / device change in the
                // final seconds of Track A keeps `cache.next` intact for gapless/crossfade, while
                // still preventing B -> B loops because `sync_transition` runs before `promote_next`.
                {
                    let mut cache = lock(&self.resolver.resolved);
                    if cache.next.as_deref() == Some(next.id.as_str()) {
                        cache.next = None;
                        cache.next_meta = None;
                    }
                }
                self.decoded = next.handoff;
                self.current_meta = next.meta;
                self.offset = Duration::ZERO;
                self.duration = next.duration;
                self.remaining = next.duration;
                *supervisor = match (next.download, self.fairplay.is_some()) {
                    (Some(dl), true) => Some(Supervisor::new(
                        Duration::ZERO,
                        next.duration,
                        dl,
                        next.layout,
                    )),
                    _ => None,
                };
                *attempted = None;
                *failed_promote = None;
                switched = true;
            }
        }
        switched
    }

    /// Attempts to prebuffer the next track. Returns `true` if the monitor should keep
    /// polling (current track still settling or filling `STREAM_MARGIN`), or `false` once
    /// idle until `Prefetched` changes or playback stops.
    pub(crate) fn prepare_next(&self, attempted: &mut Option<u64>) -> bool {
        if self.cancels.is_stopped() {
            return false;
        }
        // Check first if there is even a next track pending for this generation.
        let desired = lock(&self.live).renditions.desired;
        let next = next_to_buffer(&lock(&self.resolver.resolved), desired, *attempted);
        let Some((generation, id, track)) = next else {
            return false;
        };
        // Warm Apple's AutoMix analysis as soon as we know both track IDs (minutes before the
        // transition), so seeking or late promotion finds both analyses already in memory.
        if lock(&self.settings).transition_mode == TransitionMode::AutoMix {
            let same_album = lock(&self.resolver.resolved)
                .next_meta
                .as_ref()
                .filter(|(mid, _, _)| mid == &id)
                .is_some_and(|(_, meta, _)| self.current_meta.same_album_sequential(meta));
            if !same_album {
                let _ = self.resolver.analysis(&self.current_meta.id);
                let _ = self.resolver.analysis(&id);
            }
        }
        // Files decode directly from their seekable reader. Their PCM must have
        // a head start before the next entry uses the network.
        let settle = if self.remaining.is_zero() {
            SETTLE
        } else {
            SETTLE.min(self.remaining / 2)
        };
        if self.decoded.decoded() < settle {
            return true;
        }
        let margin = if self.remaining.is_zero() {
            STREAM_MARGIN
        } else {
            STREAM_MARGIN.min(self.remaining / 2)
        };
        let live = lock(&self.live);
        let filling = live.download.as_ref().is_some_and(|dl| {
            !dl.is_complete()
                && (dl.buffered() as f64 * 8.0) < bitrate(live.track()) * margin.as_secs_f64()
        });
        drop(live);
        if filling {
            return true;
        }

        *attempted = Some(generation);
        if track.is_library_file() {
            self.warm_file(generation, desired, track);
        } else {
            self.prepare_stream(generation, id, desired, track);
        }
        false
    }

    /// Promotes the prebuffered next track into `lyra-audio`'s [`Player::queue_next`]
    /// ahead of Track A EOF so gapless, crossfade, or AutoMix runs inside the audio engine.
    /// Returns an optional sleep interval before checking again.
    pub(crate) fn promote_next(
        &self,
        monitor_transitions: u64,
        failed_promote: &mut Option<u64>,
        analysis_wait_since: &mut Option<(u64, std::time::Instant)>,
    ) -> Option<Duration> {
        if self.cancels.is_stopped() {
            return None;
        }
        let bridge = self.bridge.as_ref()?;
        {
            let st = lock(&bridge.state);
            if st.enqueued > monitor_transitions {
                // Already queued a next track (or transition is in the ring buffer).
                return None;
            }
        }
        let desired = lock(&self.live).renditions.desired;
        let (generation, id, track, next_meta, next_dur_ms, head_ready) = {
            let cache = lock(&self.resolver.resolved);
            let generation = cache.generation;
            if *failed_promote == Some(generation) {
                return None;
            }
            let id = cache.next.as_ref()?.clone();
            let track = cache.tracks.get(&(id.clone(), desired))?.clone();
            let (meta, dur_ms) = cache
                .next_meta
                .as_ref()
                .filter(|(mid, _, _)| mid == &id)
                .map(|(_, m, d)| (m.clone(), *d))
                .unwrap_or_else(|| {
                    (
                        TrackMeta {
                            id: id.clone(),
                            ..TrackMeta::default()
                        },
                        track.song.duration_ms,
                    )
                });
            let head_ready = cache
                .head
                .as_ref()
                .is_some_and(|h| h.id == id && h.desired == desired && h.init_ready());
            (generation, id, track, meta, dur_ms, head_ready)
        };

        let settle = if self.remaining.is_zero() {
            SETTLE
        } else {
            SETTLE.min(self.remaining / 2)
        };
        if self.decoded.decoded() < settle {
            return Some(Duration::from_millis(500));
        }

        let (mode, target_device, target_lufs) = {
            let s = lock(&self.settings);
            (
                s.transition_mode,
                s.device.clone(),
                s.loudness_norm.target_lufs,
            )
        };
        let promote_window = Duration::from_secs_f32(
            (mode.effective_window_secs() + PROMOTE_EXTRA_SECS).max(PROMOTE_FLOOR_SECS),
        );
        let mut analyses_due = true;
        if !self.duration.is_zero() {
            let decoded_pos = self.offset + self.decoded.decoded();
            let left = self.duration.saturating_sub(decoded_pos);
            analyses_due = left <= ANALYSIS_PATIENCE;
            if left > promote_window {
                let wait = left
                    .saturating_sub(promote_window)
                    .clamp(Duration::from_millis(500), Duration::from_secs(2));
                return Some(wait);
            }
        }

        let duration_ms = if next_dur_ms > 0 {
            next_dur_ms
        } else {
            track.song.duration_ms
        };
        let b_duration = Duration::from_millis(duration_ms);
        let same_album = self.current_meta.same_album_sequential(&next_meta);

        let mut analyses = None;
        if mode == TransitionMode::AutoMix && !same_album {
            let playing = self.resolver.analysis(&self.current_meta.id);
            let next = self.resolver.analysis(&id);
            match (playing, next) {
                (Lookup::Known(playing), Lookup::Known(next)) => {
                    *analysis_wait_since = None;
                    analyses = Some((playing, next));
                }
                (Lookup::Loading, _) | (_, Lookup::Loading) if !analyses_due => {
                    let started = match *analysis_wait_since {
                        Some((g, at)) if g == generation => at,
                        _ => {
                            let now = std::time::Instant::now();
                            *analysis_wait_since = Some((generation, now));
                            now
                        }
                    };
                    if started.elapsed() < ANALYSIS_WAIT_MAX {
                        return Some(Duration::from_millis(250));
                    }
                    *analysis_wait_since = None;
                }
                _ => {
                    *analysis_wait_since = None;
                }
            }
        }

        // Left alone, it starts as a new song, which looks it up again for this output.
        if !self.suits_output(&track, desired, target_device.as_deref()) {
            return Some(Duration::from_secs(1));
        }

        let promoted = if track.is_library_file() {
            self.promote_library_file(generation, &id, desired, track, b_duration)
        } else {
            if !head_ready {
                return Some(Duration::from_millis(250));
            }
            self.promote_stream(generation, &id, desired, target_device.as_deref())
        };

        let Some(opened) = promoted else {
            *failed_promote = Some(generation);
            return None;
        };

        // Ensure neither the current track nor the queue generation changed while opening.
        if self.cancels.is_stopped() || lock(&self.resolver.resolved).generation != generation {
            opened.cancels.cancel();
            return None;
        }

        let mut decoder = opened.decoder;
        let handoff = decoder.handoff();
        let known_loudness = resolve_known_loudness(&self.loudness_cache, &id, opened.sound_check);
        let loudness_gain_db = known_loudness.map(|k| k.gain_db(target_lufs));
        let live_update = LiveUpdate {
            want: opened.want,
            quality: opened.quality.clone(),
            renditions: opened.renditions.clone(),
            download: opened.download.clone(),
        };
        let queued = QueuedTrack {
            track_id: id.clone(),
            decoder,
            mode,
            same_album,
            duration: (!b_duration.is_zero()).then_some(b_duration),
            loudness_gain_db,
            analyses,
        };

        {
            let mut st = lock(&bridge.state);
            if st.enqueued > monitor_transitions || self.cancels.is_stopped() {
                opened.cancels.cancel();
                return None;
            }
            st.enqueued += 1;
            st.queued_id = Some(id.clone());
            st.queued_generation = Some(generation);
            st.queued_known_loudness = known_loudness;
            st.next_cancel = Some(opened.cancels);
            st.pending_live.push_back(live_update);
            st.for_player.push_back(PromotedCurrent {
                id: id.clone(),
                meta: next_meta.clone(),
                duration: b_duration,
                downloaded: opened.downloaded,
                known_loudness,
                has_sound_check: opened.sound_check.is_some(),
            });
            if opened.sound_check.is_some() {
                st.sound_check_tracks.insert(id.clone());
            } else {
                st.sound_check_tracks.remove(&id);
            }
            st.for_monitor.push_back(PromotedMonitor {
                id: id.clone(),
                meta: next_meta,
                duration: b_duration,
                handoff,
                download: opened.download,
                layout: opened.layout,
            });
            bridge.queue.queue_next(queued);
        }
        log::debug!("queued {id} onto active audio engine ({mode:?}, same_album={same_album})");
        None
    }

    /// The settings the next song was found with.
    fn request(&self) -> PlaybackPref {
        lock(&self.resolver.resolved).request
    }

    /// Whether `next` was picked for the output that plays now. It can differ since the playing
    /// song started, when the system default moved from headphones to speakers.
    fn suits_output(&self, next: &Track, desired: PlaybackPref, target: Option<&str>) -> bool {
        let request = self.request();
        if !request.needs_output() || next.is_downloaded() || !next.song.atmos() {
            return true;
        }
        let devices = lyra_audio::output_devices_cached(DEVICE_CACHE_TTL).ok();
        devices.is_none() || CheckedDevices(devices).settle(target, request) == desired
    }

    pub(crate) fn promote_library_file(
        &self,
        generation: u64,
        id: &str,
        desired: PlaybackPref,
        mut track: Track,
        duration: Duration,
    ) -> Option<PromotedOpened> {
        track.song.duration_ms = duration.as_millis() as u64;
        let b_cancels = Cancels::with_wake(self.cancels.wake.clone());
        let downloaded = track.is_downloaded();
        let decoder = if let Some(opened) =
            crate::downloads::open_pinned_library_decoder(&track, Duration::ZERO)
        {
            match opened {
                Ok(d) => d,
                Err(e) => {
                    log::debug!("cannot decode pinned library file {id}: {e}");
                    return None;
                }
            }
        } else {
            let parent_cancels = self.cancels.clone();
            let reader_cancels = b_cancels.clone();
            let prefetched = self.resolver.resolved.clone();
            // Gate the prefetch generation check strictly to the open/probe phase: once promoted
            // and `Decoder::library` succeeds, subsequent `prefetch()` generation bumps must NOT
            // kill the promoted upload reader (post-promotion cancellation uses only stop cancels).
            let opening = Arc::new(AtomicBool::new(true));
            let opening_flag = opening.clone();
            let reader = match self
                .resolver
                .clone()
                .library_reader(&track, desired, move || {
                    parent_cancels.is_stopped()
                        || reader_cancels.is_stopped()
                        || (opening_flag.load(Ordering::Acquire)
                            && lock(&prefetched).generation != generation)
                }) {
                Ok(r) => r,
                Err(e) => {
                    log::debug!("cannot promote library file {id}: {e}");
                    return None;
                }
            };
            match Decoder::library(reader, Duration::ZERO) {
                Ok(d) => {
                    opening.store(false, Ordering::Release);
                    d
                }
                Err(e) => {
                    log::debug!("cannot decode promoted library file {id}: {e}");
                    return None;
                }
            }
        };
        let fmt = decoder.format();
        let bit_depth = decoder.alac_bit_depth();
        let want = track_want(&track, desired);
        Some(PromotedOpened {
            decoder,
            quality: StreamQuality {
                codec: fmt.codec.into(),
                sample_rate: Some(fmt.rate),
                bit_depth,
                bitrate_kbps: None,
                channels: Some(fmt.channels),
                spatial: false,
            },
            want,
            downloaded,
            sound_check: None,
            renditions: Renditions::new(desired, want, track).for_request(self.request()),
            download: None,
            layout: ChannelLayout::Stereo,
            cancels: b_cancels,
        })
    }

    fn promote_stream(
        &self,
        generation: u64,
        id: &str,
        desired: PlaybackPref,
        target_device: Option<&str>,
    ) -> Option<PromotedOpened> {
        let account = lock(&self.resolver.account).clone();
        if account.as_ref().is_some_and(|a| a.status().session_expired) {
            return None; // it starts as a new song, which says why it cannot play
        }
        let fairplay = self
            .fairplay
            .clone()
            .or_else(|| account.and_then(|account| account.fairplay()))?;
        let head = take_head(&self.resolver.resolved, id, desired)?;
        if crate::downloads::verify_offline_download_lease(
            self.resolver.store.as_ref(),
            &head.track,
            self.resolver.offline_mode.load(Ordering::Acquire),
        )
        .is_err()
        {
            log::debug!("skipping offline promotion for {id}: DRM lease expired or missing");
            return None;
        }
        if let Ok(mut recent) = self.resolver.recent() {
            recent.insert((id.to_owned(), desired), &head.track, SystemTime::now());
        }
        let decryptor = fairplay.decryptor();
        let mut cancel = Cancel::keys(decryptor.canceller());
        let stream = match AudioStream::open_with(
            &self.resolver.agent,
            &head.track,
            decryptor,
            0.0,
            Some(head.download),
        ) {
            Ok(s) => s,
            Err(e) => {
                log::debug!("cannot promote stream {id}: {e}");
                return None;
            }
        };
        if self.cancels.is_stopped() || lock(&self.resolver.resolved).generation != generation {
            return None;
        }
        let layout = if stream.codec() == Codec::Atmos || head.renditions.want == Want::Atmos {
            let checked = CheckedDevices(lyra_audio::output_devices_cached(DEVICE_CACHE_TTL).ok());
            checked.atmos_layout(target_device, desired.spatial)
        } else {
            ChannelLayout::Stereo
        };
        let downloaded = head.track.is_downloaded();
        let quality = stream_quality(&head.track, &stream, layout);
        let sound_check = stream.init().sound_check;
        let download = stream.canceller();
        cancel.download = Some(download.downgrade());
        let decoder = match Decoder::apple_with_layout(stream, layout) {
            Ok(d) => d,
            Err(e) => {
                log::debug!("cannot decode promoted stream {id}: {e}");
                return None;
            }
        };
        let b_cancels = Cancels::with_wake(self.cancels.wake.clone());
        b_cancels.add(cancel);
        if let Some(warmup) = head.warmup {
            b_cancels.add(warmup);
        }
        if downloaded && !self.resolver.offline_mode.load(Ordering::Acquire) {
            crate::downloads::refresh_download_lease_async(
                self.resolver.store.clone(),
                fairplay,
                head.track,
            );
        }
        Some(PromotedOpened {
            decoder,
            quality,
            want: head.want,
            downloaded,
            sound_check,
            renditions: head.renditions.for_request(self.request()),
            download: Some(download),
            layout,
            cancels: b_cancels,
        })
    }

    fn warm_file(&self, generation: u64, desired: PlaybackPref, track: Track) {
        if track.is_downloaded() {
            return;
        }
        let cancels = self.cancels.clone();
        let prefetched = self.resolver.resolved.clone();
        let key = track.song.id.clone();
        let result = (|| {
            // Let the demuxer locate the index and read the first playable bytes.
            // Dropping the reader commits those verified ranges to the shared cache.
            let reader = self
                .resolver
                .clone()
                .library_reader(&track, desired, move || {
                    cancels.is_stopped() || lock(&prefetched).generation != generation
                })?;
            let mut decoder = Decoder::library(reader, Duration::ZERO)?;
            while decoder.decoded() < FILE_LEAD && decoder.next_block()?.is_some() {}
            Ok::<_, Box<dyn std::error::Error>>(())
        })();
        if let Err(e) = result {
            log::debug!("cannot prebuffer library file {key}: {e}");
        }
    }

    fn prepare_stream(&self, generation: u64, id: String, desired: PlaybackPref, track: Track) {
        let resolved_want = track_want(&track, desired);
        let mut renditions =
            Renditions::new(desired, resolved_want, track).for_request(self.request());
        let (want, track) = renditions.pick_start(&self.resolver.agent, Meter::global().estimate());
        let Some(media) = track.media.as_ref() else {
            return;
        };
        if self.cancels.is_stopped() || lock(&self.resolver.resolved).generation != generation {
            return;
        }
        let init = media.ranges.first().map_or(0, |r| r.0);
        let ahead = bitrate(&track) / 8.0 * STREAM_LEAD.as_secs_f64();
        let cap = usize::try_from(init)
            .unwrap_or(0)
            .saturating_add(ahead as usize);
        let download = match Download::start_media(self.resolver.agent.clone(), media, 0, cap) {
            Ok(download) => download,
            Err(e) => {
                log::debug!("cannot download {id} ahead: {e}");
                return;
            }
        };
        let fairplay = self.fairplay.clone().or_else(|| {
            lock(&self.resolver.account)
                .as_ref()
                .and_then(|account| account.fairplay())
        });
        let warmup = fairplay.map(|fairplay| {
            let decryptor = fairplay.decryptor();
            let cancel = Cancel::keys(decryptor.canceller());
            track.warm_key(&decryptor);
            cancel
        });
        let mut cache = lock(&self.resolver.resolved);
        if cache.generation == generation && !self.cancels.is_stopped() && cache.head.is_none() {
            log::debug!("downloading the opening of {id} ahead");
            cache.head = Some(Head {
                warmup,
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

pub(crate) struct PromotedOpened {
    pub(crate) decoder: Decoder,
    pub(crate) quality: StreamQuality,
    pub(crate) want: Want,
    pub(crate) downloaded: bool,
    pub(crate) sound_check: Option<SoundCheck>,
    pub(crate) renditions: Renditions,
    pub(crate) download: Option<lyra_stream::stream::Canceller>,
    pub(crate) layout: ChannelLayout,
    pub(crate) cancels: Arc<Cancels>,
}

/// A late resolution remains eligible. Mark only a resolved queue entry as attempted.
pub(super) fn next_to_buffer(
    cache: &Prefetched,
    desired: PlaybackPref,
    attempted: Option<u64>,
) -> Option<(u64, String, Track)> {
    if attempted == Some(cache.generation) || cache.head.is_some() {
        return None;
    }
    let id = cache.next.as_ref()?;
    let track = cache.tracks.get(&(id.clone(), desired))?;
    Some((cache.generation, id.clone(), track.clone()))
}
