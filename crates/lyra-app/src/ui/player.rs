//! The player chrome: a Liquid Glass capsule floating along the bottom of the content, a glass
//! inspector for lyrics and the queue, and full-screen Now Playing with an artwork-driven blur.

use std::f32::consts::PI;

use lyra_core::Track;
use rune::{
    Beat, Color, El, LoopSpec, Phase, Sequence, SurfaceFit, Transition, col, el, row, text,
};

use crate::app::{LibTab, Lyra, Page, Panel};
use crate::icons;
use crate::progress::Bar;
use crate::queue::Repeat;
use crate::theme::{self, Theme};
use crate::ui::kit::{self, Tint, artwork, glass, ic, icon_btn, toggle_btn};
use crate::ui::menu::{self, MenuTarget};
use crate::ui::{BAR_H, INSET, PANEL_R, TOP, now_palette};

const NP_ART: &str = "np-art";

// ── Player capsule ───────────────────────────────────────────────────────────

/// Whether the page under the capsule is mostly artwork, where glass is hardest to read.
fn busy_page(s: &Lyra) -> bool {
    matches!(
        s.page,
        Page::Home
            | Page::Browse
            | Page::Radio
            | Page::Genre(_)
            | Page::Search
            | Page::Artist(_)
            | Page::Library(
                LibTab::Recent
                    | LibTab::Artists
                    | LibTab::Albums
                    | LibTab::MadeForYou
                    | LibTab::Playlists
            )
    )
}

/// The floating player: artwork, title and artist on the left; transport over a thin scrubber
/// in the middle; the honest stream format, volume, lyrics and queue on the right. Clicking
/// the artwork or title opens full-screen Now Playing.
pub fn bar(s: &Lyra, lead: f32, width: f32, t: Theme) -> El {
    let compact = width < 1050.0;
    let show_quality = width >= 720.0;
    let show_volume = width >= 610.0;
    let show_secondary = width >= 545.0;
    let show_panels = width >= 430.0;
    // The playbar "…" (MiniPlayer and the current song) needs 32pt. Below this
    // width the transport is already at its minimum, so the button would push
    // the song title into the shuffle control. Ctrl+Alt+M still toggles MiniPlayer.
    let show_more = width >= 744.0;
    let more_w = if show_more { 32.0 } else { 0.0 };
    let transport_w = if !show_secondary {
        (width - 290.0 - more_w).clamp(136.0, 200.0)
    } else if !show_volume {
        (width - 355.0 - more_w).clamp(188.0, 240.0)
    } else {
        (width - 515.0 - more_w).clamp(196.0, 350.0)
    };
    let left = bar_now(s, t);
    let centre = col()
        .key("bar-centre")
        .w(transport_w)
        .shrink()
        .gap(1.0)
        .items_center()
        .opacity(
            if s.now.is_some()
                || s.queue
                    .station()
                    .is_some_and(|session| session.station.is_stream())
            {
                1.0
            } else {
                0.4
            },
        )
        .child(bar_transport(s, show_secondary, t))
        .child(
            if s.queue
                .station()
                .is_some_and(|session| session.station.is_stream())
            {
                bar_live_note(t)
            } else {
                bar_scrubber(s, transport_w < 175.0, t)
            },
        );
    let mut right = row().key("bar-right").gap(2.0).center_y().justify_end();
    if show_volume {
        right = right.w(0.0).grow(1.0).min_w(0.0);
        let volume = volume_slider(
            s,
            if compact { 66.0 } else { 76.0 },
            t.text2,
            t.track,
            t.text2,
            t.dark,
        );
        let mut audio = if compact { col() } else { row() };
        audio = audio
            .center_y()
            .items_center()
            .gap(if compact { 0.0 } else { 12.0 });
        if let Some(q) = &s.quality
            && show_quality
        {
            audio = audio.child(kit::stream_readout("bar-quality", q, t.text2));
        }
        right = right
            .child(audio.child(volume))
            .child(el().w(4.0))
            .child(super::sound::output_button(s, t));
    }
    if show_panels {
        right = right
            .child(
                toggle_btn(
                    "lyrics-toggle",
                    &icons::LYRICS,
                    15.5,
                    s.panel == Panel::Lyrics,
                    "Lyrics",
                    t,
                )
                .on_press(|s: &mut Lyra| {
                    s.sidebar_overlay = false;
                    s.panel = if s.panel == Panel::Lyrics {
                        Panel::None
                    } else {
                        Panel::Lyrics
                    };
                }),
            )
            .child(
                toggle_btn(
                    "queue-toggle",
                    &icons::QUEUE,
                    15.5,
                    s.panel == Panel::Queue,
                    "Playing next",
                    t,
                )
                .on_press(|s: &mut Lyra| {
                    s.sidebar_overlay = false;
                    s.panel = if s.panel == Panel::Queue {
                        Panel::None
                    } else {
                        Panel::Queue
                    };
                }),
            );
        if show_more {
            right = right.child(menu::more_button(
                "bar-more".into(),
                "Player options",
                28.0,
                MenuTarget::Player,
                t,
            ));
        }
    }

    let mut bar_row = row()
        .key("player")
        .pin(Some(lead + INSET), None, Some(INSET), Some(INSET))
        .h(BAR_H)
        .pl(9.0)
        .pr(14.0)
        .gap(if compact { 8.0 } else { 18.0 })
        .center_y()
        .clip_rounded(BAR_H / 2.0)
        .motion(theme::GLIDE)
        .child(left)
        .child(centre);
    if show_volume || show_panels {
        bar_row = bar_row.child(right);
    }
    let capsule = glass(bar_row, BAR_H / 2.0, Tint::Bar, t);
    // Better than a fixed tint: over artwork grids the glass frosts further so the title,
    // times and controls keep their contrast whatever scrolls beneath.
    if busy_page(s) && !t.glass.solid {
        capsule.fill(t.glass.bar.alpha((t.glass.bar.a + 0.08).min(0.94)))
    } else {
        capsule
    }
}

