//! Desktop integration: MPRIS2, MiniPlayer windowing, system tray, and notifications.

use std::time::Duration;

use lyra_core::Track;
use rune::{AppHandle, Tx, WindowHandle};

use super::{Lyra, Panel, PendingPlay, WindowFrame};
use crate::notify::{format_window_title, notice_for, should_notify, window_title_matches};
use crate::tray::TrayController;
use crate::ui::mini::MiniStyle;

impl Lyra {
    // ── MPRIS2 ──────────────────────────────────────────────────────────────

    pub fn start_mpris(&mut self, handle: AppHandle<Lyra>) {
        let cb = handle.clone();
        if let Err(e) = rune::task::spawn("mpris-init", move || {
            match lyra_mpris::Mpris::start(move |cmd| match cmd {
                lyra_mpris::Command::Raise => cb.open(),
                lyra_mpris::Command::Quit => cb.quit(),
                other => cb.update(move |s, tx| {
                    s.handle_mpris(other);
                    if s.prefs_save_at.is_some() {
                        tx.wake_after(Duration::from_millis(650));
                    }
                }),
            }) {
                Ok(mpris) => handle.update_if(move |s, _| {
                    s.mpris = Some(mpris);
                    s.sync_mpris();
                    false
                }),
                Err(e) => log::warn!("MPRIS unavailable: {e}"),
            }
        }) {
            log::warn!("failed to spawn MPRIS startup: {e}");
        }
    }

    pub fn handle_mpris(&mut self, cmd: lyra_mpris::Command) {
        match cmd {
            lyra_mpris::Command::Play => {
                if !self.is_playing() {
                    self.toggle_play();
                }
            }
            lyra_mpris::Command::Pause => {
                if self.is_playing() {
                    self.toggle_play();
                }
            }
            lyra_mpris::Command::PlayPause => self.toggle_play(),
            lyra_mpris::Command::Stop => self.stop_playback(),
            lyra_mpris::Command::Next => self.next(),
            lyra_mpris::Command::Previous => self.prev(),
            lyra_mpris::Command::Seek(offset_us) => self.seek_by(offset_us as f64 / 1000.0),
            lyra_mpris::Command::SetPosition(pos) => self.seek_ms(pos.as_secs_f64() * 1000.0),
            lyra_mpris::Command::SetVolume(vol) => {
                self.set_volume(vol as f32);
                self.save_soon();
                self.dirty = true;
            }
            lyra_mpris::Command::PlayTrack(id) => self.play_tracks_from_control(vec![id], 0),
            lyra_mpris::Command::PlayTracks { track_ids, start } => {
                self.play_tracks_from_control(track_ids, start);
            }
            lyra_mpris::Command::Raise | lyra_mpris::Command::Quit => {}
        }
    }

    fn find_cached_track(&self, id: &str) -> Option<Track> {
        if let Some(now) = &self.now
            && now.id == id
        {
            return Some(now.clone());
        }
        if let Some(songs) = self.lib_songs.ready()
            && let Some(t) = songs
                .iter()
                .find(|t| t.id == id || t.cloud_id.as_deref() == Some(id))
        {
            return Some(t.clone());
        }
        if let Some(res) = self.results.ready()
            && let Some(t) = res.songs.iter().find(|t| t.id == id)
        {
            return Some(t.clone());
        }
        for album in self.albums.values().filter_map(super::Load::ready) {
            if let Some(t) = album.tracks.iter().find(|t| t.id == id) {
                return Some(t.clone());
            }
        }
        for playlist in self.playlists.values().filter_map(super::Load::ready) {
            if let Some(t) = playlist.tracks.iter().find(|t| t.id == id) {
                return Some(t.clone());
            }
        }
        None
    }

    /// Marks songs being looked up as what plays next. A newer choice or Stop replaces the mark.
    fn await_remote(&mut self) -> u64 {
        self.station_seq = self.station_seq.wrapping_add(1);
        self.pending_play = Some(PendingPlay::Remote(self.station_seq));
        self.station_seq
    }

    fn is_awaiting(&self, request: u64) -> bool {
        matches!(self.pending_play, Some(PendingPlay::Remote(n)) if n == request)
    }

