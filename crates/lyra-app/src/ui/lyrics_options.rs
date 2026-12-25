//! Sing-Along and lyrics text controls, kept out of the lyrics behind one button in the header.

use rune::{Align, Color, Drag, El, Live, LiveText, Phase, Side, Tx, col, el, row, text};

use crate::app::{Lyra, Panel};
use crate::icons;
use crate::theme::{self, LyricsSize, Theme};
use crate::ui::font_menu::{self, FontMenu};
use crate::ui::kit::{self, ChildOpt};
use crate::ui::settings::switch;

const POPOVER_W: f32 = 272.0;
const ROW_W: f32 = POPOVER_W - 2.0 * PAD_X;
const PAD_X: f32 = 14.0;

/// Key of the options button on the lyrics view that is showing, if one is.
fn anchor(s: &Lyra) -> Option<&'static str> {
    if s.mini.active {
        (s.mini.panel == Panel::Lyrics).then_some("mini-lyrics-options")
    } else if s.fullscreen {
        (s.fs_panel == Panel::Lyrics && s.now.is_some()).then_some("fs-lyrics-options")
    } else {
        (s.panel == Panel::Lyrics).then_some("lyrics-options")
    }
}

/// Whether the options are open over lyrics that are still on screen.
pub fn is_shown(s: &Lyra) -> bool {
    s.lyrics_options_open && anchor(s).is_some()
}

/// Opens the options. While Sing-Along is lowering the vocals, it shows a lit microphone.
pub fn button(key: &str, s: &Lyra, ink: Color, lit: Color, t: Theme) -> El {
    let singing = s.sing_along.enabled && !s.status.sing_along_bypassed;
    let (icon, color) = if singing {
        (&icons::MIC, lit)
    } else {
        (&icons::SLIDERS, ink)
    };
    kit::icon_btn(key, icon, 14.5, color, "Sing-Along and lyrics options", t)
        .radius(14.0)
        .checked(s.lyrics_options_open)
        .on_press(|s: &mut Lyra| s.lyrics_options_open = !s.lyrics_options_open)
}

pub fn popover(s: &Lyra, t: Theme) -> Option<El> {
    if !s.lyrics_options_open {
        return None;
    }
    let anchor = anchor(s)?;
    let body = col()
        .w(POPOVER_W)
        .px(PAD_X)
        .py(12.0)
        .gap(10.0)
        .child(sing_along(s, t))
        .child(kit::divider_subtle(t))
        .child(
            row()
                .w_full()
                .center_y()
                .child(kit::label("Font", theme::BODY, t.text))
                .child(el().grow(1.0))
                .child(font_menu::button(s, FontMenu::LyricsOptions, 166.0, t)),
        )
        .child(stepper(
            "lyrics-size",
            "Size",
            s.lyrics_size.label(),
            [
                s.lyrics_size != LyricsSize::Small,
                s.lyrics_size != LyricsSize::Larger,
            ],
            t,
            |s, step, tx| s.set_lyrics_size(s.lyrics_size.step(step), tx),
        ));
    Some(kit::anchored_popover(
        body,
        "lyrics-options-popover",
        Some("Sing-Along and lyrics options"),
        14.0,
        anchor.to_string(),
        Side::Bottom,
        Align::End,
        8.0,
        Some((0.06, 0.95)),
        t,
        |s| {
            s.lyrics_options_open = false;
            s.font_menu = None;
        },
    ))
}