fn bar_now(s: &Lyra, t: Theme) -> El {
    let side = BAR_H - 18.0;
    let left = row()
        .key("bar-now")
        .w(0.0)
        .grow(1.0)
        .min_w(0.0)
        .gap(11.0)
        .center_y();
    let Some(tr) = s.now.as_ref() else {
        if let Some(session) = s
            .queue
            .station()
            .filter(|session| session.station.is_stream())
        {
            return left.child(station_hold(s, &session.station, side, t));
        }
        return left
            .child(
                el().size(side, side)
                    .radius(8.0)
                    .continuous_corners()
                    .center()
                    .fill(t.control)
                    .child(ic(&icons::NOTE, 16.0, t.text3)),
            )
            .child(text("Not playing").font(theme::SMALL).color(t.text3));
    };
    let art = el()
        .key("np-art-btn")
        .size(side, side)
        .hover_group()
        .role("button")
        .label("Open Now Playing")
        .focusable(true)
        .on_press(|s: &mut Lyra| s.open_fullscreen())
        .child(
            artwork(s, tr.artwork.as_ref(), side, side, 8.0, t)
                .matched(NP_ART)
                .matched_motion(theme::FLIGHT),
        )
        .child(
            el().pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .radius(8.0)
                .center()
                .fill(Color::BLACK.alpha(0.45))
                .group_opacity(0.0, 1.0)
                .child(ic(&icons::EXPAND, 13.0, Color::WHITE)),
        );
    let mut title = row().w_full().min_w(0.0).gap(6.0).center_y().child(
        text(tr.title.as_str())
            .font(theme::SMALL_STRONG)
            .color(t.text)
            .shrink()
            .truncate(),
    );
    if tr.explicit {
        title = title.child(kit::explicit_mark(t));
    }
    left.child(art).child(
        col()
            .key("bar-meta")
            .grow(1.0)
            .shrink()
            .min_w(0.0)
            .gap(1.0)
            .role("button")
            .label("Open Now Playing")
            .focusable(true)
            .on_press(|s: &mut Lyra| s.open_fullscreen())
            .child(title)
            .child(
                text(now_subtitle(s, tr))
                    .font(theme::CARD_SUB)
                    .color(t.text2)
                    .w_full()
                    .truncate(),
            ),
    )
}

fn now_subtitle(s: &Lyra, tr: &Track) -> String {
    if let Some(session) = s.queue.station() {
        format!("Station · {}", session.station.name)
    } else {
        format!("{} — {}", tr.artist, tr.album)
    }
}

fn station_hold(s: &Lyra, station: &lyra_core::Station, side: f32, t: Theme) -> El {
    row()
        .key("bar-station")
        .w_full()
        .gap(11.0)
        .center_y()
        .child(artwork(s, station.artwork.as_ref(), side, side, 8.0, t).key("station-art"))
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(1.0)
                .child(
                    text(station.name.as_str())
                        .font(theme::SMALL_STRONG)
                        .color(t.text)
                        .w_full()
                        .truncate(),
                )
                .child(
                    text("Station · Not yet playable")
                        .key("station-unplayable")
                        .font(theme::CARD_SUB)
                        .color(t.text2)
                        .w_full()
                        .truncate(),
                ),
        )
}

fn bar_live_note(t: Theme) -> El {
    row()
        .key("bar-live")
        .w_full()
        .h(14.0)
        .center()
        .child(text("Live").font(theme::NUM_TINY).color(t.text3))
}

/// Morphing play/pause glyph without any glowing orb.
pub(super) fn play_glyph(playing: bool, size: f32, color: Color) -> El {
    let glyph = if playing { &icons::PAUSE } else { &icons::PLAY };
    el().key(if playing { "g-pause" } else { "g-play" })
        .center()
        .transition(Transition::scale(0.55).combined(Transition::opacity()))
        .transition_motion(theme::SNAP, rune::Spring::new(0.14, 0.0))
        .offset(if playing { 0.0 } else { size * 0.04 }, 0.0)
        .child(ic(glyph, size, color))
}

fn bar_transport(s: &Lyra, show_secondary: bool, t: Theme) -> El {
    let playing = s.is_playing();
    let has = s.now.is_some();
    let shuffle = s.queue.shuffle();
    let repeat = s.repeat();
    let rep_icon = if repeat == Repeat::One {
        &icons::REPEAT_ONE
    } else {
        &icons::REPEAT
    };
    let ink = if has { t.text } else { t.text3 };

    let play_btn = el()
        .key("play-pause")
        .size(34.0, 30.0)
        .radius(8.0)
        .center()
        .hover(t.glass.hover)
        .press(t.press)
        .press_scale(0.9)
        .motion(theme::SNAP)
        .role("button")
        .label(if playing { "Pause" } else { "Play" })
        .focusable(true)
        .on_press(|s: &mut Lyra| s.toggle_play())
        .child(play_glyph(playing, 21.0, ink));

    let mut r = row().key("transport").gap(8.0).h(30.0).center_y();
    if show_secondary {
        r = r.child(
            toggle_btn("shuffle", &icons::SHUFFLE, 13.5, shuffle, "Shuffle", t)
                .size(28.0, 28.0)
                .on_press(|s: &mut Lyra| s.toggle_shuffle()),
        );
    }
    r = r
        .child(
            icon_btn("prev", &icons::PREV, 17.0, ink, "Previous", t)
                .size(32.0, 28.0)
                .on_press(|s: &mut Lyra| s.prev()),
        )
        .child(play_btn)
        .child(
            icon_btn("next", &icons::NEXT, 17.0, ink, "Next", t)
                .size(32.0, 28.0)
                .on_press(|s: &mut Lyra| s.next()),
        );
    if show_secondary {
        r = r.child(
            toggle_btn(
                "repeat",
                rep_icon,
                13.5,
                repeat != Repeat::Off,
                match repeat {
                    Repeat::Off => "Repeat",
                    Repeat::All => "Repeat all",
                    Repeat::One => "Repeat one",
                },
                t,
            )
            .size(28.0, 28.0)
            .on_press(|s: &mut Lyra| s.cycle_repeat()),
        );
    }
    r
}

