//! The "…" menus on songs, albums and playlists, as in Music: Play Next, Play Last,
//! Favourite, Go to Album/Artist, and Move Up/Down in playlists you can reorder. macOS and
//! Windows show the system menu; elsewhere a Liquid Glass menu anchored to the "…" button.

use std::rc::Rc;

use lyra_core::Track;
use rune::{Color, Drag, El, Phase, PopupItem, PopupMenu, Tx, col, el};

use crate::app::downloads::downloadable_song;
use crate::app::{Load, Lyra, Page};
use crate::icons;
use crate::queue::{QueueEdit, Start};
use crate::share;
use crate::theme::Theme;
use crate::ui::kit::{self, ic};

/// What a menu acts on.
#[derive(Clone, Debug, PartialEq)]
pub enum MenuTarget {
    Queue {
        k: usize,
        id: String,
    },
    /// A song; `playlist` is the playlist id and row when it sits in one.
    Track {
        track: Box<Track>,
        playlist: Option<(String, usize)>,
    },
    Album(String),
    Playlist(String),
    /// An artist page. Create Station and Copy Link. Add to Library does not accept artists.
    Artist(String),
    /// The playbar's "…" menu: MiniPlayer toggle and actions for the current song.
    Player,
}

/// The in-app menu while it is open: what it is for and the key of the button it hangs from.
#[derive(Clone, Debug, PartialEq)]
pub struct OpenMenu {
    pub target: MenuTarget,
    pub anchor: String,
}

pub struct QueueDrag {
    pub dy: f32,
    pub from: usize,
    pub to: usize,
    pub id: String,
}

/// A playlist row being dragged by its grip, from row `from` towards row `to`.
#[derive(Clone, Debug, PartialEq)]
pub struct RowDrag {
    pub playlist: String,
    pub from: usize,
    pub to: usize,
}

#[derive(Debug, PartialEq)]
pub enum Line {
    Item {
        id: &'static str,
        title: String,
        enabled: bool,
    },
    Sep,
}

fn item(id: &'static str, title: impl Into<String>) -> Line {
    item_if(id, title, true)
}

fn item_if(id: &'static str, title: impl Into<String>, enabled: bool) -> Line {
    Line::Item {
        id,
        title: title.into(),
        enabled,
    }
}

fn fav_item(s: &Lyra, track: &Track) -> Line {
    item_if(
        "fav",
        if s.is_favorite(track) {
            "Favourited"
        } else {
            "Favourite"
        },
        s.can_favorite(track),
    )
}

fn push_nav_links(s: &Lyra, v: &mut Vec<Line>, track: &Track) {
    let can_album = s.can_open_track_album(track);
    let can_artist = s.can_open_track_artist(track);
    if can_album || can_artist {
        v.push(Line::Sep);
    }
    if can_album {
        v.push(item("album", "Go to Album"));
    }
    if can_artist {
        v.push(item("artist", "Go to Artist"));
    }
}

