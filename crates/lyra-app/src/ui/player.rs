//! The player chrome: a Liquid Glass capsule floating along the bottom of the content, a glass
//! inspector for lyrics and the queue, and full-screen Now Playing with an artwork-driven blur.

use std::borrow::Cow;
use std::f32::consts::PI;

use lyra_core::{StreamQuality, Track};
use rune::{
    Beat, Color, Cursor, El, Icon, LoopSpec, Phase, Sequence, Shadow, SurfaceFit, Transition, col,
    el, memo, row, text,
};

use crate::app::{LibTab, Lyra, Page, Panel, PlaybarStyle};
use crate::icons;
use crate::queue::Repeat;
use crate::theme::{self, Theme};
use crate::ui::automix;
use crate::ui::kit::{
    self, ChildOpt, Tint, artwork, button_box, flex_col, glass, ic, icon_btn, pin_fill,
};
use crate::ui::lyrics_options;
use crate::ui::menu::{self, MenuTarget};
use crate::ui::{BAR_H, INSET, PANEL_R, TOP};

const NP_ART: &str = "np-art";
/// Shared label for live stream radio stations across all player chrome surfaces.
const LIVE_STATION_LABEL: &str = "Live radio · Not yet supported";

/// Outer corner radius of the bottom playback bar, matching the sidebar and inspector (`PANEL_R`).
const BAR_R: f32 = PANEL_R;
/// Uniform frame inset around the playback bar artwork on top, bottom, and left edges (`8pt`).
const BAR_ART_INSET: f32 = 8.0;
/// Concentric corner radius (`BAR_R - BAR_ART_INSET = 10pt`) so top, bottom, left, and diagonal
/// corner clearances are uniformly `8pt` with zero corner pinch.
const BAR_ART_R: f32 = BAR_R - BAR_ART_INSET;
/// Square album/song artwork size in the playback bar (`60 - 16 = 44pt`).
const BAR_ART_SIDE: f32 = BAR_H - 2.0 * BAR_ART_INSET;
/// Floating macOS 26 Tahoe Liquid Glass Apple Music playback capsule dimensions (`56pt` pill).
const TAHOE_BAR_H: f32 = 56.0;
const TAHOE_BAR_R: f32 = TAHOE_BAR_H / 2.0;
const TAHOE_MAX_W: f32 = 980.0;
const TAHOE_ART_SIDE: f32 = 40.0;
const TAHOE_ART_R: f32 = 9.0;

static HEART_OUTLINE: Icon = Icon {
    name: "heart-outline",
    view: 24.0,
    body: concat!(
        r#"<path d="M12 7.2C11.1 5.4 9.7 4.5 8.2 4.5C5.6 4.5 3.8 6.4 3.8 9.1C3.8 13.7 8.4 16.9 12 19.8C15.6 16.9 20.2 13.7 20.2 9.1C20.2 6.4 18.4 4.5 15.8 4.5C14.3 4.5 12.9 5.4 12 7.2Z""#,
        r#" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"/>"#
    ),
};

static HEART_FILLED: Icon = Icon {
    name: "heart-filled",
    view: 24.0,
    body: r#"<path d="M12 6.9C11.0 5.0 9.6 4.1 8.0 4.1C5.2 4.1 3.3 6.1 3.3 9.0C3.3 13.9 8.2 17.2 12 20.2C15.8 17.2 20.7 13.9 20.7 9.0C20.7 6.1 18.8 4.1 16.0 4.1C14.4 4.1 13.0 5.0 12 6.9Z" fill="currentColor"/>"#,
};

// ── Shared playback building blocks (used by bar, fullscreen, and miniplayer) ─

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

#[allow(clippy::too_many_arguments)]
pub(super) fn play_pause_btn(
    key: &str,
    playing: bool,
    w: f32,
    h: f32,
    radius: f32,
    glyph_size: f32,
    ink: Color,
    hover: Color,
    press: Color,
) -> El {
    button_box(key, w, h, radius, if playing { "Pause" } else { "Play" })
        .hover(hover)
        .press(press)
        .press_scale(0.9)
        .motion(theme::SNAP)
        .on_press(|s: &mut Lyra| s.toggle_play())
        .child(play_glyph(playing, glyph_size, ink))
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

/// Interactive scrubber rail shared by the main player bar, full-screen Now Playing and MiniPlayer.
#[allow(clippy::too_many_arguments)]
pub(super) fn scrubber_track(
    s: &Lyra,
    slider_key: &str,
    track_key: &str,
    fill_key: &str,
    hit_h: f32,
    rail_h: f32,
    rail_fill: Color,
    rail_hover: Color,
    active_fill: Color,
) -> El {
    let r = rail_h / 2.0;
    let fill = el()
        .key(fill_key)
        .w_full()
        .h_full()
        .radius(r)
        .origin(0.0, 0.5)
        .fill(active_fill)
        .live_w_frac(s.progress.bar());
    let dur = s.progress.duration_ms();
    el().key(slider_key)
        .h(hit_h)
        .center_y()
        .hover_group()
        .role("slider")
        .label("Song position")
        .range_value(0.0, 0.0, 1.0)
        .live_range_value(s.progress.bar())
        .focusable(true)
        .on_step(|s: &mut Lyra, delta: i32, _tx: &mut rune::Tx| {
            s.seek_by(f64::from(delta) * 5_000.0);
        })
        .on_step_limit(|s: &mut Lyra, max: bool, _tx: &mut rune::Tx| {
            let target = if max { s.progress.duration_ms() } else { 0.0 };
            s.seek_ms(target);
        })
        .on_drag(move |s: &mut Lyra, d: &mut rune::Drag, tx: &mut rune::Tx| {
            scrub_drag(s, d, tx, dur);
        })
        .child(
            el().key(track_key)
                .w_full()
                .h(rail_h)
                .radius(r)
                .fill(rail_fill)
                .group_fill(rail_hover)
                .motion(theme::SNAP)
                .child(fill),
        )
}

/// Widest label the clock can show for this track. Live text does not relayout, so the
/// box has to fit `h:mm:ss` up front. Tabular figures keep the width steady as digits change.
pub(super) fn clock_sample<'a>(
    current: &'a str,
    duration_ms: f64,
    remaining: bool,
) -> Cow<'a, str> {
    let cap: Cow<'static, str> = if duration_ms <= 0.0 {
        Cow::Borrowed(if remaining { "-:--" } else { "00:00:00" })
    } else if remaining {
        Cow::Owned(format!("-{}", theme::fmt_time(duration_ms as u64)))
    } else {
        Cow::Owned(theme::fmt_time(duration_ms as u64))
    };
    if current.len() >= cap.len() {
        Cow::Borrowed(current)
    } else {
        cap
    }
}

pub(super) fn clock_label(key: &str, sample: &str, live: &rune::LiveText, color: Color) -> El {
    text(sample)
        .key(key)
        .font(theme::NUM_TINY)
        .color(color)
        .live_text(live)
}

/// Scrollable drawer content for Lyrics or Playing Next (shared with MiniPlayer).
pub(super) fn drawer_body(
    s: &Lyra,
    panel: Panel,
    w: f32,
    fade: f32,
    t: Theme,
) -> (&'static str, El) {
    let (title, body) = match panel {
        Panel::Lyrics => (
            "Lyrics",
            super::lyrics::drawer(s, (w - 2.0 * super::lyrics::DRAWER_PAD_X).max(120.0), t),
        ),
        _ => (
            "Playing next",
            playing_next_list(s, (w - 24.0).max(160.0), t, false),
        ),
    };
    let mut scroll = kit::scroll_col("drawer-scroll", fade);
    if panel == Panel::Lyrics {
        let hand = s.lyric_hand.clone();
        scroll = scroll
            .on_scroll_offset(move |pos| {
                crate::ui::lyrics::note_scroll(&hand, pos);
            })
            .on_layout_tx(|app: &mut Lyra, rect, tx| {
                app.note_drawer_lyric_box(rect[2], rect[3], tx)
            });
    }
    (title, scroll.child(body))
}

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

/// Subtle bottom-edge fade covering the floating gap beneath [`PlaybarStyle::Floating`] so
/// scrolled page slivers never peek beneath the capsule while preserving Liquid Glass blur
/// across the bar itself.
pub fn floating_bottom_mask(lead: f32, t: Theme) -> El {
    el().key("player-bottom-mask")
        .pin(Some(lead), None, Some(0.0), Some(0.0))
        .h(INSET + 16.0)
        .linear_gradient(0.0, [(0.0, t.bg), (0.45, t.bg), (1.0, t.bg.alpha(0.0))])
        .a11y_hidden()
}

/// Bottom clearance reserved for the active playback bar style (`inspector`, `toast`, etc.).
pub const fn bar_clear_bottom(style: PlaybarStyle) -> f32 {
    match style {
        PlaybarStyle::Floating => BAR_H + INSET * 2.0,
        PlaybarStyle::MacOs => TAHOE_BAR_H + INSET * 2.0,
    }
}

/// Bottom playback bar, dispatched between Lyra's full-width Liquid Glass capsule and the
/// centered floating macOS 26 Tahoe Apple Music Liquid Glass pill.
pub fn bar(s: &Lyra, lead: f32, width: f32, t: Theme) -> El {
    match s.playbar_style {
        PlaybarStyle::Floating => bar_floating(s, lead, width, t),
        PlaybarStyle::MacOs => bar_macos(s, lead, width, t),
    }
}

/// The floating player: artwork, title, artist and quick favourite on the left; primary transport
/// over a refined scrubber in the middle; precision audio readout, volume and panel controls on
/// the right.
fn bar_floating(s: &Lyra, lead: f32, width: f32, t: Theme) -> El {
    let compact = width < 1150.0;
    let show_favorite = width >= 680.0;
    let show_quality = width >= 720.0;
    let show_volume = width >= 610.0;
    let show_secondary = width >= 545.0;
    let show_panels = width >= 430.0;
    let show_more = width >= 760.0;
    let more_w = if show_more { 32.0 } else { 0.0 };
    let transport_w = if !show_secondary {
        (width - 290.0 - more_w).clamp(136.0, 200.0)
    } else if !show_volume {
        (width - 355.0 - more_w).clamp(188.0, 240.0)
    } else {
        (width - 535.0 - more_w).clamp(196.0, 340.0)
    };
    let live_stream = s
        .queue
        .station()
        .is_some_and(|session| session.station.is_stream());

    let centre = col()
        .key("bar-centre")
        .w(transport_w)
        .shrink()
        .pt(1.0)
        .gap(3.0)
        .items_center()
        .opacity(if s.now.is_some() || live_stream {
            1.0
        } else {
            0.4
        })
        .child(bar_transport(s, show_secondary, compact, t))
        .child(if live_stream {
            el().key("bar-live")
                .w_full()
                .h(12.0)
                .center()
                .child(kit::label("Live", theme::NUM_TINY, t.text2))
        } else {
            bar_scrubber(s, transport_w < 175.0, t)
        });

    let mut right = row().key("bar-right").gap(2.0).center_y().justify_end();
    if show_volume {
        right = right.w(0.0).grow(1.0).min_w(0.0);
        let vol_fill = if t.dark {
            Color::WHITE.alpha(0.78)
        } else {
            Color::BLACK.alpha(0.68)
        };
        let volume = volume_slider(
            s,
            if compact { 64.0 } else { 72.0 },
            t.text2,
            t.track,
            vol_fill,
            t.dark,
        );
        let audio = if compact { col() } else { row() }
            .center_y()
            .items_center()
            .gap(if compact { 2.0 } else { 10.0 })
            .child_opt(
                show_quality
                    .then_some(s.quality.as_ref())
                    .flatten()
                    .map(|q| bar_quality_badge(q, s.quality_popover_open, compact, t)),
            )
            .child(volume);
        let mut output_btn = super::sound::output_button(s, t).radius(14.0);
        if s.output_picker_open {
            output_btn = output_btn
                .fill(t.accent.alpha(if t.dark { 0.18 } else { 0.11 }))
                .border(t.hair, t.accent.alpha(if t.dark { 0.32 } else { 0.22 }));
        }
        right = right
            .child(audio)
            .child(
                el().px(if compact { 3.0 } else { 6.0 })
                    .center()
                    .child(kit::v_sep(16.0, t.sep, t)),
            )
            .child(output_btn);
    }
    if show_panels {
        right = right
            .child(bar_panel_btn(
                "lyrics-toggle",
                &icons::LYRICS,
                Panel::Lyrics,
                s.panel == Panel::Lyrics,
                "Lyrics",
                t,
            ))
            .child(bar_panel_btn(
                "queue-toggle",
                &icons::QUEUE,
                Panel::Queue,
                s.panel == Panel::Queue,
                "Playing next",
                t,
            ))
            .child_opt(show_more.then(|| {
                menu::more_button(
                    "bar-more".into(),
                    "Player options",
                    28.0,
                    MenuTarget::Player,
                    t.text2,
                    t,
                )
            }));
    }

    let bar_row = row()
        .key("player")
        .pin(Some(lead + INSET), None, Some(INSET), Some(INSET))
        .h(BAR_H)
        .pl(BAR_ART_INSET)
        .pr(12.0)
        .gap(if compact { 8.0 } else { 18.0 })
        .center_y()
        .clip_rounded(BAR_R)
        .motion(theme::GLIDE)
        .child(bar_now(s, show_favorite, t))
        .child(centre)
        .child_opt((show_volume || show_panels).then_some(right));
    let capsule = glass(bar_row, BAR_R, Tint::Bar, t);
    if busy_page(s) && !t.glass.solid {
        let boost = if t.dark { 0.07 } else { 0.06 };
        capsule.fill(t.glass.bar.alpha((t.glass.bar.a + boost).min(0.94)))
    } else {
        capsule
    }
}

