//! Playback transport, queue controls, status polling, and frame ticks.

use std::time::Duration;

use lyra_core::play::EndReason;
use lyra_core::{Item, PlayerState, PlayerStatus, StreamQuality, Track};
use rune::Tx;

use super::{LibTab, Load, Lyra, Page, Panel, PendingPlay};
use crate::queue::{QueueEdit, Repeat, Start};
use crate::ui::menu::MenuTarget;

/// Status polls that fail in a row before the transport is shown as stopped.
const STATUS_FAILURES: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TransitionOutcome {
    None,
    Accepted,
    Replaced,
}

// Headless runs can return from Rune without an interactive quit. The normal
// quit hook already took the history, so this cannot wait on the worker twice.
impl Drop for Lyra {
    fn drop(&mut self) {
        self.close_history();
    }
}

impl Lyra {
    pub fn toggle_listening_history(&mut self) {
        self.listening_history = !self.listening_history;
        self.configure_history();
        self.save_soon();
    }

    pub(super) fn configure_history(&mut self) {
        #[cfg(feature = "real")]
        if let Some(history) = &mut self.history {
            if !self.lastfm.is_active() {
                self.play_tracker = Default::default();
            }
            history.configure(
                !self.offline_mode && self.listening_history,
                &self.settings.creds,
            );
        }
    }

    pub(super) fn persist_play_stats(&mut self) {
        if self.sync {
            return;
        }
        if let Some((path, store, epoch)) = self.play_stats.take_background_save() {
            let _ = rune::task::spawn("save play stats", move || {
                crate::play_stats::write_background_snapshot(&path, &store, epoch);
            });
        }
    }

    pub(super) fn flush_play_stats(&mut self) {
        if !self.sync {
            self.play_stats.flush();
        }
    }

    pub(crate) fn close_history(&mut self) {
        self.flush_prefs();
        self.flush_recommender();
        self.flush_play_stats();
        self.finish_history(EndReason::Exit);
        #[cfg(feature = "real")]
        if let Some(history) = self.history.take() {
            history.close();
        }
    }

    pub(super) fn finish_history(&mut self, reason: EndReason) {
        let event = self.play_tracker.finish(reason);
        #[cfg(feature = "real")]
        if !self.offline_mode
            && let Some(history) = &mut self.history
        {
            history.finish(event);
        }
        #[cfg(not(feature = "real"))]
        let _ = event;
    }

    pub(super) fn wants_history_sink(&self) -> bool {
        !self.offline_mode && self.listening_history && self.settings.creds.signed_in()
    }

    pub(super) fn tick_play_sinks(&mut self, st: &PlayerStatus) -> bool {
        self.tick_play_sinks_inner(st, None)
    }

    #[cfg(test)]
    pub(crate) fn tick_play_sinks_at(
        &mut self,
        st: &PlayerStatus,
        now: std::time::Instant,
        at_ms: u64,
    ) -> bool {
        self.tick_play_sinks_inner(st, Some((now, at_ms)))
    }

    fn tick_play_sinks_inner(
        &mut self,
        st: &PlayerStatus,
        timing: Option<(std::time::Instant, u64)>,
    ) -> bool {
        let Some(track) = self.now.as_ref() else {
            return false;
        };
        let want_history = self.wants_history_sink();
        let want_scrobble = self.lastfm.is_active();
        let queued_before = self
            .lastfm
            .scrobbler
            .as_ref()
            .map_or(0, lyra_scrobble::Scrobbler::queued_count);
        let stats_rev_before = self.play_stats.revision();
        let mut sinks: Vec<&mut dyn lyra_core::play::PlaySink> = Vec::with_capacity(3);
        sinks.push(&mut self.play_stats);
        #[cfg(feature = "real")]
        if want_history && let Some(history) = self.history.as_mut() {
            sinks.push(history);
        }
        #[cfg(not(feature = "real"))]
        let _ = want_history;
        if want_scrobble && let Some(scrobbler) = self.lastfm.scrobbler.as_mut() {
            sinks.push(scrobbler);
        }
        dispatch_play_sinks_slice(&mut self.play_tracker, track, st, timing, &mut sinks);
        let mut changed = false;
        if self.play_stats.revision() != stats_rev_before {
            self.persist_play_stats();
            changed = true;
        }
        if want_scrobble {
            let queued_after = self
                .lastfm
                .scrobbler
                .as_ref()
                .map_or(0, lyra_scrobble::Scrobbler::queued_count);
            changed |= queued_after != self.lastfm.queued_count;
            self.lastfm.queued_count = queued_after;
            if queued_after > queued_before {
                self.lastfm_flush(false);
            }
        }
        changed
    }

    // ── Playback ────────────────────────────────────────────────────────────

    pub fn play_tracks(&mut self, tracks: Vec<Track>, start: Start) {
        self.pending_play = None;
        let prev = (self.status.state != PlayerState::Ended)
            .then(|| {
                self.now
                    .clone()
                    .map(|tr| (tr, self.progress.position_ms(self.clock).max(0.0) as u64))
            })
            .flatten();
        if !self.queue.set(tracks, start) {
            self.show_error_toast("No songs are available to play.");
            return;
        }
        if let Some((prev_track, listened_ms)) = prev
            && listened_ms >= 3_000
        {
            self.note_playback_outcome(&prev_track, listened_ms, true);
        }
        self.note_search_in_use();
        self.station_notice = None;
        self.reset_recommendations();
        self.start_current(EndReason::SkipForward);
    }

    /// Plays an album, loading it first when its tracks are not here yet (a card's play
    /// button or context menu on a shelf the user has not opened).
    pub fn play_album(&mut self, id: &str, start: Start) {
        self.queue_seq += 1;
        if let Some(a) = self.albums.get(id).and_then(Load::ready) {
            let tracks = a.tracks.clone();
            self.play_tracks(tracks, start);
            return;
        }
        self.pending_play = Some(PendingPlay::Album {
            id: id.to_string(),
            start,
        });
        self.load_album(id);
    }

    /// Plays a playlist, loading it first when its tracks are not here yet.
    pub fn play_playlist(&mut self, id: &str, start: Start) {
        self.queue_seq += 1;
        if let Some(p) = self.playlists.get(id).and_then(Load::ready) {
            let tracks = p.tracks.clone();
            self.play_tracks(tracks, start);
            return;
        }
        self.pending_play = Some(PendingPlay::Playlist {
            id: id.to_string(),
            start,
        });
        self.load_playlist(id);
    }

    /// Plays an artist's top songs directly from cached state so UI buttons avoid per-frame clones.
    pub fn play_artist_top_songs(&mut self, id: &str, library: bool, start: Start) {
        let map = if library {
            &self.lib_artist_detail
        } else {
            &self.artists
        };
        if let Some(artist) = map.get(id).and_then(Load::ready) {
            let tracks = if library {
                artist.top_songs.iter().take(60).cloned().collect()
            } else {
                artist.top_songs.clone()
            };
            self.play_tracks(tracks, start);
        }
    }

    /// Runs `then` once the target's album or playlist is loaded. A card or row stands for one
    /// that may never have been opened.
    pub fn once_loaded(
        &mut self,
        target: &MenuTarget,
        then: impl FnOnce(&mut Self) + Send + 'static,
    ) {
        match target {
            MenuTarget::Album(id) => self.load_album(id),
            MenuTarget::Playlist(id) => self.load_playlist(id),
            _ => {}
        }
        self.after_load.push((target.clone(), Box::new(then)));
        self.run_after_load();
    }

    fn run_after_load(&mut self) {
        for (target, then) in std::mem::take(&mut self.after_load) {
            let (loading, failed) = match &target {
                MenuTarget::Album(id) => load_state(self.albums.get(id)),
                MenuTarget::Playlist(id) => load_state(self.playlists.get(id)),
                _ => (false, None),
            };
            if loading {
                self.after_load.push((target, then));
            } else if let Some(err) = failed {
                self.show_error_toast(err);
            } else {
                then(self);
            }
        }
    }

    /// Starts a waiting play request once its album or playlist has finished loading.
    /// A failed load drops the request. What else waits for a load runs after it, so songs
    /// queued behind the request stay behind it.
    pub(crate) fn resume_pending_play(&mut self) {
        let ready = match &self.pending_play {
            Some(PendingPlay::Album { id, start }) => match self.albums.get(id) {
                Some(Load::Loading) => return,
                Some(Load::Ready(album)) => Some((album.tracks.clone(), *start)),
                _ => None,
            },
            Some(PendingPlay::Playlist { id, start }) => match self.playlists.get(id) {
                Some(Load::Loading) => return,
                Some(Load::Ready(playlist)) => Some((playlist.tracks.clone(), *start)),
                _ => None,
            },
            Some(PendingPlay::Station { .. } | PendingPlay::Remote(_)) | None => {
                return self.run_after_load();
            }
        };
        self.pending_play = None;
        if let Some((tracks, start)) = ready {
            self.play_tracks(tracks, start);
        }
        self.run_after_load();
    }

    /// Queues `tracks` after the current song (or plays them when nothing is queued).
    pub fn play_next(&mut self, tracks: Vec<Track>) {
        self.enqueue(tracks, true);
    }

    /// Adds `tracks` after other manual requests, before any remaining shuffled songs.
    pub fn play_last(&mut self, tracks: Vec<Track>) {
        self.enqueue(tracks, false);
    }

    fn enqueue(&mut self, tracks: Vec<Track>, next: bool) {
        if self.queue.is_live_station() {
            return;
        }
        let Some(first) = tracks.iter().position(Track::playable) else {
            self.show_error_toast("No songs are available to play.");
            return;
        };
        if self.queue.current().is_none() {
            return self.play_tracks(tracks, Start::Track(first));
        }
        self.recommendations.cleared = false;
        if next {
            self.queue.play_next(tracks);
        } else {
            self.queue.play_last(tracks);
        }
        self.after_queue_change();
    }

    /// A new queue item can replace a playing song before its final poll,
    /// even when both items have the same ID.
    pub(super) fn start_current(&mut self, reason: EndReason) {
        self.queue_drag = None;
        self.finish_history(reason);
        self.reopened_at = None;
        self.open_current_at(0);
    }

    /// Quality changes reopen the same play, even at position zero.
    pub(super) fn open_current_at(&mut self, start_ms: u64) {
        let Some(mut track) = self.queue.current().cloned() else {
            return;
        };
        self.apply_cached_track_ids(&mut track);
        let pref = self.playback_pref();
        self.lossless_upgrade_pending = !self.lossless_active()
            && pref.wants_enhanced()
            && (self.settings.restore_since.is_some()
                || matches!(self.settings.lossless, Load::Loading | Load::Idle));
        self.play_seq += 1;
        let seq = self.play_seq;
        self.last_transition_seq = None;
        self.end_mix();
        self.last_prefetched_ids.clear();
        self.status_failures = 0;
        self.ended_handled = false;
        self.status = PlayerStatus {
            state: PlayerState::Loading,
            position: Duration::from_millis(start_ms),
            duration: Duration::from_millis(track.duration_ms),
            track_id: Some(track.id.clone()),
            ..Default::default()
        };
        self.progress
            .sync(start_ms as f64, track.duration_ms as f64, false, self.clock);
        self.lyric_line = None;
        self.lyric_glide = None;
        self.lyric_hand.clear();
        self.lyric_was_held = false;
        self.lyric_scroll_pending = true;
        self.now = Some(track.clone());
        let playing = track.clone();
        self.choose_volume();
        self.spawn(
            "play",
            move |be| {
                let _ = be.apply_volume();
                be.playback.play(&playing, pref, start_ms)
            },
            move |s, r| s.finish_play(seq, start_ms, r),
        );
        // Only fetch hero-size artwork ahead of play() when it is immediately on screen;
        // lyrics, track-id enrichment, notifications, autoplay, and prefetch run once audio
        // opens so they never contend with the time-to-first-audio critical path.
        if self.fullscreen || self.mini.active {
            self.want_art(track.artwork.as_ref(), crate::art::LARGE);
        }
        self.sync_mpris();
    }

