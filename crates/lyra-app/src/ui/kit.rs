//! Shared UI primitives: flat macOS controls, monochrome audio badges, artwork tiles,
//! record-sleeve cards, equaliser bars and clean empty states.

use std::f32::consts::PI;

use lyra_core::{
    Album, Artist, Artwork, AudioTraits, Item, Playlist, Station, StreamQuality, Track,
};
use rune::{
    BackdropBlur, Beat, Color, El, Icon, LoopSpec, Sequence, Shadow, SurfaceFit, Transition, col,
    el, icon, row, text,
};

use crate::app::{Lyra, Page};
use crate::icons;
use crate::theme::{self, Theme};

// ── Liquid Glass ─────────────────────────────────────────────────────────────

/// How much a glass surface tints what it floats over.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tint {
    /// Sidebar and inspector: the content behind stays readable as colour.
    Panel,
    /// Player capsule: a heavier tint so its text passes contrast over any artwork.
    Bar,
    /// Small floating capsule buttons.
    Button,
}

/// Liquid Glass chrome: a saturated, slightly brightened backdrop blur under a neutral tint,
/// a specular rim lit from the top, an inner sheen for thickness, and contact + ambient
/// shadows. Under Reduce Transparency it is an opaque panel with the same rim and shadows.
pub fn glass(e: El, radius: f32, tint: Tint, t: Theme) -> El {
    let g = t.glass;
    let fill = if g.solid {
        g.opaque
    } else {
        match tint {
            Tint::Panel => g.panel,
            Tint::Bar => g.bar,
            Tint::Button => g.button,
        }
    };
    let lift = if tint == Tint::Button { 0.6 } else { 1.0 };
    let e = e
        .radius(radius)
        .continuous_corners()
        .box_shadow(Shadow::core_animation(0.0, 0.5, 1.0, g.contact))
        .box_shadow(Shadow::core_animation(
            0.0,
            8.0 * lift,
            18.0 * lift,
            g.ambient.alpha(g.ambient.a * lift),
        ))
        .box_shadow(Shadow {
            x: 0.0,
            y: 1.0,
            blur: 1.0,
            spread: 0.0,
            color: g.sheen,
            inset: true,
        })
        .border_gradient(1.0, g.rim_top, g.rim_bottom)
        .fill(fill);
    if g.solid {
        e
    } else {
        let sigma = if tint == Tint::Button { 10.0 } else { 22.0 };
        e.backdrop_blur(
            BackdropBlur::new(sigma)
                .saturate(g.saturate)
                .brightness(g.brighten),
        )
    }
}

/// A small round glass button floating over content (back, forward, sidebar, search).
pub fn glass_btn(key: &str, i: &'static Icon, label: &str, t: Theme) -> El {
    glass(
        el().key(key)
            .size(34.0, 34.0)
            .center()
            .role("button")
            .label(label)
            .focusable(true)
            .hover_brightness(if t.dark { 1.25 } else { 0.96 })
            .press_scale(0.94)
            .motion(theme::SNAP)
            .child(ic(i, 15.0, t.text)),
        17.0,
        Tint::Button,
        t,
    )
}

// ── Icons and buttons ────────────────────────────────────────────────────────

pub fn ic(i: &'static Icon, size: f32, c: Color) -> El {
    icon(i, size).color(c)
}

/// A flat macOS toolbar/chrome icon button with subtle hover fill.
pub fn icon_btn(key: &str, i: &'static Icon, size: f32, color: Color, label: &str, t: Theme) -> El {
    let box_ = (size + 12.0).max(28.0);
    el().key(key)
        .size(box_, box_)
        .radius(6.0)
        .center()
        .role("button")
        .label(label)
        .focusable(true)
        .hover(t.hover)
        .press(t.press)
        .press_scale(0.94)
        .motion(theme::SNAP)
        .child(ic(i, size, color))
}

/// A flat toggle button: shows accent glyph and soft neutral backing when active.
pub fn toggle_btn(key: &str, i: &'static Icon, size: f32, on: bool, label: &str, t: Theme) -> El {
    let color = if on { t.accent_text } else { t.text2 };
    let mut b = icon_btn(key, i, size, color, label, t).checked(on);
    if on {
        b = b.fill(t.glass.sel);
    }
    b
}

