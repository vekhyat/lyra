//! Content pages inside the main column: Home, New, Search, Library, Album, Playlist, Artist, Settings.

use std::borrow::Cow;
use std::f32::consts::PI;

use lyra_core::{Album, Item, Playlist, Track};
use rune::{Color, El, GrowthSpec, ScrollSpec, Transition, col, el, row, text, text_input};

use crate::app::{Load, Lyra, Page};
use crate::icons;
use crate::queue::Start;
use crate::theme::{self, Theme, fmt_time, fmt_total, parse_hex};
use crate::ui::artist;
use crate::ui::browse;
use crate::ui::kit::{
    self, ItemRef, accent_btn, artwork, ic, icon_btn, item_card_ref, rise, secondary_btn,
    section_title,
};
use crate::ui::menu::{self, MenuTarget};
use crate::ui::{BOTTOM_CLEAR, INSET, TOP};

const PAD: f32 = 32.0;

fn page_pad(avail_w: f32) -> f32 {
    if avail_w < 700.0 { 20.0 } else { PAD }
}

/// Content width and the right inset. An open inspector reserves its own width so the
/// hero's title and Play button are not laid out underneath it.
fn column_box(avail_w: f32, pad: f32, panel_w: f32) -> (f32, f32) {
    let trail = if panel_w > 0.0 {
        (panel_w + INSET + 16.0).max(pad)
    } else {
        pad
    };
    ((avail_w - pad - trail).max(200.0), trail)
}

/// Current page in the main column, crossfading gently on navigation.
/// Pages fill the whole window and scroll under the floating glass; `lead` is the room the
/// sidebar takes on the left. `panel_w` is the open inspector's width, or 0 when it is closed.
/// `own_frame`: Rune drew its own window frame (Settings offers the choice from it).
pub fn page(
    s: &Lyra,
    avail_w: f32,
    lead: f32,
    sidebar_docked: bool,
    panel_w: f32,
    own_frame: bool,
    t: Theme,
) -> El {
    let pad = page_pad(avail_w);
    let (w, trail) = column_box(avail_w, pad, panel_w);
    let body = match &s.page {
        Page::Home => home(s, w, t),
        Page::Browse => browse::new_page(s, w, t),
        Page::Radio => super::radio::page(s, w, t),
        Page::Search => search(s, w, sidebar_docked, t),
        Page::Genre(id) => browse::genre_page(s, id, w, t),
        Page::Library(tab) => super::library::page(s, *tab, w, t),
        Page::Album(id) => return keyed(s, album_page(s, id, lead, pad, trail, w, t)),
        Page::Playlist(id) => return keyed(s, playlist_page(s, id, lead, pad, trail, w, t)),
        Page::Artist(id) => return keyed(s, artist::page(s, id, lead, pad, w, t)),
        Page::Settings => super::settings::page(s, w, own_frame, t),
    };
    keyed(s, scroller(s, body, lead, pad, trail))
}

fn keyed(s: &Lyra, e: El) -> El {
    el().key(format!("page-{}", s.page.key()))
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .motion(theme::GLIDE)
        .transition(Transition::offset(0.0, 8.0).combined(Transition::opacity()))
        .transition_motion(theme::GLIDE, rune::Spring::new(0.16, 0.0))
        .child(e)
}

fn scroller(s: &Lyra, content: El, lead: f32, pad: f32, trail: f32) -> El {
    col()
        .key("scroll")
        .w_full()
        .h_full()
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .chain_scroll_offset(super::caption::follow_scroll(s))
        .child(
            col()
                .key("scroll-body")
                .w_full()
                .pl(lead + pad)
                .pr(trail)
                .pt(TOP + 8.0)
                .pb(BOTTOM_CLEAR)
                .child(content),
        )
}

pub(super) fn page_header(title: &str, subtitle: Option<&str>, t: Theme) -> El {
    let mut r = row()
        .w_full()
        .items_end()
        .gap(12.0)
        .child(text(title).font(theme::PAGE_TITLE).color(t.text));
    if let Some(sub) = subtitle {
        r = r.child(text(sub).font(theme::SMALL).color(t.text3).pb(4.0));
    }
    r
}

pub(super) fn loading(key: &str, t: Theme) -> El {
    col()
        .key(key)
        .w_full()
        .gap(18.0)
        .pt(16.0)
        .child(kit::skeleton("sk-title", 200.0, 24.0, 6.0, t))
        .child(
            row()
                .w_full()
                .flex_wrap()
                .gaps(18.0, 18.0)
                .child(kit::skeleton("sk-1", 160.0, 160.0, 7.0, t))
                .child(kit::skeleton("sk-2", 160.0, 160.0, 7.0, t))
                .child(kit::skeleton("sk-3", 160.0, 160.0, 7.0, t))
                .child(kit::skeleton("sk-4", 160.0, 160.0, 7.0, t)),
        )
}

pub(crate) fn failed(key: &str, msg: &str, t: Theme) -> El {
    let retry_key = format!("{key}-retry");
    kit::empty_state(
        key,
        &icons::CLOSE,
        "Couldn't load this page",
        &format!("{msg}. Check your connection and try again."),
        t,
    )
    .child(secondary_btn(&retry_key, None, "Try Again", t).on_press(|s: &mut Lyra| s.retry_load()))
}