/// Widest label the clock can show for this track. Live text does not relayout, so the
/// box has to fit `h:mm:ss` up front. Tabular figures keep the width steady as digits change.
fn clock_sample(current: &str, duration_ms: f64, remaining: bool) -> String {
    let cap = if duration_ms <= 0.0 {
        if remaining {
            "-:--".to_string()
        } else {
            "00:00:00".to_string()
        }
    } else if remaining {
        format!("-{}", theme::fmt_time(duration_ms as u64))
    } else {
        theme::fmt_time(duration_ms as u64)
    };
    if current.chars().count() >= cap.chars().count() {
        current.to_string()
    } else {
        cap
    }
}

fn clock_label(key: &str, sample: &str, live: &rune::LiveText, color: Color) -> El {
    text(sample.to_string())
        .key(key)
        .font(theme::NUM_TINY)
        .color(color)
        .live_text(live)
}

fn fs_times(s: &Lyra, w: f32) -> El {
    let dur = s.progress.duration_ms();
    let ink = Color::WHITE.alpha(0.78);
    let elapsed = clock_sample(&s.progress.elapsed.get(), dur, false);
    let remaining = clock_sample(&s.progress.remaining.get(), dur, true);
    row()
        .key("fs-times")
        .w(w)
        .center_y()
        .child(clock_label(
            "fs-elapsed",
            &elapsed,
            &s.progress.elapsed,
            ink,
        ))
        .child(el().grow(1.0))
        .child(clock_label(
            "fs-remaining",
            &remaining,
            &s.progress.remaining,
            ink,
        ))
}

pub(super) fn live_progress_fill(s: &Lyra, fill: El) -> El {
    match s.progress.bar() {
        Bar::Still(l) => fill.live_w_frac(l),
        Bar::Running(tw) => fill.live_w_frac(tw),
    }
}

pub(super) fn scrub_drag(s: &mut Lyra, d: &mut rune::Drag, tx: &mut rune::Tx, dur: f64) {
    let f = (d.x / d.w.max(1.0)).clamp(0.0, 1.0);
    match d.phase {
        Phase::Down => s.progress.preview(f),
        Phase::Move => {
            s.progress.preview(f);
            tx.live_only();
        }
        Phase::Up => {
            s.progress.scrub = None;
            s.seek_ms(f as f64 * dur);
        }
    }
}

/// Elapsed time, a thin accent scrubber whose track brightens on hover, and remaining time.
/// Hover only tints the track, so its size, alignment and fill fraction never shift.
fn bar_scrubber(s: &Lyra, narrow: bool, t: Theme) -> El {
    let fill = live_progress_fill(
        s,
        el().key("bar-fill")
            .w_full()
            .h_full()
            .radius(1.5)
            .origin(0.0, 0.5)
            .fill(t.accent),
    );
    let dur = s.progress.duration_ms();
    let frac = s.progress.fraction(s.clock);
    let elapsed = clock_sample(&s.progress.elapsed.get(), dur, false);
    let remaining = clock_sample(&s.progress.remaining.get(), dur, true);
    let track = el()
        .key("np-progress")
        .grow(1.0)
        .h(12.0)
        .center_y()
        .hover_group()
        .role("slider")
        .label("Song position")
        .range_value((frac * 100.0) as f64, 0.0, 100.0)
        .focusable(true)
        .on_drag(move |s: &mut Lyra, d: &mut rune::Drag, tx: &mut rune::Tx| {
            scrub_drag(s, d, tx, dur);
        })
        .child(
            el().key("bar-track")
                .w_full()
                .h(3.0)
                .radius(1.5)
                .fill(t.track)
                .group_fill(t.badge_border)
                .motion(theme::SNAP)
                .child(fill),
        );
    row()
        .key("bar-scrub")
        .w_full()
        .h(14.0)
        .gap(if narrow { 5.0 } else { 8.0 })
        .center_y()
        .child(clock_label(
            "bar-elapsed",
            &elapsed,
            &s.progress.elapsed,
            t.text3,
        ))
        .child(track)
        .child(clock_label(
            "bar-remaining",
            &remaining,
            &s.progress.remaining,
            t.text3,
        ))
}