/// Accent-filled rounded rectangle button (Apple Music Play / Shuffle / primary actions).
pub fn accent_btn(key: &str, i: Option<&'static Icon>, label: &str, t: Theme) -> El {
    let mut r = row()
        .key(key)
        .h(34.0)
        .px(18.0)
        .gap(7.0)
        .center_y()
        .justify_center()
        .radius(7.0)
        .fill(t.accent)
        .role("button")
        .label(label)
        .focusable(true)
        .hover(Color::WHITE.alpha(0.10))
        .press(Color::BLACK.alpha(0.12))
        .press_scale(0.97)
        .motion(theme::SNAP);
    if let Some(i) = i {
        r = r.child(ic(i, 14.0, Color::WHITE));
    }
    r.child(text(label).font(theme::BODY_STRONG).color(Color::WHITE))
}

/// Subtle neutral rounded rectangle button for secondary actions.
pub fn secondary_btn(key: &str, i: Option<&'static Icon>, label: &str, t: Theme) -> El {
    let mut r = row()
        .key(key)
        .h(34.0)
        .px(16.0)
        .gap(7.0)
        .center_y()
        .justify_center()
        .radius(7.0)
        .fill(t.control)
        .border(t.hair, t.sep)
        .role("button")
        .label(label)
        .focusable(true)
        .hover(t.hover)
        .press(t.press)
        .press_scale(0.97)
        .motion(theme::SNAP);
    if let Some(i) = i {
        r = r.child(ic(i, 14.0, t.text));
    }
    r.child(text(label).font(theme::BODY_STRONG).color(t.text))
}

/// A small glass capsule for a transient notice ("Link copied"). No shadow glow.
pub fn toast_capsule(label: &str, t: Theme) -> El {
    let g = t.glass;
    let fill = if g.solid { g.opaque } else { g.button };
    let capsule = row()
        .key("toast")
        .h(32.0)
        .px(14.0)
        .gap(8.0)
        .center()
        .radius(16.0)
        .continuous_corners()
        .border(t.hair, t.sep)
        .fill(fill)
        .role("status")
        .label(label)
        .child(ic(&icons::CHECK, 13.0, t.text))
        .child(text(label).font(theme::SMALL_STRONG).color(t.text));
    if g.solid {
        capsule
    } else {
        capsule.backdrop_blur(BackdropBlur::new(16.0).saturate(g.saturate))
    }
}

// ── Quality badges & honest stream readout ───────────────────────────────────

/// Formats a [`StreamQuality`] cleanly as e.g. `"ALAC 24-bit/192 kHz"` or `"AAC 256 kbps"`.
pub fn format_stream_quality(q: &StreamQuality) -> String {
    let codec = q.codec.to_uppercase();
    match (q.bit_depth, q.sample_rate, q.bitrate_kbps) {
        (Some(b), Some(r), _) => {
            let khz = r as f64 / 1000.0;
            let khz = if khz.fract() == 0.0 {
                format!("{khz:.0}")
            } else {
                format!("{khz:.1}")
            };
            format!("{codec} {b}-bit/{khz} kHz")
        }
        (_, _, Some(k)) => format!("{codec} {k} kbps"),
        _ => codec,
    }
}

/// Quiet grey stream format readout with a small lossless glyph (used in the toolbar LCD and
/// full-screen Now Playing).
pub fn stream_readout(key: &str, q: &StreamQuality, color: Color) -> El {
    let label = format_stream_quality(q);
    let mut r = row()
        .key(key)
        .gap(4.0)
        .center_y()
        .role("status")
        .label(label.as_str());
    if q.is_lossless() {
        r = r.child(ic(&icons::WAVE, 11.0, color));
    } else if q.codec.eq_ignore_ascii_case("atmos") || q.codec.to_ascii_lowercase().contains("ec-3")
    {
        r = r.child(ic(&icons::DOLBY, 11.0, color));
    }
    r.child(text(label).font(theme::NUM_TINY).color(color))
}