    /// Applies the answer from `play()`. A pause or seek that landed while the session was
    /// opening must win: otherwise the song starts at the old spot after the user already
    /// paused or scrubbed.
    pub(super) fn finish_play(
        &mut self,
        seq: u64,
        start_ms: u64,
        result: lyra_core::Result<StreamQuality>,
    ) -> bool {
        if self.play_seq != seq {
            return false;
        }
        match result {
            Ok(q) => {
                self.last_status = self.clock;
                // Only the current play may prefetch, using the queue as it is now.
                self.prefetch();
                self.quality = Some(q);
                let d = self.status.duration.as_millis() as f64;
                let pos = self.progress.position_ms(self.clock);
                let moved = (pos - start_ms as f64).abs() > 1.0;
                let at = if moved { pos } else { start_ms as f64 };
                let paused = self.status.state == PlayerState::Paused;
                self.status.position = Duration::from_millis(at.max(0.0) as u64);
                if paused {
                    self.progress.sync(at, d, false, self.clock);
                } else {
                    self.status.state = PlayerState::Playing;
                    self.progress.sync(at, d, true, self.clock);
                }
                if let Some(track) = self.now.clone() {
                    if !self.sync
                        && !self.offline_mode
                        && (track.artist_id.is_none() || track.album_id.is_none())
                        && super::is_catalog_song_id(&track.id)
                    {
                        let id = track.id.clone();
                        let epoch = self.catalog_gen;
                        self.spawn(
                            "track ids",
                            move |be| (id.clone(), be.catalog.song(&id)),
                            move |s, (id, res)| {
                                if epoch != s.catalog_gen {
                                    return false;
                                }
                                if let Ok(full) = res {
                                    s.remember_track_ids(&id, &full);
                                    return true;
                                }
                                false
                            },
                        );
                    }
                    self.want_art(track.artwork.as_ref(), crate::art::LARGE);
                    if !self.offline_mode {
                        self.load_lyrics(&track.id);
                    }
                    if !paused {
                        self.maybe_notify_track(&track);
                        if !self.offline_mode {
                            self.lastfm_now_playing(&track);
                        }
                    }
                }
                if !self.offline_mode {
                    self.refill_recommendations();
                }
                if moved {
                    self.progress.pin_seek(at);
                    let ms = at.max(0.0) as u64;
                    self.send_seek(ms);
                }
                if paused {
                    self.spawn("pause", |be| be.playback.pause(), |_, _| false);
                } else if !moved && !self.offline_mode {
                    // FairPlay became ready while this AAC session was opening.
                    self.maybe_upgrade_to_lossless();
                }
            }
            Err(e @ lyra_core::Error::SongUnavailable) => {
                self.show_error_toast(e.to_string());
                let paused = self.status.state == PlayerState::Paused;
                let next = self.queue.skip_unavailable().cloned();
                if next.is_some() && !paused {
                    self.start_current(EndReason::SkipForward);
                    self.maybe_refill_station();
                    return true;
                }
                // The engine never opened a session. Invalidate pending polls
                // and leave the surviving selection ready for an explicit Play.
                self.play_seq += 1;
                self.now = next;
                self.quality = None;
                self.status = PlayerStatus::default();
                self.progress = Default::default();
                if !paused {
                    self.maybe_refill_station();
                    self.refill_recommendations();
                    if self.queue.can_next() {
                        // Headless backends can finish a refill inline.
                        self.next();
                    } else if self.recommendations.loading
                        || self.queue.station().is_some_and(|s| s.loading)
                    {
                        self.status.state = PlayerState::Ended;
                        self.wait_for_recommendations();
                    }
                }
            }
            Err(e @ lyra_core::Error::DownloadKey) => {
                log::warn!("play failed: {e}");
                let message = if self.offline_mode {
                    "This song's FairPlay key expired. Turn off Offline Mode briefly while online to refresh it."
                        .to_owned()
                } else {
                    e.to_string()
                };
                self.show_error_toast(message);
                self.finish_history(EndReason::Other);
                self.status.state = PlayerState::Error;
            }
            Err(e) => {
                self.note_session_error(&e);
                log::warn!("play failed: {e}");
                self.show_error_toast(e.to_string());
                self.finish_history(EndReason::Other);
                self.status.state = PlayerState::Error;
            }
        }
        self.sync_mpris();
        true
    }

    pub fn is_playing(&self) -> bool {
        matches!(
            self.status.state,
            PlayerState::Playing | PlayerState::Loading
        )
    }

    pub fn toggle_play(&mut self) {
        match self.status.state {
            PlayerState::Playing | PlayerState::Loading => {
                self.set_transport_running(false);
                self.spawn("pause", |be| be.playback.pause(), |_, _| false);
            }
            PlayerState::Paused => {
                self.status.disconnected_output = None;
                self.last_status = self.clock;
                self.set_transport_running(true);
                self.spawn("resume", |be| be.playback.resume(), |_, _| false);
                if let Some(track) = self.now.clone() {
                    self.lastfm_now_playing(&track);
                }
            }
            PlayerState::Ended => {
                let pos = self.progress.position_ms(self.clock);
                let d = self.progress.duration_ms();
                // Scrubbing back from the end and pressing play should resume there, not restart.
                if d > 0.0 && pos + 50.0 < d {
                    self.open_current_at(pos as u64);
                } else {
                    self.start_current(EndReason::SkipForward);
                }
            }
            PlayerState::Error if self.now.is_some() && !self.stream_hold() => {
                self.open_current_at(self.progress.position_ms(self.clock).max(0.0) as u64);
            }
            PlayerState::Idle | PlayerState::Error => {
                if self.stream_hold() {
                    return;
                }
                if self.queue.current().is_some() {
                    self.start_current(EndReason::SkipForward);
                } else if let Some(Load::Ready(shelves)) = Some(&self.home)
                    && let Some(Item::Album(a)) = shelves
                        .iter()
                        .flat_map(|s| s.items.iter())
                        .find(|i| matches!(i, Item::Album(_)))
                {
                    let id = a.id.clone();
                    let start = if self.queue.shuffle() {
                        Start::Shuffle
                    } else {
                        Start::Play
                    };
                    self.play_album(&id, start);
                }
            }
        }
    }

    pub fn next(&mut self) {
        if self.stream_hold() || !self.queue.can_next() {
            return;
        }
        let prev = (self.status.state != PlayerState::Ended)
            .then(|| {
                self.now
                    .clone()
                    .map(|tr| (tr, self.progress.position_ms(self.clock).max(0.0) as u64))
            })
            .flatten();
        if let Some((track, listened_ms)) = prev {
            self.note_playback_outcome(&track, listened_ms, true);
        }
        if self.queue.next().is_some() {
            self.start_current(EndReason::SkipForward);
            self.maybe_refill_station();
        } else if self.recommendations.loading {
            self.status.state = PlayerState::Ended;
            self.wait_for_recommendations();
        }
    }

    pub fn prev(&mut self) {
        if self.now.is_none() {
            return;
        }
        if self.progress.position_ms(self.clock) > 3500.0 {
            self.seek_ms(0.0);
            return;
        }
        if self.queue.prev().is_some() {
            self.start_current(EndReason::SkipBackward);
        } else if self.progress.position_ms(self.clock) > 0.0 {
            // First song, or repeat does not wrap: restart in place. Reopening the session
            // flashes Loading for the song that is already on screen.
            self.seek_ms(0.0);
        }
    }

    pub fn clear_queue(&mut self) {
        if self.queue.is_live_station() {
            return;
        }
        self.queue_seq += 1;
        if self.queue.is_track_station() {
            self.queue_drag = None;
            if self.queue.clear_station_user_queued() {
                self.prefetch();
                self.sync_mpris();
            }
            return;
        }
        self.queue_drag = None;
        self.queue.clear_upcoming();
        self.reset_recommendations();
        self.recommendations.cleared = true;
        self.prefetch();
        self.sync_mpris();
    }

    fn set_transport_running(&mut self, running: bool) {
        self.status.state = if running {
            PlayerState::Playing
        } else {
            PlayerState::Paused
        };
        let pos = self.progress.position_ms(self.clock);
        self.progress
            .sync(pos, self.progress.duration_ms(), running, self.clock);
        if let Some(mix) = &mut self.mix {
            mix.set_playing(running, self.clock);
        }
        self.sync_mpris();
    }

    pub fn edit_queue(&mut self, k: usize, id: &str, edit: QueueEdit) {
        if self.queue.edit_upcoming(k, id, edit) {
            self.after_queue_change();
        }
    }

    pub fn jump_upcoming(&mut self, k: usize) {
        if self.queue.station().is_some() {
            return;
        }
        let prev = (self.status.state != PlayerState::Ended)
            .then(|| {
                self.now
                    .clone()
                    .map(|tr| (tr, self.progress.position_ms(self.clock).max(0.0) as u64))
            })
            .flatten();
        if self.queue.jump_upcoming(k).is_some() {
            if let Some((prev_track, listened_ms)) = prev {
                self.note_playback_outcome(&prev_track, listened_ms, true);
            }
            self.start_current(EndReason::SkipForward);
        }
    }

    pub fn seek_ms(&mut self, ms: f64) {
        // After Stop there is nothing to seek in.
        let stopped = self.now.is_none() || self.status.state == PlayerState::Idle;
        if stopped || self.stream_hold() {
            return;
        }
        let d = self.progress.duration_ms();
        let ms = if d > 0.0 {
            ms.clamp(0.0, d)
        } else {
            ms.max(0.0)
        };
        let mut playing = matches!(
            self.status.state,
            PlayerState::Playing | PlayerState::Loading
        );
        let resume_from_end = self.status.state == PlayerState::Ended && (d <= 0.0 || ms + 1.0 < d);
        if resume_from_end {
            // Dragging back from the end should play from the drop point, not sit frozen on Ended.
            self.status.state = PlayerState::Playing;
            playing = true;
        }
        self.reopened_at = None;
        self.status.position = Duration::from_millis(ms as u64);
        self.progress.sync(ms, d, playing, self.clock);
        self.progress.pin_seek(ms);
        self.end_mix();
        self.ended_handled = false;
        self.lyric_glide = None;
        self.lyric_line = self.lyric_index(ms);
        self.lyric_fill_ms = self.lyric_fill(ms, false).0;
        self.lyric_scroll_pending = true;
        let seek_to = ms as u64;
        self.send_seek(seek_to);
        if resume_from_end {
            self.spawn("resume", |be| be.playback.resume(), |_, _| false);
        }
        self.sync_mpris();
    }

    /// A seek reopens the stream, which can fail like `play` does. Nothing else reports that.
    fn send_seek(&mut self, ms: u64) {
        self.seek_seq += 1;
        let (play, seek) = (self.play_seq, self.seek_seq);
        self.spawn(
            "seek",
            move |be| be.playback.seek(ms),
            move |s, r| r.is_err_and(|e| s.seek_failed(play, seek, e)),
        );
    }

    fn seek_failed(&mut self, play: u64, seek: u64, e: lyra_core::Error) -> bool {
        if (play, seek) != (self.play_seq, self.seek_seq) {
            return false;
        }
        log::warn!("seek failed: {e}");
        self.note_session_error(&e);
        self.progress.clear_seek_pin();
        self.fail_playback(Some(e.to_string()))
    }

    /// Opens a song whose stream died again, where it stopped: its address expires during a long
    /// pause, and an outage can outlast the download's retries. False if it just did that.
    fn reopen_failed(&mut self, pos: f64) -> bool {
        const PROGRESS_MS: f64 = 10_000.0;
        if self.reopened_at.is_some_and(|at| pos < at + PROGRESS_MS) {
            return false;
        }
        self.open_current_at(pos as u64);
        self.reopened_at = Some(pos);
        true
    }

    pub fn seek_by(&mut self, delta_ms: f64) {
        let pos = self.progress.position_ms(self.clock);
        self.seek_ms(pos + delta_ms);
    }