pub(super) fn volume_slider(
    s: &Lyra,
    w: f32,
    icon_color: Color,
    track_color: Color,
    fill_color: Color,
    dark: bool,
) -> El {
    let v = s.volume;
    let icon_ = if v < 0.5 {
        &icons::VOLUME_LOW
    } else {
        &icons::VOLUME
    };
    let thumb = 11.0;
    let thumb_x = ((w - thumb) * v).clamp(0.0, w - thumb);
    row()
        .key("volume")
        .gap(7.0)
        .center_y()
        .child(ic(icon_, 14.0, icon_color))
        .child(
            el().key("vol-hit")
                .w(w)
                .h(20.0)
                .center_y()
                .role("slider")
                .label("Volume")
                .range_value((v * 100.0) as f64, 0.0, 100.0)
                .focusable(true)
                .on_drag(|s: &mut Lyra, d: &mut rune::Drag, _tx: &mut rune::Tx| {
                    let f = (d.x / d.w.max(1.0)).clamp(0.0, 1.0);
                    if d.phase == Phase::Up {
                        s.set_volume(f);
                        s.save_soon();
                    } else {
                        s.volume = f;
                    }
                })
                .child(
                    el().w(w)
                        .h(3.0)
                        .radius(1.5)
                        .fill(track_color)
                        .child(el().w(w * v).h_full().radius(1.5).fill(fill_color)),
                )
                .child(
                    el().key("vol-knob")
                        .absolute(thumb_x, (20.0 - thumb) / 2.0)
                        .size(thumb, thumb)
                        .radius(thumb / 2.0)
                        .fill(if dark {
                            Color::srgb(0xE5E5EA)
                        } else {
                            Color::WHITE
                        })
                        .border(
                            if dark { 0.75 } else { 1.0 },
                            if dark {
                                Color::BLACK.alpha(0.28)
                            } else {
                                Color::srgb(0x6E6E73)
                            },
                        )
                        .shadow(
                            1.0,
                            if dark { 3.0 } else { 4.0 },
                            Color::BLACK.alpha(if dark { 0.28 } else { 0.42 }),
                        ),
                ),
        )
}

// ── Inspector (Lyrics / Playing next) ────────────────────────────────────────

/// The inspector header's close button, and the least room its title needs.
const INSPECTOR_CLOSE: f32 = 32.0;
const INSPECTOR_TITLE: f32 = 120.0;

/// A floating glass inspector on the right, full height above the player capsule, as Music's side
/// panels are. `trail` is the room the window's own buttons take from the window's right edge,
/// over the panel's top-right corner: the header keeps its title and close button clear of them.
pub fn inspector(s: &Lyra, w: f32, trail: f32, t: Theme) -> El {
    let (title, body) = match s.panel {
        Panel::Lyrics => (
            "Lyrics",
            super::lyrics::drawer(s, w - 2.0 * super::lyrics::DRAWER_PAD_X, t),
        ),
        _ => ("Playing next", playing_next_list(s, w - 24.0, t, false)),
    };
    // Clear of the window buttons by the header's own 8-point margin. Where that leaves too
    // little room for the title, the header moves down below the buttons instead.
    let clear = (trail - INSET).max(0.0);
    let header_below = clear > 0.0 && w - 18.0 - 8.0 - clear - INSPECTOR_CLOSE < INSPECTOR_TITLE;
    let head_pr = if header_below { 8.0 } else { 8.0 + clear };
    glass(
        el().key(format!("inspector-{title}"))
            .pin(None, Some(INSET), Some(INSET), Some(BAR_H + INSET * 2.0))
            .w(w)
            .clip_rounded(PANEL_R)
            .transition(Transition::offset(28.0, 0.0).combined(Transition::opacity()))
            .transition_motion(theme::GLIDE, rune::Spring::new(0.20, 0.0))
            .child(
                col()
                    .w_full()
                    .h_full()
                    .min_h(0.0)
                    .children(header_below.then(|| el().h(TOP - INSET).a11y_hidden()))
                    .child(
                        row()
                            .key("inspector-head")
                            .h(TOP - INSET)
                            .w_full()
                            .pl(18.0)
                            .pr(head_pr)
                            .center_y()
                            .child(text(title).font(theme::H3).color(t.text).grow(1.0))
                            .child(
                                icon_btn("close-drawer", &icons::CLOSE, 13.5, t.text2, "Close", t)
                                    .on_press(|s: &mut Lyra| s.panel = Panel::None),
                            ),
                    )
                    .child({
                        let mut scroll = col()
                            .key("drawer-scroll")
                            .w_full()
                            .grow(1.0)
                            .min_h(0.0)
                            .scroll(rune::ScrollSpec {
                                stick_bottom: false,
                            })
                            .scroll_edge_fade(18.0);
                        if s.panel == Panel::Lyrics {
                            let hand = s.lyric_hand.clone();
                            scroll = scroll.on_scroll_offset(move |pos| {
                                crate::ui::lyrics::note_scroll(&hand, pos);
                            });
                        }
                        scroll.child(body)
                    }),
            ),
        PANEL_R,
        Tint::Panel,
        t,
    )
}