/// Horizontal scrolling shelf of square album/playlist cards.
#[allow(clippy::too_many_arguments)]
pub(crate) fn shelf(
    s: &Lyra,
    key: &str,
    title: &str,
    items: &[Item],
    card: f32,
    width: f32,
    feature_first_album: bool,
    i: usize,
    t: Theme,
) -> El {
    let refs: Vec<ItemRef<'_>> = items.iter().map(ItemRef::from).collect();
    shelf_refs(s, key, title, &refs, card, width, feature_first_album, i, t)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn shelf_refs(
    s: &Lyra,
    key: &str,
    title: &str,
    items: &[ItemRef<'_>],
    card: f32,
    width: f32,
    feature_first_album: bool,
    i: usize,
    t: Theme,
) -> El {
    let card = if width < 460.0 {
        card.min(((width - 18.0) / 2.2).max(132.0))
    } else {
        card
    };
    let mut strip = row().key("strip").gap(18.0).pb(8.0).pt(4.0).pr(PAD);
    let mut featured_used = false;
    for &it in items {
        let key_override = if feature_first_album && !featured_used && it.is_album() {
            featured_used = true;
            Some("featured")
        } else {
            None
        };
        strip = strip.child(item_card_ref(s, it, key, card, key_override, t));
    }
    let mut hdr = row().w_full().min_w(0.0).center_y().gap(8.0).child(
        section_title(title, t)
            .grow(1.0)
            .shrink()
            .min_w(0.0)
            .truncate(),
    );
    let expanded = s.expanded_shelf.as_deref() == Some(key);
    if items.len() as f32 * (card + 18.0) > width + 18.0 {
        let id = key.to_owned();
        let label = if expanded { "Show Less" } else { "See All" };
        hdr = hdr.child(
            row()
                .key("expand")
                .gap(3.0)
                .center_y()
                .px(6.0)
                .py(3.0)
                .radius(5.0)
                .hover(t.hover)
                .press(t.press)
                .role("button")
                .label(label)
                .focusable(true)
                .on_press(move |s: &mut Lyra| s.expanded_shelf = (!expanded).then(|| id.clone()))
                .child(text(label).font(theme::SMALL).color(t.text2))
                .child(ic(&icons::CHEVRON_RIGHT, 12.0, t.text3)),
        );
    }
    let body = if expanded {
        grid_refs(s, "expanded-grid", items, width, t)
    } else {
        el().key("strip-scroll")
            .w_full()
            .scroll_x()
            .scroll_edge_fade(20.0)
            .child(strip)
    };
    rise(col().key(key).w_full().gap(10.0).child(hdr).child(body), i)
}

pub(super) fn grid_refs(s: &Lyra, key: &str, items: &[ItemRef<'_>], w: f32, t: Theme) -> El {
    let gap = if w < 440.0 { 12.0 } else { 18.0 };
    let target = if w < 520.0 { 148.0 } else { 172.0 };
    let min_cols = if w < 290.0 { 1.0 } else { 2.0 };
    let cols = ((w + gap) / (target + gap)).floor().max(min_cols);
    let card = ((w - gap * (cols - 1.0)) / cols)
        .floor()
        .clamp(120.0, 210.0);
    let mut g = row().key(key).w_full().flex_wrap().gaps(24.0, gap);
    for (i, &it) in items.iter().enumerate() {
        g = g.child(rise(item_card_ref(s, it, key, card, None, t), i.min(10)));
    }
    g
}

// ── Home ─────────────────────────────────────────────────────────────────────

fn home(s: &Lyra, w: f32, t: Theme) -> El {
    let mut c = col()
        .key("home")
        .w_full()
        .gap(28.0)
        .child(page_header("Home", None, t));
    match &s.home {
        Load::Ready(shelves) => {
            if shelves.is_empty() {
                let msg = if s.settings.creds.signed_in() {
                    "Listen to a few albums or playlists and recommendations will appear here."
                } else {
                    "Sign in to Apple Music in Settings to see recommendations."
                };
                return c.child(kit::empty_state(
                    "home-empty",
                    &icons::HOME,
                    "Nothing on Home yet",
                    msg,
                    t,
                ));
            }
            let mut featured_assigned = false;
            for (i, sh) in shelves.iter().enumerate() {
                let has_album = sh.items.iter().any(|it| matches!(it, Item::Album(_)));
                let feature_here = !featured_assigned && has_album;
                if feature_here {
                    featured_assigned = true;
                }
                c = c.child(shelf(
                    s,
                    &format!("shelf-{}", sh.id),
                    &sh.title,
                    &sh.items,
                    176.0,
                    w,
                    feature_here,
                    i,
                    t,
                ));
            }
        }
        Load::Failed(e) => c = c.child(failed("home-failed", e, t)),
        _ => c = c.child(loading("home-loading", t)),
    }
    c
}

// ── Search ───────────────────────────────────────────────────────────────────

fn search(s: &Lyra, w: f32, sidebar_docked: bool, t: Theme) -> El {
    let focused = s.search_focused;
    let query = s.query.text.trim().to_string();
    let mut field = row()
        .key("search-field")
        .w_full()
        .max_w(540.0)
        .h(38.0)
        .px(12.0)
        .gap(9.0)
        .center_y()
        .radius(8.0)
        .fill(t.surface)
        .border(
            if focused { 1.5 } else { t.hair },
            if focused { t.accent } else { t.sep },
        )
        .motion(theme::SNAP)
        .child(ic(&icons::SEARCH, 15.0, t.text3))
        .child(
            text_input(&s.query, theme::BODY)
                .key("search-input")
                .label("Search")
                .grow(1.0)
                .shrink()
                .single_line()
                .placeholder("Artists, songs, albums and lyrics", t.text3)
                .color(t.text)
                .on_edit(|s: &mut Lyra| &mut s.query)
                .on_input_change(|s: &mut Lyra, _tx: &mut rune::Tx| s.on_query_changed())
                .on_submit(|s: &mut Lyra, _tx: &mut rune::Tx| s.search_now(true))
                .on_focus_change(|s: &mut Lyra, f: bool, _tx: &mut rune::Tx| s.search_focused = f),
        );
    if !query.is_empty() {
        field = field.child(
            icon_btn(
                "clear-search",
                &icons::CLOSE,
                12.0,
                t.text3,
                "Clear search",
                t,
            )
            .on_press(|s: &mut Lyra, tx: &mut rune::Tx| {
                s.query = rune::TextEdit::new("");
                s.on_query_changed();
                tx.focus("search-input", false);
            }),
        );
    }

    // The sidebar's field is the search box; the page carries its own only while the sidebar
    // is hidden.
    let mut head = col()
        .key("search-head")
        .w_full()
        .gap(14.0)
        .child(page_header("Search", None, t));
    if !sidebar_docked {
        head = head.child(field);
    }

    if !query.is_empty()
        && s.results_for != query
        && (!s.suggestions.terms.is_empty() || !s.suggestions.top.is_empty())
    {
        head = head.child(browse::suggestion_panel(s, t));
    }

    let mut c = col().key("search").w_full().gap(28.0).child(head);
    if query.is_empty() {
        if !s.recent_searches.is_empty() {
            c = c.child(recent_searches(s, t));
        }
        return c.child(browse::categories(s, w, t));
    }
    match &s.results {
        Load::Ready(r)
            if r.top.is_empty()
                && r.songs.is_empty()
                && r.albums.is_empty()
                && r.artists.is_empty()
                && r.playlists.is_empty() =>
        {
            c = c.child(kit::empty_state(
                "no-results",
                &icons::SEARCH,
                "No results",
                &format!("Nothing matched \u{201c}{query}\u{201d}. Try a different artist, album or song name."),
                t,
            ));
        }
        Load::Ready(r) => {
            let mut idx = 1;
            if !r.top.is_empty() || !r.songs.is_empty() {
                c = c.child(rise(top_results(s, &r.top, &r.songs, w, t), idx));
                idx += 1;
            }
            if !r.albums.is_empty() {
                let items: Vec<ItemRef<'_>> = r.albums.iter().map(ItemRef::Album).collect();
                c = c.child(shelf_refs(
                    s,
                    "res-albums",
                    "Albums",
                    &items,
                    168.0,
                    w,
                    false,
                    idx,
                    t,
                ));
                idx += 1;
            }
            if !r.artists.is_empty() {
                let items: Vec<ItemRef<'_>> = r.artists.iter().map(ItemRef::Artist).collect();
                c = c.child(shelf_refs(
                    s,
                    "res-artists",
                    "Artists",
                    &items,
                    152.0,
                    w,
                    false,
                    idx,
                    t,
                ));
                idx += 1;
            }
            if !r.playlists.is_empty() {
                let items: Vec<ItemRef<'_>> = r.playlists.iter().map(ItemRef::Playlist).collect();
                c = c.child(shelf_refs(
                    s,
                    "res-playlists",
                    "Playlists",
                    &items,
                    168.0,
                    w,
                    false,
                    idx,
                    t,
                ));
            }
        }
        Load::Failed(e) => c = c.child(failed("search-failed", e, t)),
        Load::Loading => c = c.child(loading("search-loading", t)),
        Load::Idle => {}
    }
    c
}

fn recent_searches(s: &Lyra, t: Theme) -> El {
    let mut list = row()
        .key("recent-searches")
        .gap(6.0)
        .flex_wrap()
        .w_full()
        .max_w(640.0);
    for query in s.recent_searches.iter().take(8) {
        let text_val = query.clone();
        let remove_val = query.clone();
        list = list.child(
            row()
                .key(format!("recent-{query}"))
                .h(28.0)
                .pl(10.0)
                .pr(4.0)
                .gap(6.0)
                .center_y()
                .radius(6.0)
                .fill(t.surface)
                .border(t.hair, t.sep)
                .hover(t.hover)
                .hover_group()
                .role("button")
                .label(query.as_str())
                .on_press(move |s: &mut Lyra| s.pick_suggestion(&text_val))
                .child(ic(&icons::CLOCK, 12.0, t.text3))
                .child(text(query.as_str()).font(theme::SMALL).color(t.text))
                .child(
                    el().key("remove")
                        .size(20.0, 20.0)
                        .radius(10.0)
                        .center()
                        .group_opacity(0.35, 1.0)
                        .hover(t.press)
                        .role("button")
                        .label(format!("Remove {query} from recent searches"))
                        .on_press(move |s: &mut Lyra| s.remove_recent_search(&remove_val))
                        .child(ic(&icons::CLOSE, 9.0, t.text2)),
                ),
        );
    }
    col()
        .w_full()
        .gap(10.0)
        .child(
            row()
                .w_full()
                .max_w(640.0)
                .center_y()
                .child(section_title("Recent searches", t).grow(1.0))
                .child(
                    text("Clear")
                        .font(theme::SMALL)
                        .color(t.accent_text)
                        .role("button")
                        .label("Clear recent searches")
                        .on_press(|s: &mut Lyra| s.clear_recent_searches()),
                ),
        )
        .child(list)
}

fn top_results(s: &Lyra, top: &[Item], songs: &[Track], w: f32, t: Theme) -> El {
    let stacked = w < 690.0;
    let left_w = if stacked { w } else { 300.0f32.min(w * 0.4) };
    let mut r = if stacked { col() } else { row() }
        .key("top-results")
        .w_full()
        .gap(24.0)
        .items_start();
    if let Some(first) = top.first() {
        let mid = kit::matched_id("top", first.id());
        let it = first.clone();
        let mid2 = mid.clone();
        let kind = match first {
            Item::Album(_) => "Album",
            Item::Artist(_) => "Artist",
            Item::Playlist(_) => "Playlist",
            Item::Station(st) if st.is_live => "Live Radio",
            Item::Station(_) => "Station",
            Item::Track(_) => "Song",
        };
        let round = matches!(first, Item::Artist(_));
        r = r.child(
            col()
                .key("top-col")
                .w(left_w)
                .gap(10.0)
                .child(section_title("Top result", t))
                .child(
                    row()
                        .key("top-card")
                        .w_full()
                        .padding(14.0)
                        .gap(14.0)
                        .center_y()
                        .radius(10.0)
                        .fill(t.surface)
                        .border(t.hair, t.sep)
                        .hover(t.hover)
                        .press_scale(0.99)
                        .motion(theme::SNAP)
                        .role("button")
                        .label(first.title())
                        .on_press(move |s: &mut Lyra| s.open_item(&it, mid2.clone()))
                        .child(
                            artwork(
                                s,
                                first.artwork(),
                                88.0,
                                88.0,
                                if round { 44.0 } else { 7.0 },
                                t,
                            )
                            .matched(mid)
                            .matched_motion(theme::FLIGHT),
                        )
                        .child(
                            col()
                                .grow(1.0)
                                .shrink()
                                .min_w(0.0)
                                .gap(3.0)
                                .child(
                                    text(first.title())
                                        .font(theme::H3)
                                        .color(t.text)
                                        .w_full()
                                        .truncate(),
                                )
                                .child(
                                    text(first.subtitle())
                                        .font(theme::BODY)
                                        .color(t.text2)
                                        .w_full()
                                        .truncate(),
                                )
                                .child(text(kind).font(theme::SMALL).color(t.text3)),
                        ),
                ),
        );
    }
    let mut list = col()
        .key("top-songs")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .gap(0.0)
        .child(section_title("Songs", t).pb(10.0));
    if songs.is_empty() {
        return r;
    }
    if stacked {
        list = list.w_full();
    }
    for (i, tr) in songs.iter().take(5).enumerate() {
        let selected = tr.clone();
        list = list.child(song_row(
            s,
            tr,
            i,
            true,
            None,
            false,
            None,
            t,
            move |s: &mut Lyra| s.play_tracks(vec![selected.clone()], Start::Track(0)),
        ));
    }
    r.child(list)
}

// ── Album and playlist ───────────────────────────────────────────────────────

struct Hero<'a> {
    id: &'a str,
    title: &'a str,
    by: &'a str,
    by_page: Option<Page>,
    meta: String,
    notes: Option<&'a str>,
    art: Option<&'a lyra_core::Artwork>,
    traits: lyra_core::AudioTraits,
    menu: MenuTarget,
    explicit: bool,
    in_library: bool,
}

fn hero(
    s: &Lyra,
    h: Hero<'_>,
    width: f32,
    t: Theme,
    on_play: impl Fn(&mut Lyra, Start) + Clone + 'static,
    on_add: impl Fn(&mut Lyra) + 'static,
) -> El {
    let stacked = width < 580.0;
    let side = if stacked {
        (width * 0.42).clamp(150.0, 220.0)
    } else {
        (width - 310.0).clamp(160.0, 260.0)
    };
    let mid = s
        .hero_match
        .clone()
        .unwrap_or_else(|| kit::matched_id("hero", h.id));
    let art = artwork(s, h.art, side, side, 8.0, t)
        .key("hero-art")
        .matched(mid)
        .matched_motion(theme::FLIGHT)
        .shadow(10.0, 28.0, t.shadow);

    let by_link = {
        let mut b = text(h.by)
            .font(theme::ARTIST_LINK)
            .color(t.accent_text)
            .w_full()
            .truncate();
        if let Some(p) = h.by_page {
            b = b
                .role("link")
                .focusable(true)
                .hover_brightness(1.15)
                .on_press(move |s: &mut Lyra| s.go(p.clone()));
        }
        b
    };

    let mut meta_row = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .flex_wrap()
        .child(text(h.meta).font(theme::SMALL_STRONG).color(t.text2));
    if h.traits.lossless || h.traits.hi_res_lossless || h.traits.atmos {
        meta_row = meta_row.child(kit::trait_badges("hero-badges", h.traits, t));
    }

    let mut title_row = row().w_full().gap(8.0).center_y().child(
        text(h.title)
            .font(theme::ALBUM_TITLE)
            .color(t.text)
            .grow(1.0)
            .shrink()
            .wrap()
            .max_lines(if stacked { 3 } else { 2 }),
    );
    if h.explicit {
        title_row = title_row.child(kit::explicit_mark(t));
    }
    let mut top_info = col()
        .w_full()
        .min_w(0.0)
        .gap(5.0)
        .child(title_row)
        .child(by_link)
        .child(meta_row.pt(2.0));
    if let Some(n) = h.notes {
        top_info = top_info.child(
            text(n)
                .font(theme::BODY)
                .color(t.text2)
                .w_full()
                .max_w(680.0)
                .wrap()
                .max_lines(3)
                .pt(8.0),
        );
    }

    let play = on_play.clone();
    let actions = row()
        .flex_wrap()
        .w_full()
        .gap(10.0)
        .center_y()
        .child(
            accent_btn("hero-play", Some(&icons::PLAY), "Play", t)
                .min_w(if width < 520.0 { 88.0 } else { 112.0 })
                .on_press(move |s: &mut Lyra| play(s, Start::Play)),
        )
        .child(
            accent_btn("hero-shuffle", Some(&icons::SHUFFLE), "Shuffle", t)
                .min_w(if width < 520.0 { 88.0 } else { 112.0 })
                .on_press(move |s: &mut Lyra| on_play(s, Start::Shuffle)),
        )
        .child(super::library::hero_library(h.in_library, t, on_add))
        .child(menu::more_button(
            format!("hero-more-{}", h.id),
            "More",
            34.0,
            h.menu,
            t,
        ));

    if stacked {
        let info = col()
            .key("hero-info")
            .w_full()
            .min_w(0.0)
            .gap(14.0)
            .child(top_info)
            .child(actions);
        col()
            .key("hero")
            .w(width)
            .pb(24.0)
            .gap(16.0)
            .items_start()
            .child(art)
            .child(info)
    } else {
        let info = col()
            .key("hero-info")
            .grow(1.0)
            .shrink()
            .min_w(0.0)
            .min_h(side)
            .justify_between()
            .gap(16.0)
            .pt(6.0)
            .child(top_info)
            .child(actions);

        row()
            .key("hero")
            .w(width)
            .pb(24.0)
            .gap(28.0)
            .items_start()
            .child(art)
            .child(info)
    }
}

fn tracklist_head(album_col_w: Option<f32>, t: Theme) -> El {
    let mut r = row()
        .key("tl-head")
        .w_full()
        .h(30.0)
        .px(10.0)
        .gap(12.0)
        .center_y()
        .border_sides([0.0, 0.0, t.hair, 0.0], t.sep)
        .child(text("#").font(theme::SMALL).color(t.text3).w(28.0))
        .child(text("Song").font(theme::SMALL).color(t.text3).grow(1.0));
    if let Some(aw) = album_col_w {
        r = r.child(text("Album").font(theme::SMALL).color(t.text3).w(aw));
    }
    r.child(el().w(64.0)).child(
        row()
            .w(44.0)
            .justify_end()
            .child(text("Time").font(theme::SMALL).color(t.text3)),
    )
}

pub(super) fn album_col_width(w: f32) -> Option<f32> {
    (w >= 660.0).then(|| (w * 0.28).clamp(150.0, 220.0))
}

/// One track row: number (or accent bars while playing; play glyph on hover), title,
/// optional thumbnail/artist/album, hover "…" menu button and right-aligned duration.
#[allow(clippy::too_many_arguments)]
pub(crate) fn song_row(
    s: &Lyra,
    tr: &Track,
    i: usize,
    with_thumb: bool,
    album_col_w: Option<f32>,
    show_number: bool,
    in_playlist: Option<&str>,
    t: Theme,
    on_press: impl Fn(&mut Lyra) + 'static,
) -> El {
    let current = s.now.as_ref().is_some_and(|n| n.id == tr.id);
    let playing = current && s.is_playing();
    let row_h = if with_thumb { 48.0 } else { 42.0 };
    let active_fill = if t.dark {
        Color::WHITE.alpha(0.075)
    } else {
        Color::BLACK.alpha(0.055)
    };

    let lead: Option<El> = if !show_number {
        None
    } else if current {
        Some(
            el().w(28.0)
                .center()
                .child(kit::equalizer("eq", playing, t.accent)),
        )
    } else {
        let num = if with_thumb {
            i + 1
        } else {
            tr.track_number.map(|n| n as usize).unwrap_or(i + 1)
        };
        Some(
            el().w(28.0)
                .h(20.0)
                .center()
                .child(
                    text(format!("{num}"))
                        .font(theme::NUM)
                        .color(t.text3)
                        .group_opacity(1.0, 0.0),
                )
                .child(
                    el().pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                        .center()
                        .group_opacity(0.0, 1.0)
                        .child(ic(&icons::PLAY, 12.5, t.accent_text)),
                ),
        )
    };

    let mut title_row = row().gap(6.0).center_y().w_full().min_w(0.0).child(
        text(tr.title.as_str())
            .font(if current {
                theme::BODY_STRONG
            } else {
                theme::BODY
            })
            .color(if current { t.accent_text } else { t.text })
            .shrink()
            .truncate(),
    );
    if tr.explicit {
        title_row = title_row.child(kit::explicit_mark(t));
    }
    if tr.is_music_video {
        title_row = title_row.child(text("Video").font(theme::SMALL).color(t.text3));
    }

    let more_key = format!("more-{}-{}-{i}", in_playlist.unwrap_or("x"), tr.id);
    let target = MenuTarget::Track {
        track: Box::new(tr.clone()),
        playlist: in_playlist.map(|p| (p.to_string(), i)),
    };
    let reorder = in_playlist.filter(|p| s.can_reorder(p));
    let drag = s
        .row_drag
        .as_ref()
        .filter(|d| Some(d.playlist.as_str()) == reorder);

    let mut r = row()
        .key(format!("row-{}-{i}", tr.id))
        .w_full()
        .h(row_h)
        .px(10.0)
        .gap(12.0)
        .center_y()
        .radius(6.0)
        .hover_group()
        .hover(t.hover)
        .press(t.press)
        .role("button")
        .label(tr.title.as_str())
        .focusable(true)
        .on_press(on_press)
        .on_secondary_press({
            let (target, anchor) = (target.clone(), more_key.clone());
            move |s: &mut Lyra, _, tx: &mut rune::Tx| {
                menu::open(s, tx, target.clone(), anchor.clone())
            }
        })
        .child(
            el().pin(Some(10.0), None, Some(10.0), Some(0.0))
                .h(t.hair)
                .fill(t.sep_subtle)
                .a11y_hidden(),
        );
    if let Some(lead_el) = lead {
        r = r.child(lead_el);
    }

    if let Some(d) = drag {
        if d.from == i {
            r = r.fill(t.accent.alpha(0.16));
        } else if d.to == i {
            // Where the dragged song lands: above this row when moving up, below when down.
            let (top, bottom) = if d.to < d.from {
                (Some(0.0), None)
            } else {
                (None, Some(0.0))
            };
            r = r.child(
                el().pin(Some(10.0), top, Some(10.0), bottom)
                    .h(2.0)
                    .radius(1.0)
                    .fill(t.accent)
                    .a11y_hidden(),
            );
        }
    }
    if current {
        r = r.fill(active_fill);
    } else if !i.is_multiple_of(2) {
        r = r.fill(t.row_alt);
    }

    if with_thumb {
        let mut thumb = el()
            .size(34.0, 34.0)
            .radius(4.0)
            .clip_rounded(4.0)
            .child(kit::thumb(s, tr, 34.0, t));
        if !show_number {
            thumb = thumb.child(
                el().pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                    .center()
                    .fill(Color::BLACK.alpha(0.45))
                    .group_opacity(if current { 1.0 } else { 0.0 }, 1.0)
                    .child(if current {
                        kit::equalizer("eq", playing, Color::WHITE)
                    } else {
                        ic(&icons::PLAY, 12.0, Color::WHITE)
                    }),
            );
        }
        r = r.child(thumb);
    }

    let title_col = if with_thumb {
        col()
            .grow(1.0)
            .shrink()
            .min_w(0.0)
            .gap(1.0)
            .child(title_row)
            .child(
                text(tr.artist.as_str())
                    .font(theme::SMALL)
                    .color(t.text2)
                    .w_full()
                    .truncate(),
            )
    } else {
        el().grow(1.0).shrink().min_w(0.0).child(title_row)
    };
    r = r.child(title_col);

    if let Some(aw) = album_col_w {
        r = r.child(
            text(tr.album.as_str())
                .font(theme::SMALL)
                .color(t.text2)
                .w(aw)
                .truncate(),
        );
    }

    if let Some(pid) = reorder {
        r = r.child(menu::grip(pid.to_string(), i, row_h, t));
    }
    let more_btn = menu::more_button(more_key, "Track options", 26.0, target, t)
        .radius(5.0)
        .group_opacity(0.0, 1.0);
    let library = super::library::row_mark(s, tr, t);

    r.child(library).child(more_btn).child(
        row().w(44.0).justify_end().child(
            text(fmt_time(tr.duration_ms))
                .font(theme::NUM)
                .color(t.text3),
        ),
    )
}

#[allow(clippy::too_many_arguments)]
fn track_scroller(
    s: &Lyra,
    head: El,
    footer: Option<El>,
    extras: Option<El>,
    count: usize,
    with_thumb: bool,
    album_col_w: Option<f32>,
    tint: Option<Color>,
    lead: f32,
    pad: f32,
    trail: f32,
    t: Theme,
) -> El {
    let page = s.page.clone();
    let page2 = s.page.clone();
    let row_h = if with_thumb { 48.0 } else { 42.0 };
    let list = col()
        .key("tracks")
        .w_full()
        .growth(GrowthSpec::default())
        .virtual_rows(
            count,
            row_h,
            move |s: &Lyra, i| -> Cow<'_, str> {
                match tracks_of(s, &page).and_then(|tr| tr.get(i)) {
                    Some(tr) => Cow::Owned(format!("{}-{i}", tr.id)),
                    None => Cow::Owned(format!("missing-{i}")),
                }
            },
            move |s: &Lyra, i| {
                let Some(tr) = tracks_of(s, &page2).and_then(|tr| tr.get(i)) else {
                    return el();
                };
                let p = page2.clone();
                song_row(
                    s,
                    tr,
                    i,
                    with_thumb,
                    album_col_w,
                    true,
                    match &page2 {
                        Page::Playlist(id) => Some(id.as_str()),
                        _ => None,
                    },
                    t,
                    move |s: &mut Lyra| match &p {
                        Page::Album(id) => s.play_album(&id.clone(), Start::Track(i)),
                        Page::Playlist(id) => s.play_playlist(&id.clone(), Start::Track(i)),
                        _ => {}
                    },
                )
            },
        );

    let mut inner = col()
        .key("scroll-body")
        .w_full()
        .pl(lead + pad)
        .pr(trail)
        .pt(TOP + 8.0)
        .pb(BOTTOM_CLEAR)
        .gap(0.0)
        .child(head);
    if album_col_w.is_some() {
        inner = inner.child(tracklist_head(album_col_w, t));
    } else {
        inner = inner.child(el().w_full().h(t.hair).fill(t.sep));
    }
    inner = inner.child(list);
    if let Some(extras) = extras {
        inner = inner.child(extras);
    }
    if let Some(foot) = footer {
        inner = inner.child(foot);
    }

    col()
        .key("scroll")
        .w_full()
        .h_full()
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .chain_scroll_offset(super::caption::follow_scroll(s))
        .child(
            col()
                .key("scroll-wrap")
                .w_full()
                .child(header_tint(tint, t))
                .child(inner),
        )
}

/// A wash of the artwork's own background colour behind an album or playlist header. It runs
/// the full window width, under the glass sidebar, and fades into the page.
fn header_tint(tint: Option<Color>, t: Theme) -> El {
    let band = el()
        .key("header-tint")
        .pin(Some(0.0), Some(0.0), Some(0.0), None)
        .h(TOP + 8.0 + 260.0 + 140.0)
        .a11y_hidden();
    let Some(c) = tint else { return band };
    // The sleeve's own background, lifted (dark) or softened (light) so it reads as colour
    // rather than mud against the page.
    let [l, a, b, _] = c.to_oklab();
    let (chroma, hue) = ((a * a + b * b).sqrt(), b.atan2(a).to_degrees());
    let (c, strength) = if t.dark {
        (
            rune::oklch(l.clamp(0.40, 0.52), chroma.clamp(0.02, 0.10), hue),
            0.42,
        )
    } else {
        (
            rune::oklch(l.clamp(0.80, 0.90), chroma.clamp(0.02, 0.07), hue),
            0.60,
        )
    };
    band.linear_gradient(
        PI,
        [
            (0.0, c.alpha(strength)),
            (0.55, c.alpha(strength * 0.55)),
            (1.0, c.alpha(0.0)),
        ],
    )
}

fn art_tint(art: Option<&lyra_core::Artwork>) -> Option<Color> {
    art.and_then(|a| a.bg_color.as_deref()).and_then(parse_hex)
}

fn tracks_of<'a>(s: &'a Lyra, page: &Page) -> Option<&'a [Track]> {
    match page {
        Page::Album(id) => s
            .albums
            .get(id)
            .and_then(Load::ready)
            .map(|a| a.tracks.as_slice()),
        Page::Playlist(id) => s
            .playlists
            .get(id)
            .and_then(Load::ready)
            .map(|p| p.tracks.as_slice()),
        _ => None,
    }
}

