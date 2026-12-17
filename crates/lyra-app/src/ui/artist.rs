//! Artist page, laid out like the Music app: a wide artwork hero, Top Songs beside
//! the latest release, then the discography shelves. Empty shelves are omitted.

use std::collections::HashSet;
use std::sync::Arc;

use lyra_core::{Album, Artist, Track};
use rune::tok::TextStyle;
use rune::{Color, El, ScrollSpec, col, el, row, text};

use crate::app::{Load, Lyra, Page};
use crate::icons;
use crate::queue::Start;
use crate::theme::{self, Theme};
use crate::ui::kit::{self, ItemRef, accent_btn, artwork, ic, rise, section_title};
use crate::ui::pages::{self, failed};
use crate::ui::{BOTTOM_CLEAR, TOP};

const HERO_NAME: TextStyle = TextStyle::new(44.0, 650.0).tracking(-0.9).lh(48.0);
const HERO_NAME_NARROW: TextStyle = TextStyle::new(32.0, 650.0).tracking(-0.6).lh(36.0);
const LATEST_W: f32 = 208.0;

/// Section titles that the page will actually draw, in order.
pub(crate) fn visible_sections(artist: &Artist) -> Vec<&'static str> {
    let mut sections = Vec::new();
    if !artist.top_songs.is_empty() {
        sections.push("Top Songs");
    }
    if artist.latest_release.is_some() {
        sections.push("Latest Release");
    }
    if !studio_albums(artist).is_empty() {
        sections.push("Albums");
    }
    if !artist.singles.is_empty() {
        sections.push("Singles & EPs");
    }
    if !artist.compilations.is_empty() {
        sections.push("Compilations");
    }
    if !artist.appears_on.is_empty() {
        sections.push("Appears On");
    }
    if !artist.playlists.is_empty() {
        sections.push("Artist Playlists");
    }
    if !artist.music_videos.is_empty() {
        sections.push("Music Videos");
    }
    if !artist.similar_artists.is_empty() {
        sections.push("Similar Artists");
    }
    if about_visible(artist) {
        sections.push("About");
    }
    sections
}

pub(crate) fn page(s: &Lyra, id: &str, lead: f32, pad: f32, w: f32, t: Theme) -> El {
    let body = match s.artists.get(id) {
        Some(Load::Ready(artist)) => ready(s, artist, pad, w, t),
        Some(Load::Failed(err)) => failed("artist-failed", err, t).pt(TOP),
        _ => loading(w, t).pt(TOP),
    };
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
                .pl(lead)
                .pb(BOTTOM_CLEAR)
                .child(body),
        )
}

fn ready(s: &Lyra, artist: &Artist, pad: f32, w: f32, t: Theme) -> El {
    let column_w = w + pad * 2.0;
    let mut sections = col().key("artist").w_full().px(pad).pt(28.0).gap(32.0);
    let names = visible_sections(artist);
    let mut index = 0;
    let mut n = 0usize;
    while index < names.len() {
        if names[index] == "Top Songs" || names[index] == "Latest Release" {
            let mut show_songs = false;
            let mut show_latest = false;
            while index < names.len()
                && (names[index] == "Top Songs" || names[index] == "Latest Release")
            {
                show_songs |= names[index] == "Top Songs";
                show_latest |= names[index] == "Latest Release";
                index += 1;
            }
            sections = sections.child(rise(top_block(s, artist, w, show_songs, show_latest, t), n));
            n += 1;
            continue;
        }
        let name = names[index];
        index += 1;
        if let Some(block) = section(s, artist, name, w, t) {
            sections = sections.child(rise(block, n));
            n += 1;
        }
    }
    col()
        .w_full()
        .child(hero(s, artist, column_w, pad, w, t))
        .child(sections)
}

