//! The window shell: content fills the window and scrolls under floating Liquid Glass chrome
//! (inset sidebar, back/forward capsules, player capsule, lyrics/queue inspector).

pub mod add_playlist;
mod artist;
mod automix;
mod browse;
pub mod caption;
mod downloads;
mod duplicates;
mod first_run;
pub mod font_menu;
mod info;
mod kit;
mod library;
pub mod lyrics;
pub mod lyrics_options;
pub mod menu;
pub mod mini;
pub mod new_playlist;
mod pages;
mod player;
mod playlists;
mod radio;
mod scrobble;
mod settings;
mod smart_playlist;
mod sound;

use std::hash::{Hash, Hasher};

use rune::{Align, Color, Cursor, Cx, El, Side, Transition, col, el, memo, row, text};

use crate::app::{LibTab, Lyra, Page, Panel, SidebarLogo};
use crate::icons;
use crate::theme::{self, Theme};
use kit::{ChildOpt, Tint, button_box, glass, glass_btn, ic, icon_btn, pin_fill};

pub const SIDEBAR_W: f32 = 228.0;
pub const INSET: f32 = 10.0;
pub const TOP: f32 = 52.0;
pub const BAR_H: f32 = 60.0;
pub const PANEL_R: f32 = 18.0;
pub const INSPECTOR_W: f32 = 320.0;
pub const SIDEBAR_OVERLAY_W: f32 = 740.0;
pub const BOTTOM_CLEAR: f32 = BAR_H + INSET * 2.0 + 48.0;

pub fn inspector_width(win_w: f32, sidebar_docked: bool) -> f32 {
    let frac = if sidebar_docked && win_w < 920.0 {
        0.36
    } else {
        0.45
    };
    (win_w * frac)
        .clamp(240.0, INSPECTOR_W)
        .min((win_w - INSET * 2.0).max(200.0))
}

struct ShellLayout {
    sidebar_w: f32,
    lead: f32,
    bar_lead: f32,
    overlay_mode: bool,
    sidebar_visible: bool,
    sidebar_docked: bool,
}

fn shell_layout(width: f32, open: bool, overlay_open: bool) -> ShellLayout {
    let overlay_mode = width < SIDEBAR_OVERLAY_W;
    let sidebar_w = if overlay_mode {
        220.0f32.min((width - INSET * 2.0).max(166.0))
    } else {
        (width * 0.24).clamp(166.0, SIDEBAR_W)
    };
    let sidebar_visible = if overlay_mode { overlay_open } else { open };
    let sidebar_docked = !overlay_mode && open;
    let lead = if sidebar_docked {
        INSET + sidebar_w
    } else {
        0.0
    };
    let bar_lead = if width - lead < 820.0 { 0.0 } else { lead };
    ShellLayout {
        sidebar_w,
        lead,
        bar_lead,
        overlay_mode,
        sidebar_visible,
        sidebar_docked,
    }
}

pub fn view(s: &Lyra, cx: &mut Cx<Lyra>) -> El {
    if s.reduce_motion {
        cx.reduced_motion(true);
    }
    let dark = s.appearance.is_dark(cx.system_dark());
    let mut t = s.active_theme(dark, cx.env().scale);
    if s.reduce_transparency || cx.system_reduced_transparency() {
        t = t.solid_chrome();
    }
    t.reduced_motion = cx.is_reduced_motion();
    cx.focus_ring(2.0, 2.0, t.accent.alpha(0.60));
    if s.focus_preview {
        cx.force_focus_rings();
    }
    let (w, h) = cx.window_size();
    let insets = frame_insets(s, cx);
    let chrome_lead = leading_inset(insets.leading, cx.titlebar_inset());
    // Rune drew its own frame for this window (`Titlebar::own_frame`, or a compositor that draws
    // none), not the desktop's titlebar. On KDE Plasma, Breeze buttons stand in for Rune's
    // (`Titlebar::controls(false)` zeroes its insets).
    let own_frame = insets.height > 0.0;
    let breeze_frame = s.frame_launch.kde && own_frame;
    let breeze = breeze_frame && !s.mini.active && !cx.is_full_screen();
    let maximized = cx.is_maximized();
    let shown = caption::shown(cx.window_actions());
    // Room the window's buttons take at the trailing edge of the top bar and of full-screen Now
    // Playing's.
    let (top_trail, chrome_trail) = if breeze {
        (
            caption::width(caption::Place::TopBar, shown.len()),
            caption::width(caption::Place::NowPlaying, shown.len()),
        )
    } else {
        (insets.trailing, insets.trailing)
    };
    let caption = |place: caption::Place, backdrop: bool| {
        breeze.then(|| {
            let t = if place == caption::Place::NowPlaying {
                // Full-screen Now Playing's chrome is always the dark glass (`fs_top_bar`).
                let mut g = Theme::resolve(true, 1.0, s.accent);
                g.hair = t.hair;
                g.glass.solid = t.glass.solid;
                g
            } else {
                t
            };
            caption::buttons(s, place, &shown, maximized, backdrop, t)
        })
    };

    let root = el()
        .key("root")
        .w_full()
        .h_full()
        .fill(t.bg)
        // Use a rectangular clip rather than `clip_rounded(0.0)`: raised chrome
        // children reopen ancestor rounded-clip layers, which would isolate
        // their `backdrop_blur` from the window content behind them.
        .clip_soft(0.0)
        .on_button(|s: &mut Lyra, button, _| crate::keys::on_button(s, button));
    if s.mini.active {
        cx.set_titlebar(rune::Titlebar::new(28.0).controls(false));
        return overlays(root.child(mini::view(s, w, h, t)), s, w, h, false, false, t);
    }
    cx.set_titlebar(rune::Titlebar::new(TOP).controls(!breeze_frame));
    if first_run::shows(s) {
        let root = root.child(first_run::view(s, t)).child(
            el().key("drag")
                .pin(Some(0.0), Some(0.0), Some(0.0), None)
                .h(TOP)
                .window_drag(),
        );
        return with_caption(root, caption(caption::Place::TopBar, false));
    }
    if s.fullscreen {
        let fs = player::fullscreen(
            s,
            w,
            h,
            chrome_lead,
            chrome_trail,
            cx.is_reduced_motion(),
            t,
        );
        return with_caption(
            overlays(root.child(fs), s, w, h, false, false, t),
            caption(caption::Place::NowPlaying, false),
        );
    }

    let sh = shell_layout(w, s.sidebar_open, s.sidebar_overlay);
    let show_inspector = s.panel != Panel::None && !(sh.overlay_mode && sh.sidebar_visible);
    let panel_w = if show_inspector {
        inspector_width(w, sh.sidebar_docked)
    } else {
        0.0
    };
    let mut root = root
        .child(
            pin_fill(el().key("content"))
                .transition(Transition::opacity())
                .motion(theme::GLIDE)
                .child(pages::page(
                    s,
                    w - sh.lead,
                    sh.lead,
                    sh.sidebar_docked,
                    panel_w,
                    own_frame,
                    t,
                )),
        )
        .child(
            el().key("drag")
                .pin(Some(sh.lead), Some(0.0), Some(0.0), None)
                .h(TOP)
                .motion(theme::GLIDE)
                .window_drag(),
        )
        // Floating Liquid Glass chrome stays raised above `content` so Rune's
        // shared-element artwork flights (which lift above normal siblings in
        // tree order) glide underneath the bar, sidebar, controls and inspector.
        .child(
            top_controls(
                s,
                w - sh.lead,
                sh.lead,
                sh.sidebar_docked,
                sh.overlay_mode,
                chrome_lead,
                t,
            )
            .raise(),
        );
    if sh.overlay_mode && sh.sidebar_visible {
        root = root
            .child(
                pin_fill(el().key("sidebar-scrim-fill"))
                    .fill(Color::BLACK.alpha(0.32))
                    .a11y_hidden()
                    .raise(),
            )
            .child(
                el().key("sidebar-scrim")
                    .pin(
                        Some(INSET + sh.sidebar_w),
                        Some(0.0),
                        Some(0.0),
                        Some(BAR_H + INSET),
                    )
                    .on_press(|s: &mut Lyra| s.sidebar_overlay = false)
                    .raise(),
            );
    }
    if sh.sidebar_visible {
        let ver = sidebar_version(
            s,
            chrome_lead,
            sh.sidebar_w,
            sh.overlay_mode,
            sh.bar_lead == 0.0,
            t,
        );
        root = root.child(memo("sidebar", ver, || {
            sidebar(
                s,
                chrome_lead,
                sh.sidebar_w,
                sh.overlay_mode,
                sh.bar_lead == 0.0,
                t,
            )
            .raise()
        }));
    }
    let bar_w = w - sh.bar_lead - INSET * 2.0;
    let bar_has_quality = match s.playbar_style {
        crate::app::PlaybarStyle::Floating => bar_w >= 720.0,
        crate::app::PlaybarStyle::MacOs => bar_w >= 760.0,
    };
    // The window buttons' glass, where they sit over the page rather than over the sidebar's or
    // the inspector's glass. Rune draws its own buttons over the whole view.
    let round_glass = |room: f32, leading: bool| {
        let over_glass = if leading {
            sh.sidebar_visible
        } else {
            show_inspector
        };
        (cfg!(target_os = "linux") && own_frame && !breeze && room > 0.0 && !over_glass)
            .then(|| caption::round_backdrop(s, room, leading, t).raise())
    };
    root = root
        .child(player::floating_bottom_mask(sh.bar_lead, t))
        .child(player::bar(s, sh.bar_lead, bar_w, t).raise())
        .child_opt(show_inspector.then(|| player::inspector(s, panel_w, top_trail, t).raise()))
        .child_opt(round_glass(insets.leading, true))
        .child_opt(round_glass(insets.trailing, false));
    with_caption(
        overlays(root, s, w, h, bar_has_quality, sh.sidebar_docked, t),
        caption(caption::Place::TopBar, !show_inspector),
    )
}