fn more_by_title(artist: &str) -> String {
    if artist.is_empty() {
        "More by this artist".into()
    } else {
        format!("More by {artist}")
    }
}

fn album_shelf_titles(album: &Album) -> Vec<String> {
    let mut titles = Vec::new();
    if !album.more_by.is_empty() {
        titles.push(more_by_title(&album.artist));
    }
    if !album.related.is_empty() {
        titles.push("You Might Also Like".into());
    }
    if !album.other_versions.is_empty() {
        titles.push("Other Versions".into());
    }
    titles
}

fn album_shelves(s: &Lyra, album: &Album, w: f32, t: Theme) -> Option<El> {
    if album_shelf_titles(album).is_empty() {
        return None;
    }
    let mut body = col().key("album-shelves").w_full().pt(28.0).gap(28.0);
    let mut i = 0usize;
    if !album.more_by.is_empty() {
        let items: Vec<ItemRef<'_>> = album.more_by.iter().map(ItemRef::Album).collect();
        body = body.child(shelf_refs(
            s,
            "more-by",
            &more_by_title(&album.artist),
            &items,
            168.0,
            w,
            false,
            i,
            t,
        ));
        i += 1;
    }
    if !album.related.is_empty() {
        let items: Vec<ItemRef<'_>> = album.related.iter().map(ItemRef::Album).collect();
        body = body.child(shelf_refs(
            s,
            "related-albums",
            "You Might Also Like",
            &items,
            168.0,
            w,
            false,
            i,
            t,
        ));
        i += 1;
    }
    if !album.other_versions.is_empty() {
        let items: Vec<ItemRef<'_>> = album.other_versions.iter().map(ItemRef::Album).collect();
        body = body.child(shelf_refs(
            s,
            "other-versions",
            "Other Versions",
            &items,
            168.0,
            w,
            false,
            i,
            t,
        ));
    }
    Some(body)
}

