//! The window shell, laid out like the macOS 26 Music app: content fills the whole window and
//! scrolls under floating Liquid Glass chrome — an inset sidebar, back/forward capsules, a
//! player capsule along the bottom and a lyrics/queue inspector on the right. Full-screen Now
//! Playing replaces it all.

pub mod add_playlist;
mod artist;
mod browse;
pub mod caption;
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

use rune::{Color, Cx, El, ScrollSpec, Transition, col, el, row, text, text_input};

use crate::app::{LibTab, Lyra, Page, Panel};
use crate::icons;
use crate::theme::{self, Palette, Theme};
use kit::{Tint, glass, glass_btn, ic, icon_btn};

pub const SIDEBAR_W: f32 = 228.0;
/// Margin between floating glass and the window edges (and between glass pieces).
pub const INSET: f32 = 10.0;
/// Height of the titlebar band the floating top controls sit in.
pub const TOP: f32 = 52.0;
/// Player capsule height.
pub const BAR_H: f32 = 60.0;
/// Radius of the sidebar and inspector panels.
pub const PANEL_R: f32 = 18.0;
/// Inspector (lyrics / queue) width.
pub const INSPECTOR_W: f32 = 320.0;
/// Below this logical window width, the sidebar auto-collapses into an overlay.
pub const SIDEBAR_OVERLAY_W: f32 = 740.0;

/// Responsive inspector width, clamped so narrow windows keep readable main content.
pub fn inspector_width(win_w: f32, sidebar_docked: bool) -> f32 {
    let cap = if sidebar_docked && win_w < 920.0 {
        (win_w * 0.36).clamp(240.0, INSPECTOR_W)
    } else {
        (win_w * 0.45).clamp(240.0, INSPECTOR_W)
    };
    cap.min((win_w - INSET * 2.0).max(200.0))
}

struct ShellLayout {
    sidebar_w: f32,
    lead: f32,
    bar_lead: f32,
    overlay_mode: bool,
    sidebar_visible: bool,
    sidebar_docked: bool,
}

/// At tile widths, auto-collapse the sidebar into an overlay and span the player across the
/// full width so transport controls never consume the title or volume area.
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

/// Space a page leaves at its bottom so its last row can scroll fully above the player.
/// The capsule occupies `BAR_H + INSET`; the rest is air so a title or footer is not tucked under it.
pub const BOTTOM_CLEAR: f32 = BAR_H + INSET * 2.0 + 48.0;