pub(super) fn playing_next_list(s: &Lyra, w: f32, t: Theme, on_dark: bool) -> El {
    let hdr_color = if on_dark {
        Color::WHITE.alpha(0.55)
    } else {
        t.text3
    };
    let mut c = col()
        .key("up-next")
        .w_full()
        .px(12.0)
        .pt(12.0)
        .pb(20.0)
        .gap(2.0);
    let mut header = row().w_full().center_y().pl(8.0).pb(6.0).child(
        text(if s.now.is_some() {
            "Now playing"
        } else {
            "Queue"
        })
        .font(theme::SIDEBAR_SECTION)
        .color(hdr_color)
        .grow(1.0),
    );
    if s.queue.station().is_none() {
        let label = if s.autoplay {
            "Turn off Autoplay"
        } else {
            "Turn on Autoplay"
        };
        let ink = if s.autoplay { Color::WHITE } else { hdr_color };
        let mut button = icon_btn("autoplay", &icons::INFINITY, 19.0, ink, label, t)
            .checked(s.autoplay)
            .on_press(|s: &mut Lyra| s.toggle_autoplay());
        if s.autoplay {
            button = button.fill(t.accent);
        }
        header = header.child(button);
    }
    c = c.child(header);
    if let Some(tr) = &s.now {
        c = c.child(queue_row(s, tr, None, w, true, t, on_dark));
    }
    let up = s.queue.upcoming(30);
    let explicit = s.queue.remaining();
    if up.is_empty() {
        if s.now.is_some() && s.queue.station().is_none() {
            let message = if !s.autoplay {
                "Turn on Autoplay to hear similar songs."
            } else if s.recommendations.loading {
                "Finding similar songs…"
            } else {
                "No recommendations available."
            };
            return c.child(
                text(message)
                    .font(theme::SMALL)
                    .color(hdr_color)
                    .padding(8.0)
                    .wrap(),
            );
        }
        if on_dark {
            return c.child(
                col()
                    .w_full()
                    .py(48.0)
                    .gap(8.0)
                    .items_center()
                    .child(
                        text("Nothing playing next")
                            .font(theme::H3)
                            .color(Color::WHITE.alpha(0.85)),
                    )
                    .child(
                        text("Play an album or playlist to build a queue.")
                            .font(theme::BODY)
                            .color(Color::WHITE.alpha(0.55)),
                    ),
            );
        }
        return c.child(kit::empty_state(
            "queue-empty",
            &icons::QUEUE,
            "Nothing playing next",
            "Play an album or playlist to build a queue.",
            t,
        ));
    }
    let section = |title: &'static str| {
        text(title)
            .font(theme::SIDEBAR_SECTION)
            .color(hdr_color)
            .px(8.0)
            .pt(14.0)
            .pb(if s.queue.station().is_some() {
                0.0
            } else {
                6.0
            })
    };
    let suggestions =
        s.queue.station().is_none() && s.repeat() == Repeat::Off && up.len() > explicit;
    if !suggestions || explicit > 0 {
        c = c.child(section("Playing next"));
    }
    if s.queue.station().is_some() {
        let note = if on_dark {
            Color::WHITE.alpha(0.55)
        } else {
            t.text3
        };
        c = c.child(
            text("This station plays in order.")
                .key("station-queue-note")
                .font(theme::SMALL)
                .color(note)
                .px(8.0)
                .pb(6.0),
        );
    }
    for (k, tr) in up.iter().enumerate() {
        if suggestions && k == explicit {
            c = c.child(section("Autoplay · Similar songs"));
        }
        c = c.child(queue_row(s, tr, Some(k), w, false, t, on_dark));
    }
    c
}

fn queue_row(
    s: &Lyra,
    tr: &Track,
    k: Option<usize>,
    w: f32,
    current: bool,
    t: Theme,
    on_dark: bool,
) -> El {
    let title_c = if current {
        if on_dark { Color::WHITE } else { t.accent_text }
    } else if on_dark {
        Color::WHITE.alpha(0.92)
    } else {
        t.text
    };
    let sub_c = if on_dark {
        Color::WHITE.alpha(0.60)
    } else {
        t.text2
    };
    let time_c = if on_dark {
        Color::WHITE.alpha(0.45)
    } else {
        t.text3
    };
    let hover_c = if on_dark {
        Color::WHITE.alpha(0.08)
    } else {
        t.hover
    };
    let sep_c = if on_dark {
        Color::WHITE.alpha(0.08)
    } else {
        t.sep_subtle
    };
    let eq_c = if on_dark { Color::WHITE } else { t.accent };

    let mut r = row()
        .key(format!("q-{}-{}", tr.id, k.map(|k| k as i64).unwrap_or(-1)))
        .w(w)
        .h(50.0)
        .px(8.0)
        .gap(10.0)
        .center_y()
        .radius(6.0)
        .hover(hover_c)
        .press(if on_dark {
            Color::WHITE.alpha(0.16)
        } else {
            t.press
        })
        .child(
            el().pin(Some(8.0), None, Some(8.0), Some(0.0))
                .h(t.hair)
                .fill(sep_c)
                .a11y_hidden(),
        )
        .child(kit::thumb(s, tr, 36.0, t))
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(1.0)
                .child(
                    text(tr.title.as_str())
                        .font(theme::CARD_TITLE)
                        .color(title_c)
                        .w_full()
                        .truncate(),
                )
                .child(
                    text(tr.artist.as_str())
                        .font(theme::SMALL)
                        .color(sub_c)
                        .w_full()
                        .truncate(),
                ),
        );
    if current {
        r = r
            .fill(if on_dark {
                Color::WHITE.alpha(0.10)
            } else {
                t.sidebar_sel
            })
            .child(kit::equalizer("q-eq", s.is_playing(), eq_c));
    } else {
        r = r.child(
            text(theme::fmt_time(tr.duration_ms))
                .font(theme::NUM)
                .color(time_c),
        );
    }
    if current {
        // The playing row is already in view here; activate it to reveal that song in its list.
        r = r
            .role("button")
            .label(tr.title.as_str())
            .focusable(true)
            .on_press(|s: &mut Lyra, tx: &mut rune::Tx| {
                s.panel = Panel::None;
                s.go_to_current(tx);
            });
    } else if let Some(k) = k.filter(|_| s.queue.station().is_none()) {
        r = r
            .role("button")
            .label(tr.title.as_str())
            .focusable(true)
            .on_press(move |s: &mut Lyra| s.jump_upcoming(k));
    }
    r
}

// ── Full-screen Now Playing + Lyrics ─────────────────────────────────────────

/// Slow Ken Burns on the blurred artwork. One cycle is long enough to read as atmosphere.
static FS_ART_DRIFT: [Beat; 3] = [
    Beat::new(0.0),
    Beat::new(22.0).translate(-36.0, 22.0).scale(1.06),
    Beat::new(44.0),
];