fn hero(s: &Lyra, artist: &Artist, column_w: f32, pad: f32, w: f32, t: Theme) -> El {
    let narrow = w < 700.0;
    let banner_h = if narrow { 300.0 } else { 380.0 };
    let art = artist.banner.as_ref().or(artist.artwork.as_ref());
    let mid = s
        .hero_match
        .clone()
        .unwrap_or_else(|| kit::matched_id("hero", &artist.id));
    let image = artwork(s, art, column_w, banner_h, 0.0, t)
        .key("artist-hero-art")
        .matched(mid)
        .matched_motion(theme::FLIGHT);
    let scrim = el()
        .key("artist-hero-scrim")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .a11y_hidden()
        .linear_gradient(
            std::f32::consts::PI,
            [
                (0.0, Color::BLACK.alpha(0.18)),
                (0.38, Color::BLACK.alpha(0.0)),
                (0.62, Color::BLACK.alpha(0.28)),
                (1.0, Color::BLACK.alpha(0.74)),
            ],
        );
    let name_font = if narrow { HERO_NAME_NARROW } else { HERO_NAME };
    let mut caption = col()
        .key("artist-caption")
        .pin(Some(pad), None, Some(pad), Some(22.0))
        .gap(6.0)
        .child(
            text(artist.name.as_str())
                .font(name_font)
                .color(Color::WHITE)
                .w_full()
                .wrap()
                .max_lines(2),
        )
        .child(
            text(artist.genre.as_deref().unwrap_or("Artist"))
                .font(theme::BODY)
                .color(Color::WHITE.alpha(0.82))
                .w_full()
                .truncate(),
        );
    let more_id = artist.id.clone();
    caption = caption.child(
        kit::icon_btn("artist-more", &icons::MORE, 16.0, Color::WHITE, "More", t).on_press(
            move |s: &mut Lyra, tx: &mut rune::Tx| {
                crate::ui::menu::open(
                    s,
                    tx,
                    crate::ui::menu::MenuTarget::Artist(more_id.clone()),
                    "artist-more".into(),
                );
            },
        ),
    );
    if !artist.top_songs.is_empty() {
        let play = artist.top_songs.clone();
        let shuffle = artist.top_songs.clone();
        caption =
            caption.child(
                row()
                    .key("artist-actions")
                    .w_full()
                    .flex_wrap()
                    .gap(10.0)
                    .pt(8.0)
                    .child(
                        accent_btn("artist-play", Some(&icons::PLAY), "Play", t)
                            .on_press(move |s: &mut Lyra| s.play_tracks(play.clone(), Start::Play)),
                    )
                    .child(shuffle_btn(t).on_press(move |s: &mut Lyra| {
                        s.play_tracks(shuffle.clone(), Start::Shuffle)
                    })),
            );
    }
    el().key("artist-hero")
        .w_full()
        .h(banner_h)
        .clip_rounded(0.0)
        .child(image)
        .child(scrim)
        .child(caption)
}

fn shuffle_btn(t: Theme) -> El {
    row()
        .key("artist-shuffle")
        .h(34.0)
        .px(16.0)
        .gap(7.0)
        .center_y()
        .radius(7.0)
        .fill(Color::WHITE.alpha(0.16))
        .border(t.hair, Color::WHITE.alpha(0.28))
        .role("button")
        .label("Shuffle")
        .focusable(true)
        .hover(Color::WHITE.alpha(0.08))
        .press_scale(0.97)
        .motion(theme::SNAP)
        .child(ic(&icons::SHUFFLE, 14.0, Color::WHITE))
        .child(text("Shuffle").font(theme::BODY_STRONG).color(Color::WHITE))
}

fn top_block(
    s: &Lyra,
    artist: &Artist,
    w: f32,
    show_songs: bool,
    show_latest: bool,
    t: Theme,
) -> El {
    let beside = show_songs && show_latest && w >= 860.0;
    let songs = if show_songs {
        Some(song_list(
            s,
            artist,
            if beside {
                (w - LATEST_W - 28.0).max(200.0)
            } else {
                w
            },
            !beside,
            t,
        ))
    } else {
        None
    };
    let latest = artist
        .latest_release
        .as_deref()
        .filter(|_| show_latest)
        .map(|album| latest_card(s, album, beside, t));
    match (songs, latest, beside) {
        (Some(songs), Some(latest), true) => row()
            .key("artist-top")
            .w_full()
            .gap(28.0)
            .items_start()
            .child(songs)
            .child(latest),
        (Some(songs), Some(latest), false) => col()
            .key("artist-top")
            .w_full()
            .gap(22.0)
            .child(songs)
            .child(latest),
        (Some(songs), None, _) => songs,
        (None, Some(latest), _) => latest,
        (None, None, _) => el(),
    }
}