/// The menu's lines for `target` in the current state.
pub fn lines(s: &Lyra, target: &MenuTarget) -> Vec<Line> {
    let mut lines = match target {
        MenuTarget::Queue { k, .. } => {
            if s.queue.is_track_station() {
                let user_queued = s.queue.station_user_queued();
                let editable = *k < user_queued;
                return vec![
                    item_if("move-up", "Move Up", editable && *k > 0),
                    item_if("move-down", "Move Down", editable && k + 1 < user_queued),
                    item_if("move-next", "Move to Next", editable && *k > 0),
                    item_if(
                        "move-last",
                        "Move to End of Queue",
                        editable && k + 1 < user_queued,
                    ),
                    Line::Sep,
                    item_if("remove", "Remove from Queue", editable),
                ];
            }
            let remaining = s.queue.remaining();
            let (start, end) = if *k < remaining {
                (0, remaining)
            } else {
                (remaining, remaining + s.queue.suggestion_count())
            };
            return vec![
                item_if("move-up", "Move Up", *k > start),
                item_if("move-down", "Move Down", k + 1 < end),
                item_if(
                    "move-next",
                    "Move to Next",
                    *k > 0 || s.queue.remaining() == 0,
                ),
                item_if("move-last", "Move to End of Queue", k + 1 != remaining),
                Line::Sep,
                item("remove", "Remove from Queue"),
            ];
        }
        MenuTarget::Track { track, playlist } => {
            let mut v = Vec::with_capacity(14);
            if track.playable() {
                let queueable = !s.queue.is_live_station();
                v.extend([
                    item_if("next", "Play Next", queueable),
                    item_if("last", "Play Last", queueable),
                    Line::Sep,
                ]);
            }
            v.push(fav_item(s, track));
            if track.playable() {
                v.push(item("station", "Create Station"));
            }
            push_nav_links(s, &mut v, track);
            v.extend([
                Line::Sep,
                item("add", "Add to Playlist"),
                item("info", "Get Info"),
            ]);
            if let Some((pid, i)) = playlist
                && s.can_reorder(pid)
            {
                let n = playlist_len(s, pid);
                v.extend([
                    Line::Sep,
                    item_if("up", "Move Up", *i > 0),
                    item_if("down", "Move Down", i + 1 < n),
                ]);
            }
            push_library_share(
                s,
                &mut v,
                target,
                s.track_in_library(track),
                !track.id.trim().is_empty(),
            );
            v
        }
        MenuTarget::Album(id) => {
            let ready = s.albums.get(id).and_then(Load::ready);
            let queueable = !s.queue.is_live_station();
            let mut v = vec![
                item("play", "Play"),
                item("shuffle", "Shuffle"),
                item_if("next", "Play Next", queueable),
                item_if("last", "Play Last", queueable),
                Line::Sep,
                item("station", "Create Station"),
            ];
            if ready.is_some_and(|a| {
                a.artist_id
                    .as_deref()
                    .is_some_and(|cid| s.can_open_catalog_artist_id(cid))
            }) {
                v.extend([Line::Sep, item("artist", "Go to Artist")]);
            }
            v.extend([Line::Sep, item("add", "Add to Playlist")]);
            push_library_share(
                s,
                &mut v,
                target,
                s.album_id_in_library(id),
                !id.trim().is_empty(),
            );
            v
        }
        MenuTarget::Playlist(id) => {
            let queueable = !s.queue.is_live_station();
            let mut v = vec![
                item("play", "Play"),
                item("shuffle", "Shuffle"),
                item_if("next", "Play Next", queueable),
                item_if("last", "Play Last", queueable),
                Line::Sep,
                item("find-duplicates", "Find Duplicates…"),
            ];
            let library = s
                .playlists
                .get(id)
                .and_then(Load::ready)
                .is_some_and(|p| p.is_library);
            if library {
                v.extend([
                    Line::Sep,
                    item(
                        "pin",
                        if s.is_playlist_pinned(id) {
                            "Unpin Playlist"
                        } else {
                            "Pin Playlist"
                        },
                    ),
                ]);
            }
            if s.has_custom_order(id) {
                v.extend([Line::Sep, item("reset", "Restore Apple Music Order")]);
            }
            push_library_share(
                s,
                &mut v,
                target,
                s.playlist_id_in_library(id),
                !id.trim().is_empty(),
            );
            v
        }
        MenuTarget::Artist(_) => {
            let mut v = vec![item("station", "Create Station")];
            push_library_share(s, &mut v, target, true, false);
            v
        }
        MenuTarget::Player => {
            let mut v = vec![item(
                "miniplayer",
                if s.mini.active {
                    "Exit MiniPlayer"
                } else {
                    "Switch to MiniPlayer"
                },
            )];
            if let Some(track) = &s.now {
                v.extend([
                    item("now-playing", "Full-Screen Now Playing"),
                    Line::Sep,
                    fav_item(s, track),
                ]);
                push_nav_links(s, &mut v, track);
            }
            v
        }
    };
    if !s.be.mock
        && let Some(pin) = crate::app::downloads::pin_for(target)
    {
        let stored = s
            .downloads
            .collections
            .ready()
            .and_then(|items| items.iter().find(|collection| collection.pin == pin));
        let busy = s.downloads.busy();
        let downloading = s
            .downloads
            .active
            .as_ref()
            .is_some_and(|active| active.pin == pin);
        // Whether one that is not loaded yet has any is found out on the click.
        let ready = match target {
            MenuTarget::Track { track, .. } => downloadable_song(track),
            MenuTarget::Album(id) => s
                .albums
                .get(id)
                .and_then(Load::ready)
                .is_none_or(|album| album.tracks.iter().any(downloadable_song)),
            MenuTarget::Playlist(id) => s
                .playlists
                .get(id)
                .and_then(Load::ready)
                .is_none_or(|playlist| playlist.tracks.iter().any(downloadable_song)),
            _ => true,
        };
        if downloading || ready || stored.is_some() {
            lines.push(Line::Sep);
            if downloading {
                lines.push(item_if("download", "Downloading…", false));
            } else if stored.is_some_and(|c| c.complete()) {
                lines.push(item_if("remove-download", "Remove download", !busy));
            } else {
                lines.push(item_if("download", "Download", !busy && ready));
                if stored.is_some() {
                    lines.push(item_if("remove-download", "Remove download", !busy));
                }
            }
        }
    }
    lines
}