/// Floating macOS 26 Tahoe Apple Music Liquid Glass playback capsule: centered detached full-pill
/// surface hovering above the bottom edge of the content pane with transport on the left (bare
/// Play/Pause glyph, no circle), open Liquid Glass Now Playing block + sleek scrubber in the
/// center (no boxed pre-Tahoe LCD cutout), and volume + utility controls on the right.
fn bar_macos(s: &Lyra, lead: f32, width: f32, t: Theme) -> El {
    let pill_w = width.min(TAHOE_MAX_W);
    let side_margin = ((width - pill_w) * 0.5).max(0.0);
    let compact = pill_w < 840.0;
    let show_secondary = pill_w >= 690.0;
    let show_volume = pill_w >= 660.0;
    let show_quality = pill_w >= 760.0;
    let show_favorite = pill_w >= 580.0;
    let show_more = pill_w >= 640.0;
    let show_panels = pill_w >= 430.0;
    let show_dividers = pill_w >= 720.0;
    let vol_w = if compact { 54.0 } else { 72.0 };
    let live_stream = s
        .queue
        .station()
        .is_some_and(|session| session.station.is_stream());

    let left = row()
        .key("bar-left")
        .shrink()
        .center_y()
        .opacity(if s.now.is_some() || live_stream {
            1.0
        } else {
            0.42
        })
        .child(macos_transport(s, show_secondary, compact, t));

    let center = tahoe_now_playing(
        s,
        live_stream,
        show_quality,
        show_favorite,
        show_more,
        pill_w < 640.0,
        t,
    );

    let mut right = row().key("bar-right").shrink().gap(2.0).center_y();
    if show_volume {
        let vol_fill = if t.dark {
            Color::WHITE.alpha(0.82)
        } else {
            Color::BLACK.alpha(0.72)
        };
        right = right
            .child(volume_slider(s, vol_w, t.text2, t.track, vol_fill, t.dark))
            .child(
                el().px(if compact { 3.0 } else { 5.0 })
                    .center()
                    .child(kit::v_sep(16.0, t.sep, t)),
            );
    }
    if show_panels {
        let mut output_btn = super::sound::output_button(s, t).radius(14.0);
        if s.output_picker_open {
            output_btn = output_btn
                .fill(t.accent.alpha(if t.dark { 0.18 } else { 0.11 }))
                .border(t.hair, t.accent.alpha(if t.dark { 0.32 } else { 0.22 }));
        }
        right = right
            .child(output_btn)
            .child(bar_panel_btn(
                "lyrics-toggle",
                &icons::LYRICS,
                Panel::Lyrics,
                s.panel == Panel::Lyrics,
                "Lyrics",
                t,
            ))
            .child(bar_panel_btn(
                "queue-toggle",
                &icons::QUEUE,
                Panel::Queue,
                s.panel == Panel::Queue,
                "Playing next",
                t,
            ));
    }

    let mut bar_row = row()
        .key("player")
        .pin(
            Some(lead + INSET + side_margin),
            None,
            Some(INSET + side_margin),
            Some(INSET),
        )
        .h(TAHOE_BAR_H)
        .pl(if compact { 12.0 } else { 16.0 })
        .pr(if compact { 10.0 } else { 14.0 })
        .gap(if compact { 8.0 } else { 12.0 })
        .center_y()
        .clip_rounded(TAHOE_BAR_R)
        .motion(theme::GLIDE)
        .child(left);
    if show_dividers {
        bar_row = bar_row.child(kit::v_sep(22.0, t.sep, t));
    }
    bar_row = bar_row.child(center);
    if show_volume || show_panels {
        if show_dividers {
            bar_row = bar_row.child(kit::v_sep(22.0, t.sep, t));
        }
        bar_row = bar_row.child(right);
    }

    let capsule = glass(bar_row, TAHOE_BAR_R, Tint::Bar, t).box_shadow(Shadow::core_animation(
        0.0,
        12.0,
        28.0,
        Color::BLACK.alpha(if t.dark { 0.40 } else { 0.16 }),
    ));
    if !t.glass.solid {
        // Tahoe Liquid Glass tint: luminous translucent frost that preserves legibility over
        // bright album covers and scrolling grids without washing out.
        let boost = if busy_page(s) {
            if t.dark { 0.08 } else { 0.07 }
        } else if t.dark {
            0.03
        } else {
            0.04
        };
        capsule.fill(t.glass.bar.alpha((t.glass.bar.a + boost).min(0.94)))
    } else {
        capsule
    }
}

fn macos_transport(s: &Lyra, show_secondary: bool, compact: bool, t: Theme) -> El {
    let has_media = s.now.is_some();
    let playing = s.is_playing();
    let ink = if has_media { t.text } else { t.text3 };
    let repeat = s.repeat();
    let (rep_icon, rep_label) = repeat_meta(repeat);
    let play_btn = play_pause_btn(
        "play-pause",
        playing,
        34.0,
        32.0,
        16.0,
        21.0,
        ink,
        t.glass.hover,
        t.press,
    );
    row()
        .key("transport")
        .gap(if compact { 2.0 } else { 4.0 })
        .h(34.0)
        .center_y()
        .child_opt(show_secondary.then(|| {
            transport_toggle("shuffle", &icons::SHUFFLE, s.queue.shuffle(), "Shuffle", t)
                .on_press(|s: &mut Lyra| s.toggle_shuffle())
        }))
        .child(
            icon_btn("prev", &icons::PREV, 15.5, ink, "Previous", t)
                .size(28.0, 28.0)
                .radius(14.0)
                .hover(t.glass.hover)
                .on_press(|s: &mut Lyra| s.prev()),
        )
        .child(play_btn)
        .child(
            icon_btn("next", &icons::NEXT, 15.5, ink, "Next", t)
                .size(28.0, 28.0)
                .radius(14.0)
                .hover(t.glass.hover)
                .on_press(|s: &mut Lyra| s.next()),
        )
        .child_opt(show_secondary.then(|| {
            transport_toggle("repeat", rep_icon, repeat != Repeat::Off, rep_label, t)
                .on_press(|s: &mut Lyra| s.cycle_repeat())
        }))
}

fn tahoe_now_playing(
    s: &Lyra,
    live_stream: bool,
    show_quality: bool,
    show_favorite: bool,
    show_more: bool,
    narrow: bool,
    t: Theme,
) -> El {
    let shell = row()
        .key("bar-now")
        .w(0.0)
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .h(TAHOE_BAR_H)
        .gap(10.0)
        .center_y();

    let Some(tr) = s.now.as_ref() else {
        if let Some(session) = s
            .queue
            .station()
            .filter(|session| session.station.is_stream())
        {
            return shell
                .child(
                    artwork(
                        s,
                        session.station.artwork.as_ref(),
                        TAHOE_ART_SIDE,
                        TAHOE_ART_SIDE,
                        TAHOE_ART_R,
                        t,
                    )
                    .key("station-art"),
                )
                .child(
                    flex_col()
                        .gap(1.0)
                        .justify_center()
                        .child(kit::label_trunc(
                            session.station.name.as_str(),
                            theme::SMALL_STRONG,
                            t.text,
                        ))
                        .child(
                            kit::label_trunc(LIVE_STATION_LABEL, theme::TINY, t.text2)
                                .key("station-unplayable"),
                        ),
                );
        }
        return shell.justify_center().child(
            row()
                .key("macos-lcd-idle")
                .gap(8.0)
                .center_y()
                .child(
                    el().size(28.0, 28.0)
                        .radius(7.0)
                        .continuous_corners()
                        .center()
                        .fill(t.control)
                        .border(t.hair, t.art_border)
                        .child(ic(&icons::NOTE, 14.0, t.text3)),
                )
                .child(kit::label("Not Playing", theme::SMALL, t.text3)),
        );
    };

    let art = el()
        .key("bar-art")
        .size(TAHOE_ART_SIDE, TAHOE_ART_SIDE)
        .shrink()
        .radius(TAHOE_ART_R)
        .continuous_corners()
        .shadow(1.5, 5.0, t.shadow_soft)
        .hover_group()
        .role("button")
        .label("Open Now Playing")
        .focusable(true)
        .on_press(|s: &mut Lyra| s.open_fullscreen())
        .child(
            automix::cover(s, TAHOE_ART_SIDE, TAHOE_ART_SIDE, TAHOE_ART_R, true, t)
                .matched(NP_ART)
                .matched_motion(theme::FLIGHT),
        )
        .child(
            pin_fill(el())
                .radius(TAHOE_ART_R)
                .continuous_corners()
                .center()
                .fill(Color::BLACK.alpha(0.42))
                .group_opacity(0.0, 1.0)
                .child(ic(&icons::EXPAND, 13.0, Color::WHITE)),
        );

    let can_fav = show_favorite && s.can_favorite(tr);
    let quality_opt = show_quality
        .then_some(s.quality.as_ref())
        .flatten()
        .map(|q| bar_quality_badge(q, s.quality_popover_open, true, t));
    let has_inline_actions = quality_opt.is_some() || can_fav || show_more;

    let inline_actions = has_inline_actions.then(|| {
        row()
            .key("tahoe-inline-actions")
            .shrink()
            .gap(3.0)
            .center_y()
            .child_opt(quality_opt)
            .child_opt(can_fav.then(|| bar_favorite_btn_sized(s, tr, 22.0, 13.0, t)))
            .child_opt(show_more.then(|| {
                menu::more_button(
                    "bar-more".into(),
                    "Player options",
                    22.0,
                    MenuTarget::Player,
                    t.text2,
                    t,
                )
                .radius(11.0)
            }))
    });

    let track_meta = col()
        .key("bar-meta")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .gap(0.5)
        .role("button")
        .label("Open Now Playing")
        .focusable(true)
        .on_press(|s: &mut Lyra| s.open_fullscreen())
        .child(automix::handover(
            s,
            kit::title_with_explicit(
                &tr.title,
                theme::SMALL_STRONG,
                t.text,
                5.0,
                tr.explicit,
                false,
                t,
            )
            .key("bar-title"),
        ))
        .child(automix::subtitle(
            s,
            bar_subtitle_styled(s, tr, theme::TINY, false, t),
            theme::TINY,
            t.text2,
        ));

    let top_row = row()
        .key("tahoe-top-row")
        .w_full()
        .min_w(0.0)
        .gap(6.0)
        .center_y()
        .child(track_meta)
        .child_opt(inline_actions);

    let scrub = if live_stream {
        row()
            .key("bar-live")
            .w_full()
            .h(12.0)
            .gap(6.0)
            .center_y()
            .child(kit::label("Live", theme::NUM_TINY, t.accent_text))
            .child(
                el().grow(1.0)
                    .h(3.0)
                    .radius(1.5)
                    .fill(t.accent.alpha(0.55))
                    .a11y_hidden(),
            )
    } else {
        bar_scrubber(s, narrow, t)
    };

    let body = col()
        .key("tahoe-now-body")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .gap(2.0)
        .justify_center()
        .child(top_row)
        .child(scrub);

    shell.child(art).child(body)
}

