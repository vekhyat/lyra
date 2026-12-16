//! Playback transport, queue controls, status polling, and frame ticks.

use std::time::Duration;

use lyra_core::{Item, PlayerState, PlayerStatus, QualityPref, StreamQuality, Track};
use rune::Tx;

use super::{LibTab, Load, Lyra, Page, Panel, PendingPlay};
use crate::queue::Repeat;

/// Status polls that fail in a row before the transport is shown as stopped.
const STATUS_FAILURES: u8 = 3;

impl Lyra {
    // ── Playback ────────────────────────────────────────────────────────────

    pub fn play_tracks(&mut self, tracks: Vec<Track>, start: usize, shuffle: bool) {
        self.pending_play = None;
        self.note_search_in_use();
        self.leave_station();
        self.replace_queue(tracks, start, shuffle);
    }

    pub(super) fn replace_queue(&mut self, tracks: Vec<Track>, start: usize, shuffle: bool) {
        if tracks.is_empty() {
            return;
        }
        self.reset_recommendations();
        let repeat = self.queue.repeat;
        self.queue.set(tracks, start, shuffle);
        self.queue.repeat = repeat;
        self.start_current(0);
    }

    /// Plays an album, loading it first when its tracks are not here yet (a card's play
    /// button or context menu on a shelf the user has not opened).
    pub fn play_album(&mut self, id: &str, start: usize, shuffle: bool) {
        if let Some(a) = self.albums.get(id).and_then(Load::ready) {
            let tracks = a.tracks.clone();
            self.play_tracks(tracks, start, shuffle);
            return;
        }
        self.pending_play = Some(PendingPlay::Album {
            id: id.to_string(),
            start,
            shuffle,
        });
        self.load_album(id);
    }

    /// Plays a playlist, loading it first when its tracks are not here yet.
    pub fn play_playlist(&mut self, id: &str, start: usize, shuffle: bool) {
        if let Some(p) = self.playlists.get(id).and_then(Load::ready) {
            let tracks = p.tracks.clone();
            self.play_tracks(tracks, start, shuffle);
            return;
        }
        self.pending_play = Some(PendingPlay::Playlist {
            id: id.to_string(),
            start,
            shuffle,
        });
        self.load_playlist(id);
    }

    /// Starts a waiting play request once its album or playlist has finished loading.
    /// A failed load drops the request.
    pub(super) fn resume_pending_play(&mut self) {
        let ready = match &self.pending_play {
            Some(PendingPlay::Album { id, .. }) => match self.albums.get(id) {
                Some(Load::Ready(_)) => true,
                Some(Load::Loading) => return,
                _ => false,
            },
            Some(PendingPlay::Playlist { id, .. }) => match self.playlists.get(id) {
                Some(Load::Ready(_)) => true,
                Some(Load::Loading) => return,
                _ => false,
            },
            None => return,
        };
        let Some(pending) = self.pending_play.take() else {
            return;
        };
        if !ready {
            return;
        }
        match pending {
            PendingPlay::Album { id, start, shuffle } => self.play_album(&id, start, shuffle),
            PendingPlay::Playlist { id, start, shuffle } => self.play_playlist(&id, start, shuffle),
        }
    }

    /// Queues `tracks` after the current song (or plays them when nothing is queued).
    pub fn play_next(&mut self, tracks: Vec<Track>) {
        if self.station.is_some() {
            return;
        }
        if self.queue.current().is_none() {
            return self.play_tracks(tracks, 0, false);
        }
        self.queue.play_next(tracks);
        self.refill_recommendations();
        self.prefetch();
    }

    /// Queues `tracks` at the end (or plays them when nothing is queued).
    pub fn play_last(&mut self, tracks: Vec<Track>) {
        if self.station.is_some() {
            return;
        }
        if self.queue.current().is_none() {
            return self.play_tracks(tracks, 0, false);
        }
        self.queue.play_last(tracks);
        self.refill_recommendations();
        self.prefetch();
    }

