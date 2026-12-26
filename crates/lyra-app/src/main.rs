//! Lyra: a native Apple Music client.
//!
//! `lyra --mock` runs entirely on `lyra_core::mock`. Debug builds also take Rune's headless
//! flags (`--snap`, `--tree`, `--script`, `--scene`); see `crates/lyra-app/README.md`.
// Windows opens a terminal beside a program that doesn't say it needs none.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

/// A folder of Lyra's settings, as people find it.
macro_rules! settings_folder {
    ($name:literal) => {
        if cfg!(windows) {
            concat!(r"%APPDATA%\lyra\", $name)
        } else {
            concat!("~/.config/lyra/", $name)
        }
    };
}

mod account;
mod app;
mod art;
mod automix;
mod backend;
mod custom_fonts;
mod custom_theme;
mod discord;
mod duplicates;
mod icons;
mod keep_awake;
mod keys;
mod notify;
mod play_stats;
mod progress;
mod queue;
mod recommend;
mod scenes;
mod scrobble_store;
mod search;
mod setup;
mod share;
mod smart_playlist;
mod sort;
mod station;
mod theme;
mod tray;
mod ui;
mod update;

use std::time::Duration;

use rune::{App, AppSpec, Titlebar, Tx, WindowPlacement};

use app::Lyra;
use backend::Backend;
use ui::mini::MiniStyle;

fn main() {
    rune::set_app_id(lyra_core::DESKTOP_ID);
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    theme::add_bundled_fonts();
    let headless = rune::is_headless();
    #[cfg(windows)]
    if !headless {
        notify::register();
    }
    let extra = rune::extra_args();
    let mock =
        extra.iter().any(|a| a == "--mock") || (headless && !extra.iter().any(|a| a == "--real"));
    let saved = if headless {
        app::Saved::default()
    } else {
        app::load_saved()
    };
    let launch_mini = !headless && saved.miniplayer;
    let initial_size = if launch_mini {
        match saved.miniplayer_style {
            MiniStyle::Square => ui::mini::SQUARE_SIZE,
            MiniStyle::Strip => ui::mini::STRIP_SIZE,
        }
    } else {
        (1440.0, 900.0)
    };
    let min_size = if launch_mini {
        ui::mini::MIN_SIZE
    } else {
        (560.0, 520.0)
    };
    let placement = if launch_mini {
        None
    } else {
        saved.window.map(|(x, y, w, h, maximized)| WindowPlacement {
            position: (x, y),
            content_position: (x, y),
            content_size: (w, h),
            maximized,
            ..Default::default()
        })
    };

    let (sans, mono) = saved.interface_font.families();
    let spec = AppSpec {
        families: (sans.leak(), mono),
        min_size: Some(min_size),
        scenes: scenes::SCENES,
        setup: Some(setup),
        poll: Some(poll),
        on_key: Some(keys::on_key),
        ..AppSpec::without_init("Lyra", initial_size, ui::view)
    };
    // `own_frame` asks Rune to draw its own frame (caption buttons in the top bar, from the
    // desktop's button layout) on X11 and on Wayland compositors that draw a titlebar
    // themselves. It is off by default, and Settings can turn it on for any desktop. GNOME
    // Wayland gets Rune's frame either way. The frame is fixed when the window is created, and
    // `RUNE_LINUX_FRAME` overrides it. On KDE Plasma, Lyra draws Breeze's window buttons itself
    // (`ui::caption`).
    let frame = app::FrameLaunch::detect(saved.window_frame);
    let titlebar = if launch_mini {
        Titlebar::new(28.0).controls(false)
    } else {
        Titlebar::new(ui::TOP).controls(!frame.breeze())
    }
    .own_frame(frame.own_frame);
    let initial_scheme = if headless {
        saved.appearance.to_color_scheme()
    } else {
        custom_theme::initial_color_scheme(&saved)
    };
    let mut app = App::new(spec)
        // Lyrics and the moving cover repaint the window, blurred glass included, for as long as
        // music plays. Input lifts the limit for up to two seconds. Not on Windows, where Rune
        // does not count touchpad scrolling as input.
        .ambient_fps(if cfg!(windows) { 0.0 } else { 60.0 })
        .on_key_capture(keys::on_key_capture)
        .titlebar(titlebar)
        .color_scheme(initial_scheme)
        .on_placement(on_placement)
        .on_focus(on_focus)
        // Covers handle.quit(), tx.quit() and the last window closing before _exit.
        .on_quit(|s, _| s.close_history())
        .menu_item(
            rune::MenuItem::new("New Playlist…", new_playlist_action)
                .menu("File")
                .id("new-playlist")
                .key_equivalent("mod+n".parse().expect("mod+n"))
                .keys_first(),
        );
    #[cfg(windows)]
    let first_size = !launch_mini && placement.is_none();
    if let Some(p) = placement {
        app = app.window_placement(p);
    }
    let handle = app.handle();
    if !headless {
        let wh_handle = handle.clone();
        app = app.on_window(move |wh| {
            // Windows opens the default size even on a screen that is smaller. Rune keeps a
            // resize inside the screen.
            #[cfg(windows)]
            if first_size {
                wh.resize_instant(initial_size);
                wh.center();
            }
            let wh = wh.clone();
            wh_handle.update_if(move |s, _| {
                s.set_window_handle(wh);
                false
            });
        });
    }
    let code = if headless {
        app.init(move || {
            let offline = saved.offline_mode;
            let mut s = Lyra::new(Backend::for_launch(mock, offline), saved);
            s.sync = true;
            s
        })
        .run();
        0
    } else {
        match app
            .init(move || {
                let offline = saved.offline_mode;
                let mut s = Lyra::new(Backend::for_launch(mock, offline), saved);
                s.sync = false;
                s.handle = Some(handle.clone());
                s.start_mpris(handle.clone());
                s.start_tray(handle);
                s
            })
            .try_run()
        {
            Ok(()) => 0,
            Err(err) => {
                eprintln!("lyra: {err}");
                1
            }
        }
    };
    // Once FairPlay has loaded, its Android libraries hang in exit handlers, and C
    // destructors (such as aws-lc's global DRBG teardown) race live `rune-task` workers.
    #[cfg(feature = "real")]
    if !mock {
        lyra_player::exit(code);
    }
    if code != 0 {
        std::process::exit(code);
    }
}

fn setup(s: &mut Lyra, waker: rune::Waker) {
    s.suggest.set_waker(waker.clone());
    s.searcher.set_waker(waker);
    s.boot();
}

fn poll(s: &mut Lyra, t: f64, tx: &mut Tx) -> bool {
    let shown = s.shown();
    let mut changed = std::mem::take(&mut s.dirty);
    if !s.custom_fonts_loaded && !s.sync && !s.be.mock {
        s.load_custom_fonts(tx, false);
        changed = true;
    }
    s.close_hidden_menus();
    changed |= s.drain_search();
    changed |= s.drain_art();
    changed |= s.tick(t, tx);
    changed |= s.tick_downloads(tx);
    changed |= s.tick_updates(tx);
    s.tick_prefs(t, tx);
    s.sync_desktop(tx);
    s.animate_since(shown, tx);
    changed
}

fn on_focus(s: &mut Lyra, focused: bool, _tx: &mut Tx) {
    s.window_focused = focused;
}

fn on_placement(s: &mut Lyra, p: WindowPlacement, tx: &mut Tx) -> bool {
    if p.minimized || p.full_screen || s.mini.active {
        return false;
    }
    let frame = Some((
        p.content_position.0,
        p.content_position.1,
        p.content_size.0,
        p.content_size.1,
        p.maximized,
    ));
    if s.window != frame {
        s.window = frame;
        // Coalesce a drag's stream of moves into one write after the drag settles.
        s.save_soon();
        tx.wake_after(Duration::from_millis(650));
    }
    false
}

fn new_playlist_action(s: &mut Lyra, tx: &mut Tx) {
    if s.new_playlist.is_none() {
        s.open_new_playlist(Vec::new());
        tx.focus("new-playlist-name", true);
    }
}

#[cfg(test)]
mod tests {
    use crate::app::Saved;
    use crate::ui::mini::MiniStyle;

    #[test]
    fn saved_defaults_preserve_backwards_compatibility() {
        let saved: Saved = serde_json::from_str("{}").expect("empty json should use defaults");
        assert!(!saved.miniplayer);
        assert_eq!(saved.miniplayer_style, MiniStyle::Square);
        assert!(!saved.miniplayer_on_top);
        assert!(!saved.notifications);
    }
}