fn song_list(s: &Lyra, artist: &Artist, width: f32, two_col: bool, t: Theme) -> El {
    let two = two_col && width >= 620.0;
    let all = Arc::new(artist.top_songs.clone());
    let songs: Vec<&Track> = artist
        .top_songs
        .iter()
        .take(if two { 8 } else { 6 })
        .collect();
    let list = if two {
        let half = ((width - 24.0) / 2.0).floor();
        let mut left = col().w(half).min_w(0.0).gap(0.0);
        let mut right = col().w(half).min_w(0.0).gap(0.0);
        for (i, track) in songs.iter().enumerate() {
            let row = song(s, &all, track, i, t);
            if i.is_multiple_of(2) {
                left = left.child(row);
            } else {
                right = right.child(row);
            }
        }
        row().w_full().gap(24.0).child(left).child(right)
    } else {
        let mut single = col().w_full().min_w(0.0).gap(0.0);
        for (i, track) in songs.iter().enumerate() {
            single = single.child(song(s, &all, track, i, t));
        }
        single
    };
    col()
        .key("artist-songs")
        .w(width)
        .min_w(0.0)
        .gap(10.0)
        .child(section_title("Top Songs", t))
        .child(list)
}

fn song(s: &Lyra, all: &Arc<Vec<Track>>, track: &Track, i: usize, t: Theme) -> El {
    let all = Arc::clone(all);
    pages::song_row(
        s,
        track,
        i,
        true,
        None,
        false,
        None,
        t,
        move |s: &mut Lyra| s.play_tracks((*all).clone(), Start::Track(i)),
    )
}

fn latest_card(s: &Lyra, album: &Album, vertical: bool, t: Theme) -> El {
    let id = album.id.clone();
    let mid = kit::matched_id("latest", &album.id);
    let mid_press = mid.clone();
    let open = move |s: &mut Lyra| s.go_from(Page::Album(id.clone()), mid_press.clone());
    let meta = release_line(album);
    if vertical {
        let side = LATEST_W;
        col()
            .key("latest-release")
            .w(side)
            .gap(8.0)
            .role("button")
            .label(album.title.as_str())
            .focusable(true)
            .on_press(open)
            .child(text("Latest Release").font(theme::TINY).color(t.text3))
            .child(cover(s, album, side, side, &mid, t))
            .child(
                text(album.title.as_str())
                    .font(theme::CARD_TITLE)
                    .color(t.text)
                    .w(side)
                    .truncate(),
            )
            .child(
                text(meta)
                    .font(theme::CARD_SUB)
                    .color(t.text2)
                    .w(side)
                    .truncate(),
            )
    } else {
        let side = 96.0;
        row()
            .key("latest-release")
            .w_full()
            .gap(14.0)
            .center_y()
            .role("button")
            .label(album.title.as_str())
            .focusable(true)
            .on_press(open)
            .child(cover(s, album, side, side, &mid, t))
            .child(
                col()
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0)
                    .gap(3.0)
                    .child(text("Latest Release").font(theme::TINY).color(t.text3))
                    .child(
                        text(album.title.as_str())
                            .font(theme::H3)
                            .color(t.text)
                            .w_full()
                            .truncate(),
                    )
                    .child(
                        text(meta)
                            .font(theme::SMALL)
                            .color(t.text2)
                            .w_full()
                            .truncate(),
                    )
                    .child(
                        text(album.artist.as_str())
                            .font(theme::SMALL)
                            .color(t.text3)
                            .w_full()
                            .truncate(),
                    ),
            )
    }
}

fn cover(s: &Lyra, album: &Album, w: f32, h: f32, mid: &str, t: Theme) -> El {
    el().key("latest-art")
        .size(w, h)
        .radius(8.0)
        .shadow(3.0, 12.0, t.shadow_soft)
        .child(
            artwork(s, album.artwork.as_ref(), w, h, 8.0, t)
                .matched(mid.to_string())
                .matched_motion(theme::FLIGHT),
        )
}

fn release_line(album: &Album) -> String {
    let mut parts = Vec::new();
    if let Some(when) = album.release_label() {
        parts.push(when);
    }
    if let Some(genre) = &album.genre {
        parts.push(genre.clone());
    }
    if parts.is_empty() {
        album.artist.clone()
    } else {
        parts.join(" · ")
    }
}