/// "Add to Library" only when the resource is not already in the library, and "Copy Link" when
/// others can open it. Apple documents no remove-from-library call.
fn push_library_share(
    s: &Lyra,
    v: &mut Vec<Line>,
    target: &MenuTarget,
    in_library: bool,
    can_add: bool,
) {
    let mut add = Vec::new();
    if can_add && !in_library {
        add.push(item("add-lib", "Add to Library"));
    }
    if share_url(s, target).is_some() {
        add.push(item("share", "Copy Link"));
    }
    if !v.is_empty() && !add.is_empty() {
        v.push(Line::Sep);
    }
    v.append(&mut add);
}

fn playlist_len(s: &Lyra, id: &str) -> usize {
    s.playlists
        .get(id)
        .and_then(Load::ready)
        .map_or(0, |p| p.tracks.len())
}

fn tracks_for(s: &Lyra, target: &MenuTarget) -> Vec<Track> {
    match target {
        MenuTarget::Track { track, .. } => vec![(**track).clone()],
        MenuTarget::Album(id) => s
            .albums
            .get(id)
            .and_then(Load::ready)
            .map(|a| a.tracks.clone())
            .unwrap_or_default(),
        MenuTarget::Playlist(id) => s
            .playlists
            .get(id)
            .and_then(Load::ready)
            .map(|p| p.tracks.clone())
            .unwrap_or_default(),
        MenuTarget::Artist(_) | MenuTarget::Queue { .. } => Vec::new(),
        MenuTarget::Player => s.now.clone().into_iter().collect(),
    }
}

/// Runs `then` with the target's songs, once they are loaded.
fn with_tracks(
    s: &mut Lyra,
    target: &MenuTarget,
    then: impl FnOnce(&mut Lyra, Vec<Track>) + Send + 'static,
) {
    let loaded = target.clone();
    s.once_loaded(target, move |s| {
        let tracks = tracks_for(s, &loaded);
        then(s, tracks);
    });
}

/// Queues the target's songs, unless the queue was replaced or cleared while they loaded.
fn enqueue(s: &mut Lyra, target: &MenuTarget, add: fn(&mut Lyra, Vec<Track>)) {
    let asked = s.queue_seq;
    with_tracks(s, target, move |s, tracks| {
        if s.queue_seq == asked {
            add(s, tracks);
        }
    });
}