    /// Escape dismisses the topmost layer: the full-screen lyrics or Playing Next
    /// panel first, then Now Playing itself, then an overlay sidebar, then the inspector.
    pub fn escape_key(&mut self) -> bool {
        if self.fullscreen {
            if self.fs_panel != Panel::None {
                self.fs_panel = Panel::None;
                return true;
            }
            self.fullscreen = false;
            return true;
        }
        if self.sidebar_overlay {
            self.sidebar_overlay = false;
            return true;
        }
        if self.panel != Panel::None {
            self.panel = Panel::None;
            return true;
        }
        false
    }

    /// Arrow-key volume. One step is 5%, matching a short slider nudge.
    pub fn nudge_volume(&mut self, delta: f32) {
        self.set_volume(self.volume + delta);
        self.save_soon();
        self.dirty = true;
    }

    /// Ctrl/Cmd+L: leave Now Playing and show the playing song in its list.
    ///
    /// Stays on an album, playlist, or Songs view that already contains it.
    /// Otherwise opens the track's album. The row scroll waits until that
    /// album's tracks are loaded.
    pub fn go_to_current(&mut self, tx: &mut Tx) {
        self.open_current();
        self.follow_current_row(tx);
    }

    fn open_current(&mut self) {
        if self.now.is_none() {
            return;
        }
        self.fullscreen = false;
        if self.current_row_key().is_none()
            && let Some(album) = self.now.as_ref().and_then(|t| t.album_id.clone())
        {
            self.go(Page::Album(album));
        }
        self.reveal_current = true;
    }

    /// Virtual-row key (`id-index`) or the library row key for the playing song.
    fn current_row_key(&self) -> Option<String> {
        let track = self.now.as_ref()?;
        let at = |tracks: &[lyra_core::Track]| tracks.iter().position(|t| t.id == track.id);
        match &self.page {
            Page::Album(id) => {
                let i = at(&self.albums.get(id)?.ready()?.tracks)?;
                Some(format!("{}-{i}", track.id))
            }
            Page::Playlist(id) => {
                let i = at(&self.playlists.get(id)?.ready()?.tracks)?;
                Some(format!("{}-{i}", track.id))
            }
            Page::Library(LibTab::Songs) => {
                let i = at(self.lib_songs.ready()?)?;
                Some(format!("row-{}-{i}", track.id))
            }
            _ => None,
        }
    }

    /// Scrolls the playing row to the centre once it is in the tree.
    fn follow_current_row(&mut self, tx: &mut Tx) -> bool {
        if !self.reveal_current {
            return false;
        }
        if let Some(key) = self.current_row_key() {
            self.reveal_current = false;
            if self.reduce_motion {
                tx.scroll_center_in_instant("scroll", key);
            } else {
                tx.scroll_center_in("scroll", key);
            }
            return true;
        }
        let waiting = match &self.page {
            Page::Album(id) => {
                matches!(self.albums.get(id), None | Some(Load::Idle | Load::Loading))
            }
            _ => false,
        };
        if !waiting {
            self.reveal_current = false;
        }
        false
    }

    pub fn toggle_mute(&mut self) {
        if self.volume > 0.0 {
            self.unmuted_volume = self.volume;
            self.set_volume(0.0);
        } else {
            self.set_volume(self.unmuted_volume);
        }
        self.save_soon();
    }

    pub fn set_volume(&mut self, v: f32) {
        self.volume = v.clamp(0.0, 1.0);
        if self.volume > 0.0 {
            self.unmuted_volume = self.volume;
        }
        self.choose_volume();
        self.spawn("volume", |be| be.apply_volume(), |_, _| false);
        self.sync_mpris();
    }

    /// The volume while its slider is dragged: heard at once, and kept by [`Self::set_volume`]
    /// on release.
    pub fn preview_volume(&mut self, v: f32) {
        let before = (self.volume * 100.0).round();
        self.volume = v.clamp(0.0, 1.0);
        if (self.volume * 100.0).round() != before {
            self.choose_volume();
            self.spawn("volume", |be| be.apply_volume(), |_, _| false);
        }
    }

    pub(super) fn choose_volume(&self) {
        self.be.choose_volume((self.volume * 100.0).round() as u8);
    }

    pub fn stop_playback(&mut self) {
        self.finish_history(EndReason::Stop);
        // Drop in-flight status and play callbacks so Stop cannot be undone by a late poll.
        self.play_seq += 1;
        // An album or station that is still loading must not start either.
        self.pending_play = None;
        self.last_transition_seq = None;
        self.end_mix();
        self.last_prefetched_ids.clear();
        self.status_failures = 0;
        self.status_wake = false;
        self.status.state = PlayerState::Idle;
        self.status.position = Duration::ZERO;
        self.progress
            .sync(0.0, self.progress.duration_ms(), false, self.clock);
        self.ended_handled = false;
        self.spawn("stop", |be| be.playback.stop(), |_, _| false);
        self.sync_mpris();
    }

    fn after_queue_change(&mut self) {
        self.refill_recommendations();
        self.prefetch();
        self.sync_mpris();
    }

    pub fn toggle_shuffle(&mut self) {
        if self.queue.station().is_some() {
            return;
        }
        let on = !self.queue.shuffle();
        self.queue.set_shuffle(on);
        self.after_queue_change();
    }

    pub fn cycle_repeat(&mut self) {
        if self.queue.station().is_some() {
            return;
        }
        self.queue.repeat = self.queue.repeat.cycle();
        // Repeat drops the waiting picks but keeps the station, which carries on afterwards.
        if self.repeat() != Repeat::Off {
            self.queue.clear_suggestions();
        }
        self.after_queue_change();
    }

    pub fn repeat(&self) -> Repeat {
        self.queue.repeat()
    }

    pub(super) fn prefetch(&mut self) {
        // An empty list tells the player to discard obsolete prebuffered audio.
        // Under Repeat One, or when the next song on natural end has the same ID as
        // the current song (`[A, A, B]`, single-track Repeat All), pass `&[]` so the
        // engine ends cleanly and the tested `PlayerState::Ended` path repeats or
        // advances without desyncing.
        let upcoming = if self.repeat() == Repeat::One {
            Vec::new()
        } else {
            let cur_id = self.queue.current().map(|t| t.id.as_str());
            if self
                .queue
                .next_on_end()
                .is_some_and(|next| Some(next.id.as_str()) == cur_id)
            {
                Vec::new()
            } else {
                let mut list = self.queue.upcoming(2);
                if list.len() >= 2 && list[0].id == list[1].id {
                    list.truncate(1);
                }
                list
            }
        };
        for track in &upcoming {
            if !track.id.is_empty() && !self.last_prefetched_ids.iter().any(|id| id == &track.id) {
                if self.last_prefetched_ids.len() >= 32 {
                    self.last_prefetched_ids.remove(0);
                }
                self.last_prefetched_ids.push(track.id.clone());
            }
        }
        let pref = self.playback_pref();
        self.spawn(
            "prefetch",
            move |be| be.playback.prefetch(&upcoming, pref),
            |_, _| false,
        );
    }

    /// Periodic drift checks, plus an immediate status check on output drain.
    pub fn tick(&mut self, t: f64, tx: &mut Tx) -> bool {
        self.clock = t;
        let mut changed = self.follow_current_row(tx);
        changed |= self.retry_recommendations(tx);
        // Redraw the setup progress bar while the libraries download.
        if self.settings.installing {
            tx.wake_after(Duration::from_millis(150));
            changed = true;
        }
        if !self.sync
            && let Some(wake) = self.poll_drm_restore()
        {
            tx.wake_after(wake);
        }
        if let Some(toast) = &self.toast {
            if toast.until <= t {
                self.toast = None;
                changed = true;
            } else {
                let left = toast.until - t;
                tx.wake_after(Duration::from_secs_f64(left.max(0.05)));
            }
        }
        if self.now.is_some() {
            let playing = self.status.state == PlayerState::Playing;
            let loading = self.status.state == PlayerState::Loading;
            let poll_active = playing || loading;
            let interval = if loading || self.be.mock { 0.25 } else { 1.0 };
            let poll_due = self.status_wake || (poll_active && t - self.last_status >= interval);
            if poll_due && !self.sync && !self.status_in_flight {
                self.poll_status(t);
            }
            self.progress.tick(t);
            if !self.lyrics_on_screen() {
                // Hidden line changes need no view commits. Recompute from the
                // current playhead when the lyrics panel opens again.
                self.lyric_line = None;
                self.lyric_glide = None;
                self.lyric_fill_ms = None;
                if let Some(delay) = self.playing_wake(t, interval) {
                    tx.wake_after(delay);
                }
                return changed;
            }
            let pos = self.progress.position_ms(t);
            let line = self.lyric_index(pos);
            if line != self.lyric_line {
                self.lyric_line = line;
                changed = true;
                self.lyric_scroll_pending = true;
            }
            changed |= self.update_lyric_glide(pos, playing, tx);
            let held = self.lyric_hand.held(t);
            let release = self.lyric_was_held && !held;
            self.lyric_was_held = held;
            if held {
                if playing || self.lyric_scroll_pending {
                    tx.wake_after(Duration::from_millis(200));
                }
            } else if release || self.lyric_scroll_pending {
                self.follow_lyrics(tx);
            }
            let (fill, lyric_wake) = self.lyric_fill(pos, playing);
            if fill != self.lyric_fill_ms {
                self.lyric_fill_ms = fill;
                changed = true;
            }
            if poll_active {
                let wake = lyric_wake
                    .into_iter()
                    .chain(self.playing_wake(t, interval))
                    .min()
                    .unwrap_or(Duration::from_secs(1));
                tx.wake_after(wake);
            }
        }
        changed
    }

    fn playing_wake(&self, t: f64, interval: f64) -> Option<Duration> {
        let playing = match self.status.state {
            PlayerState::Playing => true,
            PlayerState::Loading => false,
            _ => return None,
        };
        let status = (!self.sync)
            .then(|| Duration::from_secs_f64((interval - (t - self.last_status)).max(0.05)));
        if !playing {
            return status;
        }
        self.progress
            .next_step_delay(t)
            .into_iter()
            .chain(status)
            .min()
    }

    pub(super) fn fail_playback(&mut self, toast: Option<String>) -> bool {
        if self.status.state == PlayerState::Error {
            return false;
        }
        let pos = self.progress.position_ms(self.clock);
        self.progress
            .sync(pos, self.progress.duration_ms(), false, self.clock);
        self.end_mix();
        self.finish_history(EndReason::Other);
        self.status.state = PlayerState::Error;
        if let Some(msg) = toast {
            self.show_error_toast(msg);
        }
        self.sync_mpris();
        true
    }

    fn poll_status(&mut self, t: f64) {
        self.status_wake = false;
        self.last_status = t;
        self.status_in_flight = true;
        let seq = self.play_seq;
        self.spawn(
            "status",
            |be| be.playback.status(),
            move |s, r| s.on_status(seq, r),
        );
    }