/// What the window's own controls take of the top bar, or what a headless scene previews
/// (`Lyra::frame_preview`).
fn frame_insets(s: &Lyra, cx: &Cx<Lyra>) -> rune::ChromeInsets {
    let mut insets = cx.chrome_insets();
    if let Some(trailing) = s.frame_preview {
        insets.trailing = trailing;
        insets.height = TOP;
    }
    insets
}

/// Breeze window buttons over everything else, as Rune draws its own caption buttons.
fn with_caption(root: El, caption: Option<El>) -> El {
    match caption {
        Some(buttons) => root.child(buttons.raise()),
        None => root,
    }
}

fn sidebar_version(
    s: &Lyra,
    leading: f32,
    width: f32,
    overlay: bool,
    above_bar: bool,
    t: Theme,
) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (
        leading.to_bits(),
        width.to_bits(),
        overlay,
        above_bar,
        t.dark,
        t.hair.to_bits(),
        t.glass.solid,
        s.accent,
        s.custom_theme.as_deref(),
        s.sidebar_logo as u8,
        s.playbar_style as u8,
    )
        .hash(&mut h);
    (
        kit::color_bits(t.bg),
        kit::color_bits(t.text),
        kit::color_bits(t.accent),
        kit::color_bits(t.accent_text),
        kit::color_bits(t.glass.panel),
        kit::color_bits(t.glass.opaque),
    )
        .hash(&mut h);
    let inline_ghost = s.inline_completion_suffix();
    (
        s.page.key(),
        &s.query,
        s.search_focused,
        inline_ghost.as_deref(),
        &s.smart_playlists,
        &s.pinned_playlists,
        &s.playlist_order,
        s.playlist_menu.as_ref().map(|m| (&m.id, &m.anchor)),
        s.playlist_drag
            .as_ref()
            .map(|d| (&d.id, d.origin, d.applied, d.dy.to_bits())),
    )
        .hash(&mut h);
    if let Some(list) = s.lib_playlists.ready() {
        (true, list.len()).hash(&mut h);
        for p in list {
            (
                &p.id,
                &p.title,
                p.is_library,
                p.artwork
                    .as_ref()
                    .map(|a| (a.url_template.as_str(), a.bg_color.as_deref())),
                s.art.get(p.artwork.as_ref()).map(|a| a.px.size()),
            )
                .hash(&mut h);
        }
    } else {
        false.hash(&mut h);
    }
    h.finish()
}

fn search_overlay(s: &Lyra, win_w: f32, sidebar_docked: bool, t: Theme) -> Option<El> {
    if s.page != Page::Search
        || !s.search_focused
        || s.fullscreen
        || s.mini.active
        || s.has_open_modal()
        || !s.suggestions_visible()
    {
        return None;
    }
    let anchor = if sidebar_docked {
        "sidebar-search-box"
    } else {
        "search-field"
    };
    let panel_w = if sidebar_docked {
        368.0_f32.min((win_w - INSET * 2.0).max(220.0))
    } else {
        540.0_f32.min((win_w - 40.0).max(220.0))
    };
    Some(
        browse::suggestion_panel(s, t)
            .w(panel_w)
            .anchored(anchor.to_string(), Side::Bottom, Align::Start, 6.0)
            .raise(),
    )
}