fn album_page(s: &Lyra, id: &str, lead: f32, pad: f32, trail: f32, w: f32, t: Theme) -> El {
    match s.albums.get(id) {
        Some(Load::Ready(a)) => {
            let total: u64 = a.tracks.iter().map(|tr| tr.duration_ms).sum();
            let mut meta = Vec::new();
            if let Some(g) = &a.genre {
                meta.push(g.clone());
            }
            if let Some(when) = a.release_label() {
                meta.push(when);
            }
            let page_id = id.to_string();
            let aid_add = a.id.clone();
            let h = hero(
                s,
                Hero {
                    id: &a.id,
                    title: &a.title,
                    by: &a.artist,
                    by_page: a.artist_id.clone().map(Page::Artist),
                    meta: meta.join(" · "),
                    notes: a.editorial_notes.as_deref(),
                    art: a.artwork.as_ref(),
                    traits: a.traits,
                    menu: MenuTarget::Album(a.id.clone()),
                    explicit: a.explicit,
                    in_library: s.album_in_library(a),
                },
                w,
                t,
                move |s, start| s.play_album(&page_id, start),
                move |s| s.add_album_to_library(&aid_add),
            );
            let mut foot = col().key("album-footer").w_full().pt(20.0).gap(4.0).child(
                text(format!("{} songs, {}", a.tracks.len(), fmt_total(total)))
                    .font(theme::SMALL)
                    .color(t.text3),
            );
            if let Some(cp) = &a.copyright {
                foot = foot.child(
                    text(cp.as_str())
                        .font(theme::SMALL)
                        .color(t.text3)
                        .w_full()
                        .wrap(),
                );
            }
            let tint = art_tint(a.artwork.as_ref());
            track_scroller(
                s,
                h,
                Some(foot),
                album_shelves(s, a, w, t),
                a.tracks.len(),
                false,
                None,
                tint,
                lead,
                pad,
                trail,
                t,
            )
        }
        Some(Load::Failed(e)) => scroller(s, failed("album-failed", e, t), lead, pad, trail),
        _ => scroller(s, hero_loading(s, w, t), lead, pad, trail),
    }
}