    /// Plays the queue's current track from `start_ms`.
    pub(super) fn start_current(&mut self, start_ms: u64) {
        let Some(track) = self.queue.current().cloned() else {
            return;
        };
        self.lossless_upgrade_pending = !self.lossless_active()
            && !matches!(self.pref, QualityPref::High)
            && (self.settings.restore_since.is_some()
                || matches!(self.settings.lossless, Load::Loading | Load::Idle));
        self.play_seq += 1;
        let seq = self.play_seq;
        self.status_failures = 0;
        self.ended_handled = false;
        self.status = PlayerStatus {
            state: PlayerState::Loading,
            position: Duration::from_millis(start_ms),
            duration: Duration::from_millis(track.duration_ms),
            quality: None,
        };
        self.progress
            .sync(start_ms as f64, track.duration_ms as f64, false, self.clock);
        self.lyric_line = None;
        self.lyric_glide = None;
        self.lyric_hand.clear();
        self.lyric_was_held = false;
        self.lyric_scroll_pending = true;
        self.now = Some(track.clone());
        let pref = self.pref;
        let playing = track.clone();
        let volume = (self.volume * 100.0).round() as u8;
        self.spawn(
            "play",
            move |be| {
                let _ = be.playback.set_volume(volume);
                be.playback.play(&playing, pref, start_ms)
            },
            move |s, r| s.finish_play(seq, start_ms, r),
        );
        self.want_art(track.artwork.as_ref(), crate::art::LARGE);
        self.load_lyrics(&track.id);
        self.maybe_notify_track(&track);
        self.sync_mpris();
        self.refill_recommendations();
    }