    pub(super) fn play_tracks_from_control(&mut self, mut ids: Vec<String>, start: usize) {
        for id in &mut ids {
            *id = id.trim().to_string();
        }
        if ids.iter().all(String::is_empty) {
            return;
        }
        let mut found: Vec<Option<Track>> =
            ids.iter().map(|id| self.find_cached_track(id)).collect();
        if self.offline_mode || found.iter().all(Option::is_some) {
            self.play_found(found, start);
            return;
        }
        let request = self.await_remote();
        self.spawn(
            "control-play-tracks",
            move |be| {
                let missing: Vec<&str> = std::iter::zip(&ids, &found)
                    .filter(|(id, track)| track.is_none() && !id.is_empty())
                    .map(|(id, _)| id.as_str())
                    .collect();
                let songs = be.catalog.songs(&missing)?;
                for (id, track) in std::iter::zip(&ids, &mut found) {
                    if track.is_none() {
                        *track = songs
                            .iter()
                            .find(|t| t.id == *id || t.cloud_id.as_ref() == Some(id))
                            .cloned();
                    }
                }
                Ok(found)
            },
            move |s, res: lyra_core::Result<_>| {
                if !s.is_awaiting(request) {
                    return false;
                }
                s.pending_play = None;
                match res {
                    Ok(found) => s.play_found(found, start),
                    Err(e) => {
                        log::warn!("control PlayTracks failed: {e}");
                        s.show_error_toast(e.to_string());
                    }
                }
                true
            },
        );
    }

    /// Plays the songs that were found, from `start` or the first one found after it.
    fn play_found(&mut self, found: Vec<Option<Track>>, start: usize) {
        let before = found.iter().take(start).flatten().count();
        let tracks: Vec<Track> = found.into_iter().flatten().collect();
        if tracks.is_empty() {
            if self.offline_mode {
                self.show_info_toast("Turn off Offline Mode to play uncached songs.");
            } else {
                self.show_error_toast("No songs are available to play.");
            }
            return;
        }
        let at = before.min(tracks.len() - 1);
        self.play_tracks(tracks, crate::queue::Start::Track(at));
    }

    pub fn sync_mpris(&self) {
        let Some(mpris) = &self.mpris else { return };
        let mut status = self.status.clone();
        status.position =
            Duration::from_millis(self.progress.position_ms(self.clock).max(0.0) as u64);
        if status.duration.is_zero() {
            let dur = self.progress.duration_ms();
            if dur > 0.0 {
                status.duration = Duration::from_millis(dur as u64);
            }
        }
        if status.quality.is_none() {
            status.quality = self.quality.clone();
        }
        mpris.update(
            self.now.as_ref(),
            &status,
            f64::from(self.volume),
            self.queue.can_next(),
            self.queue.can_prev(),
        );
        let repeat = match self.queue.repeat() {
            crate::queue::Repeat::Off => lyra_mpris::RepeatMode::Off,
            crate::queue::Repeat::All => lyra_mpris::RepeatMode::All,
            crate::queue::Repeat::One => lyra_mpris::RepeatMode::One,
        };
        let upcoming = self.queue.upcoming_refs(50);
        mpris.update_control(self.queue.shuffle(), repeat, self.now.as_ref(), &upcoming);
    }

    // ── MiniPlayer, notifications, window title & system tray ───────────────

    pub fn set_window_handle(&mut self, wh: WindowHandle) {
        if self.mini.active && self.mini.on_top {
            wh.set_always_on_top(true);
        }
        self.window_handle = Some(wh);
    }

    pub fn toggle_miniplayer(&mut self, tx: &mut Tx) {
        let next = !self.mini.active;
        self.set_miniplayer(next, tx);
    }