fn section(s: &Lyra, artist: &Artist, name: &str, w: f32, t: Theme) -> Option<El> {
    match name {
        "Albums" => Some(album_ref_shelf(
            s,
            "artist-albums",
            "Albums",
            &studio_albums(artist),
            w,
            t,
        )),
        "Singles & EPs" => Some(album_shelf(
            s,
            "artist-singles",
            name,
            &artist.singles,
            w,
            t,
        )),
        "Compilations" => Some(album_shelf(
            s,
            "artist-compilations",
            name,
            &artist.compilations,
            w,
            t,
        )),
        "Appears On" => Some(album_shelf(
            s,
            "artist-appears",
            name,
            &artist.appears_on,
            w,
            t,
        )),
        "Artist Playlists" => {
            let items: Vec<ItemRef<'_>> = artist.playlists.iter().map(ItemRef::Playlist).collect();
            Some(pages::shelf_refs(
                s,
                "artist-playlists",
                name,
                &items,
                168.0,
                w,
                false,
                0,
                t,
            ))
        }
        "Music Videos" => Some(videos(s, artist, w, t)),
        "Similar Artists" => {
            let items: Vec<ItemRef<'_>> =
                artist.similar_artists.iter().map(ItemRef::Artist).collect();
            Some(pages::shelf_refs(
                s,
                "artist-similar",
                name,
                &items,
                132.0,
                w,
                false,
                0,
                t,
            ))
        }
        "About" => Some(about(artist, t)),
        _ => None,
    }
}

fn album_shelf(s: &Lyra, key: &str, title: &str, albums: &[Album], w: f32, t: Theme) -> El {
    let items: Vec<ItemRef<'_>> = albums.iter().map(ItemRef::Album).collect();
    pages::shelf_refs(s, key, title, &items, 168.0, w, false, 0, t)
}

fn album_ref_shelf(s: &Lyra, key: &str, title: &str, albums: &[&Album], w: f32, t: Theme) -> El {
    let items: Vec<ItemRef<'_>> = albums.iter().copied().map(ItemRef::Album).collect();
    pages::shelf_refs(s, key, title, &items, 168.0, w, false, 0, t)
}

fn studio_albums(artist: &Artist) -> Vec<&Album> {
    let skip: HashSet<&str> = artist
        .singles
        .iter()
        .chain(&artist.compilations)
        .map(|album| album.id.as_str())
        .collect();
    artist
        .albums
        .iter()
        .filter(|album| !album.title.is_empty() && !skip.contains(album.id.as_str()))
        .collect()
}

fn videos(s: &Lyra, artist: &Artist, w: f32, t: Theme) -> El {
    let tile = if w < 560.0 { 210.0 } else { 248.0 };
    let mut strip = row().key("strip").gap(16.0).pt(4.0).pb(8.0).pr(8.0);
    for track in &artist.music_videos {
        strip = strip.child(video_tile(s, track, tile, t));
    }
    col()
        .key("artist-videos")
        .w_full()
        .gap(10.0)
        .child(section_title("Music Videos", t))
        .child(
            el().key("strip-scroll")
                .w_full()
                .scroll_x()
                .scroll_edge_fade(20.0)
                .child(strip),
        )
}

/// Artwork only. The player plays songs, not video, so the tile does not start playback.
fn video_tile(s: &Lyra, track: &Track, w: f32, t: Theme) -> El {
    let h = (w * 9.0 / 16.0).round();
    col()
        .key(format!("video-{}", track.id))
        .w(w)
        .gap(7.0)
        .child(
            el().key("video-art")
                .size(w, h)
                .radius(8.0)
                .clip_rounded(8.0)
                .shadow(3.0, 12.0, t.shadow_soft)
                .child(artwork(s, track.artwork.as_ref(), w, h, 8.0, t))
                .child(
                    el().key("video-mark")
                        .pin(Some(8.0), None, None, Some(8.0))
                        .px(6.0)
                        .py(2.0)
                        .radius(4.0)
                        .fill(Color::BLACK.alpha(0.62))
                        .child(text("Video").font(theme::TINY).color(Color::WHITE)),
                ),
        )
        .child(
            text(track.title.as_str())
                .font(theme::CARD_TITLE)
                .color(t.text)
                .w(w)
                .truncate(),
        )
        .child(
            text(track.artist.as_str())
                .font(theme::CARD_SUB)
                .color(t.text2)
                .w(w)
                .truncate(),
        )
}

fn about(artist: &Artist, t: Theme) -> El {
    let mut card = kit::surface_card("about", t).child(
        text(format!("About {}", artist.name))
            .font(theme::SECTION)
            .color(t.text)
            .w_full()
            .wrap(),
    );
    let facts = about_facts(artist);
    if !facts.is_empty() {
        let mut list = col().key("about-facts").w_full().gap(6.0);
        for (label, value) in &facts {
            list = list.child(
                row()
                    .w_full()
                    .gap(12.0)
                    .child(text(*label).font(theme::SMALL).color(t.text3).w(64.0))
                    .child(
                        text(value.as_str())
                            .font(theme::BODY)
                            .color(t.text)
                            .grow(1.0)
                            .shrink()
                            .min_w(0.0)
                            .wrap(),
                    ),
            );
        }
        card = card.child(list);
    }
    if let Some(bio) = &artist.bio {
        card = card.child(
            text(bio.as_str())
                .font(theme::BODY)
                .color(t.text2)
                .w_full()
                .wrap(),
        );
    }
    card
}

