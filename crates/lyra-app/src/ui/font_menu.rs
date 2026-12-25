//! The dropdowns that pick the lyrics and interface fonts.

use rune::{Align, El, ScrollSpec, Side, Tx, col, el, row, text};

use crate::app::{Lyra, Page};
use crate::icons;
use crate::theme::{InterfaceFont, LyricsFont, Theme};
use crate::ui::{kit, lyrics_options};

/// Which dropdown is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontMenu {
    /// Interface font, in Settings.
    Interface,
    /// Lyrics font, in Settings.
    Lyrics,
    /// Lyrics font, in the options over the lyrics.
    LyricsOptions,
}

const ROW_H: f32 = 30.0;
/// Room for the presets and one more. Longer lists scroll.
const LIST_MAX_H: f32 = 9.5 * ROW_H;

impl FontMenu {
    const fn key(self) -> &'static str {
        match self {
            Self::Interface => "interface-font-menu",
            Self::Lyrics => "lyrics-font-menu",
            Self::LyricsOptions => "lyrics-options-font-menu",
        }
    }

    pub fn is_shown(self, s: &Lyra) -> bool {
        match self {
            Self::LyricsOptions => lyrics_options::is_shown(s),
            Self::Interface | Self::Lyrics => s.page == Page::Settings && !s.fullscreen,
        }
    }
}

/// Shows the chosen font, and opens the list of all of them.
pub fn button(s: &Lyra, menu: FontMenu, w: f32, t: Theme) -> El {
    let (name, style, label) = match menu {
        FontMenu::Interface => (
            s.interface_font.label(),
            s.interface_font.menu_style(),
            "Interface font",
        ),
        FontMenu::Lyrics | FontMenu::LyricsOptions => (
            s.lyrics_font.label(),
            s.lyrics_font.menu_style(),
            "Lyrics font",
        ),
    };
    row()
        .key(menu.key())
        .w(w)
        .h(32.0)
        .px(10.0)
        .gap(8.0)
        .center_y()
        .radius(8.0)
        .fill(t.control)
        .border(t.hair, t.sep)
        .role("button")
        .label(format!("{label}: {name}"))
        .focusable(true)
        .hover(t.hover)
        .press(t.press)
        .on_press(move |s: &mut Lyra| {
            s.font_menu = (s.font_menu != Some(menu)).then_some(menu);
        })
        .child(
            text(name)
                .font(style)
                .color(t.text)
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        )
        .child(kit::ic(&icons::CHEVRON_DOWN, 12.0, t.text2))
}

/// The fonts the user added, plus `active` when it is a typed name that isn't one of them.
fn custom_families(s: &Lyra, active: Option<&'static str>) -> Vec<(String, &'static str)> {
    let mut families: Vec<_> = s
        .custom_font_families
        .iter()
        .enumerate()
        .map(|(i, &family)| (format!("file-{i}"), family))
        .collect();
    if let Some(name) = active.filter(|name| !s.custom_font_families.contains(name)) {
        families.push(("Custom".into(), name));
    }
    families
}

fn font_row(
    key: String,
    name: &str,
    style: rune::TextStyle,
    on: bool,
    t: Theme,
    select: impl Fn(&mut Lyra, &mut Tx) + Send + Sync + 'static,
) -> El {
    let r = row()
        .key(key)
        .w_full()
        .h(ROW_H)
        .px(8.0)
        .gap(8.0)
        .center_y()
        .radius(6.0)
        .role("menuitemradio")
        .label(name)
        .checked(on)
        .focusable(true)
        .focus_selected(on)
        .focus_highlight(t.glass.hover)
        .press(t.press)
        .on_press(move |s: &mut Lyra, tx: &mut Tx| {
            select(s, tx);
            s.font_menu = None;
        })
        .child(el().size(13.0, 13.0).center().child(if on {
            kit::ic(&icons::CHECK, 12.0, t.accent_text)
        } else {
            el()
        }))
        .child(
            text(name)
                .font(style)
                .color(if on { t.text } else { t.text2 })
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        );
    if on { r.fill(t.glass.sel) } else { r }
}

/// The open dropdown. Every font is written in itself.
pub fn popover(s: &Lyra, t: Theme) -> Option<El> {
    let menu = s.font_menu.filter(|menu| menu.is_shown(s))?;
    let (title, rows): (_, Vec<El>) = if menu == FontMenu::Interface {
        let presets = InterfaceFont::OPTIONS.map(|font| (font.label().to_owned(), font));
        let custom = custom_families(s, s.interface_font.custom_name())
            .into_iter()
            .map(|(key, family)| (key, InterfaceFont::Custom(family)));
        let rows = presets.into_iter().chain(custom).map(|(key, font)| {
            font_row(
                format!("interface-font-{key}"),
                font.label(),
                font.menu_style(),
                s.interface_font == font,
                t,
                move |s, tx| s.set_interface_font(font, tx),
            )
        });
        ("Interface font", rows.collect())
    } else {
        let presets = LyricsFont::OPTIONS.map(|font| (font.key_suffix().to_owned(), font));
        let custom = custom_families(s, s.last_custom_lyrics_font)
            .into_iter()
            .map(|(key, family)| (key, LyricsFont::Custom(family)));
        let rows = presets.into_iter().chain(custom).map(|(key, font)| {
            font_row(
                format!("lyrics-font-{key}"),
                font.label(),
                font.menu_style(),
                s.lyrics_font == font,
                t,
                move |s, tx| s.set_lyrics_font_tx(font, tx),
            )
        });
        ("Lyrics font", rows.collect())
    };
    let list = col()
        .w(204.0)
        .max_h(LIST_MAX_H)
        .padding(5.0)
        .shrink()
        .min_h(0.0)
        .focus_group()
        .scroll(ScrollSpec::default());
    let list = rows.into_iter().fold(list, |list, row| list.child(row));
    let popover = kit::anchored_popover(
        list,
        "font-list",
        Some(title),
        10.0,
        menu.key().to_string(),
        Side::Bottom,
        Align::End,
        4.0,
        Some((0.08, 0.97)),
        t,
        |s| s.font_menu = None,
    );
    // The MiniPlayer has no room for all of it. There it gets shorter and scrolls.
    Some(popover.anchored_fit(menu.key(), Side::Bottom, Align::End, 4.0))
}