#[allow(clippy::too_many_arguments)]
fn overlays(
    root: El,
    s: &Lyra,
    w: f32,
    h: f32,
    bar_has_quality: bool,
    sidebar_docked: bool,
    t: Theme,
) -> El {
    let show_pl_menu = (s.sidebar_open || s.sidebar_overlay) && !s.fullscreen && !s.mini.active;
    let show_quality_popover = s.quality_popover_open
        && s.quality.is_some()
        && !s.mini.active
        && (s.fullscreen || bar_has_quality);
    root.child_opt(search_overlay(s, w, sidebar_docked, t))
        .child_opt(library::sort_popover(s, t).map(El::raise))
        .child_opt(pages::playlist_sort_popover(s, t).map(El::raise))
        .child_opt(
            show_pl_menu
                .then_some(s.playlist_menu.as_ref())
                .flatten()
                .map(|m| playlists::menu(s, m, t).raise()),
        )
        .child_opt(s.menu.as_ref().map(|m| menu::popover(s, m, t).raise()))
        .child_opt(
            s.output_picker_open
                .then(|| sound::output_popover(s, t).raise()),
        )
        .child_opt(lyrics_options::popover(s, t).map(El::raise))
        .child_opt(font_menu::popover(s, t).map(El::raise))
        .child_opt(show_quality_popover.then(|| sound::quality_popover(s, t).raise()))
        .child_opt(
            s.eq_open
                .then(|| sound::equalizer_sheet(s, w, h, t).raise()),
        )
        .child_opt(
            s.info_sheet
                .as_ref()
                .map(|sh| info::info_sheet(s, sh, w, h, t).raise()),
        )
        .child_opt(
            s.duplicates
                .as_ref()
                .map(|d| duplicates::sheet(s, d, w, h, t).raise()),
        )
        .child_opt(
            s.add_playlist
                .as_ref()
                .map(|add| add_playlist::menu(s, add, t).raise()),
        )
        .child_opt(
            s.new_playlist
                .as_ref()
                .map(|ed| new_playlist::sheet(s, ed, w, h, t).raise()),
        )
        .child_opt(
            s.smart_playlist_editor
                .as_ref()
                .map(|ed| smart_playlist::editor_sheet(s, ed, w, h, t).raise()),
        )
        .child_opt(s.toast.as_ref().map(|toast| {
            let slot = if s.mini.active && h < 120.0 {
                // MiniPlayer strip (84 px tall): center vertically over the strip so the toast
                // is never pushed off-screen above y = 0.
                pin_fill(el())
            } else {
                let bottom = if s.mini.active {
                    10.0
                } else if s.fullscreen {
                    20.0
                } else {
                    player::bar_clear_bottom(s.playbar_style) - 4.0
                };
                el().pin(Some(0.0), None, Some(0.0), Some(bottom))
            };
            let capsule = kit::toast_capsule(&toast.text, toast.kind, toast.action, w, t);
            kit::toast_slot(slot, capsule).raise()
        }))
}

/// Room for the window buttons at the top left.
///
/// Native macOS reports `insets.leading > 0.0`; native Linux reports `0.0`, so the sidebar and
/// the top bars start at the window's edge. Headless Rune simulates macOS traffic lights in
/// `cx.titlebar_inset()` on every platform. Only `--chrome` draws them, so without it a
/// screenshot keeps the spacing of a real Linux window.
fn leading_inset(insets_leading: f32, simulated: f32) -> f32 {
    if insets_leading > 0.0 {
        insets_leading
    } else if rune::is_headless() && std::env::args().any(|a| a == "--chrome") {
        simulated
    } else {
        0.0
    }
}

fn top_controls(
    s: &Lyra,
    avail_w: f32,
    lead: f32,
    docked: bool,
    overlay: bool,
    chrome_lead: f32,
    t: Theme,
) -> El {
    let disabled_ink = t.text3.alpha(if t.dark { 0.36 } else { 0.38 });
    let nav_btn = |key: &str, i: &'static rune::Icon, title: &str, on: bool| {
        button_box(key, 36.0, 34.0, 0.0, title)
            .disabled(!on)
            .hover(if on {
                t.glass.hover
            } else {
                Color::TRANSPARENT
            })
            .press_scale(0.94)
            .motion(theme::SNAP)
            .child(ic(i, 15.0, if on { t.text } else { disabled_ink }))
    };
    let nav = glass(
        row()
            .key("nav-capsule")
            .h(34.0)
            .clip_rounded(17.0)
            .center_y()
            .child(
                nav_btn("back", &icons::BACK, "Back", !s.back.is_empty())
                    .on_press(|s: &mut Lyra| s.go_back()),
            )
            .child(kit::v_sep(16.0, t.sep, t))
            .child(
                nav_btn("forward", &icons::FORWARD, "Forward", !s.fwd.is_empty())
                    .on_press(|s: &mut Lyra| s.go_forward()),
            ),
        17.0,
        Tint::Button,
        t,
    );
    let mut left = row().key("top-left").gap(8.0).center_y();
    if !docked {
        left = left
            .child(
                glass_btn("toggle-sidebar", &icons::SIDEBAR, "Show sidebar", t).on_press(
                    move |s: &mut Lyra| {
                        if overlay {
                            s.sidebar_overlay = true;
                            s.panel = Panel::None;
                        } else {
                            s.sidebar_open = true;
                            s.save_soon();
                        }
                    },
                ),
            )
            .child(
                glass_btn("top-search", &icons::SEARCH, "Search", t).on_press(
                    |s: &mut Lyra, tx: &mut rune::Tx| {
                        s.go(Page::Search);
                        tx.focus("search-input", true);
                    },
                ),
            );
    }
    let offline_pill = s.offline_mode.then(|| {
        let pill = row()
            .key("top-offline-pill")
            .h(34.0)
            .px(11.0)
            .gap(6.0)
            .center_y()
            .role("button")
            .label("Offline Mode")
            .focusable(true)
            .cursor(Cursor::Pointer)
            .hover(t.glass.hover)
            .press(t.press)
            .press_scale(0.96)
            .motion(theme::SNAP)
            .on_press(|s: &mut Lyra| {
                s.sidebar_overlay = false;
                s.go(Page::Library(LibTab::Downloaded));
            })
            .child(el().size(7.0, 7.0).radius(3.5).fill(t.amber).a11y_hidden())
            .child(kit::label("Offline", theme::SMALL_STRONG, t.text));
        glass(pill, 17.0, Tint::Button, t)
    });
    let page_pad = if avail_w < 700.0 { 20.0 } else { 32.0 };
    let leading = if docked {
        lead + page_pad
    } else {
        (chrome_lead + 8.0).max(INSET + 8.0)
    };
    row()
        .key("top-controls")
        .pin(Some(leading), Some(INSET), None, None)
        .h(34.0)
        .center_y()
        .motion(theme::GLIDE)
        .child(left.child(nav).child_opt(offline_pill))
}