/// Small monochrome outlined audio badge like Apple Music's Lossless / Hi-Res / Dolby Atmos marks.
pub fn monochrome_badge(key: &str, icon_: &'static Icon, label: &str, t: Theme) -> El {
    row()
        .key(key)
        .h(20.0)
        .px(6.0)
        .gap(4.0)
        .center_y()
        .radius(4.0)
        .border(t.hair, t.badge_border)
        .role("status")
        .label(label)
        .child(ic(icon_, 10.5, t.text2))
        .child(text(label).font(theme::TINY).color(t.text2))
}

/// Catalog audio trait badges for album & playlist headers.
pub fn trait_badges(key: &str, traits: AudioTraits, t: Theme) -> El {
    let mut r = row().key(key).gap(6.0).center_y();
    if traits.hi_res_lossless {
        r = r.child(monochrome_badge(
            &format!("{key}-hires"),
            &icons::WAVE,
            "Hi-Res Lossless",
            t,
        ));
    } else if traits.lossless {
        r = r.child(monochrome_badge(
            &format!("{key}-lossless"),
            &icons::WAVE,
            "Lossless",
            t,
        ));
    }
    if traits.atmos {
        r = r.child(monochrome_badge(
            &format!("{key}-atmos"),
            &icons::DOLBY,
            "Dolby Atmos",
            t,
        ));
    }
    r
}

pub fn explicit_mark(t: Theme) -> El {
    el().size(14.0, 14.0)
        .radius(3.0)
        .center()
        .fill(t.control)
        .label("Explicit")
        .child(
            text("E")
                .font(rune::tok::TextStyle::new(9.0, 750.0))
                .color(t.text2),
        )
}

pub fn explicit_mark_light() -> El {
    el().size(14.0, 14.0)
        .radius(3.0)
        .center()
        .fill(Color::WHITE.alpha(0.18))
        .label("Explicit")
        .child(
            text("E")
                .font(rune::tok::TextStyle::new(9.0, 750.0))
                .color(Color::WHITE.alpha(0.75)),
        )
}

// ── Equaliser ────────────────────────────────────────────────────────────────

static EQ_A: [Beat; 3] = [
    Beat::new(0.0).translate(0.0, 8.0),
    Beat::new(0.42).translate(0.0, 1.0),
    Beat::new(0.84).translate(0.0, 8.0),
];
static EQ_B: [Beat; 3] = [
    Beat::new(0.0).translate(0.0, 3.0),
    Beat::new(0.31).translate(0.0, 9.0),
    Beat::new(0.62).translate(0.0, 3.0),
];
static EQ_C: [Beat; 3] = [
    Beat::new(0.0).translate(0.0, 6.0),
    Beat::new(0.55).translate(0.0, 0.0),
    Beat::new(1.10).translate(0.0, 6.0),
];