    /// Handles a seamless backend-initiated transition (gapless, crossfade, or AutoMix)
    /// when `status.transition_seq` advances or `status.track_id` flips without ending the stream.
    fn maybe_accept_seamless_transition(&mut self, st: &PlayerStatus) -> TransitionOutcome {
        if !matches!(st.state, PlayerState::Playing | PlayerState::Paused) {
            return TransitionOutcome::None;
        }
        let Some(cur_id) = self.now.as_ref().map(|cur| cur.id.as_str()) else {
            return TransitionOutcome::None;
        };
        let Some(engine_id) = st.track_id.as_deref() else {
            return TransitionOutcome::None;
        };
        let id_changed = engine_id != cur_id;
        let seq_advanced = match self.last_transition_seq {
            None => {
                // Establish the engine's monotonic transition_seq baseline on the first
                // Playing/Paused poll for this play without treating prior session transitions
                // as a new advance. Fast A->B transitions are still caught by `id_changed`.
                self.last_transition_seq = Some(st.transition_seq);
                false
            }
            Some(prev) => st.transition_seq > prev,
        };
        if !seq_advanced && !id_changed {
            return TransitionOutcome::None;
        }

        let expected_next_id = self.queue.next_on_end().map(|t| t.id.clone());
        if expected_next_id.as_deref() == Some(engine_id) {
            self.queue_drag = None;
            self.finish_history(EndReason::Natural);
            let prev = self.now.clone();
            let Some(track) = self.queue.on_ended().cloned() else {
                return TransitionOutcome::None;
            };
            self.apply_seamless_track(st, prev, track);
            return TransitionOutcome::Accepted;
        }

        // Ignore unrelated track IDs when no transition sequence advance or prior prefetch
        // could explain them.
        let was_prefetched = self.last_prefetched_ids.iter().any(|id| id == engine_id);
        if !seq_advanced && !was_prefetched {
            return TransitionOutcome::None;
        }
        // If `transition_seq` jumped while `engine_id` still matches the current track (and the
        // queue didn't expect `cur_id` next), sync the baseline counter without skipping ahead.
        if !id_changed {
            self.last_transition_seq = Some(st.transition_seq);
            return TransitionOutcome::None;
        }

        // Late queue edit (Play Next / remove / reorder / shuffle / Repeat One) after the engine
        // already committed to an older prefetched track: adopt it if still queued (outside
        // Repeat One), otherwise cleanly start the intended next track instead of desyncing.
        if self.repeat() != Repeat::One
            && let Some((adopted, _)) = self.queue.adopt_upcoming(engine_id)
        {
            self.queue_drag = None;
            self.finish_history(EndReason::Natural);
            let prev = self.now.clone();
            self.apply_seamless_track(st, prev, adopted);
            return TransitionOutcome::Accepted;
        }

        if let Some(prev_track) = self.now.clone() {
            let listened_ms = prev_track
                .duration_ms
                .max(self.progress.position_ms(self.clock).max(0.0) as u64);
            self.note_playback_outcome(&prev_track, listened_ms, false);
        }
        if self.queue.on_ended().is_some() {
            self.start_current(EndReason::Natural);
            self.maybe_refill_station();
        } else {
            self.finish_history(EndReason::Natural);
            self.play_seq += 1;
            self.last_transition_seq = None;
            self.last_prefetched_ids.clear();
            self.ended_handled = true;
            self.status_failures = 0;
            let dur = self.progress.duration_ms();
            self.status.state = PlayerState::Ended;
            self.status.position = Duration::from_millis(dur.max(0.0) as u64);
            self.progress.sync(dur, dur, false, self.clock);
            self.spawn("stop", |be| be.playback.stop(), |_, _| false);
            self.wait_for_recommendations();
            self.sync_mpris();
        }
        TransitionOutcome::Replaced
    }

    fn apply_seamless_track(&mut self, st: &PlayerStatus, prev: Option<Track>, mut track: Track) {
        self.last_transition_seq = Some(st.transition_seq);
        self.reopened_at = None;
        self.last_prefetched_ids.clear();
        if let Some(prev_track) = prev {
            let listened_ms = prev_track
                .duration_ms
                .max(self.progress.position_ms(self.clock).max(0.0) as u64);
            self.note_playback_outcome(&prev_track, listened_ms, false);
        }
        self.apply_cached_track_ids(&mut track);
        self.ended_handled = false;
        self.status_failures = 0;
        self.lyric_line = None;
        self.lyric_glide = None;
        self.lyric_hand.clear();
        self.lyric_was_held = false;
        self.lyric_scroll_pending = true;
        self.now = Some(track.clone());
        let pos = st.position.as_millis() as f64;
        let dur = if st.duration.is_zero() {
            track.duration_ms as f64
        } else {
            st.duration.as_millis() as f64
        };
        self.progress
            .sync(pos, dur, st.state == PlayerState::Playing, self.clock);
        if st.quality.is_some() {
            self.quality = st.quality.clone();
        }
        if !self.sync
            && !self.offline_mode
            && (track.artist_id.is_none() || track.album_id.is_none())
            && super::is_catalog_song_id(&track.id)
        {
            let id = track.id.clone();
            let epoch = self.catalog_gen;
            self.spawn(
                "track ids",
                move |be| (id.clone(), be.catalog.song(&id)),
                move |s, (id, res)| {
                    if epoch != s.catalog_gen {
                        return false;
                    }
                    if let Ok(full) = res {
                        s.remember_track_ids(&id, &full);
                        return true;
                    }
                    false
                },
            );
        }
        self.want_art(track.artwork.as_ref(), crate::art::LARGE);
        if !self.offline_mode {
            self.load_lyrics(&track.id);
        }
        if st.state == PlayerState::Playing {
            self.maybe_notify_track(&track);
            if !self.offline_mode {
                self.lastfm_now_playing(&track);
            }
        }
        if !self.offline_mode {
            self.maybe_refill_station();
            self.refill_recommendations();
        }
        self.prefetch();
    }

    pub(super) fn on_status(&mut self, seq: u64, r: lyra_core::Result<PlayerStatus>) -> bool {
        self.status_in_flight = false;
        if self.status_wake && self.now.is_some() && !self.sync {
            self.poll_status(self.clock);
        }
        if seq != self.play_seq {
            return false;
        }
        let mut st = match r {
            Ok(st) => {
                self.status_failures = 0;
                st
            }
            Err(err @ lyra_core::Error::DownloadKey) => {
                let message = if self.offline_mode {
                    "This song's FairPlay key expired. Turn off Offline Mode briefly while online to refresh it."
                        .to_owned()
                } else {
                    err.to_string()
                };
                return self.fail_playback(Some(message));
            }
            Err(err) => {
                self.note_session_error(&err);
                self.status_failures = self.status_failures.saturating_add(1);
                if self.status_failures < STATUS_FAILURES {
                    return false;
                }
                log::warn!("playback status failed: {err}");
                return self.fail_playback(None);
            }
        };
        // A session still opening reports Idle; keep showing Loading until play() answers.
        if self.status.state == PlayerState::Loading && st.state == PlayerState::Idle {
            return false;
        }
        let pos = st.position.as_millis() as f64;
        // A poll that left before a seek (often an Ended at the old end) must not snap the
        // bar back or skip to the next song.
        if self.progress.seek_pending_mismatch(pos) {
            return false;
        }
        self.progress.clear_seek_pin();
        if std::mem::take(&mut self.mix_stale) {
            st.blend = None;
        }
        let before = st.blend.as_ref().and_then(|_| self.now.clone());
        let mut changed = match self.maybe_accept_seamless_transition(&st) {
            TransitionOutcome::None => false,
            TransitionOutcome::Accepted => true,
            TransitionOutcome::Replaced => {
                self.end_mix();
                return true;
            }
        };
        changed |= self.sync_mix(&st, before);
        changed |= st.state != self.status.state;
        let dur = if st.duration.is_zero() {
            self.progress.duration_ms()
        } else {
            st.duration.as_millis() as f64
        };
        changed |= self
            .progress
            .sync_soft(pos, dur, st.state == PlayerState::Playing, self.clock);
        if st.quality.is_some() && st.quality != self.quality {
            self.quality = st.quality.clone();
            changed = true;
        }
        // Paused at the end is a scrub, not a finished song. Don't skip or flip to Ended.
        if self.status.state == PlayerState::Paused && st.state == PlayerState::Ended {
            return changed;
        }
        if st.state == PlayerState::Paused
            && st.disconnected_output != self.status.disconnected_output
            && let Some(device) = &st.disconnected_output
        {
            self.show_info_toast(format!("Paused because {device} disconnected"));
            changed = true;
        }
        // Only accepted polls describe what actually played. Prefetch, stale
        // responses and the optimistic transport state must never count.
        changed |= self.tick_play_sinks(&st);
        let ended = st.state == PlayerState::Ended;
        let failed = st.state == PlayerState::Error && self.status.state != PlayerState::Error;
        // A paused song stays silent: Play opens it again.
        let paused = self.status.state == PlayerState::Paused;
        if failed && !paused && self.reopen_failed(pos) {
            return true;
        }
        if failed
            && self
                .now
                .as_ref()
                .is_some_and(|track| lyra_core::is_library_song_id(&track.id))
        {
            self.show_error_toast("Could not play this uploaded song");
        }
        self.status = st;
        if changed || ended {
            self.sync_mpris();
        }
        if ended && !self.ended_handled {
            self.ended_handled = true;
            if let Some(prev_track) = self.now.clone() {
                let listened_ms = prev_track.duration_ms.max(pos.max(0.0) as u64);
                self.note_playback_outcome(&prev_track, listened_ms, false);
            }
            if self.queue.on_ended().is_some() {
                self.start_current(EndReason::Natural);
                self.maybe_refill_station();
            } else {
                self.wait_for_recommendations();
            }
            return true;
        }
        changed
    }
}

/// Whether it is still loading, and why it failed.
fn load_state<T>(load: Option<&Load<T>>) -> (bool, Option<String>) {
    match load {
        Some(Load::Loading) => (true, None),
        Some(Load::Failed(err)) => (false, Some(err.clone())),
        _ => (false, None),
    }
}

/// Dispatches accepted playback polls to every active [`lyra_core::play::PlaySink`]
/// from a single shared timeline.
pub(super) fn dispatch_play_sinks_slice(
    tracker: &mut lyra_core::play::PlayTracker,
    track: &Track,
    st: &PlayerStatus,
    timing: Option<(std::time::Instant, u64)>,
    sinks: &mut [&mut dyn lyra_core::play::PlaySink],
) {
    if sinks.is_empty() {
        return;
    }
    match timing {
        None => tracker.tick(track, st, sinks),
        Some((now, at_ms)) => {
            let events = tracker.observe(track, st, now, at_ms);
            if !events.is_empty() {
                for sink in sinks {
                    sink.on_play_events(track, st, at_ms, &events);
                }
            }
        }
    }
}