fn about_visible(artist: &Artist) -> bool {
    artist.bio.is_some() || !about_facts(artist).is_empty()
}

fn about_text(value: &Option<String>) -> Option<&str> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn about_facts(artist: &Artist) -> Vec<(&'static str, String)> {
    let mut facts = Vec::new();
    if let Some(born) = about_text(&artist.born_or_formed) {
        let label = if artist.is_group { "Formed" } else { "Born" };
        facts.push((label, born.to_string()));
    }
    if let Some(origin) = about_text(&artist.origin) {
        facts.push(("From", origin.to_string()));
    }
    if let Some(genre) = genre_line(artist) {
        facts.push(("Genre", genre));
    }
    facts
}

fn genre_line(artist: &Artist) -> Option<String> {
    let preferred: Vec<&str> = if artist.genres.is_empty() {
        artist.genre.as_deref().into_iter().collect()
    } else {
        artist
            .genres
            .iter()
            .map(String::as_str)
            .filter(|genre| *genre != "Music")
            .collect()
    };
    let names: Vec<&str> = if preferred.is_empty() {
        artist.genres.iter().map(String::as_str).collect()
    } else {
        preferred
    };
    if names.is_empty() {
        None
    } else {
        Some(names.join(", "))
    }
}

fn loading(w: f32, t: Theme) -> El {
    let h = if w < 700.0 { 240.0 } else { 320.0 };
    col()
        .key("artist-loading")
        .w_full()
        .gap(22.0)
        .child(kit::skeleton("sk-hero", w, h, 0.0, t))
        .child(kit::skeleton("sk-line", 220.0, 18.0, 5.0, t))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(title: &str) -> Album {
        Album {
            id: title.into(),
            title: title.into(),
            ..Album::default()
        }
    }

    #[test]
    fn empty_sections_stay_hidden() {
        let artist = Artist {
            id: "1".into(),
            name: "N".into(),
            ..Artist::default()
        };
        assert!(visible_sections(&artist).is_empty());

        let singles = Artist {
            singles: vec![named("Robot Rock - Single")],
            ..artist.clone()
        };
        assert_eq!(visible_sections(&singles), ["Singles & EPs"]);

        let with_bio = Artist {
            bio: Some("A short note.".into()),
            ..singles
        };
        assert_eq!(visible_sections(&with_bio), ["Singles & EPs", "About"]);
    }

    #[test]
    fn studio_albums_skip_singles_and_compilations() {
        let artist = Artist {
            albums: vec![named("Discovery"), named("Single"), named("Hits")],
            singles: vec![named("Single")],
            compilations: vec![named("Hits")],
            ..Artist::default()
        };
        assert_eq!(
            studio_albums(&artist)
                .into_iter()
                .map(|album| album.title.as_str())
                .collect::<Vec<_>>(),
            vec!["Discovery".to_string()]
        );
        assert_eq!(
            visible_sections(&artist),
            ["Albums", "Singles & EPs", "Compilations"]
        );
    }

    #[test]
    fn about_uses_formed_for_a_group_and_hides_a_blank_hometown() {
        let artist = Artist {
            name: "The Satellites".into(),
            is_group: true,
            born_or_formed: Some("2014".into()),
            origin: Some("  ".into()),
            genres: vec!["Pop".into(), "Music".into()],
            ..Artist::default()
        };
        assert_eq!(
            about_facts(&artist),
            vec![("Formed", "2014".into()), ("Genre", "Pop".into())]
        );
    }

    #[test]
    fn the_rich_mock_artist_shows_every_shelf() {
        use lyra_core::Catalog;
        let artist = lyra_core::mock::MockCatalog::default()
            .artist("artist-2")
            .unwrap();
        assert_eq!(
            visible_sections(&artist),
            [
                "Top Songs",
                "Latest Release",
                "Albums",
                "Singles & EPs",
                "Compilations",
                "Appears On",
                "Artist Playlists",
                "Music Videos",
                "Similar Artists",
                "About",
            ]
        );
    }
}