fn bar_quality_badge(q: &StreamQuality, active: bool, compact: bool, t: Theme) -> El {
    let title = kit::format_stream_quality(q);
    let glyph = if q.is_lossless() {
        Some(&icons::WAVE)
    } else if q.is_atmos() {
        Some(&icons::DOLBY)
    } else {
        None
    };
    let (badge_fill, badge_border, ink) = if active {
        (
            t.accent.alpha(if t.dark { 0.18 } else { 0.11 }),
            t.accent.alpha(if t.dark { 0.32 } else { 0.22 }),
            t.accent_text,
        )
    } else {
        (
            if t.dark {
                Color::WHITE.alpha(0.065)
            } else {
                Color::BLACK.alpha(0.048)
            },
            if t.dark {
                Color::WHITE.alpha(0.16)
            } else {
                Color::BLACK.alpha(0.16)
            },
            t.text2,
        )
    };
    row()
        .key("bar-quality")
        .h(if compact { 18.0 } else { 20.0 })
        .px(if compact { 6.0 } else { 7.0 })
        .gap(4.0)
        .center_y()
        .radius(5.0)
        .continuous_corners()
        .fill(badge_fill)
        .border(t.hair, badge_border)
        .role("button")
        .label(format!("Audio quality: {title}"))
        .checked(active)
        .focusable(true)
        .cursor(Cursor::Pointer)
        .hover(t.glass.hover)
        .press(t.press)
        .press_scale(0.95)
        .motion(theme::SNAP)
        .on_press(|s: &mut Lyra| s.toggle_quality_popover())
        .child_opt(glyph.map(|i| ic(i, 10.5, ink)))
        .child(kit::label(title, theme::NUM_TINY, ink))
}

fn bar_panel_btn(
    key: &str,
    icon_: &'static Icon,
    target: Panel,
    active: bool,
    label: &str,
    t: Theme,
) -> El {
    let btn = button_box(key, 28.0, 28.0, 14.0, label)
        .checked(active)
        .hover(t.glass.hover)
        .press(t.press)
        .press_scale(0.93)
        .motion(theme::SNAP)
        .on_press(move |s: &mut Lyra| {
            s.sidebar_overlay = false;
            s.panel = if s.panel == target {
                Panel::None
            } else {
                target
            };
        })
        .child(ic(
            icon_,
            15.0,
            if active { t.accent_text } else { t.text2 },
        ));
    if active {
        btn.fill(t.accent.alpha(if t.dark { 0.18 } else { 0.11 }))
            .border(t.hair, t.accent.alpha(if t.dark { 0.32 } else { 0.22 }))
    } else {
        btn
    }
}

fn bar_favorite_btn(s: &Lyra, tr: &Track, t: Theme) -> El {
    bar_favorite_btn_sized(s, tr, 28.0, 14.5, t)
}

fn bar_favorite_btn_sized(s: &Lyra, tr: &Track, side: f32, icon_size: f32, t: Theme) -> El {
    let fav = s.is_favorite(tr);
    let track = tr.clone();
    button_box(
        "bar-favorite",
        side,
        side,
        side / 2.0,
        if fav { "Favourited" } else { "Favourite" },
    )
    .checked(fav)
    .hover(t.glass.hover)
    .press(t.press)
    .press_scale(0.90)
    .motion(theme::SNAP)
    .on_press(move |s: &mut Lyra| s.favorite(&track))
    .child(ic(
        if fav { &HEART_FILLED } else { &HEART_OUTLINE },
        icon_size,
        if fav { t.accent } else { t.text3 },
    ))
}

fn bar_now(s: &Lyra, show_favorite: bool, t: Theme) -> El {
    let side = BAR_ART_SIDE;
    let left = row().key("bar-now").w(0.0).grow(1.0).min_w(0.0).center_y();
    let Some(tr) = s.now.as_ref() else {
        if let Some(session) = s
            .queue
            .station()
            .filter(|session| session.station.is_stream())
        {
            return left
                .gap(12.0)
                .child(station_hold(s, &session.station, side, t));
        }
        return left
            .gap(12.0)
            .child(
                el().size(side, side)
                    .radius(BAR_ART_R)
                    .continuous_corners()
                    .center()
                    .fill(t.control)
                    .border(t.hair, t.art_border)
                    .child(ic(&icons::NOTE, 16.0, t.text3)),
            )
            .child(kit::label("Not playing", theme::SMALL, t.text3));
    };
    let art = el()
        .key("np-art-btn")
        .size(side, side)
        .radius(BAR_ART_R)
        .continuous_corners()
        .shadow(2.0, 6.0, t.shadow_soft)
        .hover_group()
        .role("button")
        .label("Open Now Playing")
        .focusable(true)
        .on_press(|s: &mut Lyra| s.open_fullscreen())
        .child(
            automix::cover(s, side, side, BAR_ART_R, true, t)
                .matched(NP_ART)
                .matched_motion(theme::FLIGHT),
        )
        .child(
            pin_fill(el())
                .radius(BAR_ART_R)
                .continuous_corners()
                .center()
                .fill(Color::BLACK.alpha(0.45))
                .group_opacity(0.0, 1.0)
                .child(ic(&icons::EXPAND, 13.0, Color::WHITE)),
        );
    let can_fav = show_favorite && s.can_favorite(tr);
    let track_info = row()
        .shrink()
        .min_w(0.0)
        .gap(12.0)
        .center_y()
        .child(art)
        .child(
            col()
                .key("bar-meta")
                .shrink()
                .min_w(0.0)
                .gap(1.0)
                .role("button")
                .label("Open Now Playing")
                .focusable(true)
                .on_press(|s: &mut Lyra| s.open_fullscreen())
                .child(automix::handover(
                    s,
                    kit::title_with_explicit(
                        &tr.title,
                        theme::SMALL_STRONG,
                        t.text,
                        6.0,
                        tr.explicit,
                        false,
                        t,
                    ),
                ))
                .child(automix::subtitle(
                    s,
                    bar_subtitle(s, tr, t),
                    theme::CARD_SUB,
                    t.text2,
                )),
        );
    left.gap(4.0)
        .child(track_info)
        // Sits after the title, so it changes place with it.
        .child_opt(can_fav.then(|| automix::handover(s, bar_favorite_btn(s, tr, t))))
}

fn station_subtitle(s: &Lyra) -> Option<String> {
    s.queue
        .station()
        .map(|session| format!("Station · {}", session.station.name))
}

fn bar_subtitle(s: &Lyra, tr: &Track, t: Theme) -> El {
    bar_subtitle_styled(s, tr, theme::CARD_SUB, false, t)
}

fn bar_subtitle_styled(
    s: &Lyra,
    tr: &Track,
    font: rune::tok::TextStyle,
    centered: bool,
    t: Theme,
) -> El {
    if let Some(label) = station_subtitle(s) {
        let lbl = text(label).font(font).color(t.text2).w_full().truncate();
        return if centered {
            row().w_full().justify_center().child(lbl)
        } else {
            lbl
        };
    }
    let link = |key: &str, label: &str, enabled: bool, want_artist: bool| {
        let shrink_factor = if want_artist { 1.0 } else { 1000.0 };
        let txt = text(label)
            .font(font)
            .color(t.text2)
            .shrink_by(shrink_factor)
            .min_w(0.0)
            .truncate();
        if enabled {
            let track = tr.clone();
            row()
                .key(key)
                .shrink_by(shrink_factor)
                .min_w(0.0)
                .role("link")
                .label(label)
                .focusable(true)
                .cursor(Cursor::Pointer)
                .hover_group()
                .on_press(move |s: &mut Lyra| {
                    if want_artist {
                        s.open_track_artist(&track);
                    } else {
                        s.open_track_album(&track);
                    }
                })
                .child(txt.group_color(t.text))
        } else {
            txt
        }
    };
    let mut sub = row()
        .key("bar-subtitle")
        .w_full()
        .min_w(0.0)
        .gap(5.0)
        .center_y();
    if centered {
        sub = sub.justify_center();
    }
    if !tr.artist.is_empty() {
        sub = sub.child(link(
            "bar-artist-link",
            &tr.artist,
            s.can_open_track_artist(tr),
            true,
        ));
    }
    if !tr.artist.is_empty() && !tr.album.is_empty() {
        sub = sub.child(text("·").font(font).color(t.text3).shrink());
    }
    if !tr.album.is_empty() {
        sub = sub.child(link(
            "bar-album-link",
            &tr.album,
            s.can_open_track_album(tr),
            false,
        ));
    }
    sub
}

/// The Now Playing subtitle: the artist and album names as links to their pages. Tapping
/// either opens the page, which leaves full screen. A name without a catalog id stays plain
/// text, and a station keeps its "Station · name" line.
fn fs_subtitle(s: &Lyra, tr: &Track, font: rune::tok::TextStyle) -> El {
    if let Some(label) = station_subtitle(s) {
        return row().key("fs-subtitle").w_full().min_w(0.0).child(
            text(label)
                .font(font)
                .color(Color::WHITE.alpha(0.68))
                .min_w(0.0)
                .truncate(),
        );
    }
    // A link rests at the subtitle's colour and turns full white while hovered or focused,
    // as menu rows do. `hover_brightness` can't do this: it scales RGB, and white is already
    // at the top.
    let link = |key: &str, label: &str, enabled: bool, want_artist: bool| {
        let shrink_factor = if want_artist { 1.0 } else { 1000.0 };
        let t = text(label)
            .font(font)
            .color(Color::WHITE.alpha(0.68))
            .shrink_by(shrink_factor)
            .min_w(0.0)
            .truncate();
        if enabled {
            let track = tr.clone();
            row()
                .key(key)
                .shrink_by(shrink_factor)
                .min_w(0.0)
                .role("link")
                .label(label)
                .focusable(true)
                .cursor(Cursor::Pointer)
                .hover_group()
                .on_press(move |s: &mut Lyra| {
                    if want_artist {
                        s.open_track_artist(&track);
                    } else {
                        s.open_track_album(&track);
                    }
                })
                .child(t.group_color(Color::WHITE))
        } else {
            t
        }
    };
    let mut sub = row()
        .key("fs-subtitle")
        .w_full()
        .min_w(0.0)
        .gap(6.0)
        .center_y();
    if !tr.artist.is_empty() {
        sub = sub.child(link(
            "fs-artist-link",
            &tr.artist,
            s.can_open_track_artist(tr),
            true,
        ));
    }
    if !tr.artist.is_empty() && !tr.album.is_empty() {
        sub = sub.child(
            text("·")
                .font(font)
                .color(Color::WHITE.alpha(0.42))
                .shrink(),
        );
    }
    if !tr.album.is_empty() {
        sub = sub.child(link(
            "fs-album-link",
            &tr.album,
            s.can_open_track_album(tr),
            false,
        ));
    }
    sub
}

fn station_hold(s: &Lyra, station: &lyra_core::Station, side: f32, t: Theme) -> El {
    row()
        .key("bar-station")
        .w_full()
        .gap(12.0)
        .center_y()
        .child(artwork(s, station.artwork.as_ref(), side, side, BAR_ART_R, t).key("station-art"))
        .child(
            flex_col()
                .gap(1.0)
                .child(kit::label_trunc(
                    station.name.as_str(),
                    theme::SMALL_STRONG,
                    t.text,
                ))
                .child(
                    kit::label_trunc(LIVE_STATION_LABEL, theme::CARD_SUB, t.text2)
                        .key("station-unplayable"),
                ),
        )
}

fn repeat_meta(repeat: Repeat) -> (&'static rune::Icon, &'static str) {
    match repeat {
        Repeat::Off => (&icons::REPEAT, "Repeat"),
        Repeat::All => (&icons::REPEAT, "Repeat all"),
        Repeat::One => (&icons::REPEAT_ONE, "Repeat one"),
    }
}

fn transport_toggle(key: &str, icon_: &'static Icon, on: bool, label: &str, t: Theme) -> El {
    let mut btn = button_box(key, 28.0, 28.0, 14.0, label)
        .checked(on)
        .hover(t.glass.hover)
        .press(t.press)
        .press_scale(0.92)
        .motion(theme::SNAP)
        .child(
            ic(icon_, 13.5, if on { t.accent_text } else { t.text2 })
                .offset(0.0, if on { -1.5 } else { 0.0 }),
        );
    if on {
        btn = btn
            .fill(t.accent.alpha(if t.dark { 0.16 } else { 0.10 }))
            .border(t.hair, t.accent.alpha(if t.dark { 0.28 } else { 0.20 }))
            .child(
                el().absolute(12.5, 22.0)
                    .size(3.0, 3.0)
                    .radius(1.5)
                    .fill(t.accent_text)
                    .a11y_hidden(),
            );
    }
    btn
}