/// Blurred artwork backdrop for full-screen Now Playing. The colour comes from the cover;
/// it drifts slowly, and holds still under Reduce Motion.
fn fullscreen_backdrop(s: &Lyra, w: f32, h: f32, reduced: bool) -> El {
    let pal = now_palette(s);
    let base = pal.fs_base();
    let key = s
        .now
        .as_ref()
        .and_then(|t| t.album_id.clone())
        .unwrap_or_else(|| "idle".into());

    let mut wash = el()
        .key(format!("fs-wash-{key}"))
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(base)
        .transition(Transition::opacity())
        .transition_motion(theme::WASH, theme::WASH);

    if let Some(a) = s.now.as_ref().and_then(|tr| s.art.get(tr.artwork.as_ref())) {
        let mut art_bg = el()
            .key("fs-art-blur")
            .absolute(-w * 0.18, -h * 0.18)
            .size(w * 1.36, h * 1.36)
            .pixels_fit(&a.px, SurfaceFit::Fill)
            .blur(72.0)
            .opacity(0.72);
        if !reduced {
            art_bg = art_bg.looping(LoopSpec::sequence(Sequence::new(&FS_ART_DRIFT).repeating()));
        }
        wash = wash.child(art_bg);
    }

    el().key("fs-backdrop")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .clip_rounded(0.0)
        .a11y_hidden()
        .child(wash)
        .child(
            el().key("fs-scrim")
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .linear_gradient(
                    PI,
                    [
                        (0.0, Color::BLACK.alpha(0.46)),
                        (0.5, Color::BLACK.alpha(0.55)),
                        (1.0, Color::BLACK.alpha(0.68)),
                    ],
                ),
        )
}

fn fs_live(s: &Lyra, station: &lyra_core::Station, w: f32, h: f32, t: Theme) -> El {
    let side = (w.min(h) * 0.42).clamp(160.0, 320.0);
    col()
        .key("fs-live")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .center()
        .gap(16.0)
        .child(artwork(s, station.artwork.as_ref(), side, side, 12.0, t).key("fs-live-art"))
        .child(
            text(station.name.as_str())
                .font(theme::PAGE_TITLE)
                .color(Color::WHITE)
                .w((w - 48.0).max(200.0))
                .truncate(),
        )
        .child(
            text("Station")
                .font(theme::BODY)
                .color(Color::WHITE.alpha(0.72)),
        )
        .child(
            text("Not yet playable")
                .font(theme::SMALL)
                .color(Color::WHITE.alpha(0.55)),
        )
}

pub fn fullscreen(
    s: &Lyra,
    w: f32,
    h: f32,
    chrome_lead: f32,
    chrome_trail: f32,
    reduced: bool,
    t: Theme,
) -> El {
    let mut root = el()
        .key("fullscreen")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .transition(Transition::opacity())
        .transition_motion(theme::GLIDE, rune::Spring::new(0.24, 0.0))
        .child(fullscreen_backdrop(s, w, h, reduced));

    let Some(tr) = s.now.as_ref() else {
        let mut held = root.child(fs_top_bar(s, chrome_lead, chrome_trail, t));
        if let Some(session) = s
            .queue
            .station()
            .filter(|session| session.station.is_stream())
        {
            held = held.child(fs_live(s, &session.station, w, h, t));
        }
        return held;
    };

    if w < 780.0 {
        let pad = (w * 0.05).clamp(16.0, 36.0);
        let content_w = (w - pad * 2.0).max(240.0);
        let compact_h = h < 700.0;
        let art_side = if compact_h { 68.0 } else { 88.0 };
        let gap = if compact_h { 10.0 } else { 14.0 };
        let art = artwork(s, tr.artwork.as_ref(), art_side, art_side, 10.0, t)
            .key("fs-art")
            .matched(NP_ART)
            .matched_motion(if reduced {
                rune::Spring::new(0.18, 0.0)
            } else {
                theme::FLIGHT
            })
            .shadow(10.0, 28.0, Color::BLACK.alpha(0.45))
            .border(1.0, Color::WHITE.alpha(0.12))
            .scale(if s.is_playing() { 1.0 } else { 0.94 })
            .motion(theme::GLIDE);
        let mut meta = col()
            .key("fs-meta")
            .grow(1.0)
            .shrink()
            .min_w(0.0)
            .gap(3.0)
            .child(
                row()
                    .w_full()
                    .min_w(0.0)
                    .gap(7.0)
                    .center_y()
                    .child(
                        text(tr.title.as_str())
                            .font(theme::SECTION)
                            .color(Color::WHITE)
                            .shrink()
                            .truncate(),
                    )
                    .child_opt(tr.explicit.then(kit::explicit_mark_light)),
            )
            .child(
                text(now_subtitle(s, tr))
                    .font(theme::BODY)
                    .color(Color::WHITE.alpha(0.68))
                    .w_full()
                    .truncate(),
            );
        if let Some(q) = &s.quality {
            meta = meta.child(el().pt(2.0).child(kit::stream_readout(
                "fs-quality",
                q,
                Color::WHITE.alpha(0.54),
            )));
        }
        let header = row()
            .key("fs-left")
            .w(content_w)
            .gap(14.0)
            .center_y()
            .child(art)
            .child(meta);

        let controls_h = if compact_h { 126.0 } else { 134.0 };
        let panel_h = (h - (TOP + 6.0) - art_side - controls_h - gap * 2.0 - 20.0).max(160.0);
        let panel_wrap =
            (s.fs_panel != Panel::None).then(|| fs_panel_view(s, content_w, panel_h, reduced, t));

        let vol_w = (content_w - 80.0).clamp(120.0, 220.0);
        let controls = col()
            .key("fs-controls")
            .w(content_w)
            .gap(if compact_h { 8.0 } else { 12.0 })
            .items_center()
            .child(
                col()
                    .w(content_w)
                    .gap(4.0)
                    .child(fs_progress(s, content_w))
                    .child(fs_times(s, content_w)),
            )
            .child(fs_transport(s))
            .child(
                row()
                    .gap(8.0)
                    .center_y()
                    .child(volume_slider(
                        s,
                        vol_w,
                        Color::WHITE.alpha(0.55),
                        Color::WHITE.alpha(0.22),
                        Color::WHITE.alpha(0.88),
                        true,
                    ))
                    .child(ic(&icons::VOLUME, 14.0, Color::WHITE.alpha(0.65))),
            );

        let mut stack = col()
            .pin(Some(0.0), Some(TOP + 6.0), Some(0.0), Some(0.0))
            .px(pad)
            .pb(16.0)
            .gap(gap)
            .items_center()
            .child(header);
        if let Some(panel) = panel_wrap {
            stack = stack.child(panel);
        } else {
            stack = stack.child(el().grow(1.0).min_h(0.0));
        }
        root = root
            .child(stack.child(controls))
            .child(fs_top_bar(s, chrome_lead, chrome_trail, t));
        return root;
    }

    let pad = ((w - 640.0) * 0.12).clamp(18.0, 72.0);
    let gap = ((w - 640.0) * 0.14).clamp(24.0, 84.0);
    let columns = w - 2.0 * pad - gap;
    let left_w = (columns * 0.44).clamp(260.0, 440.0);
    let art_side = (h - 365.0).clamp(140.0, left_w);

    let art = artwork(s, tr.artwork.as_ref(), art_side, art_side, 12.0, t)
        .key("fs-art")
        .matched(NP_ART)
        .matched_motion(if reduced {
            rune::Spring::new(0.18, 0.0)
        } else {
            theme::FLIGHT
        })
        .shadow(22.0, 60.0, Color::BLACK.alpha(0.48))
        .border(1.0, Color::WHITE.alpha(0.12))
        .scale(if s.is_playing() { 1.0 } else { 0.94 })
        .motion(theme::GLIDE);

    let mut meta = col()
        .key("fs-meta")
        .w(left_w)
        .gap(4.0)
        .child(
            row()
                .w(left_w)
                .gap(7.0)
                .center_y()
                .child(
                    text(tr.title.as_str())
                        .font(theme::SECTION)
                        .color(Color::WHITE)
                        .shrink()
                        .truncate(),
                )
                .child_opt(tr.explicit.then(kit::explicit_mark_light)),
        )
        .child(
            text(now_subtitle(s, tr))
                .font(theme::H3)
                .color(Color::WHITE.alpha(0.68))
                .w(left_w)
                .truncate(),
        );
    if let Some(q) = &s.quality {
        meta = meta.child(el().pt(4.0).child(kit::stream_readout(
            "fs-quality",
            q,
            Color::WHITE.alpha(0.54),
        )));
    }

    let left = col()
        .key("fs-left")
        .w(left_w)
        .gap(18.0)
        .items_center()
        .child(art)
        .child(meta)
        .child(
            col()
                .w(left_w)
                .gap(5.0)
                .child(fs_progress(s, left_w))
                .child(fs_times(s, left_w)),
        )
        .child(fs_transport(s))
        .child(
            row()
                .gap(8.0)
                .center_y()
                .child(volume_slider(
                    s,
                    180.0,
                    Color::WHITE.alpha(0.55),
                    Color::WHITE.alpha(0.22),
                    Color::WHITE.alpha(0.88),
                    true,
                ))
                .child(ic(&icons::VOLUME, 14.0, Color::WHITE.alpha(0.65))),
        );

    let right = (s.fs_panel != Panel::None).then(|| {
        let right_w = (columns - left_w).min(620.0);
        let panel_h = (h - TOP - 44.0).clamp(240.0, (h - TOP - 24.0).max(240.0));
        fs_panel_view(s, right_w, panel_h, reduced, t)
    });

    let mut stage = row()
        .pin(Some(0.0), Some(TOP), Some(0.0), Some(0.0))
        .px(pad)
        .gap(gap)
        .center()
        .child(left);
    if let Some(right) = right {
        stage = stage.child(right);
    }
    root = root
        .child(stage)
        .child(fs_top_bar(s, chrome_lead, chrome_trail, t));
    root
}

