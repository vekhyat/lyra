//! Global keyboard shortcut dispatch.

use rune::{Key, KeyEvent, PointerButton, Tx};

use crate::app::{Lyra, Page, Panel};

fn is_miniplayer_shortcut(e: &KeyEvent) -> bool {
    if !e.mods.alt || e.mods.shift {
        return false;
    }
    e.is_command('m')
        || ((e.mods.ctrl || e.mods.cmd)
            && matches!(&e.key, Key::Text(t) if t.eq_ignore_ascii_case("m")))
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

pub fn on_button(s: &mut Lyra, button: PointerButton) -> bool {
    match button {
        PointerButton::Back if !s.back.is_empty() => s.go_back(),
        PointerButton::Forward if !s.fwd.is_empty() => s.go_forward(),
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests {
    use rune::{Key, KeyEvent, Mods, PointerButton};

    use super::{is_miniplayer_shortcut, on_button};
    use crate::{app::Saved, backend::Backend};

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
    fn back_and_forward_buttons_follow_navigation_history() {
        let mut app = crate::app::Lyra::new(Backend::mock(), Saved::default());
        app.go(crate::app::Page::Browse);
        app.go(crate::app::Page::Radio);

        assert!(on_button(&mut app, PointerButton::Back));
        assert_eq!(app.page, crate::app::Page::Browse);
        assert!(on_button(&mut app, PointerButton::Forward));
        assert_eq!(app.page, crate::app::Page::Radio);
    }

    #[test]
    fn unavailable_back_and_forward_buttons_are_not_consumed() {
        let mut app = crate::app::Lyra::new(Backend::mock(), Saved::default());

        assert!(!on_button(&mut app, PointerButton::Back));
        assert!(!on_button(&mut app, PointerButton::Forward));
    }
}