fn playlist_page(s: &Lyra, id: &str, lead: f32, pad: f32, trail: f32, w: f32, t: Theme) -> El {
    match s.playlists.get(id) {
        Some(Load::Ready(p)) => {
            let total: u64 = p.tracks.iter().map(|tr| tr.duration_ms).sum();
            let traits = playlist_traits(p);
            let pid = p.id.clone();
            let pid_add = p.id.clone();
            let h = hero(
                s,
                Hero {
                    id: &p.id,
                    title: &p.title,
                    by: &p.curator,
                    by_page: None,
                    meta: {
                        let mut m = format!("{} songs, {}", p.tracks.len(), fmt_total(total));
                        if s.has_custom_order(&p.id) {
                            m.push_str(" · Custom order on this computer");
                        }
                        m
                    },
                    notes: p.description.as_deref(),
                    art: p.artwork.as_ref(),
                    traits,
                    menu: MenuTarget::Playlist(p.id.clone()),
                    explicit: false,
                    in_library: s.playlist_in_library(p),
                },
                w,
                t,
                move |s, start| s.play_playlist(&pid, start),
                move |s| s.add_playlist_to_library(&pid_add),
            );
            let foot = col()
                .key("playlist-footer")
                .w_full()
                .pt(20.0)
                .gap(4.0)
                .child(
                    text(format!("{} songs, {}", p.tracks.len(), fmt_total(total)))
                        .font(theme::SMALL)
                        .color(t.text3),
                );
            let tint = art_tint(p.artwork.as_ref());
            track_scroller(
                s,
                h,
                Some(foot),
                None,
                p.tracks.len(),
                true,
                album_col_width(w),
                tint,
                lead,
                pad,
                trail,
                t,
            )
        }
        Some(Load::Failed(e)) => scroller(s, failed("playlist-failed", e, t), lead, pad, trail),
        _ => scroller(s, hero_loading(s, w, t), lead, pad, trail),
    }
}