    pub fn set_miniplayer(&mut self, active: bool, tx: &mut Tx) {
        if self.mini.active == active {
            return;
        }
        self.mini.active = active;
        self.menu = None;
        if active {
            self.fullscreen = false;
            self.sidebar_overlay = false;
            self.panel = Panel::None;
            self.duplicates = None;
            self.smart_playlist_editor = None;
            self.new_playlist = None;
            self.add_playlist = None;
            self.info_sheet = None;
            self.eq_open = false;
            self.eq_preset_menu_open = false;
            self.output_picker_open = false;
            self.quality_popover_open = false;
            self.lyrics_options_open = false;
            self.font_menu = None;
            self.playlist_menu = None;
            if tx.window_maximized() {
                tx.toggle_maximized();
            }
            tx.set_window_size_limits(Some(crate::ui::mini::MIN_SIZE), None);
            tx.resize_window(self.mini.target_size());
            if let Some(wh) = &self.window_handle {
                wh.set_always_on_top(self.mini.on_top);
            }
        } else {
            self.mini.panel = Panel::None;
            if let Some(wh) = &self.window_handle {
                wh.set_always_on_top(false);
            }
            tx.set_window_size_limits(Some((560.0, 520.0)), None);
            let scale = tx.scale().max(1.0);
            if let Some((x, y, w, h, maximized)) = self.window {
                let lw = (w as f32 / scale).max(560.0);
                let lh = (h as f32 / scale).max(520.0);
                tx.set_window_frame([x as f32 / scale, y as f32 / scale, lw, lh]);
                if maximized && !tx.window_maximized() {
                    tx.toggle_maximized();
                }
            } else {
                tx.resize_window((1440.0, 900.0));
            }
        }
        self.sync_tray();
        self.save_soon();
    }

    pub fn set_mini_style(&mut self, style: MiniStyle, tx: &mut Tx) {
        if self.mini.style == style {
            return;
        }
        self.mini.style = style;
        if self.mini.active {
            tx.resize_window(self.mini.target_size());
        }
        self.save_soon();
    }

    pub fn toggle_mini_on_top(&mut self) {
        self.mini.on_top = !self.mini.on_top;
        if self.mini.active
            && let Some(wh) = &self.window_handle
        {
            wh.set_always_on_top(self.mini.on_top);
        }
        self.save_soon();
    }

    pub fn toggle_mini_panel(&mut self, panel: Panel, tx: &mut Tx) {
        let next = if self.mini.panel == panel {
            Panel::None
        } else {
            panel
        };
        if self.mini.panel != next {
            self.mini.panel = next;
            if self.mini.active {
                tx.resize_window(self.mini.target_size());
            }
        }
    }

    pub fn start_tray(&mut self, handle: AppHandle<Lyra>) {
        let cb = handle.clone();
        if let Err(e) = rune::task::spawn("tray-init", move || {
            if let Some(tray) = TrayController::start(cb) {
                handle.update_if(move |s, _| {
                    s.tray = Some(tray);
                    s.sync_tray();
                    false
                });
            }
        }) {
            log::warn!("failed to spawn tray startup: {e}");
        }
    }

    pub fn sync_desktop(&mut self, tx: &mut Tx) {
        if !window_title_matches(&self.last_window_title, self.now.as_ref()) {
            let title = format_window_title(self.now.as_ref());
            self.last_window_title = title.clone();
            tx.set_title(title);
        }
        self.sync_tray();
        self.sync_keep_awake();
        self.sync_discord();
    }

    pub fn toggle_discord(&mut self) {
        self.discord_presence = !self.discord_presence;
        self.sync_discord();
        self.save_soon();
    }

    fn sync_discord(&mut self) {
        if !self.discord_presence || self.sync || self.be.mock {
            self.discord = Default::default();
            return;
        }
        let song = self.now.as_ref().filter(|_| {
            self.status.state == lyra_core::PlayerState::Playing && self.settings.creds.signed_in()
        });
        self.discord.sync(
            song,
            self.play_seq,
            (self.progress.position_ms(self.clock) / 1000.0) as u64,
            (self.progress.duration_ms() / 1000.0) as u64,
            &self.settings.creds.storefront,
        );
    }

    /// Holds automatic suspend off while a song plays. Runs once per frame from `poll`, after every
    /// state change of the turn, so a song ending and the next one starting keep one hold.
    /// Headless renders never take one.
    pub(super) fn sync_keep_awake(&mut self) {
        let want = !self.sync && crate::keep_awake::wants_awake(self.status.state);
        self.keep_awake.set(want);
    }

