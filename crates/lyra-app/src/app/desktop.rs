//! Desktop integration: MPRIS2, MiniPlayer windowing, system tray, and notifications.

use std::time::Duration;

use lyra_core::Track;
use rune::{AppHandle, Tx, WindowHandle};

use super::{Lyra, Panel, WindowFrame};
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
                other => cb.update(move |s, _| s.handle_mpris(other)),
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
            }
            lyra_mpris::Command::Raise | lyra_mpris::Command::Quit => {}
        }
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
        if self.mini.panel == next {
            return;
        }
        self.mini.panel = next;
        if self.mini.active {
            tx.resize_window(self.mini.target_size());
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
    }

    /// Holds automatic suspend off while a song plays. Runs once per frame from `poll`, after every
    /// state change of the turn, so a song ending and the next one starting keep one hold.
    /// Headless renders never take one.
    pub(super) fn sync_keep_awake(&mut self) {
        let want = !self.sync && crate::keep_awake::wants_awake(self.status.state);
        self.keep_awake.set(want);
    }

    pub(super) fn sync_tray(&mut self) {
        if self.tray.is_none() {
            return;
        }
        let playing = self.is_playing();
        let has_track = self.now.is_some();
        let can_next = self.queue.can_next();
        let miniplayer = self.mini.active;
        let title = self.now.as_ref().map_or("", |t| t.title.as_str());
        let artist = self.now.as_ref().map_or("", |t| t.artist.as_str());
        if let Some(tray) = self.tray.as_mut() {
            tray.sync_parts(title, artist, playing, has_track, can_next, miniplayer);
        }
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
            own_frame: wants_own_frame(pref, kde),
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
        wants_own_frame(self.window_frame, self.frame_launch.kde)
    }

    /// Flips the window frame setting, for the next launch.
    pub fn toggle_own_frame(&mut self) {
        self.window_frame = frame_pref(!self.wants_own_frame(), self.frame_launch.kde);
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

/// Whether Lyra draws its own frame by default: only on KDE Plasma, where KWin's titlebar would
/// sit above Lyra's top bar. Tiling compositors (Sway, Hyprland, niri) and X11 window managers
/// keep the frame they draw, or none. GNOME draws none, and Rune draws a frame there whatever
/// Lyra asks.
fn own_frame_default(kde: bool) -> bool {
    kde
}

/// What Lyra asks Rune for with `pref` on this desktop.
pub fn wants_own_frame(pref: WindowFrame, kde: bool) -> bool {
    match pref {
        WindowFrame::Auto => own_frame_default(kde),
        WindowFrame::Lyra => true,
        WindowFrame::Desktop => false,
    }
}

/// The setting that keeps `own` on this desktop: `Auto` when it is the desktop's default, so a
/// prefs file taken to another desktop follows that desktop.
pub fn frame_pref(own: bool, kde: bool) -> WindowFrame {
    match own {
        _ if own == own_frame_default(kde) => WindowFrame::Auto,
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
    fn own_frame_defaults_on_only_on_kde() {
        assert!(wants_own_frame(WindowFrame::Auto, true));
        assert!(!wants_own_frame(WindowFrame::Auto, false));
        assert!(wants_own_frame(WindowFrame::Lyra, false));
        assert!(!wants_own_frame(WindowFrame::Desktop, true));
        assert!(is_kde(Some("KDE")));
        assert!(!is_kde(Some("ubuntu:GNOME")));
        assert!(!is_kde(Some("Hyprland")));
        assert!(!is_kde(None));
    }

    #[test]
    fn frame_pref_keeps_the_desktop_default_as_auto() {
        assert_eq!(frame_pref(true, true), WindowFrame::Auto);
        assert_eq!(frame_pref(false, true), WindowFrame::Desktop);
        assert_eq!(frame_pref(false, false), WindowFrame::Auto);
        assert_eq!(frame_pref(true, false), WindowFrame::Lyra);
    }

    #[test]
    fn frame_choice_follows_runes_decision() {
        // Hyprland, Sway, niri, X11: the desktop's frame, which Lyra's can replace.
        assert!(frame_choice(false, false, None));
        // KDE Plasma by default, or any desktop opted in.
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