fn sing_along(s: &Lyra, t: Theme) -> El {
    let on = s.sing_along.enabled;
    let bypassed = on && s.status.sing_along_bypassed;
    col()
        .w_full()
        .gap(8.0)
        .child(
            row()
                .w_full()
                .h(28.0)
                .gap(6.0)
                .center_y()
                .child(kit::label("Sing-Along", theme::BODY_STRONG, t.text))
                .child(kit::beta_badge("sing-along-options-beta", t))
                .child(el().grow(1.0))
                .child(
                    switch("sing-along-toggle", "Sing-Along", on, t)
                        .on_press(Lyra::toggle_sing_along),
                ),
        )
        .child_opt(bypassed.then(|| {
            kit::label_wrap(
                "Not available for this song. It needs stereo or surround sound.",
                theme::SMALL,
                t.text2,
            )
            .key("sing-along-unavailable")
        }))
        .child_opt((on && !bypassed).then(|| vocals_slider(s, t)))
}

fn vocals_slider(s: &Lyra, t: Theme) -> El {
    col()
        .w_full()
        .gap(2.0)
        .child(
            row()
                .w_full()
                .child(kit::label("Vocals", theme::SMALL, t.text2))
                .child(el().grow(1.0))
                .child(vocals_percent(s, t)),
        )
        .child(vocals_track("sing-along-slider", s, t))
}

const VOCALS_W: f32 = ROW_W;
const VOCALS_THUMB: f32 = 14.0;

/// The vocal level as its sliders show it. A drag moves the thumb, the fill and the percentage
/// through these, so the lyrics and glass around them are not rebuilt.
pub struct VocalsLive {
    level: Live<f32>,
    thumb: Live<[f32; 2]>,
    percent: LiveText,
}

impl Default for VocalsLive {
    fn default() -> Self {
        Self {
            level: Live::new(0.0),
            thumb: Live::new([0.0; 2]),
            percent: LiveText::new(""),
        }
    }
}

impl VocalsLive {
    fn show(&self, level: f32) {
        let level = level.clamp(0.0, 1.0);
        self.level.set(level);
        self.thumb.set([(VOCALS_W - VOCALS_THUMB) * level, 0.0]);
        self.percent.set(format!("{:.0}%", level * 100.0));
    }
}

/// The level beside a [`vocals_track`].
pub fn vocals_percent(s: &Lyra, t: Theme) -> El {
    // Live text keeps its box, so the box fits the widest value.
    el().w(38.0).items_end().child(
        text("100%")
            .font(theme::NUM)
            .color(t.text2)
            .live_text(&s.vocals_live.percent),
    )
}

/// The Sing-Along vocal level slider, in the lyrics options and in Settings.
pub fn vocals_track(key: &str, s: &Lyra, t: Theme) -> El {
    let live = &s.vocals_live;
    live.show(s.sing_along.vocal_level);
    el().key(key)
        .size(VOCALS_W, 22.0)
        .center_y()
        .role("slider")
        .label("Vocals")
        .range_value(0.0, 0.0, 1.0)
        .live_range_value(&live.level)
        .focusable(true)
        .on_step(|s: &mut Lyra, delta: i32, _tx: &mut Tx| {
            s.set_sing_along_vocal_level(s.sing_along.vocal_level + delta as f32 * 0.05);
        })
        .on_step_limit(|s: &mut Lyra, max: bool, _tx: &mut Tx| {
            s.set_sing_along_vocal_level(if max { 1.0 } else { 0.0 });
        })
        .on_drag(|s: &mut Lyra, d: &mut Drag, tx: &mut Tx| {
            let f = (d.x / d.w.max(1.0)).clamp(0.0, 1.0);
            if d.phase == Phase::Up {
                s.set_sing_along_vocal_level(f);
            } else {
                s.set_sing_along_vocal_level_preview(f);
                s.vocals_live.show(f);
                tx.live_only();
            }
        })
        .child(
            el().size(VOCALS_W, 4.0)
                .radius(2.0)
                .fill(t.track)
                .a11y_hidden()
                .child(
                    el().w_full()
                        .h_full()
                        .radius(2.0)
                        .origin(0.0, 0.5)
                        .fill(t.accent)
                        .live_w_frac(&live.level),
                ),
        )
        .child(
            el().absolute(0.0, (22.0 - VOCALS_THUMB) / 2.0)
                .live_offset(&live.thumb)
                .size(VOCALS_THUMB, VOCALS_THUMB)
                .radius(VOCALS_THUMB / 2.0)
                .fill(Color::WHITE)
                .border(0.75, Color::BLACK.alpha(0.22))
                .shadow(1.0, 2.0, Color::BLACK.alpha(0.24))
                .a11y_hidden(),
        )
}