const BROWSE_NAV: [(&str, &str, &rune::Icon, Page); 3] = [
    ("nav-home", "Home", &icons::HOME, Page::Home),
    ("nav-new", "New", &icons::STAR, Page::Browse),
    ("nav-radio", "Radio", &icons::RADIO, Page::Radio),
];

const LIBRARY_NAV: [(&str, &str, &rune::Icon, Page); 6] = [
    (
        "nav-recent",
        "Recently added",
        &icons::CLOCK,
        Page::Library(LibTab::Recent),
    ),
    (
        "nav-artists",
        "Artists",
        &icons::ARTIST,
        Page::Library(LibTab::Artists),
    ),
    (
        "nav-albums",
        "Albums",
        &icons::ALBUM,
        Page::Library(LibTab::Albums),
    ),
    (
        "nav-songs",
        "Songs",
        &icons::NOTE,
        Page::Library(LibTab::Songs),
    ),
    (
        "nav-made",
        "Made for You",
        &icons::MADE,
        Page::Library(LibTab::MadeForYou),
    ),
    (
        "nav-downloaded",
        "Downloaded",
        &icons::DOWNLOAD,
        Page::Library(LibTab::Downloaded),
    ),
];

pub(super) const SIDEBAR_SLOT: f32 = 22.0;

pub(super) fn apply_active_row(r: El, on: bool, t: Theme) -> El {
    if on {
        let rim = if t.dark {
            Color::WHITE.alpha(0.09)
        } else {
            Color::BLACK.alpha(0.075)
        };
        r.fill(t.glass.sel).border(t.hair, rim)
    } else {
        r
    }
}

fn nav_row(
    s: &Lyra,
    key: &str,
    title: &str,
    icon_: &'static rune::Icon,
    page: Page,
    t: Theme,
) -> El {
    let on = s.page == page;
    let r = row()
        .key(key)
        .w_full()
        .h(32.0)
        .px(6.0)
        .gap(7.0)
        .center_y()
        .radius(8.0)
        .continuous_corners()
        .role("tab")
        .label(title)
        .checked(on)
        .focusable(true)
        .hover(if on {
            Color::TRANSPARENT
        } else {
            t.glass.hover
        })
        .press(t.press)
        .on_press(move |s: &mut Lyra| {
            s.sidebar_overlay = false;
            s.go(page.clone());
        })
        .child(
            el().size(SIDEBAR_SLOT, SIDEBAR_SLOT)
                .center()
                .a11y_hidden()
                .child(ic(icon_, 15.5, t.accent_text)),
        )
        .child(
            text(title)
                .key("label")
                .font(if on {
                    theme::SIDEBAR_ITEM_ON
                } else {
                    theme::SIDEBAR_ITEM
                })
                .color(t.text)
                .grow(1.0)
                .shrink()
                .truncate(),
        );
    apply_active_row(r, on, t)
}

pub(super) fn section_header(key: &str, title: &str, top_pad: f32, t: Theme) -> El {
    section_header_with_action(key, title, top_pad, None, t)
}

pub(super) fn section_header_with_action(
    key: &str,
    title: &str,
    top_pad: f32,
    action: Option<El>,
    t: Theme,
) -> El {
    row().key(key).w_full().pt(top_pad).pb(2.0).px(6.0).child(
        row()
            .w_full()
            .h(22.0)
            .gap(4.0)
            .center_y()
            .child(
                text(title)
                    .font(theme::SIDEBAR_SECTION)
                    .color(t.text3)
                    .grow(1.0)
                    .shrink()
                    .truncate(),
            )
            .child_opt(action),
    )
}

const SEARCH_INSET: f32 = 10.0;
const SEARCH_HEIGHT: f32 = 32.0;
const SEARCH_RADIUS: f32 = PANEL_R - SEARCH_INSET;

fn sidebar_search(s: &Lyra, primary_key: bool, t: Theme) -> El {
    let has_query = !s.query.text.trim().is_empty();
    let on_page = s.page == Page::Search;
    let fill = if s.search_focused || on_page {
        if t.dark {
            Color::WHITE.alpha(0.095)
        } else {
            Color::BLACK.alpha(0.06)
        }
    } else if t.dark {
        Color::BLACK.alpha(0.20)
    } else {
        Color::BLACK.alpha(0.045)
    };
    let border = if s.search_focused {
        (1.5, t.accent.alpha(0.85))
    } else {
        (t.hair, t.sep)
    };
    let input = kit::search_input(
        if primary_key {
            "search-input"
        } else {
            "sidebar-search"
        },
        &s.query,
        theme::SMALL,
        "Search",
        "Search",
        t.text2,
        t,
        |s: &mut Lyra| &mut s.query,
    )
    .on_input_change(|s: &mut Lyra, _| {
        s.go(Page::Search);
        s.on_query_changed();
    })
    .on_submit(|s: &mut Lyra, tx: &mut rune::Tx| {
        s.go(Page::Search);
        s.search_now(true);
        tx.blur();
    })
    .on_focus_change(move |s: &mut Lyra, f: bool, tx: &mut rune::Tx| {
        if f {
            let from_overlay = !primary_key && s.sidebar_overlay;
            s.go(Page::Search);
            s.on_search_focus_change(true);
            if from_overlay {
                // Closing the narrow sidebar overlay unmounts `"sidebar-search"`;
                // move focus straight into the Search page's `"search-input"`.
                tx.focus("search-input", false);
            }
        } else if primary_key || s.page != Page::Search {
            s.on_search_focus_change(false);
        }
    });
    let ghost = primary_key.then(|| s.inline_completion_suffix()).flatten();
    let wrapped_input = kit::ghost_input(input, &s.query.text, ghost.as_deref(), theme::SMALL, t);
    let clear = has_query.then(|| {
        button_box("sidebar-search-clear", 24.0, 24.0, 0.0, "Clear search")
            .focusable(false)
            .preserve_focus_on_press(true)
            .cursor(Cursor::Pointer)
            .on_press(|s: &mut Lyra, tx: &mut rune::Tx| {
                let stay_focused = s.page == Page::Search;
                s.clear_search_query();
                if stay_focused {
                    s.on_search_focus_change(true);
                    tx.focus("search-input", false);
                }
            })
            .child(
                el().size(18.0, 18.0)
                    .radius(9.0)
                    .center()
                    .hover(t.glass.hover)
                    .child(ic(&icons::CLOSE, 10.5, t.text3)),
            )
    });
    kit::search_box(
        "sidebar-search-box",
        SEARCH_HEIGHT,
        9.0,
        7.0,
        SEARCH_RADIUS,
        fill,
        border,
        13.5,
        if s.search_focused || on_page {
            t.accent_text
        } else {
            t.text3
        },
        wrapped_input,
        clear,
    )
    .on_key_preview(|s: &mut Lyra, e, tx| s.on_search_input_key(e, tx))
    .continuous_corners()
    .motion(theme::SNAP)
}