/// Carries out the picked line.
pub fn run(s: &mut Lyra, tx: &mut Tx, target: &MenuTarget, id: &str) {
    match (id, target) {
        (action, MenuTarget::Queue { k, id }) => {
            let edit = match action {
                "move-up" => QueueEdit::Up,
                "move-down" => QueueEdit::Down,
                "move-next" => QueueEdit::Next,
                "move-last" => QueueEdit::Last,
                "remove" => QueueEdit::Remove,
                _ => return,
            };
            s.edit_queue(*k, id, edit);
        }
        ("download", target) => {
            let loaded = target.clone();
            s.once_loaded(target, move |s| s.pin_target(&loaded));
        }
        ("remove-download", target) => {
            if let Some(pin) = crate::app::downloads::pin_for(target) {
                s.remove_download(pin);
            }
        }
        ("miniplayer", MenuTarget::Player) => s.toggle_miniplayer(tx),
        ("now-playing", MenuTarget::Player) => {
            if s.mini.active {
                s.set_miniplayer(false, tx);
            }
            s.open_fullscreen();
        }
        ("fav", MenuTarget::Player) => {
            if let Some(tr) = s.now.clone() {
                s.favorite(&tr);
            }
        }
        ("album", MenuTarget::Player) => {
            if let Some(tr) = s.now.clone() {
                s.open_track_album(&tr);
            }
        }
        ("artist", MenuTarget::Player) => {
            if let Some(tr) = s.now.clone() {
                s.open_track_artist(&tr);
            }
        }
        ("next", _) => enqueue(s, target, Lyra::play_next),
        ("last", _) => enqueue(s, target, Lyra::play_last),
        ("play", MenuTarget::Album(a)) => s.play_album(a, Start::Play),
        ("shuffle", MenuTarget::Album(a)) => s.play_album(a, Start::Shuffle),
        ("play", MenuTarget::Playlist(p)) => s.play_playlist(p, Start::Play),
        ("shuffle", MenuTarget::Playlist(p)) => s.play_playlist(p, Start::Shuffle),
        ("fav", MenuTarget::Track { track, .. }) => s.favorite(track),
        ("add-lib", MenuTarget::Track { track, .. }) => s.add_track_to_library(track),
        ("add-lib", MenuTarget::Album(id)) => s.add_album_to_library(id),
        ("add-lib", MenuTarget::Playlist(id)) => s.add_playlist_to_library(id),
        ("share", _) => {
            if let Some(url) = share_url(s, target) {
                tx.copy(url);
                s.show_toast("Link copied");
            }
        }
        ("album", MenuTarget::Track { track, .. }) => {
            let track = (**track).clone();
            s.open_track_album(&track);
        }
        ("artist", MenuTarget::Track { track, .. }) => {
            let track = (**track).clone();
            s.open_track_artist(&track);
        }
        ("info", MenuTarget::Track { track, .. }) => {
            s.open_track_info((**track).clone());
        }
        ("artist", MenuTarget::Album(a)) => {
            if let Some(a) = s
                .albums
                .get(a)
                .and_then(Load::ready)
                .and_then(|a| a.artist_id.as_deref())
                .filter(|cid| s.can_open_catalog_artist_id(cid))
                .map(str::to_string)
            {
                s.go(Page::Artist(a));
            }
        }
        (
            "up" | "down",
            MenuTarget::Track {
                playlist: Some((pid, i)),
                ..
            },
        ) => {
            let to = if id == "up" { i.wrapping_sub(1) } else { i + 1 };
            s.move_playlist_track(pid, *i, to);
        }
        ("station", MenuTarget::Track { track, .. }) => s.create_station_from_song(&track.id),
        ("station", MenuTarget::Album(id)) => s.create_station_from_album(id),
        ("station", MenuTarget::Artist(id)) => s.create_station_from_artist(id),
        ("pin", MenuTarget::Playlist(p)) => s.toggle_playlist_pin(p),
        ("reset", MenuTarget::Playlist(p)) => s.reset_track_order(p),
        ("find-duplicates", MenuTarget::Playlist(p)) => s.open_playlist_duplicates(p),
        ("add", target) => {
            let anchor = s
                .menu
                .as_ref()
                .map(|menu| menu.anchor.clone())
                .unwrap_or_default();
            with_tracks(s, target, |s, tracks| s.open_add_playlist(anchor, tracks));
        }
        ("add-new", target) => with_tracks(s, target, Lyra::open_new_playlist),
        (id, target) if id.starts_with("add:") => {
            let pid = id["add:".len()..].to_string();
            s.menu = None;
            s.add_playlist = None;
            with_tracks(s, target, move |s, tracks| {
                s.add_tracks_to_playlist(&pid, tracks);
            });
        }
        _ => {}
    }
}

/// Opens the menu for `target` under the element keyed `anchor`.
pub fn open(s: &mut Lyra, tx: &mut Tx, target: MenuTarget, anchor: String) {
    // The system draws the menu on macOS and Windows. Tests look at Lyra's own.
    if cfg!(test) || !rune::popup_menu_supported() {
        s.menu = Some(OpenMenu { target, anchor });
        return;
    }
    let mut menu = PopupMenu::new();
    for line in lines(s, &target) {
        menu = match line {
            Line::Sep => menu.separator(),
            Line::Item { id: "add", .. } => {
                menu.submenu("Add to Playlist", add_submenu(s, &target))
            }
            Line::Item { id, title, enabled } => {
                menu.item(PopupItem::new(id, title).enabled(enabled))
            }
        };
    }
    tx.popup_menu(menu, anchor, move |s: &mut Lyra, picked, tx| {
        if let Some(id) = picked {
            run(s, tx, &target, id);
        }
    });
}