pub fn view(s: &Lyra, cx: &mut Cx<Lyra>) -> El {
    if s.reduce_motion {
        cx.reduced_motion(true);
    }
    let dark = s.appearance.is_dark(cx.system_dark());
    let mut t = Theme::resolve(dark, cx.env().scale);
    if s.reduce_transparency || cx.system_reduced_transparency() {
        t = t.solid_chrome();
    }
    // Accent ring, outside the control, following its corner radius. Rune's default
    // system ring is a faint 3pt stroke that disappears on Liquid Glass.
    cx.focus_ring(2.0, 2.0, t.accent.alpha(0.60));
    if s.focus_preview {
        cx.force_focus_rings();
    }
    let (w, h) = cx.window_size();
    let insets = frame_insets(s, cx);
    let chrome_lead = insets.leading.max(cx.titlebar_inset());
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
                let mut g = Theme::resolve(true, 1.0);
                g.hair = t.hair;
                g.glass.solid = t.glass.solid;
                g
            } else {
                t
            };
            caption::buttons(s, place, &shown, maximized, backdrop, t)
        })
    };

    let mut root = el()
        .key("root")
        .w_full()
        .h_full()
        .fill(t.bg)
        .clip_rounded(0.0);
    if s.mini.active {
        cx.set_titlebar(rune::Titlebar::new(28.0).controls(false));
        root = root.child(mini::view(s, w, h, t));
        if let Some(m) = &s.menu {
            root = root.child(menu::popover(s, m, t));
        }
        return with_toast(root, s, t);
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
        return with_caption(
            with_toast(
                root.child(player::fullscreen(
                    s,
                    w,
                    h,
                    chrome_lead,
                    chrome_trail,
                    cx.is_reduced_motion(),
                    t,
                )),
                s,
                t,
            ),
            caption(caption::Place::NowPlaying, false),
        );
    }
    let sh = shell_layout(w, s.sidebar_open, s.sidebar_overlay);
    let avail_w = w - sh.lead;
    let panel_w = if s.panel != Panel::None && !(sh.overlay_mode && sh.sidebar_visible) {
        inspector_width(w, sh.sidebar_docked)
    } else {
        0.0
    };
    root = root
        .child(
            el().key("content")
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .transition(Transition::opacity())
                .motion(theme::GLIDE)
                .child(pages::page(
                    s,
                    avail_w,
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
                el().key("sidebar-scrim-fill")
                    .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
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
    root = root
        .child(sidebar(
            s,
            chrome_lead,
            sh.sidebar_w,
            sh.sidebar_visible,
            sh.overlay_mode,
            sh.bar_lead == 0.0,
            t,
        ))
        .child(player::bar(
            s,
            sh.bar_lead,
            w - sh.bar_lead - INSET * 2.0,
            t,
        ));
    let inspector_open = s.panel != Panel::None && !(sh.overlay_mode && sh.sidebar_visible);
    if inspector_open {
        let insp_w = inspector_width(w, sh.sidebar_docked);
        root = root.child(player::inspector(s, insp_w, top_trail, t));
    }
    // The window buttons' glass, where they sit over the page rather than over the sidebar's or
    // the inspector's glass. Rune draws its own buttons over the whole view.
    let round_glass = |room: f32, leading: bool| {
        let over_glass = if leading {
            sh.sidebar_visible
        } else {
            inspector_open
        };
        (cfg!(target_os = "linux") && own_frame && !breeze && room > 0.0 && !over_glass)
            .then(|| caption::round_backdrop(s, room, leading, t))
    };
    root = root
        .children(round_glass(insets.leading, true))
        .children(round_glass(insets.trailing, false));
    // At the root so the sidebar's clip doesn't cut the menu off.
    if s.sidebar_open
        && let Some(menu) = &s.playlist_menu
    {
        root = root.child(playlists::menu(s, menu, t));
    }
    if let Some(m) = &s.menu {
        root = root.child(menu::popover(s, m, t));
    }
    if s.output_picker_open {
        root = root.child(sound::output_popover(s, t));
    }
    if s.eq_open {
        root = root.child(sound::equalizer_sheet(s, w, t));
    }
    if let Some(sheet) = &s.info_sheet {
        root = root.child(info::info_sheet(s, sheet, w, t));
    }
    if let Some(add) = &s.add_playlist {
        root = root.child(add_playlist::menu(s, add, t));
    }
    if let Some(editor) = &s.new_playlist {
        root = root.child(new_playlist::sheet(s, editor, t));
    }
    with_caption(
        with_toast(root, s, t),
        caption(caption::Place::TopBar, !inspector_open),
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
        Some(buttons) => root.child(buttons),
        None => root,
    }
}

fn with_toast(root: El, s: &Lyra, t: Theme) -> El {
    let Some(toast) = &s.toast else {
        return root;
    };
    root.child(
        el().key("toast-slot")
            .pin(Some(0.0), None, Some(0.0), Some(BAR_H + INSET + 8.0))
            .h(36.0)
            .center()
            .child(kit::toast_capsule(&toast.text, t)),
    )
}

/// Artwork palette for the currently playing track (used ONLY for full-screen Now Playing).
pub fn now_palette(s: &Lyra) -> Palette {
    s.now
        .as_ref()
        .map(|tr| s.art.palette(tr.artwork.as_ref()))
        .unwrap_or_default()
}

// ── Floating top controls ────────────────────────────────────────────────────

/// Back / forward as one glass capsule floating over the content's top-left corner; with the
/// sidebar hidden or auto-collapsed, the sidebar and search buttons join it.
fn top_controls(
    s: &Lyra,
    lead: f32,
    sidebar_docked: bool,
    overlay_mode: bool,
    chrome_lead: f32,
    t: Theme,
) -> El {
    let nav_btn = |key: &str, i: &'static rune::Icon, label: &str, on: bool| {
        el().key(key)
            .size(36.0, 34.0)
            .center()
            .role("button")
            .label(label)
            .focusable(true)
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
            .child(el().w(t.hair).h(16.0).fill(t.sep).a11y_hidden())
            .child(
                nav_btn("forward", &icons::FORWARD, "Forward", !s.fwd.is_empty())
                    .on_press(|s: &mut Lyra| s.go_forward()),
            ),
        17.0,
        Tint::Button,
        t,
    );
    let mut left = row().key("top-left").gap(8.0).center_y();
    if !sidebar_docked {
        left = left
            .child(
                glass_btn("toggle-sidebar", &icons::SIDEBAR, "Show sidebar", t).on_press(
                    move |s: &mut Lyra| {
                        if overlay_mode {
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
    left = left.child(nav);
    let leading = if sidebar_docked {
        lead + 18.0
    } else {
        // Clear the window's own controls (macOS traffic lights / CSD buttons) when collapsed.
        (chrome_lead + 8.0).max(INSET + 8.0)
    };
    row()
        .key("top-controls")
        .pin(Some(leading), Some(9.0), None, None)
        .h(34.0)
        .center_y()
        .motion(theme::GLIDE)
        .child(left)
}

// ── Sidebar ──────────────────────────────────────────────────────────────────

struct Nav {
    key: &'static str,
    label: &'static str,
    icon: &'static rune::Icon,
    page: Page,
}

/// Search has no tab of its own: as in Music, the sidebar's search field is the way in, and it
/// shows as the selected item while the Search page is open.
fn browse_nav() -> [Nav; 3] {
    [
        Nav {
            key: "nav-home",
            label: "Home",
            icon: &icons::HOME,
            page: Page::Home,
        },
        Nav {
            key: "nav-new",
            label: "New",
            icon: &icons::STAR,
            page: Page::Browse,
        },
        Nav {
            key: "nav-radio",
            label: "Radio",
            icon: &icons::RADIO,
            page: Page::Radio,
        },
    ]
}

fn library_nav() -> [Nav; 6] {
    [
        Nav {
            key: "nav-recent",
            label: "Recently added",
            icon: &icons::CLOCK,
            page: Page::Library(LibTab::Recent),
        },
        Nav {
            key: "nav-artists",
            label: "Artists",
            icon: &icons::ARTIST,
            page: Page::Library(LibTab::Artists),
        },
        Nav {
            key: "nav-albums",
            label: "Albums",
            icon: &icons::ALBUM,
            page: Page::Library(LibTab::Albums),
        },
        Nav {
            key: "nav-songs",
            label: "Songs",
            icon: &icons::NOTE,
            page: Page::Library(LibTab::Songs),
        },
        Nav {
            key: "nav-made",
            label: "Made for You",
            icon: &icons::MADE,
            page: Page::Library(LibTab::MadeForYou),
        },
        Nav {
            key: "nav-downloaded",
            label: "Downloaded",
            icon: &icons::DOWNLOAD,
            page: Page::Library(LibTab::Downloaded),
        },
    ]
}

fn nav_row(
    s: &Lyra,
    key: &str,
    label: &str,
    icon_: &'static rune::Icon,
    page: Page,
    t: Theme,
) -> El {
    let on = s.page == page;
    let mut r = row()
        .key(key)
        .w_full()
        .h(32.0)
        .px(9.0)
        .gap(9.0)
        .center_y()
        .radius(8.0)
        .continuous_corners()
        .role("tab")
        .label(label)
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
            text(label)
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
    if on {
        r = r.fill(t.glass.sel);
    }
    r
}

pub(super) fn section_header(key: &str, label: &str, top_pad: f32, t: Theme) -> El {
    el().key(key)
        .w_full()
        .pt(top_pad)
        .pb(4.0)
        .px(9.0)
        .child(text(label).font(theme::SIDEBAR_SECTION).color(t.text3))
}

fn sidebar_search(s: &Lyra, primary_key: bool, t: Theme) -> El {
    let has_query = !s.query.text.trim().is_empty();
    let on_page = s.page == Page::Search;
    let mut box_ = row()
        .key("sidebar-search-box")
        .w_full()
        .h(30.0)
        .px(9.0)
        .gap(6.0)
        .center_y()
        .radius(9.0)
        .continuous_corners()
        .fill(if on_page {
            t.glass.sel
        } else if t.dark {
            Color::WHITE.alpha(0.07)
        } else {
            Color::BLACK.alpha(0.05)
        })
        .border(
            if s.search_focused { 1.5 } else { 0.0 },
            t.accent.alpha(0.7),
        )
        .motion(theme::SNAP)
        .child(ic(
            &icons::SEARCH,
            13.0,
            if on_page { t.accent_text } else { t.text2 },
        ))
        .child(
            text_input(&s.query, theme::SMALL)
                .key(if primary_key {
                    "search-input"
                } else {
                    "sidebar-search"
                })
                .label("Search")
                .grow(1.0)
                .shrink()
                .single_line()
                .placeholder("Search", t.text2)
                .color(t.text)
                .on_edit(|s: &mut Lyra| &mut s.query)
                .on_input_change(|s: &mut Lyra, _tx: &mut rune::Tx| {
                    s.go(Page::Search);
                    s.on_query_changed();
                })
                .on_submit(|s: &mut Lyra, _tx: &mut rune::Tx| {
                    s.go(Page::Search);
                    s.search_now(true);
                })
                .on_focus_change(|s: &mut Lyra, f: bool, _tx: &mut rune::Tx| {
                    s.search_focused = f;
                    // Focusing the field opens Search (browse categories, then live results).
                    if f {
                        s.go(Page::Search);
                    }
                }),
        );
    if has_query {
        box_ = box_.child(
            el().key("sidebar-search-clear")
                .size(24.0, 24.0)
                .center()
                .role("button")
                .label("Clear search")
                .focusable(true)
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
                ),
        );
    }
    el().key("sidebar-search-wrap")
        .w_full()
        .px(10.0)
        .pb(10.0)
        .child(box_)
}

fn sidebar(
    s: &Lyra,
    leading: f32,
    width: f32,
    open: bool,
    overlay_mode: bool,
    above_bar: bool,
    t: Theme,
) -> El {
    let header = row()
        .key("sidebar-head")
        .h(TOP - INSET)
        .w_full()
        .pl(leading.max(14.0))
        .pr(6.0)
        .center_y()
        .window_drag()
        .child(el().grow(1.0))
        .child(
            icon_btn(
                "toggle-sidebar",
                &icons::SIDEBAR,
                16.0,
                t.text2,
                "Hide sidebar",
                t,
            )
            .on_press(move |s: &mut Lyra| {
                if overlay_mode {
                    s.sidebar_overlay = false;
                } else {
                    s.sidebar_open = false;
                    s.save_soon();
                }
            }),
        );

    let mut list = col().key("nav").w_full().gap(1.0).px(10.0);
    list = list.child(section_header("sec-apple", "Apple Music", 6.0, t));
    for n in browse_nav() {
        list = list.child(nav_row(s, n.key, n.label, n.icon, n.page, t));
    }
    list = list.child(section_header("sec-lib", "Library", 16.0, t));
    for n in library_nav() {
        list = list.child(nav_row(s, n.key, n.label, n.icon, n.page, t));
    }
    let (pins, rest) = playlists::sections(s, t);
    if let Some(pins) = pins {
        list = list.child(pins);
    }
    if let Some(rest) = rest {
        list = list.child(rest);
    }

    let footer = col()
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
        ));

    let inner = col()
        .key("sidebar-inner")
        .w(width)
        .h_full()
        .child(header)
        .child(sidebar_search(s, open && !overlay_mode, t))
        .child(
            col()
                .key("sidebar-scroll")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .scroll_edge_fade(32.0)
                .child(list.pb(6.0)),
        )
        .child(footer);
    let inner = if open { inner } else { inner.inert() };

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
            .offset(if open { 0.0 } else { -(width + INSET * 2.0) }, 0.0)
            .opacity(if open { 1.0 } else { 0.0 })
            .motion(theme::GLIDE)
            .child(inner),
        PANEL_R,
        Tint::Panel,
        t,
    )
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
        let panel = rect(&rt, "inspector-Playing next").expect("inspector");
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
        let panel = rect(&rt, "inspector-Lyrics").expect("inspector");
        assert_eq!(panel[1], INSET);
        let close = rect(&rt, "close-drawer").expect("close");
        assert!(close[0] + close[2] <= W - room, "{close:?}");
        assert!(rect(&rt, "breeze-caption").is_none());
    }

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