/// A named value between a button for the previous one and a button for the next. `enabled` is
/// whether there is a previous one and a next one.
fn stepper(
    key: &str,
    name: &str,
    value: &str,
    enabled: [bool; 2],
    t: Theme,
    step: fn(&mut Lyra, isize, &mut Tx),
) -> El {
    let arrow = |dir: &str, icon, by: isize, on: bool| {
        let b = kit::icon_btn(
            &format!("{key}-{dir}"),
            icon,
            12.0,
            if on { t.text2 } else { t.text3.alpha(0.4) },
            &format!(
                "{} {}",
                if by < 0 { "Previous" } else { "Next" },
                name.to_lowercase()
            ),
            t,
        )
        .disabled(!on);
        if on {
            b.on_press(move |s: &mut Lyra, tx: &mut Tx| step(s, by, tx))
        } else {
            b
        }
    };
    row()
        .w_full()
        .h(28.0)
        .center_y()
        .child(kit::label(name, theme::BODY, t.text))
        .child(el().grow(1.0))
        .child(arrow("prev", &icons::BACK, -1, enabled[0]))
        .child(
            el().w(110.0).center().child(
                kit::label(value, theme::SMALL_STRONG, t.text)
                    .max_w(106.0)
                    .truncate(),
            ),
        )
        .child(arrow("next", &icons::FORWARD, 1, enabled[1]))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use lyra_core::mock::MockPlayback;
    use rune::{Env, Runtime};

    use super::*;
    use crate::app::{Load, Saved};
    use crate::backend::Backend;
    use crate::queue::Start;

    fn playing_with_lyrics(pb: Arc<MockPlayback>) -> Lyra {
        let mut s = Lyra::new(Backend::with_playback(pb), Saved::default());
        s.sync = true;
        s.boot();
        let track = lyra_core::Track {
            id: "t1".into(),
            title: "Song".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            duration_ms: 180_000,
            ..Default::default()
        };
        s.play_tracks(vec![track], Start::Track(0));
        let line = lyra_core::LyricLine {
            start_ms: 0,
            end_ms: 5_000,
            text: "A line".into(),
            agent: None,
            words: Vec::new(),
        };
        s.lyrics.insert(
            "t1".into(),
            Load::Ready(lyra_core::Lyrics {
                synced: true,
                lines: vec![line],
            }),
        );
        s.panel = Panel::Lyrics;
        s
    }

    #[test]
    fn one_button_opens_sing_along_and_text_options_in_the_drawer_and_fullscreen() {
        let pb = Arc::new(MockPlayback::default());
        let s = playing_with_lyrics(pb.clone());
        let mut rt = Runtime::new(s, crate::ui::view, (1280.0, 800.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.1);

        assert!(rt.find("sing-along-toggle").is_none());
        rt.click("lyrics-options");
        rt.frame(0.1);
        assert!(rt.find("sing-along-slider").is_none());
        rt.click("sing-along-toggle");
        rt.frame(0.1);
        assert!(pb.sing_along().enabled);
        assert!(rt.find("sing-along-slider").is_some());

        rt.click("lyrics-options-font-menu");
        rt.frame(0.5);
        rt.click("lyrics-font-Serif");
        rt.frame(0.5);
        assert_eq!(rt.state.lyrics_font, theme::LyricsFont::Serif);
        assert!(rt.state.lyrics_options_open, "only the font list closes");
        rt.click("lyrics-size-next");
        rt.frame(0.1);
        assert_eq!(rt.state.lyrics_size, LyricsSize::Large);

        // Songs Sing-Along cannot work on say so in place of the slider.
        rt.update(|s, _| s.status.sing_along_bypassed = true);
        rt.frame(0.1);
        assert!(rt.find("sing-along-unavailable").is_some());
        assert!(rt.find("sing-along-slider").is_none());

        rt.update(|s, _| {
            s.lyrics_options_open = false;
            s.status.sing_along_bypassed = false;
        });
        rt.frame(0.1);
        rt.click("bar-meta");
        rt.frame(0.1);
        assert!(rt.state.fullscreen);
        rt.click("fs-lyrics-options");
        rt.frame(0.1);
        rt.click("sing-along-toggle");
        rt.frame(0.1);
        assert!(!pb.sing_along().enabled);

        // Leaving the lyrics takes the options along.
        rt.update(|s, _| s.set_fs_panel(Panel::Queue));
        rt.frame(0.5);
        assert!(!rt.state.lyrics_options_open);
        assert!(rt.find("fs-lyrics-options").is_none());
    }

    #[test]
    fn vocal_sliders_follow_the_level() {
        let live = VocalsLive::default();
        live.show(0.25);
        assert_eq!(live.level.get(), 0.25);
        assert_eq!(live.percent.get().as_ref(), "25%");
        live.show(2.0);
        assert_eq!(live.thumb.get()[0], VOCALS_W - VOCALS_THUMB);
        assert_eq!(live.percent.get().as_ref(), "100%");
    }

    #[test]
    fn the_font_list_fits_the_miniplayer_takes_arrow_keys_and_closes_with_the_lyrics() {
        let mut s = playing_with_lyrics(Arc::new(MockPlayback::default()));
        s.panel = Panel::None;
        s.volume = 0.5;
        s.mini.active = true;
        s.mini.style = crate::ui::mini::MiniStyle::Strip;
        s.mini.panel = Panel::Lyrics;
        let (w, h) = crate::ui::mini::STRIP_DRAWER_SIZE;
        let mut rt = Runtime::new(s, crate::ui::view, (w, h), Env::default());
        rt.on_key = Some(crate::keys::on_key);
        rt.frame(0.0);
        rt.frame(0.5);
        rt.click("mini-lyrics-options");
        rt.frame(1.0);
        rt.click("lyrics-options-font-menu");
        rt.frame(1.5);
        rt.frame(2.0);
        let [_, y, _, list_h] = rt.presented("font-list").unwrap().0;
        assert!(y >= 0.0 && y + list_h <= h, "{y} + {list_h} is outside {h}");

        let press = |rt: &mut Runtime<Lyra>, key| {
            rt.key(rune::KeyEvent {
                key,
                mods: rune::Mods::default(),
            });
        };
        press(&mut rt, rune::Key::Down);
        press(&mut rt, rune::Key::Down);
        rt.frame(2.1);
        assert_eq!(rt.state.volume, 0.5, "arrows move through the list");
        assert_eq!(rt.state.lyrics_font, theme::LyricsFont::Sans);
        press(&mut rt, rune::Key::Right);
        press(&mut rt, rune::Key::Text("l".into()));
        rt.frame(2.15);
        assert_eq!(rt.state.mini.panel, Panel::Lyrics, "shortcuts wait");
        press(&mut rt, rune::Key::Enter);
        rt.frame(2.2);
        // The first Down shows where the list is, the second moves on.
        assert_eq!(rt.state.lyrics_font, theme::LyricsFont::Serif);
        assert_eq!(rt.state.font_menu, None);

        rt.click("lyrics-options-font-menu");
        rt.frame(3.0);
        rt.update(|s, tx| s.toggle_lyrics(tx));
        rt.frame(4.0);
        assert!(rt.find("font-list").is_none());
        rt.state.close_hidden_menus();
        assert!(rt.state.font_menu.is_none() && !rt.state.lyrics_options_open);
    }
}