fn song_share_url(storefront: &str, track: &Track) -> Option<String> {
    share::song_link(
        storefront,
        &track.id,
        &track.title,
        track.album_id.as_deref(),
        &track.album,
        track.is_music_video,
    )
}

fn share_url(s: &Lyra, target: &MenuTarget) -> Option<String> {
    let storefront = s.settings.creds.storefront.as_str();
    match target {
        MenuTarget::Queue { .. } => None,
        MenuTarget::Track { track, .. } => song_share_url(storefront, track),
        MenuTarget::Player => song_share_url(storefront, s.now.as_ref()?),
        MenuTarget::Album(id) => {
            let title = s
                .albums
                .get(id)
                .and_then(Load::ready)
                .map_or("", |a| a.title.as_str());
            share::album_link(storefront, id, title)
        }
        MenuTarget::Playlist(id) => {
            let title = s
                .playlists
                .get(id)
                .and_then(Load::ready)
                .map_or("", |p| p.title.as_str());
            share::playlist_link(storefront, id, title)
        }
        MenuTarget::Artist(id) => {
            let name = s
                .artists
                .get(id)
                .and_then(Load::ready)
                .map_or("", |a| a.name.as_str());
            share::artist_link(storefront, id, name)
        }
    }
}

/// The round "…" button. `key` must be unique in the window: the menu hangs from it.
pub fn more_button(
    key: String,
    label: &str,
    size: f32,
    target: MenuTarget,
    ink: Color,
    t: Theme,
) -> El {
    more_button_rc(Rc::from(key), label, size, Rc::new(target), ink, t)
}

/// Same as [`more_button`], sharing a pre-allocated key & target to avoid cloning `Track`s per row.
pub fn more_button_rc(
    key: Rc<str>,
    label: &str,
    size: f32,
    target: Rc<MenuTarget>,
    ink: Color,
    t: Theme,
) -> El {
    let anchor = Rc::clone(&key);
    el().key(&*key)
        .size(size, size)
        .radius(size / 2.0)
        .center()
        .hover(t.hover)
        .press(t.press)
        .role("button")
        .label(label)
        .focusable(true)
        .on_press(move |s: &mut Lyra, tx: &mut Tx| {
            open(s, tx, (*target).clone(), anchor.to_string());
        })
        .child(ic(&icons::MORE, size * 0.55, ink))
}

/// The in-app menu, mounted at the window root so no page clips it.
pub fn popover(s: &Lyra, m: &OpenMenu, t: Theme) -> El {
    let target = Rc::new(m.target.clone());
    let mut list = col().key("menu-items").w(236.0).px(5.0).py(5.0);
    for line in lines(s, &m.target) {
        list = list.child(match line {
            Line::Sep => kit::padded_divider(10.0, 4.0, t.sep, t),
            Line::Item { id, title, enabled } => {
                let target = Rc::clone(&target);
                kit::menu_row(
                    &format!("menu-{id}"),
                    &title,
                    enabled,
                    26.0,
                    (id == "add").then_some("›"),
                    t,
                    move |s: &mut Lyra, tx: &mut Tx| {
                        // "Add to Playlist" reads the anchor off the open menu.
                        if id != "add" {
                            s.menu = None;
                        }
                        run(s, tx, &target, id);
                    },
                )
            }
        });
    }
    kit::menu_popover(list, "menu", None, m.anchor.clone(), t, |s| s.menu = None)
}

/// The grip that drags playlist row `i` into a new place (`row_h` tall rows).
pub fn grip(pid: String, i: usize, row_h: f32, t: Theme) -> El {
    el().key(format!("grip-{pid}-{i}"))
        .size(22.0, 26.0)
        .center()
        .group_opacity(0.0, 1.0)
        .role("button")
        .label("Drag to reorder")
        .child(ic(&icons::GRIP, 14.0, t.text3))
        .on_drag(
            move |s: &mut Lyra, d: &mut Drag, _: &mut Tx| match d.phase {
                Phase::Down => {
                    s.row_drag = Some(RowDrag {
                        playlist: pid.clone(),
                        from: i,
                        to: i,
                    });
                }
                Phase::Move => {
                    let last = playlist_len(s, &pid).saturating_sub(1) as f32;
                    if let Some(r) = &mut s.row_drag {
                        r.to = (i as f32 + d.dy / row_h).round().clamp(0.0, last) as usize;
                    }
                }
                Phase::Up => {
                    if let Some(r) = s.row_drag.take()
                        && !d.cancelled()
                    {
                        s.move_playlist_track(&r.playlist, r.from, r.to);
                    }
                }
            },
        )
}