fn sidebar(s: &Lyra, leading: f32, width: f32, overlay: bool, above_bar: bool, t: Theme) -> El {
    let toggle = icon_btn(
        "toggle-sidebar",
        &icons::SIDEBAR,
        16.0,
        t.text2,
        "Hide sidebar",
        t,
    )
    .on_press(move |s: &mut Lyra| {
        if overlay {
            s.sidebar_overlay = false;
        } else {
            s.sidebar_open = false;
            s.save_soon();
        }
    });
    let search = sidebar_search(s, !overlay, t);
    let local_lead = if leading > 0.0 {
        (leading - INSET + 8.0).max(0.0)
    } else {
        0.0
    };
    let header = if s.sidebar_logo == SidebarLogo::None {
        row()
            .key("sidebar-head")
            .w_full()
            .h(SEARCH_HEIGHT + 2.0 * SEARCH_INSET)
            .pl(local_lead.max(SEARCH_INSET))
            .pr(8.0)
            .center_y()
            .gap(6.0)
            .child(el().grow(1.0).shrink().min_w(0.0).child(search))
            .child(toggle)
    } else {
        let (mark, title, padding, max_scale) = if s.sidebar_logo == SidebarLogo::Lyra {
            (&icons::LYRA_WORDMARK, "Lyra", 0.0, 0.68)
        } else {
            (&icons::APPLE_MUSIC_WORDMARK, "Apple Music", 4.0, 0.66)
        };
        let inset = local_lead.max(14.0);
        let scale = ((width - inset - 42.0).max(0.0) / (mark.view - 2.0 * padding)).min(max_scale);
        let left = if local_lead > 0.0 {
            local_lead
        } else {
            inset - padding * scale
        };
        let size = mark.view * scale;
        let wordmark = el()
            .key("sidebar-wordmark")
            .label(title)
            .size(size, 35.0 * scale)
            .clip_rounded(0.0)
            .offset(
                0.0,
                if s.sidebar_logo == SidebarLogo::Lyra {
                    1.0
                } else {
                    0.0
                },
            )
            .child(ic(mark, size, t.text).absolute(0.0, 0.0).a11y_hidden());
        col()
            .w_full()
            .child(
                row()
                    .key("sidebar-head")
                    .h(42.0)
                    .w_full()
                    .pl(left)
                    .pr(8.0)
                    .center_y()
                    .window_drag()
                    .child(wordmark)
                    .child(el().grow(1.0))
                    .child(toggle),
            )
            .child(
                el().key("sidebar-search-wrap")
                    .w_full()
                    .px(SEARCH_INSET)
                    .pb(SEARCH_INSET)
                    .child(search),
            )
    };

    let mut list = col().key("nav").w_full().gap(1.0).px(10.0);
    for (k, lbl, i, p) in BROWSE_NAV {
        list = list.child(nav_row(s, k, lbl, i, p, t));
    }
    list = list.child(section_header("sec-lib", "Library", 12.0, t));
    for (k, lbl, i, p) in LIBRARY_NAV {
        list = list.child(nav_row(s, k, lbl, i, p, t));
    }
    let (pins, rest) = playlists::sections(s, t);
    let inner = col()
        .key("sidebar-inner")
        .w(width)
        .h_full()
        .child(header)
        .child(
            kit::scroll_col("sidebar-scroll", 32.0)
                .child(list.child_opt(pins).child_opt(rest).pb(6.0)),
        )
        .child(
            col()
                .key("sidebar-foot")
                .w_full()
                .px(10.0)
                .child(
                    el().key("sidebar-foot-sep")
                        .w_full()
                        .h(t.hair)
                        .fill(t.sep)
                        .a11y_hidden(),
                )
                .child(el().w_full().pt(7.0).pb(8.0).child(nav_row(
                    s,
                    "nav-settings",
                    "Settings",
                    &icons::SETTINGS,
                    Page::Settings,
                    t,
                ))),
        );
    glass(
        el().key("sidebar")
            .pin(
                Some(INSET),
                Some(INSET),
                None,
                Some(if above_bar {
                    player::bar_clear_bottom(s.playbar_style)
                } else {
                    INSET
                }),
            )
            .w(width)
            .clip_rounded(PANEL_R)
            .transition(
                Transition::offset(-(width + INSET * 2.0), 0.0).combined(Transition::opacity()),
            )
            .transition_motion(theme::GLIDE, theme::GLIDE_EXIT)
            .motion(theme::GLIDE)
            .child(inner),
        PANEL_R,
        Tint::Panel,
        t,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Saved;
    use crate::backend::Backend;
    use rune::{Env, Runtime};

    #[test]
    fn collapsed_sidebar_unmounts_and_remounts_on_toggle() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        let mut rt = Runtime::new(app, view, (1280.0, 800.0), Env::default());
        rt.frame(0.0);
        assert!(rt.find("sidebar").is_some());
        rt.click("toggle-sidebar");
        for _ in 0..30 {
            rt.frame(0.02);
        }
        assert!(!rt.state.sidebar_open);
        assert!(rt.find("sidebar").is_none());
        rt.click("toggle-sidebar");
        rt.frame(0.02);
        assert!(rt.state.sidebar_open);
        assert!(rt.find("sidebar").is_some());
    }

    #[test]
    fn album_back_transition_artwork_stays_under_playing_bar() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        // Window height 900 puts the third Home shelf ("New releases") artwork
        // (~745..921) half-visible above and half-under the floating player bar (~830..890).
        let mut rt = Runtime::new(app, view, (1280.0, 900.0), Env::default());
        for _ in 0..40 {
            rt.frame(0.02);
        }

        let player_rect = rt.presented("player").expect("player bar mounted").0;
        let card_key = "card-shelf-new-album-9";
        let card_rect = rt.presented(card_key).expect("lower-shelf album card").0;
        let card_bottom = card_rect[1] + card_rect[3];
        assert!(
            card_rect[1] < player_rect[1] && card_bottom > player_rect[1],
            "test setup: card {card_rect:?} should be partially under player bar {player_rect:?}",
        );

        let rects_overlap = |a: [f32; 4], b: [f32; 4]| {
            a[0] < b[0] + b[2] && a[0] + a[2] > b[0] && a[1] < b[1] + b[3] && a[1] + a[3] > b[1]
        };
        let rect_matches = |a: [f32; 4], b: [f32; 4]| {
            (a[0] - b[0]).abs() < 2.0
                && (a[1] - b[1]).abs() < 2.0
                && (a[2] - b[2]).abs() < 2.0
                && (a[3] - b[3]).abs() < 2.0
        };

        // Click the visible top portion of the card to open the album page.
        rt.pointer_down(card_rect[0] + 40.0, card_rect[1] + 20.0);
        rt.pointer_up(card_rect[0] + 40.0, card_rect[1] + 20.0);
        rt.frame(0.02);
        assert!(matches!(rt.state.page, Page::Album(_)));

        // Verify Home -> Album forward takeoff also stays under the player bar.
        let hero_takeoff = rt.presented("hero-art").expect("hero art flying").0;
        assert!(
            rects_overlap(hero_takeoff, player_rect),
            "expected forward takeoff {hero_takeoff:?} to still overlap player bar {player_rect:?}",
        );
        let above_player_forward = rt.drawn_above("player");
        assert!(
            above_player_forward.is_empty(),
            "forward album artwork flight must stay under player bar, got {above_player_forward:?}",
        );
        assert!(
            rt.drawn_above("hero-art")
                .iter()
                .any(|occ| rect_matches(occ.rect, player_rect)),
            "player bar must paint above overlapping forward hero-art takeoff",
        );

        // Settle on the Album page, record hero-art resting y, then press Back to return to Home.
        for _ in 0..60 {
            rt.frame(0.02);
        }
        let hero_rest = rt.presented("hero-art").expect("settled hero art").0;
        assert!(
            hero_rest[1] < 200.0,
            "hero art should rest near top of album page, got {hero_rest:?}",
        );

        rt.click("back");
        rt.frame(0.0);
        assert_eq!(rt.state.page, Page::Home);

        let art_path = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("art") && e.path.contains(card_key) && !e.exiting)
            .expect("returning Home card artwork")
            .path;

        let mut saw_mid_flight_travel = false;
        let mut saw_mid_flight_overlap = false;
        let mut elapsed = 0.0f64;
        while elapsed < 0.40 {
            rt.frame(0.02);
            elapsed += 0.02;
            let (art_rect, _) = rt.presented(&art_path).expect("flying card art");
            let player_now = rt.presented("player").expect("player bar").0;

            if art_rect[1] > hero_rest[1] + 20.0 && art_rect[1] < card_rect[1] - 20.0 {
                saw_mid_flight_travel = true;
            }

            // At every frame of the Back transition, nothing from content may draw over chrome.
            for chrome_key in ["player", "sidebar", "top-controls"] {
                let above_chrome = rt.drawn_above(chrome_key);
                assert!(
                    above_chrome.is_empty(),
                    "t={elapsed:.2}s: flying album artwork drew over {chrome_key}: {above_chrome:?}",
                );
            }

            if rects_overlap(art_rect, player_now) && elapsed >= 0.04 {
                saw_mid_flight_overlap = true;
                let above_art = rt.drawn_above(&art_path);
                assert!(
                    above_art
                        .iter()
                        .any(|occ| rect_matches(occ.rect, player_now)),
                    "t={elapsed:.2}s: player bar {player_now:?} must paint above overlapping flying artwork {art_rect:?}, drawn_above={above_art:?}",
                );
            }
        }
        assert!(
            saw_mid_flight_travel,
            "expected returning artwork to smoothly fly from hero y={} down to card y={}",
            hero_rest[1], card_rect[1],
        );
        assert!(
            saw_mid_flight_overlap,
            "expected returning artwork flight to overlap player bar during t=0.04..0.40s",
        );

        let player_info = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("player"))
            .expect("player element info");
        assert!(
            player_info.backdrop_blur > 0.0,
            "raised player bar must keep Liquid Glass backdrop blur active",
        );
    }

    #[test]
    fn overlays_paint_above_raised_player_bar_and_fullscreen_flight_settles() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        let mut rt = Runtime::new(app, view, (1280.0, 900.0), Env::default());
        for _ in 0..10 {
            rt.frame(0.02);
        }

        // Modal sheets (scrim + sheet) must still paint above the raised player bar.
        rt.update(|s, _| s.eq_open = true);
        rt.frame(0.02);
        rt.frame(0.02);
        assert!(
            !rt.drawn_above("player").is_empty(),
            "open modal sheet scrim must paint above the raised player bar",
        );
        rt.update(|s, _| s.close_equalizer());
        for _ in 0..30 {
            rt.frame(0.02);
        }
        assert!(rt.drawn_above("player").is_empty());

        // Anchored player menu popover must still paint above the raised player bar.
        rt.click("bar-more");
        rt.frame(0.02);
        rt.frame(0.02);
        assert!(rt.find("menu").is_some(), "bar-more popover mounted");
        let menu_rect = rt.presented("menu").expect("menu rect").0;
        let player_rect = rt.presented("player").expect("player rect").0;
        if menu_rect[1] + menu_rect[3] > player_rect[1] {
            assert!(
                !rt.drawn_above("player").is_empty(),
                "anchored popover overlapping player bar must paint above it",
            );
        }
        rt.update(|s, _| s.menu = None);
        for _ in 0..20 {
            rt.frame(0.02);
        }

        // Opening and closing Fullscreen Now Playing with NP_ART flight settles cleanly.
        rt.update(|s, _| {
            s.play_album("album-0", crate::queue::Start::Play);
            s.open_fullscreen();
        });
        for _ in 0..30 {
            rt.frame(0.02);
        }
        assert!(rt.state.fullscreen);
        assert!(rt.find("fs-art").is_some());

        rt.update(|s, _| s.fullscreen = false);
        for _ in 0..40 {
            rt.frame(0.02);
        }
        assert!(!rt.state.fullscreen);
        assert!(rt.find("player").is_some());
        assert!(rt.drawn_above("player").is_empty());
    }

    #[test]
    fn covers_and_messages_move_when_no_click_caused_the_change() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.play_album("album-0", crate::queue::Start::Play);
        let mut rt = Runtime::new(app, view, (1280.0, 900.0), Env::default());
        for _ in 0..20 {
            rt.frame(0.02);
        }
        // `(staying, leaving)` elements whose key starts with `key`.
        let count = |rt: &Runtime<Lyra>, key: &str| {
            let found: Vec<bool> = rt
                .elements()
                .iter()
                .filter(|e| e.key.as_deref().is_some_and(|k| k.starts_with(key)))
                .map(|e| e.exiting)
                .collect();
            let leaving = found.iter().filter(|exiting| **exiting).count();
            (found.len() - leaving, leaving)
        };
        assert_eq!(count(&rt, "cover-"), (1, 0));

        rt.update(|s, tx| {
            let shown = s.shown();
            s.play_album("album-1", crate::queue::Start::Play);
            s.show_info_toast("Next album");
            s.animate_since(shown, tx);
        });
        rt.frame(0.02);
        rt.frame(0.02);
        assert_eq!(count(&rt, "cover-"), (1, 1), "the old cover fades off");
        assert_eq!(count(&rt, "toast-slot"), (1, 0));
        for _ in 0..30 {
            rt.frame(0.02);
        }
        assert_eq!(count(&rt, "cover-"), (1, 0));

        rt.update(|s, tx| {
            let shown = s.shown();
            s.toast = None;
            s.animate_since(shown, tx);
        });
        rt.frame(0.02);
        rt.frame(0.02);
        assert_eq!(count(&rt, "toast-slot"), (0, 1), "the message fades out");
        for _ in 0..30 {
            rt.frame(0.02);
        }
        assert_eq!(count(&rt, "toast-slot"), (0, 0));
    }

    #[test]
    fn sidebar_rows_share_label_column_and_footer_separator() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        let mut rt = Runtime::new(app, view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.2);

        assert!(rt.find("sec-lib").is_some());
        assert!(rt.find("sec-smart-pl").is_none());
        assert!(rt.find("sec-pl").is_some());
        assert!(rt.find("new-smart-playlist").is_some());
        assert!(rt.find("playlist-add").is_some());
        assert!(rt.find("sidebar-foot-sep").is_some());

        // New Smart Playlist & New Playlist buttons sit side-by-side in the Playlists header
        // with identical circular 22×22 geometry.
        let smart_add = rt.presented("new-smart-playlist").unwrap().0;
        let pl_add = rt.presented("playlist-add").unwrap().0;
        assert!((smart_add[2] - 22.0).abs() < 0.5 && (smart_add[3] - 22.0).abs() < 0.5);
        assert!((pl_add[2] - 22.0).abs() < 0.5 && (pl_add[3] - 22.0).abs() < 0.5);
        assert!(
            (smart_add[1] - pl_add[1]).abs() < 0.5,
            "Playlists header action buttons should share the same vertical y alignment: {smart_add:?} vs {pl_add:?}"
        );

        // Optical column alignment: Browse, Library, Smart Playlists, Playlists, and Settings labels
        // all start along the exact same horizontal x coordinate.
        let label_x = |row_key: &str| {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some("label") && e.path.contains(row_key))
                .unwrap_or_else(|| panic!("missing label inside {row_key}"))
                .rect[0]
        };
        let home_x = label_x("nav-home");
        for row_key in [
            "nav-recent",
            "smart-pl-smart-recent-30",
            "nav-pl-pl-0",
            "nav-settings",
        ] {
            let x = label_x(row_key);
            assert!(
                (x - home_x).abs() < 0.5,
                "row `{row_key}` label x={x} should align optically with nav-home x={home_x}"
            );
        }
    }

    #[test]
    fn sidebar_wordmark_honors_leading_traffic_light_inset() {
        for size in [(1440.0, 900.0), (760.0, 1000.0)] {
            let mut app = Lyra::new(Backend::mock(), Saved::default());
            app.sync = true;
            app.boot();
            let mut rt = Runtime::new(app, view, size, Env::default());
            rt.frame(0.0);

            let linux_rect = rt.presented("sidebar-wordmark").unwrap().0;
            assert!(
                linux_rect[0] < 30.0,
                "Linux leading=0 should keep wordmark flush-left at {size:?}, got {linux_rect:?}"
            );

            let mut insets = rune::ChromeInsets::default();
            insets.leading = 76.0;
            insets.height = TOP;
            rt.set_chrome_insets(insets);
            for _ in 0..30 {
                rt.frame(0.05);
            }
            let mac_rect = rt.presented("sidebar-wordmark").unwrap().0;
            assert!(
                mac_rect[0] >= 80.0,
                "macOS leading=76 must keep wordmark clear of traffic-light 4pt zone (>=80) at {size:?}, got {mac_rect:?}"
            );
        }
    }

    #[test]
    fn sidebar_search_clear_stays_on_current_artist_page() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Search);
        app.query = rune::TextEdit::new("neon");
        app.on_query_changed();
        app.go(Page::Artist("artist-0".into()));

        let mut rt = Runtime::new(app, view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.1);

        assert_eq!(rt.state.page, Page::Artist("artist-0".into()));
        assert!(rt.find("sidebar-search-clear").is_some());

        rt.click("sidebar-search-clear");
        rt.frame(0.1);

        assert_eq!(
            rt.state.page,
            Page::Artist("artist-0".into()),
            "clearing sidebar search must not hijack navigation away from the current Artist page"
        );
        assert!(rt.state.query.text.is_empty());
        assert!(rt.find("sidebar-search-clear").is_none());
    }

    #[test]
    fn offline_mode_shows_persistent_pill_that_navigates_to_downloaded() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.offline_mode = true;

        let mut rt = Runtime::new(app, view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.1);

        assert!(rt.find("top-offline-pill").is_some());
        rt.click("top-offline-pill");
        rt.frame(0.1);
        assert_eq!(rt.state.page, Page::Library(LibTab::Downloaded));
    }

    #[test]
    fn toast_kinds_wrap_within_narrow_windows_and_stay_visible_in_miniplayer_strip() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.show_error_toast(
            "Could not connect to Apple Music right now. Check your network connection and try again shortly.",
        );

        // 1. Narrow 560x520 window: error toast uses alert role and stays within window width.
        let mut rt = Runtime::new(app, view, (560.0, 520.0), Env::default());
        rt.frame(0.0);
        let toast = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("toast"))
            .expect("error toast mounted");
        assert_eq!(toast.role, "alert");
        assert!(
            toast.rect[0] >= 0.0 && toast.rect[0] + toast.rect[2] <= 560.0,
            "toast overflowed 560px window: {:?}",
            toast.rect
        );
        assert!(
            toast.rect[2] <= 441.0,
            "toast exceeded 440px cap: {:?}",
            toast.rect
        );

        // 2. MiniPlayer strip mode (340x84): toast stays completely inside 0..84 vertically!
        rt.update(|s, _| {
            s.mini.active = true;
            s.mini.style = crate::ui::mini::MiniStyle::Strip;
            s.show_info_toast("Live radio isn't playable yet.");
        });
        let mut strip_rt = Runtime::new(rt.state, view, (340.0, 84.0), Env::default());
        strip_rt.frame(0.0);
        let strip_toast = strip_rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("toast"))
            .expect("strip toast mounted");
        assert_eq!(strip_toast.role, "status");
        assert!(
            strip_toast.rect[1] >= 0.0 && strip_toast.rect[1] + strip_toast.rect[3] <= 84.0,
            "toast must stay inside 84px MiniPlayer strip, got {:?}",
            strip_toast.rect
        );
    }

    #[test]
    fn narrow_sidebar_overlay_closes_on_playlist_click_and_hands_search_focus_to_search_input() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.sidebar_overlay = true;

        let mut rt = Runtime::new(app, view, (640.0, 600.0), Env::default());
        rt.frame(0.0);
        assert!(rt.find("sidebar").is_some());
        assert!(rt.find("nav-pl-pl-0").is_some());

        // Clicking a playlist in narrow overlay closes the overlay and opens the playlist.
        rt.click("nav-pl-pl-0");
        rt.frame(0.1);
        assert!(!rt.state.sidebar_overlay);
        assert_eq!(rt.state.page, Page::Playlist("pl-0".into()));

        // Focusing search inside the narrow overlay closes it, navigates to Search, and focuses
        // the Search page's primary `search-input`.
        rt.update(|s, _| s.sidebar_overlay = true);
        rt.frame(0.1);
        assert!(rt.find("sidebar-search").is_some());
        rt.click("sidebar-search");
        rt.frame(0.1);
        rt.frame(0.1);
        assert!(!rt.state.sidebar_overlay);
        assert_eq!(rt.state.page, Page::Search);
        assert!(rt.state.search_focused);
        assert!(rt.find("search-input").is_some());
    }
}

