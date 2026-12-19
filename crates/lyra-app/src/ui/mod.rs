//! The window shell: content fills the window and scrolls under floating Liquid Glass chrome
//! (inset sidebar, back/forward capsules, player capsule, lyrics/queue inspector).

pub mod add_playlist;
mod artist;
mod browse;
mod downloads;
mod first_run;
mod info;
mod kit;
mod library;
pub mod lyrics;
pub mod menu;
pub mod mini;
pub mod new_playlist;
mod pages;
mod player;
mod playlists;
mod radio;
mod settings;
mod sound;

use std::hash::{Hash, Hasher};

use rune::{Color, Cx, El, Transition, col, el, memo, row, text};

use crate::app::{LibTab, Lyra, Page, Panel, SidebarLogo};
use crate::icons;
use crate::theme::{self, Palette, Theme};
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
    let mut t = Theme::resolve(dark, cx.env().scale, s.accent);
    if s.reduce_transparency || cx.system_reduced_transparency() {
        t = t.solid_chrome();
    }
    cx.focus_ring(2.0, 2.0, t.accent.alpha(0.60));
    if s.focus_preview {
        cx.force_focus_rings();
    }
    let (w, h) = cx.window_size();
    let insets = cx.chrome_insets();
    let chrome_lead = insets.leading.max(cx.titlebar_inset());

    let root = el()
        .key("root")
        .w_full()
        .h_full()
        .fill(t.bg)
        .clip_rounded(0.0)
        .on_button(|s: &mut Lyra, button, _| crate::keys::on_button(s, button));
    if s.mini.active {
        cx.set_titlebar(rune::Titlebar::new(28.0).controls(false));
        return overlays(root.child(mini::view(s, w, h, t)), s, w, t);
    }
    cx.set_titlebar(rune::Titlebar::new(TOP));
    if first_run::shows(s) {
        return root.child(first_run::view(s, t)).child(
            el().key("drag")
                .pin(Some(0.0), Some(0.0), Some(0.0), None)
                .h(TOP)
                .window_drag(),
        );
    }
    if s.fullscreen {
        let fs = player::fullscreen(
            s,
            w,
            h,
            chrome_lead,
            insets.trailing,
            cx.is_reduced_motion(),
            t,
        );
        return overlays(root.child(fs), s, w, t);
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
        .child(top_controls(
            s,
            sh.lead,
            sh.sidebar_docked,
            sh.overlay_mode,
            chrome_lead,
            t,
        ));
    if sh.overlay_mode && sh.sidebar_visible {
        root = root
            .child(
                pin_fill(el().key("sidebar-scrim-fill"))
                    .fill(Color::BLACK.alpha(0.32))
                    .a11y_hidden(),
            )
            .child(
                el().key("sidebar-scrim")
                    .pin(
                        Some(INSET + sh.sidebar_w),
                        Some(0.0),
                        Some(0.0),
                        Some(BAR_H + INSET),
                    )
                    .on_press(|s: &mut Lyra| s.sidebar_overlay = false),
            );
    }
    if sh.sidebar_visible {
        let ver = sidebar_version(
            s,
            insets.leading,
            sh.sidebar_w,
            sh.overlay_mode,
            sh.bar_lead == 0.0,
            t,
        );
        root = root.child(memo("sidebar", ver, || {
            sidebar(
                s,
                insets.leading,
                sh.sidebar_w,
                sh.overlay_mode,
                sh.bar_lead == 0.0,
                t,
            )
        }));
    }
    root = root
        .child(player::bar(
            s,
            sh.bar_lead,
            w - sh.bar_lead - INSET * 2.0,
            t,
        ))
        .child_opt(show_inspector.then(|| player::inspector(s, panel_w, t)));
    overlays(root, s, w, t)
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
        s.accent as u8,
        s.sidebar_logo as u8,
    )
        .hash(&mut h);
    (
        s.page.key(),
        &s.query,
        s.search_focused,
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

fn overlays(root: El, s: &Lyra, w: f32, t: Theme) -> El {
    let show_pl_menu = (s.sidebar_open || s.sidebar_overlay) && !s.fullscreen && !s.mini.active;
    root.child_opt(
        show_pl_menu
            .then_some(s.playlist_menu.as_ref())
            .flatten()
            .map(|m| playlists::menu(s, m, t)),
    )
    .child_opt(s.menu.as_ref().map(|m| menu::popover(s, m, t)))
    .child_opt(s.output_picker_open.then(|| sound::output_popover(s, t)))
    .child_opt(s.eq_open.then(|| sound::equalizer_sheet(s, w, t)))
    .child_opt(
        s.info_sheet
            .as_ref()
            .map(|sh| info::info_sheet(s, sh, w, t)),
    )
    .child_opt(
        s.add_playlist
            .as_ref()
            .map(|add| add_playlist::menu(s, add, t)),
    )
    .child_opt(
        s.new_playlist
            .as_ref()
            .map(|ed| new_playlist::sheet(s, ed, t)),
    )
    .child_opt(s.toast.as_ref().map(|toast| {
        el().key("toast-slot")
            .pin(Some(0.0), None, Some(0.0), Some(BAR_H + INSET + 8.0))
            .h(36.0)
            .center()
            .child(kit::toast_capsule(&toast.text, t))
    }))
}

pub fn now_palette(s: &Lyra) -> Palette {
    s.now
        .as_ref()
        .map(|tr| s.art.palette(tr.artwork.as_ref()))
        .unwrap_or_default()
}

fn top_controls(
    s: &Lyra,
    lead: f32,
    docked: bool,
    overlay: bool,
    chrome_lead: f32,
    t: Theme,
) -> El {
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
            .child(ic(i, 15.0, if on { t.text } else { t.text3 }))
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
    let leading = if docked {
        lead + 18.0
    } else {
        (chrome_lead + 8.0).max(INSET + 8.0)
    };
    row()
        .key("top-controls")
        .pin(Some(leading), Some(9.0), None, None)
        .h(34.0)
        .center_y()
        .motion(theme::GLIDE)
        .child(left.child(nav))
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
        .px(9.0)
        .gap(9.0)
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
        .child(ic(icon_, 15.5, t.accent_text))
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
    if on { r.fill(t.glass.sel) } else { r }
}

pub(super) fn section_header(key: &str, title: &str, top_pad: f32, t: Theme) -> El {
    el().key(key)
        .w_full()
        .pt(top_pad)
        .pb(4.0)
        .px(9.0)
        .child(kit::label(title, theme::SIDEBAR_SECTION, t.text3))
}

const SEARCH_INSET: f32 = 10.0;
const SEARCH_HEIGHT: f32 = 30.0;
const SEARCH_RADIUS: f32 = PANEL_R - SEARCH_INSET;

fn sidebar_search(s: &Lyra, primary_key: bool, t: Theme) -> El {
    let has_query = !s.query.text.trim().is_empty();
    let on_page = s.page == Page::Search;
    let fill = if on_page {
        t.glass.sel
    } else if t.dark {
        Color::WHITE.alpha(0.07)
    } else {
        Color::BLACK.alpha(0.05)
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
    .on_submit(|s: &mut Lyra, _| {
        s.go(Page::Search);
        s.search_now(true);
    })
    .on_focus_change(|s: &mut Lyra, f: bool, _| {
        s.search_focused = f;
        if f {
            s.go(Page::Search);
        }
    });
    let clear = has_query.then(|| {
        button_box("sidebar-search-clear", 24.0, 24.0, 0.0, "Clear search")
            .on_press(|s: &mut Lyra| {
                s.query = rune::TextEdit::new("");
                s.on_query_changed();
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
        6.0,
        SEARCH_RADIUS,
        fill,
        (
            if s.search_focused { 1.5 } else { 0.0 },
            t.accent.alpha(0.7),
        ),
        13.0,
        if on_page { t.accent_text } else { t.text2 },
        input,
        clear,
    )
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
    let header = if s.sidebar_logo == SidebarLogo::None {
        row()
            .key("sidebar-head")
            .w_full()
            .h(SEARCH_HEIGHT + 2.0 * SEARCH_INSET)
            .pl(leading.max(SEARCH_INSET))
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
        let inset = leading.max(14.0);
        let scale = ((width - inset - 42.0).max(0.0) / (mark.view - 2.0 * padding)).min(max_scale);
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
                    .h(48.0)
                    .w_full()
                    .pl(inset - padding * scale)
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
    list = list.child(section_header("sec-lib", "Library", 16.0, t));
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
                .py(8.0)
                .border_sides([t.hair, 0.0, 0.0, 0.0], t.sep_subtle)
                .child(nav_row(
                    s,
                    "nav-settings",
                    "Settings",
                    &icons::SETTINGS,
                    Page::Settings,
                    t,
                )),
        );
    glass(
        el().key("sidebar")
            .pin(
                Some(INSET),
                Some(INSET),
                None,
                Some(if above_bar {
                    BAR_H + INSET * 2.0
                } else {
                    INSET
                }),
            )
            .w(width)
            .clip_rounded(PANEL_R)
            .transition(
                Transition::offset(-(width + INSET * 2.0), 0.0).combined(Transition::opacity()),
            )
            .transition_motion(theme::GLIDE, rune::Spring::new(0.20, 0.0))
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
}