fn bar_transport(s: &Lyra, show_secondary: bool, compact: bool, t: Theme) -> El {
    let has_media = s.now.is_some();
    let playing = s.is_playing();
    let ink = if has_media { t.text } else { t.text3 };
    let repeat = s.repeat();
    let (rep_icon, rep_label) = repeat_meta(repeat);
    let play_btn = play_pause_btn(
        "play-pause",
        playing,
        34.0,
        30.0,
        8.0,
        21.0,
        ink,
        t.glass.hover,
        t.press,
    );
    row()
        .key("transport")
        .gap(if compact { 6.0 } else { 10.0 })
        .h(32.0)
        .center_y()
        .child_opt(show_secondary.then(|| {
            transport_toggle("shuffle", &icons::SHUFFLE, s.queue.shuffle(), "Shuffle", t)
                .on_press(|s: &mut Lyra| s.toggle_shuffle())
        }))
        .child(
            icon_btn("prev", &icons::PREV, 16.0, ink, "Previous", t)
                .size(30.0, 30.0)
                .radius(15.0)
                .hover(t.glass.hover)
                .on_press(|s: &mut Lyra| s.prev()),
        )
        .child(play_btn)
        .child(
            icon_btn("next", &icons::NEXT, 16.0, ink, "Next", t)
                .size(30.0, 30.0)
                .radius(15.0)
                .hover(t.glass.hover)
                .on_press(|s: &mut Lyra| s.next()),
        )
        .child_opt(show_secondary.then(|| {
            transport_toggle("repeat", rep_icon, repeat != Repeat::Off, rep_label, t)
                .on_press(|s: &mut Lyra| s.cycle_repeat())
        }))
}

fn bar_scrubber(s: &Lyra, narrow: bool, t: Theme) -> El {
    let dur = s.progress.duration_ms();
    let el_live = s.progress.elapsed.get();
    let rem_live = s.progress.remaining.get();
    let elapsed = clock_sample(&el_live, dur, false);
    let remaining = clock_sample(&rem_live, dur, true);
    let rail_hover = if t.dark {
        Color::WHITE.alpha(0.28)
    } else {
        Color::BLACK.alpha(0.26)
    };
    let track = scrubber_track(
        s,
        "np-progress",
        "bar-track",
        "bar-fill",
        12.0,
        3.5,
        t.track,
        rail_hover,
        t.accent,
    )
    .grow(1.0);
    row()
        .key("bar-scrub")
        .w_full()
        .h(12.0)
        .gap(if narrow { 5.0 } else { 8.0 })
        .center_y()
        .child(clock_label("bar-elapsed", &elapsed, &s.progress.elapsed, t.text2).offset(0.0, -0.5))
        .child(track)
        .child(
            clock_label("bar-remaining", &remaining, &s.progress.remaining, t.text2)
                .offset(0.0, -0.5),
        )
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
    let icon_ = if v <= 0.0 {
        &icons::VOLUME_MUTED
    } else if v < 0.5 {
        &icons::VOLUME_LOW
    } else {
        &icons::VOLUME
    };
    let thumb = 10.0;
    let thumb_x = ((w - thumb) * v).clamp(0.0, w - thumb);
    let track_hover = if dark {
        Color::WHITE.alpha(0.26)
    } else {
        Color::BLACK.alpha(0.24)
    };
    row()
        .key("volume")
        .gap(4.0)
        .center_y()
        .child(
            button_box(
                "mute",
                20.0,
                20.0,
                6.0,
                if v > 0.0 { "Mute" } else { "Unmute" },
            )
            .hover(track_color)
            .on_press(|s: &mut Lyra| s.toggle_mute())
            .child(ic(icon_, 14.0, icon_color)),
        )
        .child(
            el().key("vol-hit")
                .w(w)
                .h(20.0)
                .center_y()
                .hover_group()
                .role("slider")
                .label("Volume")
                .range_value((v * 100.0) as f64, 0.0, 100.0)
                .focusable(true)
                .on_step(|s: &mut Lyra, delta: i32, _tx: &mut rune::Tx| {
                    s.nudge_volume(delta as f32 * 0.05);
                })
                .on_step_limit(|s: &mut Lyra, max: bool, _tx: &mut rune::Tx| {
                    s.set_volume(if max { 1.0 } else { 0.0 });
                    s.save_soon();
                })
                .on_drag(
                    move |s: &mut Lyra, d: &mut rune::Drag, _tx: &mut rune::Tx| {
                        let travel = (d.w - thumb).max(1.0);
                        if d.phase == Phase::Down {
                            // Pressing the knob off its middle must not move it.
                            let off = d.x - (s.volume * travel + thumb / 2.0);
                            d.data = if off.abs() <= thumb / 2.0 { off } else { 0.0 };
                        }
                        let f = ((d.x - d.data - thumb / 2.0) / travel).clamp(0.0, 1.0);
                        if d.phase == Phase::Up {
                            s.set_volume(f);
                            s.save_soon();
                        } else {
                            s.preview_volume(f);
                        }
                    },
                )
                .child(
                    el().w(w)
                        .h(3.5)
                        .radius(1.75)
                        .fill(track_color)
                        .group_fill(track_hover)
                        .motion(theme::SNAP)
                        .child(el().w(w * v).h_full().radius(1.75).fill(fill_color)),
                )
                .child(
                    el().key("vol-knob")
                        .absolute(thumb_x, (20.0 - thumb) / 2.0)
                        .size(thumb, thumb)
                        .radius(thumb / 2.0)
                        .fill(if dark {
                            Color::srgb(0xF5F5F7)
                        } else {
                            Color::WHITE
                        })
                        .border(0.75, Color::BLACK.alpha(if dark { 0.28 } else { 0.20 }))
                        .shadow(
                            1.0,
                            if dark { 3.0 } else { 3.5 },
                            Color::BLACK.alpha(if dark { 0.30 } else { 0.20 }),
                        ),
                ),
        )
}

// ── Inspector (Lyrics / Playing next) ────────────────────────────────────────

/// The inspector header's options and close buttons, and the least room its title needs.
const INSPECTOR_BUTTONS: f32 = 60.0;
const INSPECTOR_TITLE: f32 = 120.0;

/// A floating glass inspector on the right, full height above the player capsule, as Music's side
/// panels are. `trail` is the room the window's own buttons take from the window's right edge,
/// over the panel's top-right corner: the header keeps its title and close button clear of them.
pub fn inspector(s: &Lyra, w: f32, trail: f32, t: Theme) -> El {
    let (fade_in, fade_out) = theme::page_fade();
    let (title, body) = drawer_body(s, s.panel, w, 18.0, t);
    // Clear of the window buttons by the header's own 10-point margin. Where that leaves too
    // little room for the title, the header moves down below the buttons instead.
    let clear = (trail - INSET).max(0.0);
    let header_below = clear > 0.0 && w - 18.0 - 10.0 - clear - INSPECTOR_BUTTONS < INSPECTOR_TITLE;
    let head_pr = if header_below { 10.0 } else { 10.0 + clear };
    glass(
        el().key("inspector")
            .pin(
                None,
                Some(INSET),
                Some(INSET),
                Some(bar_clear_bottom(s.playbar_style)),
            )
            .w(w)
            .clip_rounded(PANEL_R)
            .transition(Transition::offset(28.0, 0.0).combined(Transition::opacity()))
            .transition_motion(theme::GLIDE, theme::GLIDE_EXIT)
            .child(
                col()
                    .w_full()
                    .h_full()
                    .min_h(0.0)
                    .child_opt(header_below.then(|| el().h(TOP - INSET).a11y_hidden()))
                    .child(
                        row()
                            .key("inspector-head")
                            .h(TOP - INSET)
                            .w_full()
                            .pl(18.0)
                            .pr(head_pr)
                            .center_y()
                            .border_sides([0.0, 0.0, t.hair, 0.0], t.sep_subtle)
                            .child(text(title).font(theme::H3).color(t.text).grow(1.0))
                            .child_opt((s.panel == Panel::Lyrics).then(|| {
                                lyrics_options::button(
                                    "lyrics-options",
                                    s,
                                    t.text2,
                                    t.accent_text,
                                    t,
                                )
                                .hover(t.glass.hover)
                            }))
                            .child(
                                icon_btn("close-drawer", &icons::CLOSE, 13.5, t.text2, "Close", t)
                                    .radius(14.0)
                                    .hover(t.glass.hover)
                                    .on_press(|s: &mut Lyra| s.panel = Panel::None),
                            ),
                    )
                    .child(
                        // Lyrics and the queue trade places inside the same glass.
                        el().key("inspector-body")
                            .w_full()
                            .grow(1.0)
                            .min_h(0.0)
                            .child(
                                pin_fill(col().key(format!("drawer-{:?}", s.panel)))
                                    .min_h(0.0)
                                    .transition(Transition::opacity())
                                    .transition_opacity_motion(fade_in, fade_out)
                                    .child(body),
                            ),
                    ),
            ),
        PANEL_R,
        Tint::Panel,
        t,
    )
}

const QUEUE_ROW_HEIGHT: f32 = 50.0;
const QUEUE_GAP: f32 = 2.0;
const QUEUE_STRIDE: f32 = QUEUE_ROW_HEIGHT + QUEUE_GAP;
const QUEUE_LIMIT: usize = 30;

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
        .gap(QUEUE_GAP);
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
        let (ink, fill, label) = if s.autoplay {
            (Color::WHITE, t.accent, "Turn off Autoplay")
        } else if on_dark {
            (
                Color::WHITE.alpha(0.8),
                Color::WHITE.alpha(0.12),
                "Turn on Autoplay",
            )
        } else {
            (t.text2, t.control, "Turn on Autoplay")
        };
        header = header.pr(4.0).child(
            icon_btn("autoplay", &icons::INFINITY, 18.0, ink, label, t)
                .size(40.0, 26.0)
                .radius(13.0)
                .fill(fill)
                .cursor(Cursor::Pointer)
                .checked(s.autoplay)
                .on_press(|s: &mut Lyra| s.toggle_autoplay()),
        );
    }
    c = c.child(header).child_opt(
        s.now
            .as_ref()
            .map(|tr| queue_row(s, tr, None, w, true, t, on_dark)),
    );

    let up = s.queue.upcoming_refs(QUEUE_LIMIT);
    let explicit = s.queue.remaining();
    let is_station = s.queue.station().is_some();
    let suggestions = !is_station && s.repeat() == Repeat::Off && up.len() > explicit;
    if !is_station && (!up.is_empty() || s.recommendations.loading) {
        let title = if suggestions && explicit == 0 {
            "Similar songs"
        } else {
            "Playing next"
        };
        let (ink, fill) = if on_dark {
            (Color::WHITE.alpha(0.9), Color::WHITE.alpha(0.12))
        } else {
            (t.text2, t.control)
        };
        c = c.child(
            row()
                .w_full()
                .center_y()
                .pl(8.0)
                .pr(4.0)
                .pt(9.0)
                .pb(3.0)
                .child(
                    text(title)
                        .font(theme::SIDEBAR_SECTION)
                        .color(hdr_color)
                        .grow(1.0),
                )
                .child(
                    el().key("clear-queue")
                        .role("button")
                        .label("Clear Queue")
                        .focusable(true)
                        .cursor(Cursor::Pointer)
                        .px(11.0)
                        .h(26.0)
                        .center()
                        .radius(13.0)
                        .fill(fill)
                        .hover(t.hover)
                        .press(t.press)
                        .press_scale(0.96)
                        .motion(theme::SNAP)
                        .child(text("Clear Queue").font(theme::SMALL).color(ink))
                        .on_press(|s: &mut Lyra| s.clear_queue()),
                ),
        );
    }
    if up.is_empty() {
        if s.now.is_some() && !is_station {
            let message = if s.recommendations.cleared && s.autoplay {
                "Queue cleared. Autoplay resumes when you add music."
            } else if !s.autoplay {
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
        return c.child(if on_dark {
            kit::dark_empty_state(
                None,
                "Nothing playing next",
                "Play an album or playlist to build a queue.",
            )
            .w_full()
            .py(48.0)
        } else {
            kit::empty_state(
                "queue-empty",
                &icons::QUEUE,
                "Nothing playing next",
                "Play an album or playlist to build a queue.",
                t,
            )
        });
    }
    let section = |title: &'static str| {
        text(title)
            .font(theme::SIDEBAR_SECTION)
            .color(hdr_color)
            .px(8.0)
            .pt(14.0)
            .pb(if is_station { 0.0 } else { 6.0 })
    };
    let station_user_queued = if is_station {
        s.queue.station_user_queued()
    } else {
        0
    };
    let station_user_queued_total = if is_station {
        s.queue.station_user_queued_count()
    } else {
        0
    };
    if is_station {
        if s.queue.is_track_station() && station_user_queued_total > 0 {
            let (ink, fill) = if on_dark {
                (Color::WHITE.alpha(0.9), Color::WHITE.alpha(0.12))
            } else {
                (t.text2, t.control)
            };
            c = c.child(
                row()
                    .w_full()
                    .center_y()
                    .pl(8.0)
                    .pr(4.0)
                    .pt(9.0)
                    .pb(3.0)
                    .child(
                        text("Playing next")
                            .font(theme::SIDEBAR_SECTION)
                            .color(hdr_color)
                            .grow(1.0),
                    )
                    .child(
                        el().key("clear-queue")
                            .role("button")
                            .label("Clear Queue")
                            .focusable(true)
                            .cursor(Cursor::Pointer)
                            .px(11.0)
                            .h(26.0)
                            .center()
                            .radius(13.0)
                            .fill(fill)
                            .hover(t.hover)
                            .press(t.press)
                            .press_scale(0.96)
                            .motion(theme::SNAP)
                            .child(text("Clear Queue").font(theme::SMALL).color(ink))
                            .on_press(|s: &mut Lyra| s.clear_queue()),
                    ),
            );
        } else {
            c = c
                .child(section("Playing next"))
                .child_opt((station_user_queued == 0).then(|| {
                    text("This station plays in order.")
                        .key("station-queue-note")
                        .font(theme::SMALL)
                        .color(hdr_color)
                        .px(8.0)
                        .pb(6.0)
                }));
        }
    }
    for (k, tr) in up.iter().enumerate() {
        if suggestions && explicit > 0 && k == explicit {
            c = c.child(section("Autoplay · Similar songs"));
        } else if is_station && station_user_queued > 0 && k == station_user_queued {
            c = c.child(section("Station · Up next"));
        }
        c = c.child(queue_row(s, tr, Some(k), w, false, t, on_dark));
    }
    c
}