#[cfg(test)]
mod frame_tests {
    use rune::{ChromeInsets, Env, Runtime, WindowActions, WindowManagerState};

    use super::{INSET, TOP};
    use crate::app::{Lyra, Page, Panel, Saved};
    use crate::backend::Backend;

    const W: f32 = 1280.0;

    fn lyra(kde: bool, panel: Panel) -> Lyra {
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        s.boot();
        s.frame_launch.kde = kde;
        s.frame_launch.forced = None;
        s.panel = panel;
        s
    }

    /// A window Rune framed itself, its buttons taking `trailing` points of the top bar.
    fn framed(s: Lyra, trailing: Option<f32>, actions: WindowActions) -> Runtime<Lyra> {
        let mut rt = Runtime::new(s, super::view, (W, 800.0), Env::default());
        if let Some(trailing) = trailing {
            let mut insets = ChromeInsets::default();
            insets.trailing = trailing;
            insets.height = TOP;
            rt.set_chrome_insets(insets);
        }
        rt.set_window_manager_state(WindowManagerState::default().with_actions(actions));
        rt.frame(0.0);
        rt.frame(0.016);
        rt
    }

    fn rect(rt: &Runtime<Lyra>, key: &str) -> Option<[f32; 4]> {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key) && !e.exiting)
            .map(|e| e.rect)
    }

    fn labels(rt: &Runtime<Lyra>) -> Vec<String> {
        rt.elements()
            .into_iter()
            .filter(|e| e.path.contains("/breeze-caption/") && e.role == "button")
            .filter_map(|e| e.label)
            .collect()
    }

    fn clear_of(a: [f32; 4], b: [f32; 4]) -> bool {
        a[0] + a[2] <= b[0] || b[0] + b[2] <= a[0] || a[1] + a[3] <= b[1] || b[1] + b[3] <= a[1]
    }

    #[test]
    fn kde_draws_breeze_buttons_in_a_window_controls_group() {
        let rt = framed(lyra(true, Panel::None), Some(0.0), WindowActions::default());
        let group = rt.find_by_role("group", "Window controls").expect("group");
        assert_eq!(group.key.as_deref(), Some("breeze-caption"));
        assert_eq!(labels(&rt), ["Minimize", "Maximize", "Close"]);
    }

    #[test]
    fn breeze_buttons_follow_the_window_managers_actions() {
        let actions = WindowActions::default()
            .with_minimize(Some(false))
            .with_maximize(Some(false));
        let rt = framed(lyra(true, Panel::None), Some(0.0), actions);
        assert_eq!(labels(&rt), ["Close"]);
    }

    #[test]
    fn no_breeze_buttons_with_the_desktops_frame() {
        // KDE with "Draw Lyra's own window frame" off, Hyprland, Sway, niri, X11: no titlebar of
        // Rune's, so nothing of Lyra's own in the corner.
        for kde in [true, false] {
            let rt = framed(lyra(kde, Panel::Queue), None, WindowActions::default());
            assert!(rect(&rt, "breeze-caption").is_none());
            assert!(rect(&rt, "caption-backdrop").is_none());
        }
    }

    #[test]
    fn inspector_stays_full_height_clear_of_breeze_buttons() {
        let rt = framed(
            lyra(true, Panel::Queue),
            Some(0.0),
            WindowActions::default(),
        );
        let panel = rect(&rt, "inspector").expect("inspector");
        assert_eq!(panel[1], INSET);
        let caption = rect(&rt, "breeze-caption").expect("buttons");
        let close = rect(&rt, "close-drawer").expect("close");
        assert!(clear_of(caption, close), "{caption:?} vs {close:?}");
        // Over the panel's glass, the buttons need no capsule of their own.
        assert!(rect(&rt, "caption-backdrop").is_none());
    }

    #[test]
    fn inspector_header_clears_gnomes_close_button() {
        let room = 41.0;
        let rt = framed(
            lyra(false, Panel::Lyrics),
            Some(room),
            WindowActions::default(),
        );
        let panel = rect(&rt, "inspector").expect("inspector");
        assert_eq!(panel[1], INSET);
        let close = rect(&rt, "close-drawer").expect("close");
        assert!(close[0] + close[2] <= W - room, "{close:?}");
        assert!(rect(&rt, "breeze-caption").is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rune_buttons_get_the_scroll_capsule_over_the_page() {
        let room = 41.0;
        let rt = framed(
            lyra(false, Panel::None),
            Some(room),
            WindowActions::default(),
        );
        let glass = rect(&rt, "caption-backdrop").expect("capsule");
        assert_eq!(glass[0] + glass[2], W - 7.0);
        assert_eq!(glass[2], room - 7.0);
        assert_eq!(glass[1] + glass[3] / 2.0, TOP / 2.0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn settings_offers_the_frame_choice_only_where_it_does_something() {
        let settings = |kde, asked, trailing| {
            let mut s = lyra(kde, Panel::None);
            s.frame_launch.own_frame = asked;
            s.go(Page::Settings);
            let rt = framed(s, trailing, WindowActions::default());
            rect(&rt, "own-frame-switch").is_some()
        };
        // Lyra's frame on KDE, and the desktop's frame anywhere.
        assert!(settings(true, true, Some(0.0)));
        assert!(settings(false, false, None));
        // GNOME: Rune draws a frame Lyra did not ask for, with nothing to go back to.
        assert!(!settings(false, false, Some(41.0)));
    }
}