fn fs_panel_view(s: &Lyra, panel_w: f32, panel_h: f32, reduced: bool, t: Theme) -> El {
    let panel = if s.fs_panel == Panel::Queue {
        el().key("fs-queue")
            .w(panel_w)
            .h(panel_h)
            .clip_rounded(12.0)
            .child(
                col()
                    .w_full()
                    .h_full()
                    .min_h(0.0)
                    .scroll(rune::ScrollSpec {
                        stick_bottom: false,
                    })
                    .scroll_edge_fade(32.0)
                    .child(playing_next_list(s, panel_w - 24.0, t, true)),
            )
    } else {
        super::lyrics::big(s, panel_w, panel_h, reduced)
    };
    el().key(format!("fs-panel-{:?}", s.fs_panel))
        .w(panel_w)
        .transition(Transition::offset(0.0, 12.0).combined(Transition::opacity()))
        .child(panel)
}

fn fs_top_bar(s: &Lyra, chrome_lead: f32, chrome_trail: f32, t: Theme) -> El {
    // Glass over the artwork blur is always the dark variant: the backdrop is always dark.
    let mut g = Theme::resolve(true, 1.0);
    g.hair = t.hair;
    g.glass.solid = t.glass.solid;
    let tab = |key: &str, label: &str, active: bool, target: Panel| {
        el().key(key)
            .h(28.0)
            .px(12.0)
            .center()
            .radius(14.0)
            .fill(if active {
                Color::WHITE.alpha(0.18)
            } else {
                Color::TRANSPARENT
            })
            .hover(Color::WHITE.alpha(0.10))
            .press(Color::WHITE.alpha(0.18))
            .role("tab")
            .label(label)
            .checked(active)
            .focusable(true)
            .on_press(move |s: &mut Lyra| s.set_fs_panel(target))
            .child(text(label).font(theme::SMALL_STRONG).color(if active {
                Color::WHITE
            } else {
                Color::WHITE.alpha(0.65)
            }))
    };

    row()
        .key("fs-top")
        .pin(Some(0.0), Some(0.0), Some(0.0), None)
        .h(TOP + 6.0)
        .pl((chrome_lead + 12.0).max(22.0))
        .pr((chrome_trail + 12.0).max(22.0))
        .center_y()
        .window_drag()
        .child(glass(
            el().key("fs-close")
                .size(34.0, 34.0)
                .center()
                .hover_brightness(1.25)
                .press_scale(0.94)
                .motion(theme::SNAP)
                .role("button")
                .label("Close Now Playing")
                .focusable(true)
                .on_press(|s: &mut Lyra| s.fullscreen = false)
                .child(ic(&icons::CHEVRON_DOWN, 18.0, Color::WHITE)),
            17.0,
            Tint::Button,
            g,
        ))
        .child(el().grow(1.0))
        .child(glass(
            row()
                .key("fs-tabs")
                .gap(2.0)
                .padding(3.0)
                .child(tab(
                    "fs-tab-lyrics",
                    "Lyrics",
                    s.fs_panel == Panel::Lyrics,
                    Panel::Lyrics,
                ))
                .child(tab(
                    "fs-tab-queue",
                    "Playing next",
                    s.fs_panel == Panel::Queue,
                    Panel::Queue,
                )),
            17.0,
            Tint::Button,
            g,
        ))
}