/// Three compact animated level bars for the active track row; still when paused.
pub fn equalizer(key: &str, playing: bool, c: Color) -> El {
    let frames: [&'static [Beat]; 3] = [&EQ_A, &EQ_B, &EQ_C];
    let rest = [5.0, 2.0, 6.0];
    let mut r = row()
        .key(key)
        .size(13.0, 12.0)
        .gap(2.0)
        .items_end()
        .clip_rounded(1.0)
        .a11y_hidden();
    for (i, f) in frames.into_iter().enumerate() {
        let mut bar = el().key(format!("b{i}")).w(2.6).h(12.0).radius(1.3).fill(c);
        bar = if playing {
            bar.looping(LoopSpec::sequence(Sequence::new(f).repeating()))
        } else {
            bar.offset(0.0, rest[i])
        };
        r = r.child(bar);
    }
    r
}

// ── Artwork ──────────────────────────────────────────────────────────────────

/// Decoded album artwork, or a flat placeholder square in the album's `bg_color` with a
/// centred muted music-note glyph. Always carries a subtle 1 px edge border.
pub fn artwork(s: &Lyra, art: Option<&Artwork>, w: f32, h: f32, radius: f32, t: Theme) -> El {
    let base = el()
        .size(w, h)
        .radius(radius)
        .clip_rounded(radius)
        .role("img");
    let content = if let Some(a) = s.art.get(art) {
        base.pixels_fit(&a.px, SurfaceFit::Fill)
    } else {
        let bg = theme::placeholder_bg(art, t);
        let note_color = if bg.luminance() > 0.35 {
            Color::BLACK.alpha(0.30)
        } else {
            Color::WHITE.alpha(0.32)
        };
        let note_size = (w.min(h) * 0.34).clamp(12.0, 56.0);
        // Covers that were offscreen at load time or evicted while browsing
        // must get another chance as soon as their tile becomes visible.
        let mut placeholder = base.fill(bg);
        if let Some(art) = art.filter(|a| !a.url_template.is_empty()) {
            let art = art.clone();
            let px = if w >= 220.0 {
                crate::art::LARGE
            } else {
                crate::art::SMALL
            };
            placeholder = placeholder.child(
                el().key(format!("load-{px}-{}", art.url_template))
                    .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                    .on_visible(move |s: &mut Lyra, visible, _tx: &mut rune::Tx| {
                        if visible {
                            s.want_art(Some(&art), px);
                        }
                    }),
            );
        }
        placeholder
            .center()
            .child(ic(&icons::NOTE, note_size, note_color))
    };
    content.child(
        el().pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .radius(radius)
            .border(t.hair, t.art_border)
            .a11y_hidden(),
    )
}

/// Compact square artwork thumbnail for track rows and queue lists.
pub fn thumb(s: &Lyra, track: &Track, side: f32, t: Theme) -> El {
    artwork(s, track.artwork.as_ref(), side, side, 4.0, t)
}

// ── Cards ────────────────────────────────────────────────────────────────────

pub fn matched_id(scope: &str, id: &str) -> String {
    format!("art:{scope}:{id}")
}

/// Borrowed view over any catalog/library card item so shelves and grids avoid deep-cloning
/// albums, playlists, and artists into temporary `Vec<Item>` buffers on every frame.
#[derive(Clone, Copy)]
pub enum ItemRef<'a> {
    Album(&'a Album),
    Playlist(&'a Playlist),
    Artist(&'a Artist),
    Station(&'a Station),
    Track(&'a Track),
}

impl<'a> From<&'a Item> for ItemRef<'a> {
    fn from(item: &'a Item) -> Self {
        match item {
            Item::Album(a) => Self::Album(a),
            Item::Playlist(p) => Self::Playlist(p),
            Item::Artist(a) => Self::Artist(a),
            Item::Station(s) => Self::Station(s),
            Item::Track(t) => Self::Track(t),
        }
    }
}

impl<'a> ItemRef<'a> {
    pub fn id(self) -> &'a str {
        match self {
            Self::Album(a) => &a.id,
            Self::Playlist(p) => &p.id,
            Self::Artist(a) => &a.id,
            Self::Station(s) => &s.id,
            Self::Track(t) => &t.id,
        }
    }

    pub fn title(self) -> &'a str {
        match self {
            Self::Album(a) => &a.title,
            Self::Playlist(p) => &p.title,
            Self::Artist(a) => &a.name,
            Self::Station(s) => &s.name,
            Self::Track(t) => &t.title,
        }
    }

    pub fn subtitle(self) -> &'a str {
        match self {
            Self::Album(a) => &a.artist,
            Self::Playlist(p) => &p.curator,
            Self::Artist(a) => a.genre.as_deref().unwrap_or("Artist"),
            Self::Station(s) => {
                s.tagline
                    .as_deref()
                    .unwrap_or(if s.is_live { "Live Radio" } else { "Station" })
            }
            Self::Track(t) => &t.artist,
        }
    }

    pub fn artwork(self) -> Option<&'a Artwork> {
        match self {
            Self::Album(a) => a.artwork.as_ref(),
            Self::Playlist(p) => p.artwork.as_ref(),
            Self::Artist(a) => a.artwork.as_ref(),
            Self::Station(s) => s.artwork.as_ref(),
            Self::Track(t) => t.artwork.as_ref(),
        }
    }

    pub fn is_album(self) -> bool {
        matches!(self, Self::Album(_))
    }

    fn is_artist(self) -> bool {
        matches!(self, Self::Artist(_))
    }
}