    pub(super) fn sync_tray(&mut self) {
        let Some(tray) = self.tray.as_mut() else {
            return;
        };
        let playing = matches!(
            self.status.state,
            lyra_core::PlayerState::Playing | lyra_core::PlayerState::Loading
        );
        let title = self.now.as_ref().map_or("", |t| t.title.as_str());
        let artist = self.now.as_ref().map_or("", |t| t.artist.as_str());
        tray.sync_parts(
            title,
            artist,
            playing,
            self.now.is_some(),
            self.queue.can_next(),
            self.mini.active,
        );
    }

    pub(super) fn maybe_notify_track(&mut self, track: &Track) {
        if !should_notify(
            self.notifications,
            self.window_focused,
            self.sync,
            self.last_notified_track.as_deref(),
            track,
        ) {
            return;
        }
        self.last_notified_track = Some(track.id.clone());
        self.notifier.send(&self.be, notice_for(track));
    }
}

// ── Window frame ────────────────────────────────────────────────────────────

/// How Lyra asks for its window frame when the window opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameLaunch {
    /// The session runs KDE Plasma, where Lyra draws Breeze's window buttons in its own frame.
    pub kde: bool,
    /// What Lyra asks Rune for (`Titlebar::own_frame`), from Settings and the desktop.
    pub own_frame: bool,
    /// `RUNE_LINUX_FRAME`, which decides the frame whatever Lyra asks.
    pub forced: Option<bool>,
}

impl FrameLaunch {
    /// This session's choice for `pref`.
    pub fn detect(pref: WindowFrame) -> Self {
        let kde = is_kde(std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref());
        Self {
            kde,
            own_frame: wants_own_frame(pref),
            forced: forced_frame(std::env::var("RUNE_LINUX_FRAME").ok().as_deref()),
        }
    }

    /// Whether Lyra hides Rune's caption buttons for its own Breeze ones when the window opens:
    /// on KDE Plasma, when Rune is expected to draw the frame. The view then follows what Rune
    /// actually chose (`ui::view`).
    pub fn breeze(&self) -> bool {
        self.kde && self.forced.unwrap_or(self.own_frame)
    }
}

impl Lyra {
    /// Whether Settings asks for Lyra's own window frame on this desktop.
    pub fn wants_own_frame(&self) -> bool {
        wants_own_frame(self.window_frame)
    }

    /// Flips the window frame setting, for the next launch.
    pub fn toggle_own_frame(&mut self) {
        self.window_frame = frame_pref(!self.wants_own_frame());
        self.save_soon();
    }

    /// Whether the window frame setting can change anything here, given whether Rune drew its
    /// own frame for this window.
    pub fn frame_choice(&self, drawn: bool) -> bool {
        frame_choice(drawn, self.frame_launch.own_frame, self.frame_launch.forced)
    }
}

/// `RUNE_LINUX_FRAME` as Rune reads it: `0` keeps the desktop's titlebar, `1` draws Rune's frame,
/// anything else leaves the choice to the app.
fn forced_frame(value: Option<&str>) -> Option<bool> {
    match value {
        Some("0") => Some(false),
        Some("1") => Some(true),
        _ => None,
    }
}

fn is_kde(desktop: Option<&str>) -> bool {
    desktop.is_some_and(|d| {
        d.split(':')
            .any(|entry| entry.trim().eq_ignore_ascii_case("kde"))
    })
}

/// Whether Lyra draws its own frame by default. On KDE Plasma it would save a second titlebar
/// above Lyra's top bar, but Rune's frame has no shadow there and no resize area outside the
/// window (#16), so it stays opt-in until it does. GNOME draws no titlebar, and Rune draws a
/// frame there whatever Lyra asks.
const OWN_FRAME_DEFAULT: bool = false;

/// What Lyra asks Rune for with `pref`.
pub fn wants_own_frame(pref: WindowFrame) -> bool {
    match pref {
        WindowFrame::Auto => OWN_FRAME_DEFAULT,
        WindowFrame::Lyra => true,
        WindowFrame::Desktop => false,
    }
}