fn draggable_song(mut row: El, s: &Lyra, k: usize, id: String, start: usize, end: usize) -> El {
    use super::playlists::REORDER_SLOP;
    row = row.cursor(Cursor::Grab).click_slop(REORDER_SLOP);
    if let Some(drag) = &s.queue_drag {
        if k == drag.from && drag.dy.abs() >= REORDER_SLOP {
            row = row.offset(0.0, drag.dy).raise().cursor(Cursor::Grabbing);
        } else if drag.from < k && k <= drag.to {
            row = row.offset(0.0, -QUEUE_STRIDE).offset_motion(theme::SNAP);
        } else if drag.to <= k && k < drag.from {
            row = row.offset(0.0, QUEUE_STRIDE).offset_motion(theme::SNAP);
        }
    }
    row.on_drag(move |s: &mut Lyra, d: &mut rune::Drag, tx: &mut rune::Tx| {
        tx.instant();
        match d.phase {
            Phase::Down => {
                s.queue_drag = Some(menu::QueueDrag {
                    from: k,
                    to: k,
                    dy: 0.0,
                    id: id.clone(),
                })
            }
            Phase::Move => {
                if let Some(drag) = &mut s.queue_drag {
                    let origin = drag.from as f32;
                    drag.dy = d.dy.clamp(
                        (start as f32 - origin) * QUEUE_STRIDE,
                        ((end - 1) as f32 - origin) * QUEUE_STRIDE,
                    );
                    drag.to = (origin + drag.dy / QUEUE_STRIDE).round() as usize;
                }
            }
            Phase::Up => {
                if let Some(drag) = s.queue_drag.take()
                    && !d.cancelled()
                    && drag.from != drag.to
                {
                    s.edit_queue(
                        drag.from,
                        &drag.id,
                        crate::queue::QueueEdit::MoveTo(drag.to),
                    );
                }
            }
        }
    })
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
    let (title_c, sub_c, time_c, hover_c, press_c, sep_c, eq_c) = if on_dark {
        (
            if current {
                Color::WHITE
            } else {
                Color::WHITE.alpha(0.92)
            },
            Color::WHITE.alpha(0.60),
            Color::WHITE.alpha(0.45),
            Color::WHITE.alpha(0.08),
            Color::WHITE.alpha(0.16),
            Color::WHITE.alpha(0.08),
            Color::WHITE,
        )
    } else {
        (
            if current { t.accent_text } else { t.text },
            t.text2,
            t.text3,
            t.hover,
            t.press,
            t.sep_subtle,
            t.accent,
        )
    };

    let mut r = row()
        .key(format!("q-{}-{}", tr.id, k.map_or(-1, |k| k as i64)))
        .w(w)
        .h(QUEUE_ROW_HEIGHT)
        .px(8.0)
        .gap(10.0)
        .center_y()
        .radius(6.0)
        .hover(hover_c)
        .press(press_c)
        .child(
            el().pin(Some(8.0), None, Some(8.0), Some(0.0))
                .h(t.hair)
                .fill(sep_c)
                .a11y_hidden(),
        )
        .child(kit::thumb(s, tr, 36.0, t))
        .child(
            flex_col()
                .gap(1.0)
                .child(kit::label_trunc(
                    tr.title.as_str(),
                    theme::CARD_TITLE,
                    title_c,
                ))
                .child(kit::label_trunc(tr.artist.as_str(), theme::SMALL, sub_c)),
        );
    if current {
        return r
            .fill(if on_dark {
                Color::WHITE.alpha(0.10)
            } else {
                t.sidebar_sel
            })
            .child(kit::equalizer("q-eq", s.is_playing(), eq_c))
            .role("button")
            .label(tr.title.as_str())
            .focusable(true)
            .on_press(|s: &mut Lyra, tx: &mut rune::Tx| {
                s.panel = Panel::None;
                s.go_to_current(tx);
            });
    }
    r = r.child(
        text(theme::fmt_time(tr.duration_ms))
            .font(theme::NUM)
            .color(time_c),
    );
    if let Some(k) = k {
        if s.queue.station().is_none() {
            let remaining = s.queue.remaining();
            if k < remaining || s.repeat() == Repeat::Off {
                let (start, end) = if k < remaining {
                    (0, remaining)
                } else {
                    (remaining, remaining + s.queue.suggestion_count())
                };
                let end = end.min(QUEUE_LIMIT);
                if end > start + 1 {
                    if s.queue_drag.as_ref().is_some_and(|d| {
                        d.from == k && d.dy.abs() >= super::playlists::REORDER_SLOP
                    }) {
                        r = r.fill(if on_dark {
                            Color::srgb(0x343438)
                        } else {
                            t.sidebar_sel
                        });
                    }
                    r = draggable_song(r, s, k, tr.id.clone(), start, end);
                }
                r = r.child(menu::more_button(
                    format!("queue-more-{k}"),
                    "Queue options",
                    26.0,
                    MenuTarget::Queue {
                        k,
                        id: tr.id.clone(),
                    },
                    sub_c,
                    t,
                ));
            }
            r = r
                .role("button")
                .label(tr.title.as_str())
                .focusable(true)
                .on_press(move |s: &mut Lyra| s.jump_upcoming(k));
        } else if s.queue.is_track_station() && k < s.queue.station_user_queued() {
            let end = s.queue.station_user_queued().min(QUEUE_LIMIT);
            if end > 1 {
                if s.queue_drag
                    .as_ref()
                    .is_some_and(|d| d.from == k && d.dy.abs() >= super::playlists::REORDER_SLOP)
                {
                    r = r.fill(if on_dark {
                        Color::srgb(0x343438)
                    } else {
                        t.sidebar_sel
                    });
                }
                r = draggable_song(r, s, k, tr.id.clone(), 0, end);
            }
            r = r.child(menu::more_button(
                format!("queue-more-{k}"),
                "Queue options",
                26.0,
                MenuTarget::Queue {
                    k,
                    id: tr.id.clone(),
                },
                sub_c,
                t,
            ));
        }
    }
    r
}

// ── Full-screen Now Playing + Lyrics ─────────────────────────────────────────

/// Slow Ken Burns on the blurred artwork. Holds still when paused or under Reduce Motion.
static FS_ART_DRIFT: [Beat; 3] = [
    Beat::new(0.0),
    Beat::new(22.0).translate(-36.0, 22.0).scale(1.06),
    Beat::new(44.0),
];

fn fullscreen_backdrop(s: &Lyra, w: f32, h: f32, reduced: bool) -> El {
    let album = |tr: Option<&Track>| -> String {
        tr.and_then(|t| t.album_id.as_deref())
            .unwrap_or("idle")
            .into()
    };
    // During an AutoMix overlap the incoming song's backdrop arrives over the outgoing one's.
    let mix = s
        .mix
        .as_ref()
        .filter(|m| album(Some(&m.from)) != album(Some(&m.to)));
    let songs = match mix {
        Some(m) => [Some(Some(&m.from)), Some(Some(&m.to))],
        None => [Some(s.now.as_ref()), None],
    };
    let layers = songs.map(|song| {
        song.map(|tr| {
            let artwork = tr.and_then(|tr| tr.artwork.as_ref());
            let base = tr
                .map(|_| s.art.palette(artwork))
                .unwrap_or_default()
                .fs_base();
            (album(tr), artwork, s.art.get(artwork), base)
        })
    });
    let playing = s.is_playing();
    let ver = (
        layers.each_ref().map(|layer| {
            layer.as_ref().map(|(key, artwork, art, base)| {
                (
                    key.clone(),
                    artwork.map(|a| a.url_template.as_str()),
                    art.map(|a| a.px.size()),
                    kit::color_bits(*base),
                )
            })
        }),
        mix.map(crate::automix::Mix::rev),
        w.to_bits(),
        h.to_bits(),
        reduced,
        playing,
    );
    memo("fs-backdrop", ver, || {
        let mut washes = layers.into_iter().flatten().map(|(key, _, art, base)| {
            let mut wash = pin_fill(el().key(format!("fs-wash-{key}")))
                .fill(base)
                .transition(Transition::opacity())
                .transition_motion(theme::WASH, theme::WASH);
            if let Some(a) = art {
                let mut art_bg = el()
                    .key("fs-art-blur")
                    .absolute(-w * 0.18, -h * 0.18)
                    .size(w * 1.36, h * 1.36)
                    .pixels_fit(&a.px, SurfaceFit::Fill)
                    .blur(72.0)
                    .opacity(0.72);
                if !reduced && playing {
                    art_bg = art_bg
                        .looping(LoopSpec::sequence(Sequence::new(&FS_ART_DRIFT).repeating()));
                }
                wash = wash.child(art_bg);
            }
            wash
        });
        pin_fill(el())
            .clip_rounded(0.0)
            .a11y_hidden()
            .child_opt(washes.next())
            .child_opt(washes.next().map(|wash| automix::arrive(s, wash)))
            .child(pin_fill(el().key("fs-scrim")).linear_gradient(
                PI,
                [
                    (0.0, Color::BLACK.alpha(0.46)),
                    (0.5, Color::BLACK.alpha(0.55)),
                    (1.0, Color::BLACK.alpha(0.68)),
                ],
            ))
    })
}

fn fs_live(s: &Lyra, station: &lyra_core::Station, w: f32, h: f32, t: Theme) -> El {
    let side = (w.min(h) * 0.42).clamp(160.0, 320.0);
    pin_fill(col().key("fs-live"))
        .center()
        .gap(16.0)
        .child(artwork(s, station.artwork.as_ref(), side, side, 12.0, t).key("fs-live-art"))
        .child(
            kit::label(station.name.as_str(), theme::PAGE_TITLE, Color::WHITE)
                .w((w - 48.0).max(200.0))
                .truncate(),
        )
        .child(kit::label("Station", theme::BODY, Color::WHITE.alpha(0.72)))
        .child(kit::label(
            LIVE_STATION_LABEL,
            theme::SMALL,
            Color::WHITE.alpha(0.55),
        ))
}

fn fs_art(s: &Lyra, side: f32, compact: bool, reduced: bool, t: Theme) -> El {
    let (radius, sy, sb, sa) = if compact {
        (10.0, 10.0, 28.0, 0.45)
    } else {
        (12.0, 22.0, 60.0, 0.48)
    };
    automix::cover(s, side, side, radius, true, t)
        .key("fs-art")
        .matched(NP_ART)
        .matched_motion(if reduced {
            rune::Spring::new(0.18, 0.0)
        } else {
            theme::FLIGHT
        })
        .shadow(sy, sb, Color::BLACK.alpha(sa))
        .border(1.0, Color::WHITE.alpha(0.12))
        .scale(if s.is_playing() { 1.0 } else { 0.94 })
        .motion(theme::GLIDE)
}