/// Lightweight press payload for cards: albums, playlists, and artists only capture their id.
enum CardAction {
    Album(String),
    Playlist(String),
    Artist(String),
    Station(Box<Station>),
    Track(Box<Track>),
}

impl CardAction {
    fn from_ref(item: ItemRef<'_>) -> Self {
        match item {
            ItemRef::Album(a) => Self::Album(a.id.clone()),
            ItemRef::Playlist(p) => Self::Playlist(p.id.clone()),
            ItemRef::Artist(a) => Self::Artist(a.id.clone()),
            ItemRef::Station(st) => Self::Station(Box::new(st.clone())),
            ItemRef::Track(t) => Self::Track(Box::new(t.clone())),
        }
    }

    fn run(&self, s: &mut Lyra, matched: String) {
        match self {
            Self::Album(id) => s.go_from(Page::Album(id.clone()), matched),
            Self::Playlist(id) => s.go_from(Page::Playlist(id.clone()), matched),
            Self::Artist(id) => s.go_from(Page::Artist(id.clone()), matched),
            Self::Station(st) => s.open_station((**st).clone()),
            Self::Track(t) => s.play_tracks(vec![(**t).clone()], 0, false),
        }
    }

    /// The hover play button: starts playback in place instead of opening the item.
    fn play(&self, s: &mut Lyra) {
        match self {
            Self::Album(id) => s.play_album(id, 0, false),
            Self::Playlist(id) => s.play_playlist(id, 0, false),
            Self::Artist(id) => s.go(Page::Artist(id.clone())),
            Self::Station(st) => s.open_station((**st).clone()),
            Self::Track(t) => s.play_tracks(vec![(**t).clone()], 0, false),
        }
    }
}

/// An album, playlist or artist tile for horizontal shelves and library grids.
pub fn item_card(
    s: &Lyra,
    item: &Item,
    scope: &str,
    w: f32,
    key_override: Option<&str>,
    t: Theme,
) -> El {
    item_card_ref(s, item.into(), scope, w, key_override, t)
}

/// Same as [`item_card`], taking a borrowed [`ItemRef`] to avoid cloning full models per frame.
pub fn item_card_ref(
    s: &Lyra,
    item: ItemRef<'_>,
    scope: &str,
    w: f32,
    key_override: Option<&str>,
    t: Theme,
) -> El {
    let id = item.id();
    let mid = matched_id(scope, id);
    let round = item.is_artist();
    let radius = if round { w / 2.0 } else { 7.0 };
    let art = artwork(s, item.artwork(), w, w, radius, t)
        .key("art")
        .matched(mid.clone())
        .matched_motion(theme::FLIGHT);
    let play_action = CardAction::from_ref(item);
    let play = el()
        .key("play")
        .pin(None, None, Some(8.0), Some(8.0))
        .size(32.0, 32.0)
        .radius(16.0)
        .center()
        .fill(Color::BLACK.alpha(0.62))
        .backdrop_blur(8.0)
        .group_opacity(0.0, 1.0)
        .hover(Color::BLACK.alpha(0.78))
        .hover_scale(1.08)
        .press_scale(0.94)
        .motion(theme::SNAP)
        .role("button")
        .label(format!("Play {}", item.title()))
        .on_press(move |s: &mut Lyra| play_action.play(s))
        .child(ic(&icons::PLAY, 13.0, Color::WHITE).offset(1.0, 0.0));
    let mut art_box = el()
        .key("art-box")
        .size(w, w)
        .radius(radius)
        .shadow(3.0, 12.0, t.shadow_soft)
        .hover_scale(1.02)
        .motion(theme::SNAP)
        .child(art);
    if !round {
        art_box = art_box.child(play);
    }
    let action = CardAction::from_ref(item);
    let mid_c = mid.clone();
    let key = key_override
        .map(str::to_string)
        .unwrap_or_else(|| format!("card-{scope}-{id}"));
    let mut c = col()
        .key(key)
        .w(w)
        .gap(7.0)
        .hover_group()
        .role("button")
        .label(item.title())
        .focusable(true)
        .on_press(move |s: &mut Lyra| action.run(s, mid_c.clone()))
        .child(art_box)
        .child(
            col()
                .w(w)
                .gap(2.0)
                .items_start()
                .child(
                    text(item.title())
                        .font(theme::CARD_TITLE)
                        .color(t.text)
                        .w(w)
                        .truncate(),
                )
                .child(
                    text(item.subtitle())
                        .font(theme::CARD_SUB)
                        .color(t.text2)
                        .w(w)
                        .truncate(),
                ),
        );
    if round {
        c = c.items_center();
    }
    c
}

