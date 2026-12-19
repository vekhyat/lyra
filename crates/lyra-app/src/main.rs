//! Lyra: a native Apple Music client.
//!
//! `lyra --mock` runs entirely on `lyra_core::mock`. Debug builds also take Rune's headless
//! flags (`--snap`, `--tree`, `--script`, `--scene`); see `crates/lyra-app/README.md`.

mod account;
mod app;
mod art;
mod backend;
mod discord;
mod icons;
mod keep_awake;
mod keys;
mod notify;
mod progress;
mod queue;
mod scenes;
mod setup;
mod share;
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
    let headless = rune::is_headless();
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

    let spec = AppSpec {
        min_size: Some(min_size),
        scenes: scenes::SCENES,
        setup: Some(setup),
        poll: Some(poll),
        on_key: Some(keys::on_key),
        ..AppSpec::without_init("Lyra", initial_size, ui::view)
    };
    let titlebar = if launch_mini {
        Titlebar::new(28.0).controls(false)
    } else {
        Titlebar::new(ui::TOP)
    };
    let mut app = App::new(spec)
        .on_key_capture(keys::on_key_capture)
        .titlebar(titlebar)
        .color_scheme(saved.appearance.to_color_scheme())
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
    if let Some(p) = placement {
        app = app.window_placement(p);
    }
    let handle = app.handle();
    if !headless {
        let wh_handle = handle.clone();
        app = app.on_window(move |wh| {
            let wh = wh.clone();
            wh_handle.update_if(move |s, _| {
                s.set_window_handle(wh);
                false
            });
        });
    }
    let code = if headless {
        app.init(move || {
            let mut s = Lyra::new(Backend::for_launch(mock), saved);
            s.sync = true;
            s
        })
        .run();
        0
    } else {
        match app
            .init(move || {
                let mut s = Lyra::new(Backend::for_launch(mock), saved);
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
    let mut changed = std::mem::take(&mut s.dirty);
    changed |= s.drain_search();
    changed |= s.tick(t, tx);
    changed |= s.tick_downloads(tx);
    changed |= s.tick_updates(tx);
    s.tick_prefs(t, tx);
    s.sync_desktop(tx);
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