fn fs_meta(s: &Lyra, tr: &Track, compact: bool, t: Theme) -> El {
    let (sub_font, gap) = if compact {
        (theme::BODY, 3.0)
    } else {
        (theme::H3, 4.0)
    };
    automix::handover(s, col().key("fs-meta"))
        .min_w(0.0)
        .gap(gap)
        .child(kit::title_with_explicit(
            &tr.title,
            theme::SECTION,
            Color::WHITE,
            7.0,
            tr.explicit,
            true,
            t,
        ))
        .child(fs_subtitle(s, tr, sub_font))
}

const FS_QUALITY_H: f32 = 20.0;

/// The stream quality, between the elapsed and the remaining time.
fn fs_quality(s: &Lyra, q: &StreamQuality) -> El {
    let title = kit::format_stream_quality(q);
    let glyph = if q.is_lossless() {
        Some(&icons::WAVE)
    } else if q.is_atmos() {
        Some(&icons::DOLBY)
    } else {
        None
    };
    let open = s.quality_popover_open;
    let ink = Color::WHITE.alpha(if open { 1.0 } else { 0.60 });
    row()
        .key("fs-quality")
        .h(FS_QUALITY_H)
        .px(6.0)
        .gap(4.0)
        .center_y()
        .radius(5.0)
        .continuous_corners()
        .fill(if open {
            Color::WHITE.alpha(0.16)
        } else {
            Color::TRANSPARENT
        })
        .role("button")
        .label(format!("Audio quality: {title}"))
        .checked(open)
        .focusable(true)
        .cursor(Cursor::Pointer)
        .hover(Color::WHITE.alpha(0.12))
        .press(Color::WHITE.alpha(0.20))
        .motion(theme::SNAP)
        .on_press(|s: &mut Lyra| s.toggle_quality_popover())
        .child_opt(glyph.map(|i| ic(i, 11.0, ink)))
        .child(kit::label(title, theme::TINY, ink))
}

fn fs_times(s: &Lyra, w: f32) -> El {
    let dur = s.progress.duration_ms();
    let ink = Color::WHITE.alpha(0.78);
    let el_live = s.progress.elapsed.get();
    let rem_live = s.progress.remaining.get();
    let elapsed = clock_sample(&el_live, dur, false);
    let remaining = clock_sample(&rem_live, dur, true);
    let times = pin_fill(row())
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
        ));
    // Pinned times keep the badge at the exact centre, however wide each time is.
    let badge = s.quality.as_ref().map(|q| fs_quality(s, q));
    el().key("fs-times")
        .w(w)
        .h(FS_QUALITY_H)
        .child(times)
        .child(automix::quality(s, badge, theme::TINY))
}

fn fs_volume(s: &Lyra, vol_w: f32) -> El {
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
        .child(ic(&icons::VOLUME, 14.0, Color::WHITE.alpha(0.65)))
}

fn fs_progress_block(s: &Lyra, w: f32, gap: f32) -> El {
    let track = scrubber_track(
        s,
        "fs-progress",
        "fs-track",
        "fs-fill",
        18.0,
        4.5,
        Color::WHITE.alpha(0.22),
        Color::WHITE.alpha(0.32),
        Color::WHITE.alpha(0.90),
    )
    .w(w);
    col().w(w).gap(gap).child(track).child(fs_times(s, w))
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
    let root = pin_fill(el().key("fullscreen"))
        .transition(Transition::opacity())
        .transition_motion(theme::GLIDE, rune::Spring::new(0.24, 0.0))
        .child(fullscreen_backdrop(s, w, h, reduced));

    let top = fs_top_bar(s, chrome_lead, chrome_trail, t);
    let Some(tr) = s.now.as_ref() else {
        let station = s
            .queue
            .station()
            .filter(|session| session.station.is_stream())
            .map(|session| fs_live(s, &session.station, w, h, t));
        return root.child(top).child_opt(station);
    };

    if w < 780.0 {
        let pad = (w * 0.05).clamp(16.0, 36.0);
        let content_w = (w - pad * 2.0).max(240.0);
        let compact_h = h < 700.0;
        let art_side = if compact_h { 68.0 } else { 88.0 };
        let gap = if compact_h { 10.0 } else { 14.0 };
        let header = row()
            .key("fs-left")
            .w(content_w)
            .gap(14.0)
            .center_y()
            .child(fs_art(s, art_side, true, reduced, t))
            .child(fs_meta(s, tr, true, t).grow(1.0).shrink());

        let controls_h = if compact_h { 126.0 } else { 134.0 };
        let panel_h = (h - (TOP + 6.0) - art_side - controls_h - gap * 2.0 - 20.0).max(160.0);
        let middle = if s.fs_panel != Panel::None {
            fs_panel_view(s, content_w, panel_h, reduced, t)
        } else {
            el().grow(1.0).min_h(0.0)
        };
        let controls = col()
            .key("fs-controls")
            .w(content_w)
            .gap(if compact_h { 8.0 } else { 12.0 })
            .items_center()
            .child(fs_progress_block(s, content_w, 4.0))
            .child(fs_transport(s))
            .child(fs_volume(s, (content_w - 80.0).clamp(120.0, 220.0)));

        let stack = col()
            .pin(Some(0.0), Some(TOP + 6.0), Some(0.0), Some(0.0))
            .px(pad)
            .pb(16.0)
            .gap(gap)
            .items_center()
            .child(header)
            .child(middle)
            .child(controls);
        return root.child(stack).child(top);
    }

    let pad = ((w - 640.0) * 0.12).clamp(18.0, 72.0);
    let gap = ((w - 640.0) * 0.14).clamp(24.0, 84.0);
    let columns = w - 2.0 * pad - gap;
    let left_w = (columns * 0.44).clamp(260.0, 440.0);
    let art_side = (h - 365.0).clamp(140.0, left_w);

    let left = col()
        .key("fs-left")
        .w(left_w)
        .gap(18.0)
        .items_center()
        .child(fs_art(s, art_side, false, reduced, t))
        .child(fs_meta(s, tr, false, t).w(left_w))
        .child(fs_progress_block(s, left_w, 5.0))
        .child(fs_transport(s))
        .child(fs_volume(s, 180.0));

    let right = (s.fs_panel != Panel::None).then(|| {
        let right_w = (columns - left_w).min(620.0);
        let panel_h = (h - TOP - 44.0).clamp(240.0, (h - TOP - 24.0).max(240.0));
        fs_panel_view(s, right_w, panel_h, reduced, t)
    });

    let stage = row()
        .pin(Some(0.0), Some(TOP), Some(0.0), Some(0.0))
        .px(pad)
        .gap(gap)
        .center()
        .child(left)
        .child_opt(right);
    root.child(stage).child(top)
}

fn fs_panel_view(s: &Lyra, panel_w: f32, panel_h: f32, reduced: bool, t: Theme) -> El {
    let panel = if s.fs_panel == Panel::Queue {
        el().key("fs-queue")
            .w(panel_w)
            .h(panel_h)
            .clip_rounded(12.0)
            .child(
                kit::scroll_col("fs-queue-scroll", 32.0)
                    .h_full()
                    .child(playing_next_list(s, panel_w - 24.0, t, true)),
            )
    } else {
        super::lyrics::big(s, panel_w, panel_h, reduced)
    };
    let (fade_in, fade_out) = theme::page_fade();
    el().key(format!("fs-panel-{:?}", s.fs_panel))
        .w(panel_w)
        .transition(Transition::offset(0.0, 12.0).combined(Transition::opacity()))
        .transition_motion(theme::GLIDE, theme::GLIDE_EXIT)
        .transition_opacity_motion(fade_in, fade_out)
        .child(panel)
}

fn fs_top_bar(s: &Lyra, chrome_lead: f32, chrome_trail: f32, t: Theme) -> El {
    let ver = (
        chrome_lead.to_bits(),
        chrome_trail.to_bits(),
        s.fs_panel as u8,
        (
            s.lyrics_options_open,
            s.sing_along.enabled,
            s.status.sing_along_bypassed,
        ),
        s.accent,
        t.hair.to_bits(),
        t.glass.solid,
        s.now.as_ref().map(|tr| {
            (
                tr.id.as_str(),
                tr.title.as_str(),
                tr.artist.as_str(),
                tr.album.as_str(),
                tr.album_id.as_deref(),
                tr.artist_id.as_deref(),
                tr.in_library,
            )
        }),
    );
    memo("fs-top", ver, || {
        let mut g = Theme::resolve(true, 1.0, s.accent);
        g.hair = t.hair;
        g.glass.solid = t.glass.solid;
        row()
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
            .child(
                // Tabs last, so the options button can come and go without moving them.
                row()
                    .gap(8.0)
                    .center_y()
                    .child_opt(fs_actions(s, &g).map(|a| glass(a, 17.0, Tint::Button, g)))
                    .child(glass(fs_tabs(s), 17.0, Tint::Button, g)),
            )
    })
}

fn fs_tabs(s: &Lyra) -> El {
    let tab = |key: &str, label: &str, target: Panel| {
        let active = s.fs_panel == target;
        el().key(key)
            .h(28.0)
            .px(12.0)
            .center()
            .radius(14.0)
            .hover(if active {
                Color::TRANSPARENT
            } else {
                Color::WHITE.alpha(0.10)
            })
            .press(Color::WHITE.alpha(0.18))
            .role("tab")
            .label(label)
            .checked(active)
            .focusable(true)
            .on_press(move |s: &mut Lyra| s.set_fs_panel(target))
            .child_opt(
                active
                    .then(|| kit::sliding_pill("fs-tab-pill", 14.0).fill(Color::WHITE.alpha(0.18))),
            )
            .child(text(label).font(theme::SMALL_STRONG).color(if active {
                Color::WHITE
            } else {
                Color::WHITE.alpha(0.65)
            }))
    };
    row()
        .key("fs-tabs")
        .gap(2.0)
        .padding(3.0)
        .center_y()
        .child(tab("fs-tab-lyrics", "Lyrics", Panel::Lyrics))
        .child(tab("fs-tab-queue", "Playing next", Panel::Queue))
}

/// The current song's buttons: lyrics options on the lyrics tab, and the track menu.
fn fs_actions(s: &Lyra, g: &Theme) -> Option<El> {
    let tr = s.now.as_ref()?;
    let ink = Color::WHITE.alpha(0.82);
    let over_art = |button: El| {
        button
            .hover(Color::WHITE.alpha(0.10))
            .press(Color::WHITE.alpha(0.18))
    };
    let target = MenuTarget::Track {
        track: Box::new(tr.clone()),
        playlist: None,
    };
    Some(
        row()
            .key("fs-actions")
            .gap(2.0)
            .padding(3.0)
            .center_y()
            .child_opt((s.fs_panel == Panel::Lyrics).then(|| {
                over_art(lyrics_options::button(
                    "fs-lyrics-options",
                    s,
                    ink,
                    g.accent_text,
                    *g,
                ))
            }))
            .child(over_art(menu::more_button(
                "fs-more".into(),
                "Track options",
                28.0,
                target,
                ink,
                *g,
            ))),
    )
}

