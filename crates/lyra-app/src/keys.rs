//! Global keyboard shortcut dispatch.

use rune::{Key, KeyEvent, Tx};

use crate::app::{Lyra, Page, Panel};

fn is_miniplayer_shortcut(e: &KeyEvent) -> bool {
    if !e.mods.alt || e.mods.shift {
        return false;
    }
    e.is_command('m')
        || ((e.mods.ctrl || e.mods.cmd)
            && matches!(&e.key, Key::Text(t) if t.eq_ignore_ascii_case("m")))
}

/// Capture-phase shortcut handler so Space always toggles play/pause outside text inputs,
/// even when a button, track row or scroll container currently holds keyboard focus.
pub fn on_key_capture(s: &mut Lyra, e: &KeyEvent, tx: &mut Tx) -> bool {
    if tx.text_focused() || e.mods.ctrl || e.mods.cmd || e.mods.alt || e.mods.shift {
        return false;
    }
    if matches!(&e.key, Key::Text(t) if t == " ") {
        if !tx.key_repeat() {
            s.toggle_play();
        }
        return true;
    }
    false
}

pub fn on_key(s: &mut Lyra, e: &KeyEvent, tx: &mut Tx) -> bool {
    if is_miniplayer_shortcut(e) {
        s.toggle_miniplayer(tx);
        return true;
    }
    if e.is_command('f') {
        if s.mini.active {
            s.set_miniplayer(false, tx);
        }
        s.go(Page::Search);
        tx.focus("search-input", true);
        return true;
    }
    if e.is_command('l') {
        s.go_to_current(tx);
        return true;
    }
    if e.is_command('n') {
        if s.new_playlist.is_none() {
            let tracks = s
                .add_playlist
                .as_ref()
                .map(|menu| menu.tracks.clone())
                .unwrap_or_default();
            s.open_new_playlist(tracks);
            tx.focus("new-playlist-name", true);
        }
        return true;
    }
    if tx.text_focused() {
        if e.key == Key::Escape {
            s.search_focused = false;
        }
        return false;
    }
    let ctrl = e.mods.cmd || e.mods.ctrl;
    match &e.key {
        Key::Text(t) if t == " " => s.toggle_play(),
        Key::Text(t) if t == "/" && !s.mini.active => {
            s.go(Page::Search);
            tx.focus("search-input", true);
        }
        Key::Text(t) if t.eq_ignore_ascii_case("f") && !ctrl && !e.mods.alt && !s.mini.active => {
            if !s.toggle_fullscreen() {
                return false;
            }
        }
        Key::Text(t) if t.eq_ignore_ascii_case("l") && !ctrl && !e.mods.alt => {
            s.toggle_lyrics(tx);
        }
        Key::Left if ctrl => s.prev(),
        Key::Right if ctrl => s.next(),
        Key::Left => s.seek_by(-10_000.0),
        Key::Right => s.seek_by(10_000.0),
        Key::Up if !ctrl => s.nudge_volume(0.05),
        Key::Down if !ctrl => s.nudge_volume(-0.05),
        Key::Escape if s.info_sheet.is_some() => s.close_track_info(),
        Key::Escape if s.eq_preset_menu_open => s.eq_preset_menu_open = false,
        Key::Escape if s.eq_open => s.close_equalizer(),
        Key::Escape if s.output_picker_open => s.close_output_picker(),
        Key::Escape if s.mini.active && s.mini.panel != Panel::None => {
            s.toggle_mini_panel(Panel::None, tx);
        }
        Key::Escape => {
            // Now Playing closes its lyrics or queue panel before the screen itself.
            if !s.escape_key() {
                return false;
            }
        }
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests {
    use rune::{Env, Key, KeyEvent, Mods, Runtime};

    use super::{is_miniplayer_shortcut, on_key, on_key_capture};
    use crate::app::{Lyra, Panel, Saved};
    use crate::backend::Backend;
    use lyra_core::PlayerState;

    fn text_key(ch: &str) -> KeyEvent {
        KeyEvent {
            key: Key::Text(ch.into()),
            mods: Mods::default(),
        }
    }

    fn runtime_with_track() -> Runtime<Lyra> {
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        s.now = Some(lyra_core::Track {
            id: "t1".into(),
            title: "Test Track".into(),
            artist: "Test Artist".into(),
            album: "Test Album".into(),
            ..Default::default()
        });
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.on_key = Some(on_key);
        rt.frame(0.0);
        rt
    }

    #[test]
    fn miniplayer_shortcut_matches_ctrl_alt_m_and_opt_cmd_m() {
        let ctrl_alt_m = KeyEvent {
            key: Key::Command('m'),
            mods: Mods {
                ctrl: true,
                cmd: true,
                alt: true,
                ..Mods::default()
            },
        };
        assert!(is_miniplayer_shortcut(&ctrl_alt_m));

        let text_fallback = KeyEvent {
            key: Key::Text("m".into()),
            mods: Mods {
                ctrl: true,
                alt: true,
                ..Mods::default()
            },
        };
        assert!(is_miniplayer_shortcut(&text_fallback));

        let plain_cmd_m = KeyEvent {
            key: Key::Command('m'),
            mods: Mods {
                ctrl: true,
                cmd: true,
                ..Mods::default()
            },
        };
        assert!(!is_miniplayer_shortcut(&plain_cmd_m));
    }

    #[test]
    fn f_toggles_now_playing_fullscreen_when_playing() {
        let mut rt = runtime_with_track();
        assert!(!rt.state.fullscreen);

        rt.key(text_key("f"));
        rt.frame(0.1);
        assert!(rt.state.fullscreen);

        rt.key(text_key("F"));
        rt.frame(0.2);
        assert!(!rt.state.fullscreen);

        // Ignored when nothing is playing.
        rt.state.now = None;
        rt.key(text_key("f"));
        rt.frame(0.3);
        assert!(!rt.state.fullscreen);
    }

    #[test]
    fn l_toggles_lyrics_in_drawer_fullscreen_and_miniplayer() {
        let mut rt = runtime_with_track();
        assert_eq!(rt.state.panel, Panel::None);

        // Normal window drawer
        rt.state.sidebar_overlay = true;
        rt.key(text_key("l"));
        rt.frame(0.1);
        assert_eq!(rt.state.panel, Panel::Lyrics);
        assert!(!rt.state.sidebar_overlay);

        rt.key(text_key("L"));
        rt.frame(0.2);
        assert_eq!(rt.state.panel, Panel::None);

        // Fullscreen Now Playing
        rt.key(text_key("f"));
        rt.frame(0.3);
        assert!(rt.state.fullscreen);
        assert_eq!(rt.state.fs_panel, Panel::Lyrics);

        rt.key(text_key("l"));
        rt.frame(0.4);
        assert_eq!(rt.state.fs_panel, Panel::None);

        rt.key(text_key("l"));
        rt.frame(0.5);
        assert_eq!(rt.state.fs_panel, Panel::Lyrics);

        // MiniPlayer
        rt.state.fullscreen = false;
        rt.state.mini.active = true;
        rt.state.mini.panel = Panel::None;
        rt.key(text_key("l"));
        rt.frame(0.6);
        assert_eq!(rt.state.mini.panel, Panel::Lyrics);

        rt.key(text_key("l"));
        rt.frame(0.7);
        assert_eq!(rt.state.mini.panel, Panel::None);

        // F does not open fullscreen while MiniPlayer is active.
        rt.key(text_key("f"));
        rt.frame(0.8);
        assert!(!rt.state.fullscreen);
    }

    #[test]
    fn f_and_l_do_not_trigger_while_typing_in_search() {
        let mut rt = runtime_with_track();
        rt.key(text_key("/"));
        rt.frame(0.1);

        rt.key(text_key("f"));
        rt.key(text_key("l"));
        rt.frame(0.2);

        assert!(!rt.state.fullscreen);
        assert_eq!(rt.state.panel, Panel::None);
    }

    #[test]
    fn space_toggles_play_pause_outside_text_inputs() {
        let mut rt = runtime_with_track();
        rt.state.status.state = PlayerState::Playing;

        // Capture-phase handler toggles play/pause even when a non-text element is focused.
        let mut tx = rune::Tx::default();
        assert!(on_key_capture(&mut rt.state, &text_key(" "), &mut tx));
        assert_eq!(rt.state.status.state, PlayerState::Paused);

        // Fallback on_key handler also toggles play/pause.
        rt.key(text_key(" "));
        rt.frame(0.2);
        assert_eq!(rt.state.status.state, PlayerState::Playing);

        // Ignored while typing in search.
        rt.key(text_key("/"));
        rt.frame(0.3);
        rt.key(text_key(" "));
        rt.frame(0.4);
        assert_eq!(rt.state.status.state, PlayerState::Playing);
    }
}