    /// Applies the answer from `play()`. A pause or seek that landed while the session was
    /// opening must win: otherwise the song starts at the old spot after the user already
    /// paused or scrubbed.
    fn finish_play(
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
                if moved {
                    self.progress.pin_seek(at);
                    let ms = at.max(0.0) as u64;
                    self.spawn("seek", move |be| be.playback.seek(ms), |_, _| false);
                }
                if paused {
                    self.spawn("pause", |be| be.playback.pause(), |_, _| false);
                } else if !moved {
                    // FairPlay became ready while this AAC session was opening.
                    self.maybe_upgrade_to_lossless();
                }
            }
            Err(e) => {
                self.note_session_error(&e);
                log::warn!("play failed: {e}");
                self.show_toast(e.to_string());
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
                self.status.state = PlayerState::Paused;
                let pos = self.progress.position_ms(self.clock);
                self.progress
                    .sync(pos, self.progress.duration_ms(), false, self.clock);
                self.spawn("pause", |be| be.playback.pause(), |_, _| false);
                self.sync_mpris();
            }
            PlayerState::Paused => {
                self.status.state = PlayerState::Playing;
                let pos = self.progress.position_ms(self.clock);
                self.progress
                    .sync(pos, self.progress.duration_ms(), true, self.clock);
                self.spawn("resume", |be| be.playback.resume(), |_, _| false);
                self.sync_mpris();
            }
            PlayerState::Ended => {
                let pos = self.progress.position_ms(self.clock);
                let d = self.progress.duration_ms();
                // Scrubbing back from the end and pressing play should resume there, not restart.
                if d > 0.0 && pos + 50.0 < d {
                    self.start_current(pos as u64);
                } else {
                    self.start_current(0);
                }
            }
            PlayerState::Idle | PlayerState::Error => {
                if self.stream_hold() {
                    return;
                }
                if self.queue.current().is_some() {
                    self.start_current(0);
                } else if let Some(Load::Ready(shelves)) = Some(&self.home)
                    && let Some(Item::Album(a)) = shelves
                        .iter()
                        .flat_map(|s| s.items.iter())
                        .find(|i| matches!(i, Item::Album(_)))
                {
                    let id = a.id.clone();
                    self.play_album(&id, 0, false);
                }
            }
        }
    }

    pub fn next(&mut self) {
        if self.stream_hold() {
            return;
        }
        if self.queue.next().is_some() {
            self.start_current(0);
            self.maybe_refill_station();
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
            self.start_current(0);
        } else if self.progress.position_ms(self.clock) > 0.0 {
            // First song, or repeat does not wrap: restart in place. Reopening the session
            // flashes Loading for the song that is already on screen.
            self.seek_ms(0.0);
        }
    }

    pub fn jump_upcoming(&mut self, k: usize) {
        if self.station.is_some() {
            return;
        }
        if self.queue.jump_upcoming(k).is_some() {
            self.start_current(0);
        }
    }

    pub fn seek_ms(&mut self, ms: f64) {
        if self.now.is_none() || self.stream_hold() {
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
        self.status.position = Duration::from_millis(ms as u64);
        self.progress.sync(ms, d, playing, self.clock);
        self.progress.pin_seek(ms);
        self.ended_handled = false;
        self.lyric_glide = None;
        self.lyric_line = self.lyric_index(ms);
        self.lyric_fill_ms = self.lyric_fill(ms, false).0;
        self.lyric_scroll_pending = true;
        let seek_to = ms as u64;
        self.spawn("seek", move |be| be.playback.seek(seek_to), |_, _| false);
        if resume_from_end {
            self.spawn("resume", |be| be.playback.resume(), |_, _| false);
        }
        self.sync_mpris();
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

    pub fn set_volume(&mut self, v: f32) {
        self.volume = v.clamp(0.0, 1.0);
        let vol = (self.volume * 100.0).round() as u8;
        self.spawn(
            "volume",
            move |be| be.playback.set_volume(vol),
            |_, _| false,
        );
        self.sync_mpris();
    }

    pub fn stop_playback(&mut self) {
        // Drop in-flight status and play callbacks so Stop cannot be undone by a late poll.
        self.play_seq += 1;
        self.status_failures = 0;
        self.status.state = PlayerState::Idle;
        self.status.position = Duration::ZERO;
        self.progress
            .sync(0.0, self.progress.duration_ms(), false, self.clock);
        self.ended_handled = false;
        self.spawn("stop", |be| be.playback.stop(), |_, _| false);
        self.sync_mpris();
    }

    pub fn toggle_shuffle(&mut self) {
        if self.station.is_some() {
            return;
        }
        let on = !self.queue.shuffle;
        self.reset_recommendations();
        self.queue.set_shuffle(on);
        self.refill_recommendations();
        self.prefetch();
        self.sync_mpris();
    }

    pub fn cycle_repeat(&mut self) {
        if self.station.is_some() {
            return;
        }
        self.reset_recommendations();
        self.queue.repeat = self.queue.repeat.cycle();
        self.refill_recommendations();
        self.prefetch();
        self.sync_mpris();
    }

    pub fn repeat(&self) -> Repeat {
        self.queue.repeat
    }

    pub(super) fn prefetch(&mut self) {
        let upcoming = self.queue.upcoming(2);
        if upcoming.is_empty() {
            return;
        }
        let pref = self.pref;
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
            let interval = match self.status.state {
                PlayerState::Loading => 0.25,
                PlayerState::Playing if !self.be.mock => 0.5,
                PlayerState::Playing => 0.25,
                _ => 1.0,
            };
            if !self.sync && !self.status_in_flight && t - self.last_status >= interval {
                self.last_status = t;
                self.status_in_flight = true;
                let seq = self.play_seq;
                self.spawn(
                    "status",
                    |be| be.playback.status(),
                    move |s, r| s.on_status(seq, r),
                );
            }
            self.progress.tick_text(t);
            if !self.lyrics_on_screen() {
                // Hidden line changes need no view commits. Recompute from the
                // current playhead when the lyrics panel opens again.
                self.lyric_line = None;
                self.lyric_glide = None;
                self.lyric_fill_ms = None;
                if self.is_playing() {
                    tx.wake_after(Duration::from_millis(250));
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
            let playing = self.status.state == PlayerState::Playing;
            changed |= self.update_lyric_glide(pos, playing, tx);
            let held = self.lyric_hand.held(t);
            let release = self.lyric_was_held && !held;
            self.lyric_was_held = held;
            if held {
                tx.wake_after(Duration::from_millis(200));
            } else if release || self.lyric_scroll_pending {
                self.follow_lyrics(tx);
            }
            let (fill, wake) = self.lyric_fill(pos, playing);
            if fill != self.lyric_fill_ms {
                self.lyric_fill_ms = fill;
                changed = true;
            }
            if playing || self.status.state == PlayerState::Loading {
                tx.wake_after(wake.unwrap_or(Duration::from_millis(250)));
            }
        }
        changed
    }

    fn on_status(&mut self, seq: u64, r: lyra_core::Result<PlayerStatus>) -> bool {
        self.status_in_flight = false;
        if seq != self.play_seq {
            return false;
        }
        let st = match r {
            Ok(st) => {
                self.status_failures = 0;
                st
            }
            Err(err @ lyra_core::Error::DownloadKey) => {
                if self.status.state == PlayerState::Error {
                    return false;
                }
                let at = self.progress.position_ms(self.clock);
                self.progress
                    .sync(at, self.progress.duration_ms(), false, self.clock);
                self.status.state = PlayerState::Error;
                self.show_toast(err.to_string());
                self.sync_mpris();
                return true;
            }
            Err(err) => {
                self.note_session_error(&err);
                self.status_failures = self.status_failures.saturating_add(1);
                if self.status_failures < STATUS_FAILURES {
                    return false;
                }
                log::warn!("playback status failed: {err}");
                if self.status.state == PlayerState::Error {
                    return false;
                }
                let pos = self.progress.position_ms(self.clock);
                self.progress
                    .sync(pos, self.progress.duration_ms(), false, self.clock);
                self.status.state = PlayerState::Error;
                self.sync_mpris();
                return true;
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
        let mut changed = st.state != self.status.state;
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
        let ended = st.state == PlayerState::Ended;
        self.status = st;
        self.sync_mpris();
        if ended && !self.ended_handled {
            self.ended_handled = true;
            if self.queue.on_ended().is_some() {
                self.start_current(0);
                self.maybe_refill_station();
            } else {
                self.wait_for_recommendations();
            }
            return true;
        }
        changed
    }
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
        app.albums.clear();
        app.play_album("album-0", 0, false);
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
    fn a_later_play_replaces_a_waiting_card_play() {
        let mut app = player();
        app.pending_play = Some(PendingPlay::Album {
            id: "album-0".into(),
            start: 0,
            shuffle: false,
        });
        app.play_tracks(vec![song("a", 1000)], 0, false);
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

    fn ended(dur: u64) -> PlayerStatus {
        PlayerStatus {
            state: PlayerState::Ended,
            position: Duration::from_millis(dur),
            duration: Duration::from_millis(dur),
            quality: None,
        }
    }

    #[test]
    fn natural_end_advances_and_repeat_one_replays() {
        let mut app = player();
        app.play_tracks(vec![song("a", 180_000), song("b", 180_000)], 0, false);
        app.on_status(app.play_seq, Ok(ended(180_000)));
        assert_eq!(app.now.as_ref().unwrap().id, "b");

        let mut app = player();
        app.play_tracks(vec![song("a", 180_000), song("b", 180_000)], 0, false);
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
            2,
            false,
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
        app.play_tracks(vec![song("a", 180_000), song("b", 180_000)], 0, false);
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
        app.play_tracks(vec![song("a", 180_000), song("b", 180_000)], 1, false);
        app.clock = 1.0;
        app.progress.sync(1_000.0, 180_000.0, true, app.clock);
        app.prev();
        assert_eq!(app.now.as_ref().unwrap().id, "a");
    }

    #[test]
    fn scrubbing_back_from_the_end_resumes_there() {
        let mut app = player();
        app.play_tracks(vec![song("a", 180_000)], 0, false);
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
        app.play_tracks(vec![song("a", 180_000), song("b", 180_000)], 0, false);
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
        app.play_tracks(vec![song("a", 180_000), song("b", 180_000)], 0, false);
        let seq = app.play_seq;
        app.stop_playback();
        app.on_status(
            seq,
            Ok(PlayerStatus {
                state: PlayerState::Playing,
                position: Duration::from_secs(3),
                duration: Duration::from_secs(180),
                quality: None,
            }),
        );
        assert_eq!(app.status.state, PlayerState::Idle);
        app.on_status(seq, Ok(ended(180_000)));
        assert_eq!(app.now.as_ref().unwrap().id, "a");
        assert_eq!(app.status.state, PlayerState::Idle);
    }

    #[test]
    fn volume_nudge_clamps_and_go_to_current_opens_the_album_row() {
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        s.volume = 0.98;
        s.nudge_volume(0.05);
        assert!((s.volume - 1.0).abs() < f32::EPSILON);
        s.nudge_volume(-0.25);
        assert!((s.volume - 0.75).abs() < 0.001);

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
        app.play_tracks(vec![song("a", 180_000)], 0, false);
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
        app.play_tracks(vec![song("a", 180_000)], 0, false);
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
        app.play_tracks(vec![song("a", 180_000), song("b", 180_000)], 0, false);
        app.toggle_play();
        assert_eq!(app.status.state, PlayerState::Paused);
        app.seek_ms(180_000.0);
        let st = app.be.playback.status().unwrap();
        assert_eq!(
            st.state,
            PlayerState::Paused,
            "scrubbing to the end while paused ended the transport"
        );
        app.on_status(
            app.play_seq,
            Ok(PlayerStatus {
                state: PlayerState::Ended,
                position: Duration::from_millis(180_000),
                duration: Duration::from_millis(180_000),
                quality: None,
            }),
        );
        assert_eq!(app.now.as_ref().unwrap().id, "a");
        assert_eq!(app.status.state, PlayerState::Paused);
    }

    #[test]
    fn repeated_status_failures_stop_the_transport() {
        let mut app = player();
        app.play_tracks(vec![song("a", 180_000)], 0, false);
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
                quality: None,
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
}