/// Dispatches accepted playback polls to whichever sinks are currently active
/// (Apple listening history, Last.fm scrobbler, or both) from a single shared timeline.
#[cfg(test)]
pub(super) fn dispatch_play_sinks(
    tracker: &mut lyra_core::play::PlayTracker,
    track: &Track,
    st: &PlayerStatus,
    timing: Option<(std::time::Instant, u64)>,
    history_sink: Option<&mut dyn lyra_core::play::PlaySink>,
    scrobbler: Option<&mut lyra_scrobble::Scrobbler>,
) {
    let mut sinks: Vec<&mut dyn lyra_core::play::PlaySink> = Vec::with_capacity(2);
    if let Some(sink) = history_sink {
        sinks.push(sink);
    }
    if let Some(sink) = scrobbler {
        sinks.push(sink);
    }
    dispatch_play_sinks_slice(tracker, track, st, timing, &mut sinks);
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use lyra_core::{Album, PlayerState, PlayerStatus, Track};

    use super::*;
    use crate::app::{Load, Page, Panel, Saved};
    use crate::backend::Backend;
    use crate::queue::Repeat;

    fn player() -> Lyra {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app
    }

    #[test]
    fn card_play_loads_an_unopened_album_then_plays_it() {
        let mut app = player();
        app.toggle_shuffle();
        app.albums.clear();
        app.play_album("album-0", Start::Play);
        assert!(!app.queue.shuffle());
        assert!(app.pending_play.is_none());
        let first = app
            .albums
            .get("album-0")
            .and_then(Load::ready)
            .and_then(|a| a.tracks.first())
            .map(|t| t.id.clone())
            .expect("album loaded");
        assert_eq!(app.queue.current().map(|t| t.id.clone()), Some(first));
        assert_eq!(app.page, Page::Home, "play buttons do not navigate");
    }

    #[test]
    fn shuffle_waits_for_the_collection_without_selecting_a_track() {
        let mut app = player();
        app.albums.insert("album-0".into(), Load::Loading);
        app.play_album("album-0", Start::Shuffle);
        assert!(matches!(
            app.pending_play,
            Some(PendingPlay::Album {
                start: Start::Shuffle,
                ..
            })
        ));

        app.playlists.insert("pl-0".into(), Load::Loading);
        app.play_playlist("pl-0", Start::Shuffle);
        assert!(matches!(
            app.pending_play,
            Some(PendingPlay::Playlist {
                start: Start::Shuffle,
                ..
            })
        ));
        let playlist = lyra_core::mock::playlist(0);
        let playable = playlist
            .tracks
            .iter()
            .filter(|track| track.playable())
            .count();
        app.playlists.insert("pl-0".into(), Load::Ready(playlist));
        app.resume_pending_play();
        assert!(app.queue.shuffle());
        assert!(app.queue.current().is_some());
        app.play_playlist("pl-0", Start::Track(4));
        assert!(app.queue.shuffle());
        assert_eq!(app.queue.current().unwrap().id, app.queue.track_ids()[4]);
        assert_eq!(app.queue.remaining(), playable - 1);
        app.play_playlist("pl-0", Start::Play);
        assert!(!app.queue.shuffle());
        assert_eq!(app.queue.current().unwrap().id, app.queue.track_ids()[0]);
    }

    #[test]
    fn a_later_play_replaces_a_waiting_card_play() {
        let mut app = player();
        app.pending_play = Some(PendingPlay::Album {
            id: "album-0".into(),
            start: Start::Play,
        });
        app.play_tracks(vec![song("a", 1000)], Start::Track(0));
        assert!(app.pending_play.is_none());
    }

    fn song(id: &str, dur: u64) -> Track {
        Track {
            id: id.into(),
            title: id.into(),
            duration_ms: dur,
            ..Default::default()
        }
    }

    #[test]
    fn unavailable_play_requests_leave_the_active_song_alone() {
        let mut app = player();
        let blocked = Track {
            availability: lyra_core::Availability::Unavailable,
            ..song("x", 0)
        };
        app.play_last(vec![blocked.clone(), song("ok", 1000)]);
        let seq = app.play_seq;
        app.play_tracks(vec![blocked.clone()], Start::Shuffle);
        app.play_next(vec![blocked]);
        assert_eq!(app.now.as_ref().unwrap().id, "ok");
        assert_eq!(app.play_seq, seq);
        assert_eq!(
            app.toast.as_ref().unwrap().text,
            "No songs are available to play."
        );
    }

    #[test]
    fn catalog_rejection_skips_once_but_other_errors_stay_on_the_song() {
        let mut app = player();
        app.autoplay = false;
        app.queue.repeat = Repeat::One;
        app.play_tracks(vec![song("a", 1000), song("b", 1000)], Start::Play);
        let seq = app.play_seq;
        app.finish_play(seq, 0, Err(lyra_core::Error::SongUnavailable));
        assert_eq!(app.now.as_ref().unwrap().id, "b");
        assert_eq!(app.toast.take().unwrap().text, "This song is unavailable.");
        assert!(!app.finish_play(seq, 0, Err(lyra_core::Error::SongUnavailable)));
        app.finish_play(app.play_seq, 0, Err(lyra_core::Error::NotFound));
        assert_eq!(app.status.state, PlayerState::Error);
        assert!(app.queue.current().unwrap().playable());
        app.finish_play(
            app.play_seq,
            0,
            Err(lyra_core::Error::Engine("output".into())),
        );
        assert_eq!(app.status.state, PlayerState::Error);
        assert_eq!(app.queue.current().unwrap().id, "b");
        app.finish_play(app.play_seq, 0, Err(lyra_core::Error::SongUnavailable));
        assert!(app.queue.current().is_none());
        assert!(!app.is_playing());
    }

    #[test]
    fn rejecting_the_last_song_does_not_restore_the_previous_song() {
        let mut app = player();
        app.autoplay = false;
        app.play_tracks(vec![song("a", 1000), song("b", 1000)], Start::Play);
        app.next();
        app.finish_play(app.play_seq, 0, Err(lyra_core::Error::SongUnavailable));
        assert!(app.now.is_none());
        assert_eq!(app.status.state, PlayerState::Idle);
    }

    #[test]
    fn disconnected_output_freezes_the_playbar_and_notifies_once() {
        let mut app = player();
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        let paused = PlayerStatus {
            state: PlayerState::Paused,
            position: Duration::from_secs(8),
            duration: Duration::from_secs(180),
            disconnected_output: Some("Headphones".into()),
            ..PlayerStatus::default()
        };
        assert!(app.on_status(app.play_seq, Ok(paused.clone())));
        assert!(!app.is_playing());
        assert_eq!(app.progress.position_ms(app.clock + 5.0), 8000.0);
        assert_eq!(
            app.toast.take().unwrap().text,
            "Paused because Headphones disconnected"
        );
        app.on_status(app.play_seq, Ok(paused));
        assert!(app.toast.is_none());
        app.toggle_play();
        assert!(app.is_playing());
        assert!(app.status.disconnected_output.is_none());
        assert_eq!(app.progress.position_ms(app.clock), 8000.0);
    }

    /// Whether a windowed app holds system sleep off now. Headless (`sync`) never does.
    fn keeps_awake(app: &mut Lyra) -> bool {
        app.sync = false;
        app.sync_keep_awake();
        app.sync = true;
        app.keep_awake.held()
    }

    #[test]
    fn playing_keeps_the_computer_awake_until_paused_stopped_or_done() {
        let mut app = player();
        app.autoplay = false;
        assert!(!keeps_awake(&mut app));
        app.play_tracks(
            vec![song("a", 180_000), song("b", 180_000)],
            Start::Track(0),
        );
        assert!(keeps_awake(&mut app));
        app.toggle_play();
        assert!(!keeps_awake(&mut app), "paused");
        app.toggle_play();
        assert!(keeps_awake(&mut app));

        app.on_status(app.play_seq, Ok(ended(180_000)));
        assert!(keeps_awake(&mut app), "the next song started");
        app.on_status(app.play_seq, Ok(ended(180_000)));
        assert_eq!(app.status.state, PlayerState::Ended);
        assert!(!keeps_awake(&mut app), "end of the queue");

        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        app.stop_playback();
        assert!(!keeps_awake(&mut app), "stopped");

        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        app.sync_keep_awake();
        assert!(!app.keep_awake.held(), "headless renders never hold");
    }

    fn ended(dur: u64) -> PlayerStatus {
        PlayerStatus {
            state: PlayerState::Ended,
            position: Duration::from_millis(dur),
            duration: Duration::from_millis(dur),
            ..Default::default()
        }
    }

    #[test]
    fn natural_end_advances_and_repeat_one_replays() {
        let mut app = player();
        app.play_tracks(
            vec![song("a", 180_000), song("b", 180_000)],
            Start::Track(0),
        );
        app.on_status(app.play_seq, Ok(ended(180_000)));
        assert_eq!(app.now.as_ref().unwrap().id, "b");

        let mut app = player();
        app.play_tracks(
            vec![song("a", 180_000), song("b", 180_000)],
            Start::Track(0),
        );
        app.cycle_repeat();
        app.cycle_repeat();
        assert_eq!(app.repeat(), Repeat::One);
        app.on_status(app.play_seq, Ok(ended(180_000)));
        assert_eq!(app.now.as_ref().unwrap().id, "a");
        assert_eq!(app.status.state, PlayerState::Playing);
    }

    #[test]
    fn clicking_wrapped_up_next_plays_that_song() {
        let mut app = player();
        app.play_tracks(
            vec![song("a", 180_000), song("b", 180_000), song("c", 180_000)],
            Start::Track(2),
        );
        app.cycle_repeat();
        assert_eq!(app.repeat(), Repeat::All);
        app.jump_upcoming(0);
        assert_eq!(
            app.now.as_ref().unwrap().id,
            "a",
            "clicking the wrapped row restarted the current song"
        );
    }

    #[test]
    fn previous_on_the_first_song_seeks_instead_of_reloading() {
        let mut app = player();
        app.play_tracks(
            vec![song("a", 180_000), song("b", 180_000)],
            Start::Track(0),
        );
        app.clock = 10.0;
        app.progress.sync(2_000.0, 180_000.0, true, app.clock);
        let seq = app.play_seq;
        app.prev();
        assert_eq!(
            app.play_seq, seq,
            "previous on the first song reloaded the session"
        );
        assert!(app.progress.position_ms(app.clock) < 1.0);

        app.clock = 20.0;
        app.progress.sync(8_000.0, 180_000.0, true, app.clock);
        app.prev();
        assert_eq!(app.now.as_ref().unwrap().id, "a");
        assert!(app.progress.position_ms(app.clock) < 1.0);

        let mut app = player();
        app.play_tracks(
            vec![song("a", 180_000), song("b", 180_000)],
            Start::Track(1),
        );
        app.clock = 1.0;
        app.progress.sync(1_000.0, 180_000.0, true, app.clock);
        app.prev();
        assert_eq!(app.now.as_ref().unwrap().id, "a");
    }

    #[test]
    fn scrubbing_back_from_the_end_resumes_there() {
        let mut app = player();
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        app.on_status(app.play_seq, Ok(ended(180_000)));
        assert_eq!(app.status.state, PlayerState::Ended);
        app.seek_ms(40_000.0);
        assert_eq!(app.status.state, PlayerState::Playing);
        let pos = app.progress.position_ms(app.clock);
        assert!(
            (pos - 40_000.0).abs() < 1.0,
            "scrubbing back from the end left the playhead at {pos}"
        );
        assert_eq!(app.now.as_ref().unwrap().id, "a");
    }

    #[test]
    fn late_end_after_a_seek_does_not_skip() {
        let mut app = player();
        app.play_tracks(
            vec![song("a", 180_000), song("b", 180_000)],
            Start::Track(0),
        );
        app.seek_ms(12_000.0);
        app.on_status(app.play_seq, Ok(ended(180_000)));
        assert_eq!(
            app.now.as_ref().unwrap().id,
            "a",
            "a late end event skipped the song"
        );
        let pos = app.progress.position_ms(app.clock);
        assert!(
            (pos - 12_000.0).abs() < 1.0,
            "the late end event snapped the bar to {pos}"
        );
    }

    #[test]
    fn stop_is_not_undone_by_a_late_status() {
        let mut app = player();
        app.play_tracks(
            vec![song("a", 180_000), song("b", 180_000)],
            Start::Track(0),
        );
        let seq = app.play_seq;
        app.stop_playback();
        app.on_status(
            seq,
            Ok(PlayerStatus {
                state: PlayerState::Playing,
                position: Duration::from_secs(3),
                duration: Duration::from_secs(180),
                ..Default::default()
            }),
        );
        assert_eq!(app.status.state, PlayerState::Idle);
        app.on_status(seq, Ok(ended(180_000)));
        assert_eq!(app.now.as_ref().unwrap().id, "a");
        assert_eq!(app.status.state, PlayerState::Idle);
    }

    #[test]
    fn volume_nudge_clamps_and_go_to_current_opens_the_album_row() {
        let mut s = player();
        s.volume = 0.98;
        s.nudge_volume(0.05);
        assert!((s.volume - 1.0).abs() < f32::EPSILON);
        s.nudge_volume(-0.25);
        assert!((s.volume - 0.75).abs() < 0.001);
        s.toggle_mute();
        assert_eq!(s.volume, 0.0);
        s.toggle_mute();
        assert!((s.volume - 0.75).abs() < 0.001);

        // The volume to go back to survives a restart, however low it is.
        let saved = |volume, unmuted_volume| {
            Lyra::new(
                Backend::mock(),
                Saved {
                    volume,
                    unmuted_volume,
                    ..Saved::default()
                },
            )
            .unmuted_volume
        };
        assert_eq!(saved(0.0, 0.01), 0.01);
        assert_eq!(saved(0.3, 0.8), 0.3);
        assert_eq!(saved(0.0, 0.0), 0.8);

        let song = Track {
            id: "t9".into(),
            title: "Nine".into(),
            album_id: Some("alb".into()),
            ..Default::default()
        };
        s.albums.insert(
            "alb".into(),
            Load::Ready(Album {
                id: "alb".into(),
                tracks: vec![
                    Track {
                        id: "t0".into(),
                        ..Default::default()
                    },
                    song.clone(),
                ],
                ..Default::default()
            }),
        );
        s.now = Some(song);
        s.page = Page::Home;
        s.fullscreen = true;
        s.open_current();
        assert_eq!(s.page, Page::Album("alb".into()));
        assert!(!s.fullscreen);
        assert_eq!(s.current_row_key().as_deref(), Some("t9-1"));
        assert!(s.reveal_current);

        let back = s.back.len();
        s.open_current();
        assert_eq!(s.back.len(), back, "already on the album, so history stays");
    }

    #[test]
    fn dragging_the_volume_is_heard_live_and_saved_on_release() {
        use rune::{Env, Runtime};
        use std::sync::Arc;

        // Always disable prefs flushing before `Lyra::drop`, even if an assertion panics.
        struct NoSave(Runtime<Lyra>);
        impl Drop for NoSave {
            fn drop(&mut self) {
                self.0.state.sync = true;
                self.0.state.prefs_save_at = None;
            }
        }

        let playback = Arc::new(lyra_core::mock::MockPlayback::default());
        let mut app = Lyra::new(
            Backend::with_playback(playback.clone()),
            Saved {
                volume: 0.8,
                unmuted_volume: 0.8,
                ..Saved::default()
            },
        );
        app.sync = true;
        app.boot();
        assert_eq!(playback.volume(), 80);

        // Run spawned playback calls inline while keeping `save_soon()` observable.
        app.sync = false;
        app.defer_spawns = true;
        app.prefs_save_at = None;

        let mut guard = NoSave(Runtime::new(
            app,
            crate::ui::view,
            (1280.0, 800.0),
            Env::default(),
        ));
        let rt = &mut guard.0;
        rt.frame(0.0);
        rt.frame(0.5);

        let r = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("vol-hit") && !e.exiting)
            .expect("volume slider missing")
            .rect;
        let y = r[1] + r[3] * 0.5;
        // The middle of the 10 pt knob at a volume.
        let at = |volume: f32| r[0] + 5.0 + (r[2] - 10.0) * volume;

        rt.pointer_move(at(0.8) + 3.0, y);
        rt.pointer_down(at(0.8) + 3.0, y);
        rt.frame(0.05);
        assert_eq!(playback.volume(), 80, "pressing the knob keeps the volume");

        for (volume, heard) in [(0.3, 30), (0.01, 1)] {
            rt.pointer_move(at(volume) + 3.0, y);
            rt.frame(0.05);
            assert_eq!(playback.volume(), heard, "heard before release");
            assert!(rt.state.prefs_save_at.is_none(), "not saved mid-drag");
        }

        rt.pointer_up(at(0.0), y);
        rt.frame(0.05);
        assert_eq!(rt.state.volume, 0.0);
        assert_eq!(playback.volume(), 0);
        assert!(rt.state.prefs_save_at.is_some(), "saved on release");
        assert!((rt.state.unmuted_volume - 0.8).abs() < 1e-6);

        rt.pointer_down(at(0.6), y);
        rt.frame(0.05);
        assert_eq!(playback.volume(), 60, "a press on the track goes there");
        rt.pointer_up(at(0.6), y);
    }

    #[test]
    fn escape_closes_the_fullscreen_panel_before_now_playing() {
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.fullscreen = true;
        s.fs_panel = Panel::Queue;
        assert!(s.escape_key());
        assert!(s.fullscreen);
        assert_eq!(s.fs_panel, Panel::None);
        assert!(s.escape_key());
        assert!(!s.fullscreen);

        s.fullscreen = true;
        s.fs_panel = Panel::Lyrics;
        assert!(s.escape_key());
        assert_eq!(s.fs_panel, Panel::None);
        assert!(s.fullscreen);

        s.fullscreen = false;
        s.sidebar_overlay = true;
        s.panel = Panel::Lyrics;
        assert!(s.escape_key());
        assert!(!s.sidebar_overlay);
        assert_eq!(s.panel, Panel::Lyrics);
        assert!(s.escape_key());
        assert_eq!(s.panel, Panel::None);
        assert!(!s.escape_key());
    }

    #[test]
    fn pause_and_seek_during_load_survive_the_session_opening() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        assert_eq!(app.status.state, PlayerState::Loading);
        app.toggle_play();
        assert_eq!(app.status.state, PlayerState::Paused);
        app.finish_play(app.play_seq, 0, Ok(StreamQuality::default()));
        assert_eq!(
            app.status.state,
            PlayerState::Paused,
            "pause during load was undone when the session opened"
        );

        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        app.seek_ms(8_000.0);
        app.finish_play(app.play_seq, 0, Ok(StreamQuality::default()));
        assert_eq!(app.status.state, PlayerState::Playing);
        let pos = app.progress.position_ms(app.clock);
        assert!(
            (pos - 8_000.0).abs() < 1.0,
            "a seek during load was discarded, playhead at {pos}"
        );
    }

    #[test]
    fn paused_scrub_to_the_end_does_not_skip() {
        let mut app = player();
        app.play_tracks(
            vec![song("a", 180_000), song("b", 180_000)],
            Start::Track(0),
        );
        app.toggle_play();
        assert_eq!(app.status.state, PlayerState::Paused);
        app.seek_ms(180_000.0);
        let st = app.be.playback.status().unwrap();
        assert_eq!(
            st.state,
            PlayerState::Paused,
            "scrubbing to the end while paused ended the transport"
        );
        app.on_status(app.play_seq, Ok(ended(180_000)));
        assert_eq!(app.now.as_ref().unwrap().id, "a");
        assert_eq!(app.status.state, PlayerState::Paused);
    }

    fn polled(state: PlayerState, position_ms: u64) -> PlayerStatus {
        PlayerStatus {
            state,
            position: Duration::from_millis(position_ms),
            duration: Duration::from_secs(180),
            ..Default::default()
        }
    }

    #[test]
    fn a_failed_seek_is_reported_and_play_resumes_there() {
        let mut app = player();
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        app.defer_spawns = true;
        app.seek_ms(60_000.0);
        app.status.state = PlayerState::Loading;
        // Only the newest seek counts.
        let (play, seek) = (app.play_seq, app.seek_seq);
        assert!(!app.seek_failed(play, seek - 1, lyra_core::Error::Network("down".into())));
        assert_eq!(app.status.state, PlayerState::Loading);
        assert!(app.seek_failed(play, seek, lyra_core::Error::Network("down".into())));
        assert_eq!(app.status.state, PlayerState::Error);
        assert!(app.toast.is_some());
        app.toggle_play();
        assert_eq!(app.status.state, PlayerState::Loading);
        assert_eq!(app.status.position, Duration::from_secs(60));
    }

    #[test]
    fn a_stream_that_dies_mid_song_continues_where_it_stopped() {
        let mut app = player();
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        app.on_status(app.play_seq, Ok(polled(PlayerState::Playing, 90_000)));
        app.on_status(app.play_seq, Ok(polled(PlayerState::Error, 90_000)));
        assert_eq!(app.status.state, PlayerState::Playing, "it was given up on");
        assert_eq!(app.status.position, Duration::from_secs(90));
        // A paused song must not start by itself.
        app.toggle_play();
        app.on_status(app.play_seq, Ok(polled(PlayerState::Error, 170_000)));
        assert_eq!(app.status.state, PlayerState::Error);
        app.toggle_play();
        app.seek_ms(90_000.0);
        app.on_status(app.play_seq, Ok(polled(PlayerState::Error, 90_000)));
        assert_eq!(app.status.state, PlayerState::Playing, "after a seek back");
        // Failing again at the same place is not repeated forever.
        app.on_status(app.play_seq, Ok(polled(PlayerState::Error, 91_000)));
        assert_eq!(app.status.state, PlayerState::Error);
        app.toggle_play();
        assert_eq!(app.status.state, PlayerState::Playing);
        assert_eq!(app.status.position, Duration::from_secs(91));
    }

    #[test]
    fn a_song_reached_without_a_gap_gets_its_own_second_chance() {
        let mut app = player();
        app.autoplay = false;
        app.play_tracks(
            vec![song("a", 180_000), song("b", 180_000)],
            Start::Track(0),
        );
        let poll = |state, id: &str, seq, ms| PlayerStatus {
            track_id: Some(id.into()),
            transition_seq: seq,
            ..polled(state, ms)
        };
        app.on_status(app.play_seq, Ok(poll(PlayerState::Playing, "a", 0, 90_000)));
        app.on_status(app.play_seq, Ok(poll(PlayerState::Error, "a", 0, 90_000)));
        app.on_status(app.play_seq, Ok(poll(PlayerState::Playing, "a", 0, 91_000)));
        app.on_status(app.play_seq, Ok(poll(PlayerState::Playing, "b", 1, 1_000)));
        assert_eq!(app.now.as_ref().unwrap().id, "b");
        app.on_status(app.play_seq, Ok(poll(PlayerState::Error, "b", 1, 40_000)));
        assert_eq!(app.status.state, PlayerState::Playing);
        assert_eq!(app.status.position, Duration::from_secs(40));
    }

    #[test]
    fn stop_also_cancels_songs_a_remote_is_waiting_for() {
        let mut app = player();
        app.defer_spawns = true;
        app.play_tracks_from_control(vec!["170000000000".into()], 0);
        app.stop_playback();
        for done in std::mem::take(&mut app.deferred_spawns) {
            done(&mut app);
        }
        assert!(app.now.is_none(), "music started after Stop");
    }

    #[test]
    fn a_remote_song_apple_does_not_have_starts_the_next_one() {
        let mut app = player();
        let ids = ["170000000000", "gone", "170000000001"];
        app.play_tracks_from_control(ids.map(String::from).to_vec(), 1);
        assert_eq!(app.now.as_ref().unwrap().id, "170000000001");
        assert_eq!(app.queue.track_ids().len(), 2);
    }

    #[test]
    fn stop_also_cancels_an_album_that_is_still_loading() {
        let mut app = player();
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        app.sync = false;
        app.play_album("album-0", Start::Play);
        assert!(app.pending_play.is_some());
        app.stop_playback();
        assert!(app.pending_play.is_none());
        app.sync = true;
        app.seek_ms(60_000.0);
        assert_eq!(app.status.state, PlayerState::Idle);
    }

    #[test]
    fn repeated_status_failures_stop_the_transport() {
        let mut app = player();
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        assert_eq!(app.status.state, PlayerState::Playing);
        let seq = app.play_seq;
        let down = || Err(lyra_core::Error::Network("down".into()));
        app.on_status(seq, down());
        app.on_status(seq, down());
        assert_eq!(app.status.state, PlayerState::Playing);
        app.on_status(
            seq,
            Ok(PlayerStatus {
                state: PlayerState::Playing,
                position: Duration::from_secs(2),
                duration: Duration::from_secs(180),
                ..Default::default()
            }),
        );
        app.on_status(seq, down());
        assert_eq!(
            app.status.state,
            PlayerState::Playing,
            "one failure after a good poll stopped playback"
        );
        app.on_status(seq, down());
        app.on_status(seq, down());
        assert_eq!(app.status.state, PlayerState::Error);
    }

    #[test]
    fn paused_skips_polls_loading_keeps_polling_and_play_artist_top_songs_works() {
        let mut app = player();
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        app.toggle_play();
        app.sync = false;
        let mut tx = Tx::default();
        assert!(!app.tick(10.0, &mut tx));
        assert!(!app.status_in_flight, "paused tick must not poll status");
        assert!(app.playing_wake(10.0, 1.0).is_none());

        // One-shot end_waker signals must still poll while paused (e.g. Bluetooth disconnect).
        app.status_wake = true;
        assert!(!app.tick(10.0, &mut tx));
        assert!(!app.status_wake, "end_waker flag should be consumed");
        assert!(
            app.status_in_flight,
            "end_waker must dispatch one-shot status poll while paused"
        );

        // Loading state (during seeks, output switches, or slow startups) must keep polling
        // so the UI transitions back to Playing instead of freezing in Loading.
        app.status_in_flight = false;
        app.status.state = PlayerState::Loading;
        app.last_status = 10.0;
        assert!(app.playing_wake(10.0, 0.25).is_some());
        assert!(!app.tick(10.3, &mut tx));
        assert!(
            app.status_in_flight,
            "loading state must keep polling status to observe Playing"
        );

        app.sync = true;
        app.load_artist("artist-0");
        app.play_artist_top_songs("artist-0", false, Start::Play);
        assert!(app.now.is_some());
    }

    #[test]
    fn backend_seamless_transition_advances_queue_without_restarting_stream() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        struct SpyPlayback {
            inner: lyra_core::mock::MockPlayback,
            play_calls: AtomicUsize,
            prefetched: Mutex<Vec<Vec<String>>>,
        }

        impl lyra_core::Playback for SpyPlayback {
            fn play(
                &self,
                track: &Track,
                pref: lyra_core::PlaybackPref,
                start_ms: u64,
            ) -> lyra_core::Result<StreamQuality> {
                self.play_calls.fetch_add(1, Ordering::SeqCst);
                self.inner.play(track, pref, start_ms)
            }
            fn pause(&self) -> lyra_core::Result<()> {
                self.inner.pause()
            }
            fn resume(&self) -> lyra_core::Result<()> {
                self.inner.resume()
            }
            fn stop(&self) -> lyra_core::Result<()> {
                self.inner.stop()
            }
            fn seek(&self, ms: u64) -> lyra_core::Result<()> {
                self.inner.seek(ms)
            }
            fn set_volume(&self, vol: u8) -> lyra_core::Result<()> {
                self.inner.set_volume(vol)
            }
            fn status(&self) -> lyra_core::Result<PlayerStatus> {
                self.inner.status()
            }
            fn prefetch(
                &self,
                upcoming: &[Track],
                pref: lyra_core::PlaybackPref,
            ) -> lyra_core::Result<()> {
                self.prefetched
                    .lock()
                    .unwrap()
                    .push(upcoming.iter().map(|t| t.id.clone()).collect());
                self.inner.prefetch(upcoming, pref)
            }
            fn lossless_status(&self) -> lyra_core::Result<lyra_core::LosslessStatus> {
                self.inner.lossless_status()
            }
            fn drm_sign_in(&self, a: &str, p: &str) -> lyra_core::Result<lyra_core::DrmAuthStep> {
                self.inner.drm_sign_in(a, p)
            }
            fn drm_submit_code(&self, c: &str) -> lyra_core::Result<lyra_core::DrmAuthStep> {
                self.inner.drm_submit_code(c)
            }
            fn drm_sign_out(&self) -> lyra_core::Result<()> {
                self.inner.drm_sign_out()
            }
            fn set_credentials(&self, c: &lyra_core::Credentials) -> lyra_core::Result<()> {
                self.inner.set_credentials(c)
            }
        }

        let spy = Arc::new(SpyPlayback {
            inner: lyra_core::mock::MockPlayback::default(),
            play_calls: AtomicUsize::new(0),
            prefetched: Mutex::new(Vec::new()),
        });
        let mut app = Lyra::new(Backend::with_playback(spy.clone()), Saved::default());
        app.sync = true;
        app.autoplay = false;

        app.play_tracks(
            vec![song("a", 180_000), song("b", 210_000), song("c", 195_000)],
            Start::Track(0),
        );
        assert_eq!(spy.play_calls.load(Ordering::SeqCst), 1);
        assert_eq!(app.now.as_ref().unwrap().id, "a");
        let seq = app.play_seq;

        // Unknown track_id does not disturb queue.
        let unknown = PlayerStatus {
            state: PlayerState::Playing,
            position: Duration::from_secs(5),
            duration: Duration::from_secs(180),
            track_id: Some("unrelated".into()),
            ..Default::default()
        };
        app.on_status(seq, Ok(unknown));
        assert_eq!(app.now.as_ref().unwrap().id, "a");

        // Backend transitions seamlessly to Track B while Playing.
        let hi_res = StreamQuality {
            codec: "alac".into(),
            sample_rate: Some(96_000),
            bit_depth: Some(24),
            channels: Some(2),
            ..Default::default()
        };
        let flipped = PlayerStatus {
            state: PlayerState::Playing,
            position: Duration::from_millis(350),
            duration: Duration::from_millis(210_000),
            quality: Some(hi_res.clone()),
            track_id: Some("b".into()),
            disconnected_output: None,
            ..Default::default()
        };
        assert!(app.on_status(seq, Ok(flipped)));
        assert_eq!(app.now.as_ref().unwrap().id, "b");
        assert_eq!(app.queue.current().unwrap().id, "b");
        assert_eq!(
            spy.play_calls.load(Ordering::SeqCst),
            1,
            "seamless backend transition must not call play() again"
        );
        assert_eq!(app.play_seq, seq);
        assert_eq!(app.quality.as_ref(), Some(&hi_res));
        assert!((app.progress.position_ms(app.clock) - 350.0).abs() < 1.0);
        assert!((app.progress.duration_ms() - 210_000.0).abs() < 1.0);
        assert_eq!(
            spy.prefetched.lock().unwrap().last().cloned(),
            Some(vec!["c".to_string()]),
            "prefetch must immediately queue Track C after seamless flip to B"
        );

        // Fallback Ended still advances to Track C and calls play().
        assert!(app.on_status(app.play_seq, Ok(ended(210_000))));
        assert_eq!(app.now.as_ref().unwrap().id, "c");
        assert_eq!(spy.play_calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn play_stats_sink_records_plays_even_when_history_and_lastfm_are_disabled() {
        let mut app = player();
        app.listening_history = false;
        app.lastfm.enabled = false;
        let track = Track {
            id: "local-track-1".into(),
            title: "Signal".into(),
            artist: "Neon Tides".into(),
            duration_ms: 180_000,
            in_library: true,
            ..Track::default()
        };
        let baseline = app.play_stats.baseline_unix();
        app.play_stats.note_added_to_library(&track, baseline + 10);
        assert!(app.play_stats.is_unplayed(&track));
        app.now = Some(track.clone());

        let base = std::time::Instant::now();
        let unix_ms = (baseline + 60) * 1_000;
        let st = |secs| PlayerStatus {
            state: PlayerState::Playing,
            position: Duration::from_secs(secs),
            duration: Duration::from_secs(180),
            ..Default::default()
        };
        assert!(!app.tick_play_sinks_at(&st(0), base, unix_ms));
        assert!(app.play_stats.is_unplayed(&track));
        assert!(app.tick_play_sinks_at(&st(30), base + Duration::from_secs(30), unix_ms + 30_000,));
        assert!(!app.play_stats.is_unplayed(&track));
        assert_eq!(app.play_stats.play_count(&track), 1);
    }

    #[test]
    fn track_station_play_next_and_play_last_update_prefetch_and_keep_station_disabled_controls() {
        use std::sync::{Arc, Mutex};

        struct PrefetchSpy {
            inner: lyra_core::mock::MockPlayback,
            prefetched: Mutex<Vec<Vec<String>>>,
        }

        impl lyra_core::Playback for PrefetchSpy {
            fn play(
                &self,
                track: &Track,
                pref: lyra_core::PlaybackPref,
                start_ms: u64,
            ) -> lyra_core::Result<StreamQuality> {
                self.inner.play(track, pref, start_ms)
            }
            fn pause(&self) -> lyra_core::Result<()> {
                self.inner.pause()
            }
            fn resume(&self) -> lyra_core::Result<()> {
                self.inner.resume()
            }
            fn stop(&self) -> lyra_core::Result<()> {
                self.inner.stop()
            }
            fn seek(&self, ms: u64) -> lyra_core::Result<()> {
                self.inner.seek(ms)
            }
            fn set_volume(&self, vol: u8) -> lyra_core::Result<()> {
                self.inner.set_volume(vol)
            }
            fn status(&self) -> lyra_core::Result<PlayerStatus> {
                self.inner.status()
            }
            fn prefetch(
                &self,
                upcoming: &[Track],
                pref: lyra_core::PlaybackPref,
            ) -> lyra_core::Result<()> {
                self.prefetched
                    .lock()
                    .unwrap()
                    .push(upcoming.iter().map(|t| t.id.clone()).collect());
                self.inner.prefetch(upcoming, pref)
            }
            fn lossless_status(&self) -> lyra_core::Result<lyra_core::LosslessStatus> {
                self.inner.lossless_status()
            }
            fn drm_sign_in(&self, a: &str, p: &str) -> lyra_core::Result<lyra_core::DrmAuthStep> {
                self.inner.drm_sign_in(a, p)
            }
            fn drm_submit_code(&self, c: &str) -> lyra_core::Result<lyra_core::DrmAuthStep> {
                self.inner.drm_submit_code(c)
            }
            fn drm_sign_out(&self) -> lyra_core::Result<()> {
                self.inner.drm_sign_out()
            }
            fn set_credentials(&self, c: &lyra_core::Credentials) -> lyra_core::Result<()> {
                self.inner.set_credentials(c)
            }
        }

        let spy = Arc::new(PrefetchSpy {
            inner: lyra_core::mock::MockPlayback::default(),
            prefetched: Mutex::new(Vec::new()),
        });
        let mut app = Lyra::new(Backend::with_playback(spy.clone()), Saved::default());
        app.sync = true;

        app.play_station("ra.pop");
        let current_id = app.now.as_ref().unwrap().id.clone();
        let station_after: Vec<String> = app.queue.upcoming(2).into_iter().map(|t| t.id).collect();
        assert_eq!(station_after.len(), 2);

        app.play_next(vec![song("u1", 180_000)]);
        assert_eq!(
            spy.prefetched.lock().unwrap().last().cloned(),
            Some(vec!["u1".to_string(), station_after[0].clone()]),
            "Play Next on a track station must update prebuffer immediately"
        );

        app.play_last(vec![song("u2", 180_000)]);
        assert_eq!(
            spy.prefetched.lock().unwrap().last().cloned(),
            Some(vec!["u1".to_string(), "u2".to_string()]),
            "Play Last on a track station must insert after prior user-queued songs and update prebuffer"
        );

        app.play_next(vec![song("u3", 180_000)]);
        assert_eq!(
            spy.prefetched.lock().unwrap().last().cloned(),
            Some(vec!["u3".to_string(), "u1".to_string()]),
        );

        // Shuffle, Repeat, and direct jump stay disabled on track stations.
        app.toggle_shuffle();
        app.cycle_repeat();
        app.jump_upcoming(0);
        assert!(!app.queue.shuffle());
        assert_eq!(app.repeat(), Repeat::Off);
        assert_eq!(app.now.as_ref().unwrap().id, current_id);

        // Advancing plays [u3, u1, u2] and transitions back into station tracks.
        for expected in ["u3", "u1", "u2", station_after[0].as_str()] {
            app.next();
            assert_eq!(app.now.as_ref().unwrap().id, expected);
            assert!(app.queue.is_track_station());
        }

        // Clear queue on a track station clears only the user-queued slice, leaving station tracks.
        app.play_next(vec![song("u4", 180_000)]);
        app.play_last(vec![song("u5", 180_000)]);
        assert_eq!(app.queue.station_user_queued(), 2);
        let station_before = app.queue.station_remaining();
        app.clear_queue();
        assert_eq!(app.queue.station_user_queued(), 0);
        assert_eq!(app.queue.station_remaining(), station_before);
        assert!(app.queue.is_track_station());

        // Clicking a live stream station shows a toast and leaves current playback undisturbed.
        let now_before = app.now.clone();
        app.play_station("ra.am1");
        assert!(app.queue.is_track_station());
        assert_eq!(app.now, now_before);
        assert_eq!(
            app.toast.as_ref().map(|t| t.text.as_str()),
            Some(crate::station::LIVE_NOTICE)
        );
    }

    #[derive(Default)]
    struct TransitionSpyPlayback {
        inner: lyra_core::mock::MockPlayback,
        play_calls: std::sync::Mutex<Vec<String>>,
        stop_calls: std::sync::atomic::AtomicUsize,
        prefetched: std::sync::Mutex<Vec<Vec<String>>>,
    }

    impl lyra_core::Playback for TransitionSpyPlayback {
        fn play(
            &self,
            track: &Track,
            pref: lyra_core::PlaybackPref,
            start_ms: u64,
        ) -> lyra_core::Result<StreamQuality> {
            self.play_calls.lock().unwrap().push(track.id.clone());
            self.inner.play(track, pref, start_ms)
        }
        fn pause(&self) -> lyra_core::Result<()> {
            self.inner.pause()
        }
        fn resume(&self) -> lyra_core::Result<()> {
            self.inner.resume()
        }
        fn stop(&self) -> lyra_core::Result<()> {
            self.stop_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.stop()
        }
        fn seek(&self, ms: u64) -> lyra_core::Result<()> {
            self.inner.seek(ms)
        }
        fn set_volume(&self, vol: u8) -> lyra_core::Result<()> {
            self.inner.set_volume(vol)
        }
        fn status(&self) -> lyra_core::Result<PlayerStatus> {
            self.inner.status()
        }
        fn prefetch(
            &self,
            upcoming: &[Track],
            pref: lyra_core::PlaybackPref,
        ) -> lyra_core::Result<()> {
            self.prefetched
                .lock()
                .unwrap()
                .push(upcoming.iter().map(|t| t.id.clone()).collect());
            self.inner.prefetch(upcoming, pref)
        }
        fn lossless_status(&self) -> lyra_core::Result<lyra_core::LosslessStatus> {
            self.inner.lossless_status()
        }
        fn drm_sign_in(&self, a: &str, p: &str) -> lyra_core::Result<lyra_core::DrmAuthStep> {
            self.inner.drm_sign_in(a, p)
        }
        fn drm_submit_code(&self, c: &str) -> lyra_core::Result<lyra_core::DrmAuthStep> {
            self.inner.drm_submit_code(c)
        }
        fn drm_sign_out(&self) -> lyra_core::Result<()> {
            self.inner.drm_sign_out()
        }
        fn set_credentials(&self, c: &lyra_core::Credentials) -> lyra_core::Result<()> {
            self.inner.set_credentials(c)
        }
    }

    #[test]
    fn repeat_one_passes_empty_prefetch_and_never_lets_next_track_hijack_or_loop() {
        let spy = std::sync::Arc::new(TransitionSpyPlayback::default());
        let mut app = Lyra::new(Backend::with_playback(spy.clone()), Saved::default());
        app.sync = true;
        app.autoplay = false;

        app.play_tracks(
            vec![song("a", 180_000), song("b", 200_000)],
            Start::Track(0),
        );
        assert_eq!(
            spy.prefetched.lock().unwrap().last().cloned(),
            Some(vec!["b".to_string()])
        );

        // Turn on Repeat One: prefetch must immediately clear to empty (`&[]`).
        app.cycle_repeat();
        app.cycle_repeat();
        assert_eq!(app.repeat(), Repeat::One);
        assert_eq!(
            spy.prefetched.lock().unwrap().last().cloned(),
            Some(Vec::<String>::new()),
            "Repeat One must send an empty prefetch slice so B never plays seamlessly"
        );

        // Natural end replays A cleanly and keeps prefetch empty.
        let seq = app.play_seq;
        assert!(app.on_status(seq, Ok(ended(180_000))));
        assert_eq!(app.now.as_ref().unwrap().id, "a");
        assert_eq!(app.queue.current().unwrap().id, "a");
        assert_eq!(
            spy.play_calls.lock().unwrap().as_slice(),
            &["a".to_string(), "a".to_string()]
        );
        assert_eq!(
            spy.prefetched.lock().unwrap().last().cloned(),
            Some(Vec::<String>::new())
        );

        // Even if Repeat One was enabled AFTER B was already prefetched and the engine
        // already flipped to B before `&[]` arrived, on_status must force play(A) instead
        // of leaving B playing or entering an infinite 1s re-accept loop!
        let mut app2 = Lyra::new(Backend::with_playback(spy.clone()), Saved::default());
        app2.sync = true;
        app2.autoplay = false;
        spy.play_calls.lock().unwrap().clear();
        app2.play_tracks(
            vec![song("a", 180_000), song("b", 200_000)],
            Start::Track(0),
        );
        app2.cycle_repeat();
        app2.cycle_repeat();
        assert_eq!(app2.repeat(), Repeat::One);
        let old_seq = app2.play_seq;
        let engine_jumped_to_b = PlayerStatus {
            state: PlayerState::Playing,
            position: Duration::from_millis(200),
            duration: Duration::from_millis(200_000),
            track_id: Some("b".into()),
            transition_seq: 1,
            ..Default::default()
        };
        assert!(app2.on_status(old_seq, Ok(engine_jumped_to_b.clone())));
        assert_eq!(app2.now.as_ref().unwrap().id, "a");
        assert_ne!(
            app2.play_seq, old_seq,
            "forced replay of A must bump play_seq"
        );
        assert_eq!(
            spy.play_calls.lock().unwrap().as_slice(),
            &["a".to_string(), "a".to_string()]
        );
        // Any late poll from the old session is dropped cleanly.
        assert!(!app2.on_status(old_seq, Ok(engine_jumped_to_b)));
    }

    #[test]
    fn consecutive_identical_track_ids_advance_cleanly_to_following_track() {
        let spy = std::sync::Arc::new(TransitionSpyPlayback::default());
        let mut app = Lyra::new(Backend::with_playback(spy.clone()), Saved::default());
        app.sync = true;
        app.autoplay = false;

        // Queue [A, A, B]: on index 0 (A), next is also A -> prefetch must be empty.
        app.play_tracks(
            vec![song("a", 180_000), song("a", 180_000), song("b", 210_000)],
            Start::Track(0),
        );
        assert_eq!(
            spy.prefetched.lock().unwrap().last().cloned(),
            Some(Vec::<String>::new()),
            "consecutive identical track IDs must send empty prefetch"
        );

        // First A ends -> advances to second A and NOW prefetches [B].
        assert!(app.on_status(app.play_seq, Ok(ended(180_000))));
        assert_eq!(app.now.as_ref().unwrap().id, "a");
        assert_eq!(app.queue.remaining(), 1);
        assert_eq!(
            spy.prefetched.lock().unwrap().last().cloned(),
            Some(vec!["b".to_string()])
        );

        // Second A transitions seamlessly to B -> advances cleanly to B!
        let to_b = PlayerStatus {
            state: PlayerState::Playing,
            position: Duration::from_millis(120),
            duration: Duration::from_millis(210_000),
            track_id: Some("b".into()),
            transition_seq: 1,
            ..Default::default()
        };
        assert!(app.on_status(app.play_seq, Ok(to_b)));
        assert_eq!(app.now.as_ref().unwrap().id, "b");
        assert_eq!(app.queue.remaining(), 0);

        // Also verify transition_seq establishes its baseline on the first Playing poll
        // (even when the engine counter is already > 0 from prior session transitions) and
        // detects a genuine engine-reported A -> A advance only when the counter subsequently rises.
        let mut app2 = Lyra::new(Backend::with_playback(spy.clone()), Saved::default());
        app2.sync = true;
        app2.autoplay = false;
        app2.play_tracks(
            vec![song("a", 180_000), song("a", 180_000), song("b", 210_000)],
            Start::Track(0),
        );
        assert_eq!(app2.queue.remaining(), 2);
        // First Playing poll arrives with a non-zero engine counter (e.g. 3 from earlier plays):
        // must establish baseline without skipping the second A!
        let baseline_a = PlayerStatus {
            state: PlayerState::Playing,
            position: Duration::from_millis(100),
            duration: Duration::from_millis(180_000),
            track_id: Some("a".into()),
            transition_seq: 3,
            ..Default::default()
        };
        app2.on_status(app2.play_seq, Ok(baseline_a));
        assert_eq!(
            app2.queue.remaining(),
            2,
            "first poll with non-zero transition_seq must establish baseline, not advance"
        );
        // Next poll advances transition_seq from 3 -> 4: genuine A -> A seamless transition!
        let a_to_a = PlayerStatus {
            state: PlayerState::Playing,
            position: Duration::from_millis(100),
            duration: Duration::from_millis(180_000),
            track_id: Some("a".into()),
            transition_seq: 4,
            ..Default::default()
        };
        assert!(app2.on_status(app2.play_seq, Ok(a_to_a.clone())));
        assert_eq!(app2.queue.remaining(), 1);
        // Repeating the same transition_seq must NOT advance a second time!
        app2.on_status(app2.play_seq, Ok(a_to_a));
        assert_eq!(app2.queue.remaining(), 1);
    }

    #[test]
    fn late_queue_edit_before_transition_adopts_or_restarts_without_desync() {
        let spy = std::sync::Arc::new(TransitionSpyPlayback::default());
        let mut app = Lyra::new(Backend::with_playback(spy.clone()), Saved::default());
        app.sync = true;
        app.autoplay = false;

        // Case 1: Play Next [X] after engine already committed to prefetched B.
        // Adopting B keeps UI in sync with B and preserves X right after B!
        app.play_tracks(
            vec![song("a", 180_000), song("b", 200_000), song("c", 190_000)],
            Start::Track(0),
        );
        app.play_next(vec![song("x", 170_000)]);
        assert_eq!(
            app.queue
                .upcoming(3)
                .into_iter()
                .map(|t| t.id)
                .collect::<Vec<_>>(),
            vec!["x", "b", "c"]
        );
        let plays_before = spy.play_calls.lock().unwrap().len();
        let engine_on_b = PlayerStatus {
            state: PlayerState::Playing,
            position: Duration::from_millis(250),
            duration: Duration::from_millis(200_000),
            track_id: Some("b".into()),
            transition_seq: 1,
            ..Default::default()
        };
        assert!(app.on_status(app.play_seq, Ok(engine_on_b)));
        assert_eq!(app.now.as_ref().unwrap().id, "b");
        assert_eq!(app.queue.current().unwrap().id, "b");
        assert_eq!(
            spy.play_calls.lock().unwrap().len(),
            plays_before,
            "adopting queued B must not restart the stream"
        );
        assert_eq!(
            app.queue
                .upcoming(2)
                .into_iter()
                .map(|t| t.id)
                .collect::<Vec<_>>(),
            vec!["x", "c"],
            "Play Next track X must remain next after adopted B"
        );

        // Case 2: Remove B after engine already committed to prefetched B -> forces play(C).
        spy.play_calls.lock().unwrap().clear();
        app.play_tracks(
            vec![song("a", 180_000), song("b", 200_000), song("c", 190_000)],
            Start::Track(0),
        );
        app.edit_queue(0, "b", QueueEdit::Remove);
        assert_eq!(
            app.queue
                .upcoming(2)
                .into_iter()
                .map(|t| t.id)
                .collect::<Vec<_>>(),
            vec!["c"]
        );
        let engine_on_removed_b = PlayerStatus {
            state: PlayerState::Playing,
            position: Duration::from_millis(300),
            duration: Duration::from_millis(200_000),
            track_id: Some("b".into()),
            ..Default::default()
        };
        assert!(app.on_status(app.play_seq, Ok(engine_on_removed_b)));
        assert_eq!(app.now.as_ref().unwrap().id, "c");
        assert_eq!(app.queue.current().unwrap().id, "c");
        assert_eq!(
            spy.play_calls.lock().unwrap().as_slice(),
            &["a".to_string(), "c".to_string()]
        );

        // Case 3: Clear queue after engine already committed to B -> stops runaway B cleanly.
        let stops_before = spy.stop_calls.load(std::sync::atomic::Ordering::SeqCst);
        app.play_tracks(
            vec![song("a", 180_000), song("b", 200_000)],
            Start::Track(0),
        );
        app.clear_queue();
        let engine_on_cleared_b = PlayerStatus {
            state: PlayerState::Playing,
            position: Duration::from_millis(150),
            duration: Duration::from_millis(200_000),
            track_id: Some("b".into()),
            ..Default::default()
        };
        assert!(app.on_status(app.play_seq, Ok(engine_on_cleared_b)));
        assert_eq!(app.status.state, PlayerState::Ended);
        assert_eq!(
            spy.stop_calls.load(std::sync::atomic::Ordering::SeqCst),
            stops_before + 1
        );
    }
}