fn playlist_traits(p: &Playlist) -> lyra_core::AudioTraits {
    let all = !p.tracks.is_empty();
    lyra_core::AudioTraits {
        lossless: all && p.tracks.iter().all(|tr| tr.traits.lossless),
        hi_res_lossless: all && p.tracks.iter().all(|tr| tr.traits.hi_res_lossless),
        atmos: all && p.tracks.iter().all(|tr| tr.traits.atmos),
    }
}

fn hero_loading(s: &Lyra, width: f32, t: Theme) -> El {
    let mid = s
        .hero_match
        .clone()
        .unwrap_or_else(|| "hero-loading".into());
    let stacked = width < 580.0;
    let side = if stacked {
        (width * 0.42).clamp(150.0, 220.0)
    } else {
        (width - 310.0).clamp(160.0, 260.0)
    };
    let bar_w = if stacked {
        width.min(320.0)
    } else {
        (width - side - 28.0).clamp(140.0, 320.0)
    };
    let art = kit::skeleton("sk-art", side, side, 8.0, t)
        .matched(mid)
        .matched_motion(theme::FLIGHT);
    let bars = col()
        .gap(12.0)
        .pt(8.0)
        .child(kit::skeleton("sk-t1", bar_w, 32.0, 6.0, t))
        .child(kit::skeleton(
            "sk-t2",
            (bar_w * 0.6).max(100.0),
            22.0,
            5.0,
            t,
        ))
        .child(kit::skeleton(
            "sk-t3",
            (bar_w * 0.78).max(120.0),
            14.0,
            4.0,
            t,
        ));
    if stacked {
        col()
            .key("hero-loading")
            .w(width)
            .gap(16.0)
            .pt(6.0)
            .items_start()
            .child(art)
            .child(bars)
    } else {
        row()
            .key("hero-loading")
            .w(width)
            .gap(28.0)
            .pt(6.0)
            .items_start()
            .child(art)
            .child(bars)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn album_shelves_hide_when_empty_and_name_the_artist() {
        assert!(album_shelf_titles(&Album::default()).is_empty());
        let album = Album {
            artist: "Neon Tides".into(),
            more_by: vec![Album {
                id: "b".into(),
                title: "After Hours".into(),
                ..Album::default()
            }],
            related: vec![Album {
                id: "r".into(),
                title: "Glass Gardens".into(),
                ..Album::default()
            }],
            other_versions: vec![Album {
                id: "v".into(),
                title: "Midnight Arcade (Deluxe)".into(),
                ..Album::default()
            }],
            ..Album::default()
        };
        assert_eq!(
            album_shelf_titles(&album),
            [
                "More by Neon Tides".to_string(),
                "You Might Also Like".to_string(),
                "Other Versions".to_string(),
            ]
        );
        assert_eq!(more_by_title(""), "More by this artist");
    }
}