fn add_submenu(s: &Lyra, target: &MenuTarget) -> PopupMenu {
    let count = tracks_for(s, target).len();
    let mut menu = PopupMenu::new().item(PopupItem::new(
        "add-new",
        crate::ui::add_playlist::new_playlist_label(count),
    ));
    let playlist_rows = crate::ui::add_playlist::rows(s);
    if !playlist_rows.is_empty() {
        menu = menu.separator();
    }
    for row in playlist_rows {
        menu = menu.item(PopupItem::new(format!("add:{}", row.id), row.title).enabled(row.enabled));
    }
    menu
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(lines: &[Line]) -> Vec<&'static str> {
        lines
            .iter()
            .filter_map(|l| match l {
                Line::Item { id, .. } => Some(*id),
                Line::Sep => None,
            })
            .collect()
    }

    #[test]
    fn unavailable_song_keeps_info_but_omits_playback_and_download_actions() {
        let mut s = Lyra::new(crate::backend::Backend::mock(), Default::default());
        s.be.mock = false;
        let target = MenuTarget::Track {
            track: Box::new(Track {
                id: "1".into(),
                availability: lyra_core::Availability::Unavailable,
                ..Default::default()
            }),
            playlist: None,
        };
        let actions = ids(&lines(&s, &target));
        assert!(actions.contains(&"info"));
        assert!(
            !actions
                .iter()
                .any(|id| matches!(*id, "play" | "next" | "last" | "station" | "download"))
        );
        assert!(!actions.contains(&"remove-download"));
        s.downloads.collections = Load::Ready(vec![lyra_core::downloads::Collection {
            pin: crate::app::downloads::pin_for(&target).unwrap(),
            title: "Pinned".into(),
            artwork: None,
            tracks: vec![Track {
                id: "1".into(),
                ..Default::default()
            }],
            expected: 1,
        }]);
        let actions = ids(&lines(&s, &target));
        assert!(actions.contains(&"remove-download"));
        assert!(!actions.contains(&"download"));
    }

    #[test]
    fn song_menu_offers_queue_and_navigation() {
        let s = Lyra::new(crate::backend::Backend::mock(), Default::default());
        let track = Track {
            id: "1".into(),
            album_id: Some("a".into()),
            ..Default::default()
        };
        let l = lines(
            &s,
            &MenuTarget::Track {
                track: Box::new(track),
                playlist: None,
            },
        );
        assert_eq!(
            ids(&l),
            [
                "next", "last", "fav", "station", "album", "add", "info", "add-lib", "share",
            ]
        );
        assert!(titles(&l).contains(&"Add to Library".to_string()));
        assert!(titles(&l).contains(&"Copy Link".to_string()));
        assert!(!titles(&l).iter().any(|title| title.contains("Remove")));
    }

    #[test]
    fn library_membership_hides_add_and_only_public_things_are_shared() {
        let mut s = Lyra::new(crate::backend::Backend::mock(), Default::default());
        let saved = Track {
            id: "1".into(),
            album_id: Some("a".into()),
            in_library: true,
            ..Default::default()
        };
        let saved_lines = lines(
            &s,
            &MenuTarget::Track {
                track: Box::new(saved),
                playlist: None,
            },
        );
        assert_eq!(
            ids(&saved_lines),
            [
                "next", "last", "fav", "station", "album", "add", "info", "share"
            ]
        );

        s.albums.insert(
            "a".into(),
            Load::Ready(lyra_core::Album {
                id: "a".into(),
                title: "Midnight Arcade".into(),
                in_library: true,
                artist_id: Some("artist-1".into()),
                ..Default::default()
            }),
        );
        let album = lines(&s, &MenuTarget::Album("a".into()));
        assert!(!ids(&album).contains(&"add-lib"));
        assert!(ids(&album).contains(&"share"));
        assert!(ids(&album).contains(&"artist"));
        assert!(ids(&album).contains(&"station"));

        s.playlists.insert(
            "pl-1".into(),
            Load::Ready(lyra_core::Playlist {
                id: "pl-1".into(),
                is_library: false,
                ..Default::default()
            }),
        );
        assert!(ids(&lines(&s, &MenuTarget::Playlist("pl-1".into()))).contains(&"add-lib"));
        s.playlists.insert(
            "p.mine".into(),
            Load::Ready(lyra_core::Playlist {
                id: "p.mine".into(),
                is_library: true,
                ..Default::default()
            }),
        );
        let owned = lines(&s, &MenuTarget::Playlist("p.mine".into()));
        assert!(!ids(&owned).contains(&"add-lib"));
        assert!(!ids(&owned).contains(&"share"), "nobody else can open it");
        assert!(ids(&owned).contains(&"find-duplicates"));
        assert!(titles(&owned).contains(&"Find Duplicates…".to_string()));

        let artist = lines(&s, &MenuTarget::Artist("artist-2".into()));
        assert_eq!(ids(&artist), ["station", "share"]);
        assert!(
            !titles(&artist)
                .iter()
                .any(|title| title.contains("Library"))
        );
    }

    #[test]
    fn share_links_follow_the_open_resource() {
        let mut s = Lyra::new(crate::backend::Backend::mock(), Default::default());
        s.settings.creds.storefront = "gb".into();
        s.albums.insert(
            "144".into(),
            Load::Ready(lyra_core::Album {
                id: "144".into(),
                title: "Midnight Arcade".into(),
                ..Default::default()
            }),
        );
        assert_eq!(
            share_url(&s, &MenuTarget::Album("144".into())).as_deref(),
            Some("https://music.apple.com/gb/album/midnight-arcade/144")
        );
        let track = Track {
            id: "9".into(),
            title: "Signal".into(),
            album: "Midnight Arcade".into(),
            album_id: Some("144".into()),
            ..Default::default()
        };
        assert_eq!(
            share_url(
                &s,
                &MenuTarget::Track {
                    track: Box::new(track),
                    playlist: None,
                }
            )
            .as_deref(),
            Some("https://music.apple.com/gb/album/midnight-arcade/144?i=9")
        );
        s.artists.insert(
            "159".into(),
            Load::Ready(lyra_core::Artist {
                id: "159".into(),
                name: "Taylor Swift".into(),
                ..Default::default()
            }),
        );
        assert_eq!(
            share_url(&s, &MenuTarget::Artist("159".into())).as_deref(),
            Some("https://music.apple.com/gb/artist/taylor-swift/159")
        );
    }

    fn titles(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .filter_map(|line| match line {
                Line::Item { title, .. } => Some(title.clone()),
                Line::Sep => None,
            })
            .collect()
    }

    #[test]
    fn player_menu_offers_miniplayer_entry() {
        let mut s = Lyra::new(crate::backend::Backend::mock(), Default::default());
        assert_eq!(ids(&lines(&s, &MenuTarget::Player)), ["miniplayer"]);
        s.now = Some(Track {
            id: "1".into(),
            album_id: Some("a".into()),
            artist_id: Some("ar".into()),
            ..Default::default()
        });
        assert_eq!(
            ids(&lines(&s, &MenuTarget::Player)),
            ["miniplayer", "now-playing", "fav", "album", "artist"]
        );
    }

    #[test]
    fn album_menu_offers_add_to_playlist() {
        let mut s = Lyra::new(crate::backend::Backend::mock(), Default::default());
        s.sync = true;
        s.load_album("album-0");
        let l = lines(&s, &MenuTarget::Album("album-0".into()));
        assert!(ids(&l).contains(&"add"));
        assert_eq!(
            crate::ui::add_playlist::new_playlist_label(
                tracks_for(&s, &MenuTarget::Album("album-0".into())).len()
            ),
            "Add to New Playlist…"
        );
    }

    fn enabled(lines: &[Line], target_id: &str) -> bool {
        lines
            .iter()
            .find_map(|line| match line {
                Line::Item { id, enabled, .. } if *id == target_id => Some(*enabled),
                _ => None,
            })
            .expect("menu item should exist")
    }

    #[test]
    fn play_next_loads_an_album_or_playlist_that_was_never_opened() {
        let mut s = Lyra::new(crate::backend::Backend::mock(), Default::default());
        s.sync = true;
        s.play_album("album-0", Start::Play);
        let playlist = s.be.catalog.library_playlists().unwrap()[0].id.clone();
        for target in [
            MenuTarget::Album("album-1".into()),
            MenuTarget::Playlist(playlist),
        ] {
            assert!(tracks_for(&s, &target).is_empty());
            let before = s.queue.upcoming(1000).len();
            enqueue(&mut s, &target, Lyra::play_next);
            assert!(
                s.queue.upcoming(1000).len() > before,
                "{target:?} was not queued"
            );
        }
    }

    /// Puts an album back to loading and returns it.
    fn loading_album(s: &mut Lyra, id: &str) -> lyra_core::Album {
        s.load_album(id);
        match s.albums.insert(id.into(), Load::Loading) {
            Some(Load::Ready(album)) => album,
            _ => panic!("{id} did not load"),
        }
    }

    fn finish_loading(s: &mut Lyra, album: lyra_core::Album) {
        s.albums.insert(album.id.clone(), Load::Ready(album));
        s.resume_pending_play();
    }

    #[test]
    fn songs_queued_while_loading_stay_out_of_a_cleared_or_replaced_queue() {
        let mut s = Lyra::new(crate::backend::Backend::mock(), Default::default());
        s.sync = true;
        let target = MenuTarget::Album("album-1".into());

        // Shuffle after Play Next on the same album: the album plays once, shuffled.
        let album = loading_album(&mut s, "album-1");
        let songs = album.tracks.iter().filter(|t| t.playable()).count();
        enqueue(&mut s, &target, Lyra::play_next);
        s.play_album("album-1", Start::Shuffle);
        finish_loading(&mut s, album);
        assert!(s.queue.shuffle());
        assert_eq!(s.queue.remaining(), songs - 1);

        // Clear Queue after Play Next.
        let album = loading_album(&mut s, "album-1");
        enqueue(&mut s, &target, Lyra::play_next);
        s.clear_queue();
        finish_loading(&mut s, album);
        assert_eq!(s.queue.remaining(), 0);
    }

    #[test]
    fn songs_queued_behind_a_loading_album_play_after_it_starts() {
        let mut s = Lyra::new(crate::backend::Backend::mock(), Default::default());
        s.sync = true;
        let first = loading_album(&mut s, "album-0");
        let next = loading_album(&mut s, "album-1");
        let (first_song, next_song) = (first.tracks[0].id.clone(), next.tracks[0].id.clone());
        s.play_album("album-0", Start::Track(0));
        enqueue(
            &mut s,
            &MenuTarget::Album("album-1".into()),
            Lyra::play_next,
        );
        finish_loading(&mut s, next);
        finish_loading(&mut s, first);
        assert_eq!(s.queue.current().unwrap().id, first_song);
        assert_eq!(s.queue.upcoming(1)[0].id, next_song);
    }

    #[test]
    fn play_next_and_play_last_enabled_on_track_station_and_disabled_on_live_station() {
        let mut s = Lyra::new(crate::backend::Backend::mock(), Default::default());
        s.sync = true;
        s.load_album("album-0");
        let track_target = MenuTarget::Track {
            track: Box::new(Track {
                id: "1".into(),
                ..Default::default()
            }),
            playlist: None,
        };
        let album_target = MenuTarget::Album("album-0".into());
        let playlist_target = MenuTarget::Playlist("pl-0".into());

        // Track station: Play Next and Play Last are enabled for tracks, albums, and playlists.
        s.play_station("ra.pop");
        assert!(s.queue.is_track_station());
        for target in [&track_target, &album_target, &playlist_target] {
            let menu_lines = lines(&s, target);
            assert!(enabled(&menu_lines, "next"));
            assert!(enabled(&menu_lines, "last"));
        }

        // Live stream station: Play Next and Play Last are disabled for tracks, albums, and playlists.
        s.queue.set_station(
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
        assert!(s.queue.is_live_station());
        for target in [&track_target, &album_target, &playlist_target] {
            let menu_lines = lines(&s, target);
            assert!(!enabled(&menu_lines, "next"));
            assert!(!enabled(&menu_lines, "last"));
        }
    }
}