// ── Layout helpers ───────────────────────────────────────────────────────────

pub fn section_title(title: &str, t: Theme) -> El {
    text(title).font(theme::SECTION).color(t.text)
}

/// Subtle fade-up for blocks entering a page.
pub fn rise(e: El, i: usize) -> El {
    e.transition(Transition::offset(0.0, 10.0).combined(Transition::opacity()))
        .transition_motion(theme::GLIDE, rune::Spring::new(0.18, 0.0))
        .enter_delay(0.02 + 0.03 * i as f32)
}

/// Solid neutral grouped card (macOS Settings style).
pub fn surface_card(key: &str, t: Theme) -> El {
    col()
        .key(key)
        .w_full()
        .padding(16.0)
        .gap(12.0)
        .radius(10.0)
        .fill(t.surface)
        .border(t.hair, t.sep)
}

pub fn empty_state(key: &str, i: &'static Icon, title: &str, body: &str, t: Theme) -> El {
    col()
        .key(key)
        .w_full()
        .py(64.0)
        .gap(10.0)
        .items_center()
        .child(ic(i, 30.0, t.text3))
        .child(text(title).font(theme::H3).color(t.text))
        .child(
            text(body)
                .font(theme::BODY)
                .color(t.text2)
                .max_w(420.0)
                .wrap(),
        )
}

/// Neutral loading skeleton block.
pub fn skeleton(key: &str, w: f32, h: f32, r: f32, t: Theme) -> El {
    el().key(key)
        .size(w, h)
        .radius(r)
        .clip_rounded(r)
        .fill(t.control)
        .child(
            el().pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .linear_gradient(
                    PI / 2.0,
                    [
                        (0.3, Color::WHITE.alpha(0.0)),
                        (
                            0.5,
                            if t.dark {
                                Color::WHITE.alpha(0.05)
                            } else {
                                Color::WHITE.alpha(0.45)
                            },
                        ),
                        (0.7, Color::WHITE.alpha(0.0)),
                    ],
                )
                .looping(LoopSpec::slide(1.6, [-1.0, 0.0], [1.0, 0.0])),
        )
}

/// Centred Liquid Glass modal dialog with a dimmed scrim overlay and escape/outside-click dismiss.
pub fn modal_sheet(
    inner: El,
    overlay_key: &str,
    scrim_key: &str,
    sheet_key: &str,
    label: &str,
    t: Theme,
    on_dismiss: fn(&mut Lyra),
) -> El {
    let sheet = glass(
        inner.key(sheet_key).role("dialog").label(label),
        16.0,
        Tint::Panel,
        t,
    );
    let sheet = if t.glass.solid {
        sheet
    } else {
        sheet.fill(t.glass.bar.alpha((t.glass.bar.a + 0.08).min(0.96)))
    }
    .transition(Transition::scale(0.96).combined(Transition::opacity()))
    .transition_motion(theme::SNAP, rune::Spring::new(0.18, 0.0))
    .modal(true, on_dismiss)
    .on_escape(move |s: &mut Lyra, _| on_dismiss(s));

    el().key(overlay_key)
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .child(
            el().key(scrim_key)
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .fill(Color::BLACK.alpha(if t.dark { 0.46 } else { 0.22 }))
                .a11y_hidden(),
        )
        .child(
            el().pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .center()
                .child(sheet),
        )
}