fn fs_progress(s: &Lyra, w: f32) -> El {
    let fill = live_progress_fill(
        s,
        el().key("fs-fill")
            .w_full()
            .h_full()
            .radius(2.5)
            .origin(0.0, 0.5)
            .fill(Color::WHITE.alpha(0.90)),
    );
    let dur = s.progress.duration_ms();
    let frac = s.progress.fraction(s.clock);
    el().key("fs-progress")
        .w(w)
        .h(18.0)
        .center_y()
        .hover_group()
        .role("slider")
        .label("Song position")
        .range_value((frac * 100.0) as f64, 0.0, 100.0)
        .focusable(true)
        .on_drag(move |s: &mut Lyra, d: &mut rune::Drag, tx: &mut rune::Tx| {
            scrub_drag(s, d, tx, dur);
        })
        .child(
            el().key("fs-track")
                .w_full()
                .h(4.5)
                .radius(2.25)
                .fill(Color::WHITE.alpha(0.22))
                .group_fill(Color::WHITE.alpha(0.32))
                .motion(theme::SNAP)
                .child(fill),
        )
}

fn fs_transport(s: &Lyra) -> El {
    let playing = s.is_playing();
    let shuffle = s.queue.shuffle();
    let repeat = s.repeat();
    let rep_icon = if repeat == Repeat::One {
        &icons::REPEAT_ONE
    } else {
        &icons::REPEAT
    };

    let btn = |key: &str, icon_: &'static rune::Icon, sz: f32, active: bool, label: &str| {
        let mut e = el()
            .key(key)
            .size(sz + 18.0, sz + 18.0)
            .radius(8.0)
            .center()
            .hover(Color::WHITE.alpha(0.12))
            .press(Color::WHITE.alpha(0.20))
            .press_scale(0.92)
            .motion(theme::SNAP)
            .role("button")
            .label(label)
            .focusable(true)
            .child(ic(
                icon_,
                sz,
                if active {
                    Color::WHITE
                } else {
                    Color::WHITE.alpha(0.60)
                },
            ));
        if active {
            e = e.fill(Color::WHITE.alpha(0.14));
        }
        e
    };

    let play_btn = el()
        .key("play-pause")
        .size(48.0, 48.0)
        .radius(24.0)
        .center()
        .hover(Color::WHITE.alpha(0.14))
        .press(Color::WHITE.alpha(0.22))
        .press_scale(0.92)
        .motion(theme::SNAP)
        .role("button")
        .label(if playing { "Pause" } else { "Play" })
        .focusable(true)
        .on_press(|s: &mut Lyra| s.toggle_play())
        .child(play_glyph(playing, 30.0, Color::WHITE));

    row()
        .key("transport")
        .gap(16.0)
        .center_y()
        .child(
            btn("shuffle", &icons::SHUFFLE, 16.0, shuffle, "Shuffle")
                .on_press(|s: &mut Lyra| s.toggle_shuffle()),
        )
        .child(
            el().key("prev")
                .size(40.0, 40.0)
                .radius(8.0)
                .center()
                .hover(Color::WHITE.alpha(0.12))
                .press(Color::WHITE.alpha(0.20))
                .press_scale(0.92)
                .motion(theme::SNAP)
                .role("button")
                .label("Previous")
                .focusable(true)
                .on_press(|s: &mut Lyra| s.prev())
                .child(ic(&icons::PREV, 22.0, Color::WHITE)),
        )
        .child(play_btn)
        .child(
            el().key("next")
                .size(40.0, 40.0)
                .radius(8.0)
                .center()
                .hover(Color::WHITE.alpha(0.12))
                .press(Color::WHITE.alpha(0.20))
                .press_scale(0.92)
                .motion(theme::SNAP)
                .role("button")
                .label("Next")
                .focusable(true)
                .on_press(|s: &mut Lyra| s.next())
                .child(ic(&icons::NEXT, 22.0, Color::WHITE)),
        )
        .child(
            btn(
                "repeat",
                rep_icon,
                16.0,
                repeat != Repeat::Off,
                match repeat {
                    Repeat::Off => "Repeat",
                    Repeat::All => "Repeat all",
                    Repeat::One => "Repeat one",
                },
            )
            .on_press(|s: &mut Lyra| s.cycle_repeat()),
        )
}

trait ChildOpt {
    fn child_opt(self, c: Option<El>) -> El;
}

impl ChildOpt for El {
    fn child_opt(self, c: Option<El>) -> El {
        match c {
            Some(c) => self.child(c),
            None => self,
        }
    }
}