fn fs_transport(s: &Lyra) -> El {
    let playing = s.is_playing();
    let repeat = s.repeat();
    let (rep_icon, rep_label) = repeat_meta(repeat);
    let btn =
        |key: &str, icon_: &'static rune::Icon, sz: f32, active: Option<bool>, label: &str| {
            let on = active.unwrap_or(true);
            let e = button_box(key, sz + 18.0, sz + 18.0, 8.0, label)
                .hover(Color::WHITE.alpha(0.12))
                .press(Color::WHITE.alpha(0.20))
                .press_scale(0.92)
                .motion(theme::SNAP)
                .child(ic(
                    icon_,
                    sz,
                    if on {
                        Color::WHITE
                    } else {
                        Color::WHITE.alpha(0.60)
                    },
                ));
            if active == Some(true) {
                e.fill(Color::WHITE.alpha(0.14))
            } else {
                e
            }
        };
    row()
        .key("transport")
        .gap(16.0)
        .center_y()
        .child(
            btn(
                "shuffle",
                &icons::SHUFFLE,
                16.0,
                Some(s.queue.shuffle()),
                "Shuffle",
            )
            .on_press(|s: &mut Lyra| s.toggle_shuffle()),
        )
        .child(btn("prev", &icons::PREV, 22.0, None, "Previous").on_press(|s: &mut Lyra| s.prev()))
        .child(play_pause_btn(
            "play-pause",
            playing,
            48.0,
            48.0,
            24.0,
            30.0,
            Color::WHITE,
            Color::WHITE.alpha(0.14),
            Color::WHITE.alpha(0.22),
        ))
        .child(btn("next", &icons::NEXT, 22.0, None, "Next").on_press(|s: &mut Lyra| s.next()))
        .child(
            btn(
                "repeat",
                rep_icon,
                16.0,
                Some(repeat != Repeat::Off),
                rep_label,
            )
            .on_press(|s: &mut Lyra| s.cycle_repeat()),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Saved;
    use crate::backend::Backend;
    use rune::{Env, Runtime};

    fn fullscreen_player() -> Lyra {
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        s.fullscreen = true;
        s.now = Some(Track {
            id: "t1".into(),
            title: "BOOMERAN".into(),
            artist: "Jaze".into(),
            album: "QNEPT: 0001 (Live Session)".into(),
            artist_id: Some("artist-2".into()),
            album_id: Some("album-0".into()),
            ..Default::default()
        });
        s
    }

    #[test]
    fn now_playing_artist_link_opens_the_artist_and_leaves_fullscreen() {
        let mut rt = Runtime::new(
            fullscreen_player(),
            crate::ui::view,
            (1440.0, 900.0),
            Env::default(),
        );
        rt.frame(0.0);
        rt.click("fs-artist-link");
        rt.frame(0.1);
        assert!(!rt.state.fullscreen);
        assert_eq!(rt.state.page, Page::Artist("artist-2".into()));
    }

    #[test]
    fn now_playing_album_link_opens_the_album_and_leaves_fullscreen() {
        let mut rt = Runtime::new(
            fullscreen_player(),
            crate::ui::view,
            (1440.0, 900.0),
            Env::default(),
        );
        rt.frame(0.0);
        rt.click("fs-album-link");
        rt.frame(0.1);
        assert!(!rt.state.fullscreen);
        assert_eq!(rt.state.page, Page::Album("album-0".into()));
    }

    #[test]
    fn now_playing_more_button_opens_the_track_menu() {
        let mut rt = Runtime::new(
            fullscreen_player(),
            crate::ui::view,
            (1440.0, 900.0),
            Env::default(),
        );
        rt.frame(0.0);
        rt.click("fs-more");
        rt.frame(0.1);
        let menu = rt.state.menu.as_ref().expect("track menu opened");
        assert_eq!(menu.anchor, "fs-more");
        assert!(matches!(menu.target, MenuTarget::Track { .. }));
    }

    #[test]
    fn now_playing_menu_album_entry_leaves_fullscreen() {
        let mut rt = Runtime::new(
            fullscreen_player(),
            crate::ui::view,
            (1440.0, 900.0),
            Env::default(),
        );
        rt.frame(0.0);
        rt.click("fs-more");
        rt.frame(0.1);
        rt.click("menu-album");
        rt.frame(0.1);
        assert!(rt.state.menu.is_none());
        assert!(!rt.state.fullscreen);
        assert_eq!(rt.state.page, Page::Album("album-0".into()));
    }

    #[test]
    fn now_playing_menu_add_to_playlist_mounts_over_fullscreen() {
        let mut s = fullscreen_player();
        s.boot();
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.click("fs-more");
        rt.frame(0.1);
        rt.click("menu-add");
        rt.frame(0.1);
        assert!(rt.state.add_playlist.is_some());
        assert!(
            rt.find("add-pl").is_some(),
            "Add to Playlist menu shows in full screen"
        );
        assert!(rt.state.fullscreen);
    }

    #[test]
    fn now_playing_new_playlist_leaves_fullscreen_for_its_sheet() {
        let mut s = fullscreen_player();
        s.boot();
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.click("fs-more");
        rt.frame(0.1);
        rt.click("menu-add");
        rt.frame(0.1);
        rt.click("add-pl-new");
        rt.frame(0.1);
        assert!(rt.state.new_playlist.is_some());
        assert!(!rt.state.fullscreen);
        assert!(rt.find("new-playlist-name").is_some());
    }

    #[test]
    fn now_playing_menu_info_sheet_mounts_over_fullscreen() {
        let mut rt = Runtime::new(
            fullscreen_player(),
            crate::ui::view,
            (1440.0, 900.0),
            Env::default(),
        );
        rt.frame(0.0);
        rt.click("fs-more");
        rt.frame(0.1);
        rt.click("menu-info");
        rt.frame(0.1);
        assert!(rt.state.info_sheet.is_some());
        assert!(
            rt.find("info-sheet").is_some(),
            "Get Info shows in full screen"
        );
        assert!(rt.state.fullscreen);
    }

    #[test]
    fn now_playing_subtitle_without_catalog_ids_is_plain_text() {
        let mut s = fullscreen_player();
        let tr = s.now.as_mut().unwrap();
        tr.artist_id = None;
        tr.album_id = None;
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        assert!(rt.find("fs-subtitle").is_some());
        assert!(rt.find("fs-artist-link").is_none());
        assert!(rt.find("fs-album-link").is_none());
    }

    #[test]
    fn compact_now_playing_keeps_the_more_button_and_links() {
        let mut rt = Runtime::new(
            fullscreen_player(),
            crate::ui::view,
            (700.0, 800.0),
            Env::default(),
        );
        rt.frame(0.0);
        rt.click("fs-more");
        rt.frame(0.1);
        assert!(rt.state.menu.is_some());
        rt.key(rune::KeyEvent {
            key: rune::Key::Escape,
            mods: rune::Mods::default(),
        });
        rt.frame(0.2);
        assert!(rt.state.menu.is_none());
        rt.click("fs-artist-link");
        rt.frame(0.1);
        assert_eq!(rt.state.page, Page::Artist("artist-2".into()));
    }

    #[test]
    fn now_playing_tabs_stay_put_and_the_song_buttons_have_even_margins() {
        let mut s = fullscreen_player();
        s.fs_panel = Panel::Lyrics;
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        let rect = |rt: &Runtime<Lyra>, key: &str| rt.presented(key).unwrap().0;
        let tabs = rect(&rt, "fs-tabs");
        let group = rect(&rt, "fs-actions");
        let options = rect(&rt, "fs-lyrics-options");
        let more = rect(&rt, "fs-more");
        assert_eq!(options[2], more[2]);
        let left = options[0] - group[0];
        let right = group[0] + group[2] - more[0] - more[2];
        assert!((left - right).abs() < 0.5, "{left} and {right}");

        rt.click("fs-tab-queue");
        rt.frame(0.5);
        assert!(rt.find("fs-lyrics-options").is_none());
        assert_eq!(rect(&rt, "fs-tabs"), tabs);
    }

    #[test]
    fn now_playing_without_a_song_has_no_more_button() {
        let mut s = fullscreen_player();
        s.now = None;
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        assert!(rt.find("fs-tabs").is_some());
        assert!(rt.find("fs-more").is_none());
    }

    #[test]
    fn now_playing_station_keeps_its_subtitle_and_allows_track_station_queueing() {
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        s.go(Page::Radio);
        s.play_station("ra.pop");
        assert!(s.queue.station().is_some_and(|st| !st.station.is_stream()));
        s.fullscreen = true;
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        assert!(rt.find("fs-artist-link").is_none());
        assert!(rt.find("fs-album-link").is_none());
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some("Station · Pop Station")),
            "the subtitle names the station"
        );

        rt.click("fs-more");
        rt.frame(0.1);
        let disabled = |rt: &Runtime<Lyra>, key: &str| {
            rt.elements()
                .iter()
                .find(|e| e.key.as_deref() == Some(key))
                .unwrap_or_else(|| panic!("{key} is in the menu"))
                .disabled
        };
        // Track stations allow Play Next / Play Last ahead of station tracks (Issue #39).
        assert!(!disabled(&rt, "menu-next"));
        assert!(!disabled(&rt, "menu-last"));
        assert!(!disabled(&rt, "menu-info"));

        // Live stream stations still disable queueing.
        let mut live = Lyra::new(Backend::mock(), Saved::default());
        live.sync = true;
        live.go(Page::Radio);
        live.queue.set_station(
            crate::station::StationSession {
                station: lyra_core::Station {
                    id: "ra.am1".into(),
                    name: "Apple Music 1".into(),
                    is_live: true,
                    format: lyra_core::StationFormat::Stream,
                    ..Default::default()
                },
                generation: 99,
                next_offset: 0,
                has_more: false,
                loading: false,
            },
            Vec::new(),
        );
        assert!(live.queue.is_live_station());
        live.now = Some(lyra_core::Track {
            id: "t-live".into(),
            title: "Live Track".into(),
            artist: "Host".into(),
            ..Default::default()
        });
        live.fullscreen = true;
        let mut rt_live = Runtime::new(live, crate::ui::view, (1440.0, 900.0), Env::default());
        rt_live.frame(0.0);
        rt_live.click("fs-more");
        rt_live.frame(0.1);
        assert!(disabled(&rt_live, "menu-next"));
        assert!(disabled(&rt_live, "menu-last"));
    }

    #[test]
    fn escape_closes_the_menu_before_now_playing() {
        let mut rt = Runtime::new(
            fullscreen_player(),
            crate::ui::view,
            (1440.0, 900.0),
            Env::default(),
        );
        rt.on_key = Some(crate::keys::on_key);
        rt.frame(0.0);
        rt.click("fs-more");
        rt.frame(0.1);
        assert!(rt.state.menu.is_some());

        rt.key(rune::KeyEvent {
            key: rune::Key::Escape,
            mods: rune::Mods::default(),
        });
        rt.frame(0.2);
        assert!(rt.state.menu.is_none());
        assert!(rt.find("menu-items").is_none());
        assert!(rt.state.fullscreen);
        assert_eq!(rt.state.fs_panel, Panel::Lyrics);
    }

    #[test]
    fn sound_popovers_mount_over_fullscreen() {
        let mut s = fullscreen_player();
        s.toggle_output_picker();
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        assert!(
            rt.find("output-popover").is_some(),
            "Audio Output shows in full screen"
        );
        assert!(rt.state.fullscreen);

        let mut s = fullscreen_player();
        s.open_equalizer();
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        assert!(
            rt.find("eq-sheet").is_some(),
            "Equalizer shows in full screen"
        );
        assert!(rt.state.fullscreen);
    }

    #[test]
    fn fullscreen_queue_renders_upcoming_refs_and_memoized_chrome() {
        let mut s = fullscreen_player();
        s.fs_panel = Panel::Queue;
        let tracks: Vec<Track> = (0..5)
            .map(|i| Track {
                id: format!("t{i}"),
                title: format!("Song {i}"),
                artist: "Artist".into(),
                album: "Album".into(),
                ..Default::default()
            })
            .collect();
        s.play_tracks(tracks, crate::queue::Start::Track(0));
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        assert!(rt.find("fs-backdrop").is_some());
        assert!(rt.find("fs-top").is_some());
        assert!(rt.find("q-t1-0").is_some());
        assert!(rt.find("q-t4-3").is_some());
    }

    #[test]
    fn bar_artist_and_album_links_open_pages_without_em_dash_or_fullscreen() {
        let mut s = fullscreen_player();
        s.fullscreen = false;
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        assert!(
            !rt.elements()
                .iter()
                .any(|e| e.text.as_deref().is_some_and(|t| t.contains('—'))),
            "playbar subtitle has no em-dash"
        );
        rt.click("bar-artist-link");
        rt.frame(0.1);
        assert!(!rt.state.fullscreen);
        assert_eq!(rt.state.page, Page::Artist("artist-2".into()));

        rt.click("bar-album-link");
        rt.frame(0.1);
        assert!(!rt.state.fullscreen);
        assert_eq!(rt.state.page, Page::Album("album-0".into()));
    }

    #[test]
    fn fullscreen_subtitle_uses_middle_dot_not_em_dash() {
        let mut rt = Runtime::new(
            fullscreen_player(),
            crate::ui::view,
            (1440.0, 900.0),
            Env::default(),
        );
        rt.frame(0.0);
        assert!(
            !rt.elements()
                .iter()
                .any(|e| e.text.as_deref().is_some_and(|t| t.contains('—'))),
            "fullscreen subtitle has no em-dash"
        );
        assert!(
            rt.elements().iter().any(|e| e.text.as_deref() == Some("·")),
            "fullscreen subtitle separates artist and album with a middle dot"
        );
    }

    #[test]
    fn bar_artist_link_resolves_catalog_track_missing_artist_id() {
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        // Mock catalog track 170000000000 belongs to artist-0 / album-0, but simulate a
        // library playlist track whose artist_id and album_id were omitted by Apple.
        s.now = Some(Track {
            id: "170000000000".into(),
            title: "Signal".into(),
            artist: "Neon Tides".into(),
            album: "Midnight Arcade".into(),
            artist_id: None,
            album_id: None,
            ..Default::default()
        });
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        assert!(rt.find("bar-artist-link").is_some());
        rt.click("bar-artist-link");
        rt.frame(0.1);
        assert!(!rt.state.fullscreen);
        assert_eq!(rt.state.page, Page::Artist("artist-0".into()));
        assert_eq!(
            rt.state.now.as_ref().and_then(|t| t.artist_id.as_deref()),
            Some("artist-0")
        );
    }

    #[test]
    fn bar_favorite_toggles_catalog_tracks_and_hides_for_uploads_or_narrow_bars() {
        let mut s = fullscreen_player();
        s.fullscreen = false;
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);

        let fav_btn = |rt: &Runtime<Lyra>| {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some("bar-favorite") && !e.exiting)
        };
        let idle = fav_btn(&rt).expect("bar-favorite mounted for catalog track");
        assert_eq!(idle.label.as_deref(), Some("Favourite"));

        // Clicking invokes `favorite` (in mock mode the cloud call errors and reverts,
        // while positive recommender signal confirms the click reached `favorite`).
        rt.click("bar-favorite");
        rt.frame(0.1);
        assert!(
            rt.state.recommender.artist_affinity_score("Jaze") > 0.0,
            "clicking bar-favorite should invoke favorite"
        );

        // When favourited, the heart reflects active state & label.
        rt.update(|s, _| {
            s.favorites.insert("t1".into());
        });
        rt.frame(0.1);
        let active = fav_btn(&rt).expect("bar-favorite mounted when favourited");
        assert_eq!(active.label.as_deref(), Some("Favourited"));

        // Library-only uploads (i.*) cannot be favourited via the catalog API.
        rt.update(|s, _| {
            if let Some(now) = s.now.as_mut() {
                now.id = "i.upload123".into();
            }
        });
        rt.frame(0.1);
        assert!(fav_btn(&rt).is_none());

        // Restore a catalog track and verify the quick heart hides cleanly at narrow widths.
        rt.update(|s, _| {
            if let Some(now) = s.now.as_mut() {
                now.id = "t1".into();
            }
        });
        let mut narrow = Runtime::new(rt.state, crate::ui::view, (640.0, 600.0), Env::default());
        narrow.frame(0.0);
        assert!(narrow.find("bar-favorite").is_none());
    }

    #[test]
    fn bar_artwork_has_uniform_concentric_frame_inset() {
        use rune::{Env, Runtime};

        assert_eq!(BAR_R, PANEL_R);
        assert_eq!(BAR_R - BAR_ART_R, BAR_ART_INSET);
        assert_eq!(BAR_ART_SIDE, BAR_H - 2.0 * BAR_ART_INSET);

        let mut app = Lyra::new(crate::backend::Backend::mock(), Default::default());
        app.sync = true;
        app.boot();
        app.load_album("album-0");
        app.play_album("album-0", crate::queue::Start::Track(1));
        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);

        let elems = rt.elements();
        let bar = elems
            .iter()
            .find(|e| e.key.as_deref() == Some("player"))
            .expect("player bar");
        let art = elems
            .iter()
            .find(|e| e.key.as_deref() == Some("np-art-btn"))
            .expect("np-art-btn");

        let left_gap = art.rect[0] - bar.rect[0];
        let top_gap = art.rect[1] - bar.rect[1];
        let bottom_gap = (bar.rect[1] + bar.rect[3]) - (art.rect[1] + art.rect[3]);
        assert!(
            (left_gap - BAR_ART_INSET).abs() < 0.5,
            "left gap {left_gap} != {BAR_ART_INSET}"
        );
        assert!(
            (top_gap - BAR_ART_INSET).abs() < 0.5,
            "top gap {top_gap} != {BAR_ART_INSET}"
        );
        assert!(
            (bottom_gap - BAR_ART_INSET).abs() < 0.5,
            "bottom gap {bottom_gap} != {BAR_ART_INSET}"
        );
        assert!((art.rect[2] - BAR_ART_SIDE).abs() < 0.5);
        assert!((art.rect[3] - BAR_ART_SIDE).abs() < 0.5);

        let mask = floating_bottom_mask(238.0, Theme::resolve(true, 1.0, Default::default()));
        let _ = mask;
    }

    #[test]
    fn full_screen_quality_sits_centred_between_the_times() {
        let rect = |rt: &Runtime<Lyra>, key: &str| rt.presented(key).unwrap().0;
        for (w, h) in [
            (1440.0, 900.0),
            (1024.0, 700.0),
            (700.0, 800.0),
            (420.0, 640.0),
        ] {
            let mut s = fullscreen_player();
            s.quality = Some(StreamQuality {
                codec: "alac".into(),
                bit_depth: Some(24),
                sample_rate: Some(192_000),
                bitrate_kbps: None,
                channels: Some(2),
                spatial: false,
            });
            let mut rt = Runtime::new(s, crate::ui::view, (w, h), Env::default());
            for _ in 0..90 {
                rt.frame(1.0 / 60.0);
            }
            let [x, y, bw, bh] = rect(&rt, "fs-quality");
            let [tx, ty, tw, th] = rect(&rt, "fs-times");
            assert!(
                (x + bw / 2.0 - tx - tw / 2.0).abs() < 1.0,
                "centred at {w}x{h}"
            );
            assert!(
                (y + bh / 2.0 - ty - th / 2.0).abs() < 1.0,
                "in line at {w}x{h}"
            );
            let [ex, _, ew, _] = rect(&rt, "fs-elapsed");
            let [rx, ..] = rect(&rt, "fs-remaining");
            assert!(ex + ew < x && x + bw < rx, "clear of the times at {w}x{h}");
            rt.click("fs-quality");
            assert!(rt.state.quality_popover_open);
        }
    }

    #[test]
    fn macos_playbar_renders_cleanly_across_widths_with_clickable_quality_and_no_circle_play() {
        let intersects = |a: [f32; 4], b: [f32; 4]| {
            a[0] + 0.5 < b[0] + b[2]
                && b[0] + 0.5 < a[0] + a[2]
                && a[1] + 0.5 < b[1] + b[3]
                && b[1] + 0.5 < a[1] + a[3]
        };

        for (w, h, expect_quality) in [
            (1440.0, 900.0, true),
            (800.0, 600.0, true),
            (560.0, 520.0, false),
        ] {
            let mut s = fullscreen_player();
            s.fullscreen = false;
            s.playbar_style = PlaybarStyle::MacOs;
            s.quality = Some(StreamQuality {
                codec: "alac".into(),
                bit_depth: Some(24),
                sample_rate: Some(96_000),
                bitrate_kbps: None,
                channels: Some(2),
                spatial: false,
            });
            s.progress.sync(72_000.0, 215_000.0, false, 0.0);

            let mut rt = Runtime::new(s, crate::ui::view, (w, h), Env::default());
            rt.frame(0.0);
            rt.frame(0.2);

            let elems = rt.elements();
            let find_rect = |key: &str| {
                elems
                    .iter()
                    .find(|e| e.key.as_deref() == Some(key) && !e.exiting)
                    .unwrap_or_else(|| panic!("{key} missing at {w}x{h}"))
                    .rect
            };

            let bar_r = find_rect("player");
            assert!(
                (bar_r[3] - TAHOE_BAR_H).abs() < 0.5,
                "Tahoe bar height at {w}x{h}: {bar_r:?}"
            );
            assert!(
                ((bar_r[1] + bar_r[3]) - (h - INSET)).abs() < 0.5,
                "Tahoe bar should float INSET above bottom at {w}x{h}: {bar_r:?}"
            );
            if w >= 1440.0 {
                assert!(
                    (bar_r[2] - TAHOE_MAX_W).abs() < 0.5,
                    "Tahoe bar should center at max width {TAHOE_MAX_W} on wide windows: {bar_r:?}"
                );
            }

            let left_r = find_rect("bar-left");
            let now_r = find_rect("bar-now");
            let right_r = find_rect("bar-right");
            assert!(!intersects(left_r, now_r), "left/now overlap at {w}x{h}");
            assert!(!intersects(now_r, right_r), "now/right overlap at {w}x{h}");
            assert!(
                !intersects(left_r, right_r),
                "left/right overlap at {w}x{h}"
            );

            let art_r = find_rect("bar-art");
            assert!((art_r[2] - TAHOE_ART_SIDE).abs() < 0.5);
            assert!((art_r[3] - TAHOE_ART_SIDE).abs() < 0.5);
            assert!((art_r[0] - now_r[0]).abs() < 1.5);

            for key in [
                "play-pause",
                "prev",
                "next",
                "bar-title",
                "bar-artist-link",
                "bar-album-link",
                "np-progress",
                "bar-elapsed",
                "bar-remaining",
                "output-toggle",
                "lyrics-toggle",
                "queue-toggle",
            ] {
                let r = find_rect(key);
                assert!(
                    r[0] >= -0.5
                        && r[0] + r[2] <= w + 0.5
                        && r[1] >= bar_r[1] - 0.5
                        && r[1] + r[3] <= h + 0.5,
                    "{key} out of bounds at {w}x{h}: {r:?} vs bar {bar_r:?}"
                );
            }

            // Bare Play/Pause button has rectangular non-circular geometry (34x32, no circle).
            let play_r = find_rect("play-pause");
            assert!((play_r[2] - 34.0).abs() < 0.5 && (play_r[3] - 32.0).abs() < 0.5);

            // Pairwise overlap check across all interactive/text leaves inside root/player.
            let leaves: Vec<_> = elems
                .iter()
                .filter(|e| {
                    !e.exiting
                        && e.path.starts_with("root/player/")
                        && (matches!(e.role, "button" | "slider" | "status") || e.text.is_some())
                        && e.rect[2] > 0.0
                        && e.rect[3] > 0.0
                })
                .collect();
            for i in 0..leaves.len() {
                for j in (i + 1)..leaves.len() {
                    let (a, b) = (leaves[i], leaves[j]);
                    if b.path.starts_with(&format!("{}/", a.path))
                        || a.path.starts_with(&format!("{}/", b.path))
                    {
                        continue;
                    }
                    assert!(
                        !intersects(a.rect, b.rect),
                        "player child overlap at {w}x{h}: {} {:?} vs {} {:?}",
                        a.path,
                        a.rect,
                        b.path,
                        b.rect
                    );
                }
            }

            if expect_quality {
                assert!(rt.find("bar-quality").is_some(), "bar-quality at {w}x{h}");
                rt.click("bar-quality");
                rt.frame(0.1);
                assert!(rt.state.quality_popover_open);
                assert!(
                    rt.find("quality-popover").is_some(),
                    "quality-popover opened from macOS bar at {w}x{h}"
                );
            } else {
                assert!(rt.find("bar-quality").is_none());
            }
        }

        // Idle macOS playbar renders the quiet centered Apple Music note emblem inside the LCD.
        let mut idle = Lyra::new(Backend::mock(), Saved::default());
        idle.sync = true;
        idle.playbar_style = PlaybarStyle::MacOs;
        let mut rt = Runtime::new(idle, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        assert!(rt.find("macos-lcd-idle").is_some());
    }

    #[test]
    fn track_station_user_queued_rows_offer_menu_and_clear_queue() {
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        s.go(Page::Radio);
        s.play_station("ra.pop");
        s.play_next(vec![Track {
            id: "u-next".into(),
            title: "Queued Song".into(),
            artist: "Artist".into(),
            duration_ms: 180_000,
            ..Default::default()
        }]);
        s.panel = Panel::Queue;

        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.1);

        // User-queued row 0 has options button and Clear Queue is present.
        assert!(rt.find("queue-more-0").is_some());
        assert!(rt.find("queue-more-1").is_none());
        assert!(rt.find("clear-queue").is_some());

        // Clicking Clear Queue clears only user-queued rows, preserving station tracks.
        rt.click("clear-queue");
        rt.frame(0.1);
        assert_eq!(rt.state.queue.station_user_queued(), 0);
        assert!(rt.state.queue.station_remaining() > 0);
        assert!(rt.find("clear-queue").is_none());
    }

    #[test]
    fn the_volume_icon_mutes_and_brings_the_volume_back() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.volume = 0.6;
        let mut rt = Runtime::new(app, crate::ui::view, (1280.0, 800.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.5);
        rt.click("mute");
        rt.frame(0.1);
        assert_eq!(rt.state.volume, 0.0);
        rt.click("mute");
        rt.frame(0.1);
        assert_eq!(rt.state.volume, 0.6);
    }
}