/// The setting that keeps `own`: `Auto` when it is the default, so it follows the default if
/// that changes.
pub fn frame_pref(own: bool) -> WindowFrame {
    match own {
        _ if own == OWN_FRAME_DEFAULT => WindowFrame::Auto,
        true => WindowFrame::Lyra,
        false => WindowFrame::Desktop,
    }
}

/// Whether the window frame setting can change anything, from what Rune chose for this window:
/// `drawn` when Rune drew its own frame (`ChromeInsets::height` is non-zero), `asked` when Lyra
/// asked for it. A desktop's frame can always give way to Lyra's. Lyra's frame can give way only
/// when Lyra asked for it, since Rune also draws one where the compositor has no titlebar to
/// offer (GNOME, Pantheon, Phosh). `RUNE_LINUX_FRAME` overrides the setting.
pub fn frame_choice(drawn: bool, asked: bool, forced: Option<bool>) -> bool {
    cfg!(target_os = "linux") && forced.is_none() && (!drawn || asked)
}

#[cfg(test)]
mod frame_tests {
    use super::*;

    #[test]
    fn own_frame_is_opt_in() {
        assert!(!wants_own_frame(WindowFrame::Auto));
        assert!(wants_own_frame(WindowFrame::Lyra));
        assert!(!wants_own_frame(WindowFrame::Desktop));
    }

    #[test]
    fn kde_is_read_from_the_desktop_list() {
        assert!(is_kde(Some("KDE")));
        assert!(!is_kde(Some("ubuntu:GNOME")));
        assert!(!is_kde(Some("Hyprland")));
        assert!(!is_kde(None));
    }

    #[test]
    fn frame_pref_keeps_the_default_as_auto() {
        assert_eq!(frame_pref(false), WindowFrame::Auto);
        assert_eq!(frame_pref(true), WindowFrame::Lyra);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn frame_choice_follows_runes_decision() {
        // KDE Plasma, Hyprland, Sway, niri, X11: the desktop's frame, which Lyra's can replace.
        assert!(frame_choice(false, false, None));
        // Any desktop opted in to Lyra's frame.
        assert!(frame_choice(true, true, None));
        // GNOME, Pantheon, Phosh: Rune draws a frame Lyra did not ask for.
        assert!(!frame_choice(true, false, None));
        // `RUNE_LINUX_FRAME` decides.
        assert!(!frame_choice(false, false, Some(false)));
        assert!(!frame_choice(true, true, Some(true)));
    }

    #[test]
    fn breeze_buttons_only_on_kde_with_lyras_frame() {
        let launch = |kde, own_frame, forced| FrameLaunch {
            kde,
            own_frame,
            forced,
        };
        assert!(launch(true, true, None).breeze());
        assert!(!launch(true, false, None).breeze());
        assert!(launch(true, false, Some(true)).breeze());
        assert!(!launch(true, true, Some(false)).breeze());
        assert!(!launch(false, true, None).breeze());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Saved;
    use crate::backend::Backend;

    #[test]
    fn mpris_set_volume_and_nudge_volume_schedule_prefs_saving() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        assert!(app.prefs_save_at.is_none());
        assert!(!app.dirty);

        app.handle_mpris(lyra_mpris::Command::SetVolume(0.42));
        assert!((app.volume - 0.42).abs() < 1e-6);
        assert!(
            app.prefs_save_at.is_some(),
            "MPRIS SetVolume must schedule a prefs.json write"
        );
        assert!(app.dirty, "MPRIS SetVolume must mark state dirty");

        app.handle_mpris(lyra_mpris::Command::SetVolume(1.5));
        assert!((app.volume - 1.0).abs() < 1e-6);
        app.handle_mpris(lyra_mpris::Command::SetVolume(-0.25));
        assert!(app.volume.abs() < 1e-6);

        app.prefs_save_at = None;
        app.dirty = false;
        app.nudge_volume(0.15);
        assert!((app.volume - 0.15).abs() < 1e-6);
        assert!(
            app.prefs_save_at.is_some(),
            "nudge_volume must schedule a prefs.json write"
        );
        assert!(app.dirty, "nudge_volume must mark state dirty");
    }
}
