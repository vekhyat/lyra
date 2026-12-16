//! Catalog, library, favorites, lyrics, and artwork loading.

use std::collections::{HashMap, HashSet, VecDeque};

use lyra_core::{Album, Artist, LibraryAdd, Lyrics, Playlist, RadioHome, Shelf, Track};

use super::{LibTab, Load, Lyra, Page, apply_track_order, startup};
use crate::sort::{AlbumSort, ArtistSort, SongSort};

const PAGE_CACHE: usize = 24;

/// Loading and Ready are kept. Idle and Failed run again the next time the page is opened,
/// so a dropped connection is not stuck until the process restarts.
fn load_kept<T>(load: &Load<T>) -> bool {
    matches!(load, Load::Loading | Load::Ready(_))
}

/// Lyrics kept in memory. Each transcript is the full TTML document, so this is capped.
const LYRIC_CAP: usize = 32;

fn library_mark(kind: LibraryAdd, id: &str) -> String {
    let prefix = match kind {
        LibraryAdd::Song => "song",
        LibraryAdd::Album => "album",
        LibraryAdd::Playlist => "playlist",
        LibraryAdd::MusicVideo => "music-video",
    };
    format!("{prefix}:{}", id.trim())
}

fn touch_lru<T>(
    map: &mut HashMap<String, Load<T>>,
    order: &mut VecDeque<String>,
    id: &str,
    protected: &HashSet<String>,
) {
    order.retain(|key| key != id);
    order.push_back(id.to_string());
    let mut spun = 0;
    while order.len() > PAGE_CACHE && spun <= order.len() {
        spun += 1;
        let Some(old) = order.pop_front() else {
            break;
        };
        if protected.contains(&old) {
            order.push_back(old);
            if order.iter().all(|key| protected.contains(key)) {
                break;
            }
            continue;
        }
        map.remove(&old);
    }
}

impl Lyra {
    pub(super) fn catalog_load<T>(&mut self, r: lyra_core::Result<T>) -> Load<T> {
        if let Err(err) = &r {
            self.note_session_error(err);
        }
        Load::from(r)
    }

    fn touch_album(&mut self, id: &str) {
        let protected = self.protected_page_ids();
        touch_lru(&mut self.albums, &mut self.album_lru, id, &protected);
    }

    fn touch_playlist(&mut self, id: &str) {
        let protected = self.protected_page_ids();
        touch_lru(&mut self.playlists, &mut self.playlist_lru, id, &protected);
    }

    fn touch_artist(&mut self, id: &str) {
        let protected = self.protected_page_ids();
        touch_lru(&mut self.artists, &mut self.artist_lru, id, &protected);
    }

    fn touch_genre(&mut self, id: &str) {
        let protected = self.protected_page_ids();
        touch_lru(&mut self.genre_pages, &mut self.genre_lru, id, &protected);
    }

    fn touch_lib_artist(&mut self, id: &str) {
        let mut protected = self.protected_page_ids();
        if let Some(selected) = &self.library_artist_id {
            protected.insert(selected.clone());
        }
        touch_lru(
            &mut self.lib_artist_detail,
            &mut self.lib_artist_lru,
            id,
            &protected,
        );
    }

    fn protected_page_ids(&self) -> HashSet<String> {
        let mut ids = HashSet::new();
        for page in self.back.iter().chain(std::iter::once(&self.page)) {
            if let Page::Album(id) | Page::Playlist(id) | Page::Artist(id) | Page::Genre(id) = page
            {
                ids.insert(id.clone());
            }
        }
        ids
    }

    /// Re-runs the load for the page that failed. Failed slots are not kept, so this
    /// is also what a later visit would do.
    pub fn retry_load(&mut self) {
        match self.page.clone() {
            Page::Home => {
                self.home = Load::Idle;
                self.load_home();
            }
            Page::Search => {
                self.results = Load::Idle;
                self.search_now(true);
            }
            Page::Library(LibTab::Recent) => {
                self.recent = Load::Idle;
                self.load_recent();
            }
            Page::Library(LibTab::Albums) => {
                self.lib_albums = Load::Idle;
                self.load_library_albums();
            }
            Page::Library(LibTab::Songs) => {
                self.lib_songs = Load::Idle;
                self.load_library_songs();
            }
            Page::Library(LibTab::Downloaded) => {
                self.downloads.collections = Load::Idle;
                self.load_downloads();
            }
            Page::Library(LibTab::Playlists) => {
                self.lib_playlists = Load::Idle;
                self.load_library_playlists();
            }
            Page::Library(LibTab::Artists) => {
                self.lib_artists = Load::Idle;
                self.load_library_artists();
            }
            Page::Library(LibTab::MadeForYou) => {
                self.made_for_you = Load::Idle;
                self.load_made_for_you();
            }
            Page::Album(id) => {
                self.albums.insert(id.clone(), Load::Idle);
                self.load_album(&id);
            }
            Page::Playlist(id) => {
                self.playlists.insert(id.clone(), Load::Idle);
                self.load_playlist(&id);
            }
            Page::Artist(id) => {
                self.artists.insert(id.clone(), Load::Idle);
                self.load_artist(&id);
            }
            Page::Settings => {
                self.settings.lossless = Load::Idle;
                self.refresh_lossless();
            }
            Page::Radio => {
                self.radio = Load::Idle;
                self.load_radio();
            }
            Page::Browse => {
                self.browse = Load::Idle;
                self.load_browse();
            }
            Page::Genre(id) => {
                self.genre_pages.insert(id.clone(), Load::Idle);
                self.load_genre(&id);
            }
        }
    }

    /// Whether this session has marked the track's catalog id as a favourite.
    ///
    /// Cloud state cannot be read: Apple documents no favorites GET. A song favorited
    /// only in Apple Music, and not toggled here, reports false.
    pub fn is_favorite(&self, track: &Track) -> bool {
        let id = track.id.trim();
        !id.is_empty() && self.favorites.contains(id)
    }

    /// Flips the favourite mark immediately, then syncs `POST /v1/me/favorites` off the
    /// UI thread. A failed call (including unfavorite, which the public API does not
    /// document) puts the mark back.
    pub fn toggle_favorite(&mut self, track: &Track) {
        let id = track.id.trim();
        if id.is_empty() {
            return;
        }
        let id = id.to_string();
        let favorite = !self.favorites.contains(&id);
        let epoch = {
            let n = self.favorite_gen.entry(id.clone()).or_default();
            *n = n.wrapping_add(1);
            *n
        };
        self.note_favorite(&id, favorite);
        if !self.sync && self.handle.is_none() {
            self.note_favorite(&id, !favorite);
            log::warn!("could not sync favourite: no ui handle");
            return;
        }
        self.spawn(
            "favorite",
            {
                let id = id.clone();
                move |be| match be.set_favorite_song(&id, favorite) {
                    Ok(()) => Ok(()),
                    Err(err) => Err(err.to_string()),
                }
            },
            move |s, result| s.finish_favorite(&id, epoch, favorite, result),
        );
    }

    fn finish_favorite(
        &mut self,
        id: &str,
        epoch: u64,
        favorite: bool,
        result: Result<(), String>,
    ) -> bool {
        if let Err(err) = result {
            self.note_session_text(&err);
            log::warn!("could not sync favourite: {err}");
            if self.favorite_gen.get(id).copied() == Some(epoch) {
                self.note_favorite(id, !favorite);
            }
        }
        true
    }

    fn note_favorite(&mut self, id: &str, favorite: bool) {
        if favorite {
            self.favorites.insert(id.to_string());
        } else {
            self.favorites.remove(id);
        }
    }

    pub fn track_in_library(&self, track: &Track) -> bool {
        let id = track.id.trim();
        if id.is_empty() {
            return false;
        }
        let kind = if track.is_music_video {
            LibraryAdd::MusicVideo
        } else {
            LibraryAdd::Song
        };
        track.in_library || self.library_added.contains(&library_mark(kind, id))
    }

    pub fn album_in_library(&self, album: &Album) -> bool {
        album.in_library || self.album_id_in_library(&album.id)
    }

    pub fn album_id_in_library(&self, id: &str) -> bool {
        let id = id.trim();
        if id.is_empty() {
            return false;
        }
        self.library_added
            .contains(&library_mark(LibraryAdd::Album, id))
            || self
                .albums
                .get(id)
                .and_then(Load::ready)
                .is_some_and(|album| album.in_library)
    }

    pub fn playlist_in_library(&self, playlist: &Playlist) -> bool {
        playlist.is_library || playlist.in_library || self.playlist_id_in_library(&playlist.id)
    }

    pub fn playlist_id_in_library(&self, id: &str) -> bool {
        let id = id.trim();
        if id.is_empty() {
            return false;
        }
        id.starts_with("p.")
            || self
                .library_added
                .contains(&library_mark(LibraryAdd::Playlist, id))
            || self
                .playlists
                .get(id)
                .and_then(Load::ready)
                .is_some_and(|playlist| playlist.is_library || playlist.in_library)
    }

    pub fn add_track_to_library(&mut self, track: &Track) {
        if self.track_in_library(track) {
            return;
        }
        let kind = if track.is_music_video {
            LibraryAdd::MusicVideo
        } else {
            LibraryAdd::Song
        };
        self.add_library(kind, &track.id, Vec::new());
    }

    pub fn add_album_to_library(&mut self, id: &str) {
        let tracks = self
            .albums
            .get(id)
            .and_then(Load::ready)
            .map(|album| {
                album
                    .tracks
                    .iter()
                    .filter(|track| !track.id.trim().is_empty())
                    .map(|track| {
                        let kind = if track.is_music_video {
                            LibraryAdd::MusicVideo
                        } else {
                            LibraryAdd::Song
                        };
                        (kind, track.id.clone())
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.add_library(LibraryAdd::Album, id, tracks);
    }

    pub fn add_playlist_to_library(&mut self, id: &str) {
        self.add_library(LibraryAdd::Playlist, id, Vec::new());
    }

    /// Marks the resource immediately, then posts `POST /v1/me/library`. A failed
    /// call removes only the marks this attempt added. Success reloads Recently
    /// Added and the matching library list.
    fn add_library(&mut self, kind: LibraryAdd, id: &str, extra: Vec<(LibraryAdd, String)>) {
        let id = id.trim();
        if id.is_empty() || self.already_in_library(kind, id) {
            return;
        }
        let mut fresh = Vec::new();
        if self.library_added.insert(library_mark(kind, id)) {
            fresh.push((kind, id.to_string()));
        }
        for (extra_kind, extra_id) in extra {
            let extra_id = extra_id.trim();
            if extra_id.is_empty() {
                continue;
            }
            if self
                .library_added
                .insert(library_mark(extra_kind, extra_id))
            {
                fresh.push((extra_kind, extra_id.to_string()));
            }
        }
        if fresh.is_empty() {
            return;
        }
        if !self.sync && self.handle.is_none() {
            self.revert_library(&fresh);
            log::warn!("could not add to library: no ui handle");
            return;
        }
        let primary = id.to_string();
        self.spawn(
            "library-add",
            {
                let primary = primary.clone();
                move |be| match be.add_to_library(kind, &primary) {
                    Ok(()) => Ok(()),
                    Err(err) => Err(err.to_string()),
                }
            },
            move |s, result| {
                if let Err(err) = result {
                    log::warn!("could not add to library: {err}");
                    if s.library_added.contains(&library_mark(kind, &primary)) {
                        s.revert_library(&fresh);
                    }
                } else {
                    s.refresh_library_lists(kind);
                }
                true
            },
        );
    }

    fn already_in_library(&self, kind: LibraryAdd, id: &str) -> bool {
        match kind {
            LibraryAdd::Song => self.track_in_library(&Track {
                id: id.into(),
                ..Track::default()
            }),
            LibraryAdd::MusicVideo => self.track_in_library(&Track {
                id: id.into(),
                is_music_video: true,
                ..Track::default()
            }),
            LibraryAdd::Album => self.album_id_in_library(id),
            LibraryAdd::Playlist => self.playlist_id_in_library(id),
        }
    }

    fn revert_library(&mut self, marks: &[(LibraryAdd, String)]) {
        for (kind, id) in marks {
            self.library_added.remove(&library_mark(*kind, id));
        }
    }

    fn refresh_library_lists(&mut self, kind: LibraryAdd) {
        self.library_epoch = self.library_epoch.wrapping_add(1);
        self.recent = Load::Idle;
        self.load_recent();
        match kind {
            LibraryAdd::Song | LibraryAdd::MusicVideo => {
                self.lib_songs = Load::Idle;
                self.load_library_songs();
            }
            LibraryAdd::Album => {
                self.lib_albums = Load::Idle;
                self.load_library_albums();
                self.lib_songs = Load::Idle;
                self.load_library_songs();
            }
            LibraryAdd::Playlist => {
                self.lib_playlists = Load::Idle;
                self.load_library_playlists();
            }
        }
    }

    /// Starts whatever the page needs.
    pub fn ensure_page(&mut self, page: &Page) {
        match page {
            Page::Home => self.load_home(),
            Page::Browse => self.load_browse(),
            Page::Radio => self.load_radio(),
            Page::Search => self.load_genres(),
            Page::Genre(id) => self.load_genre(id),
            Page::Library(LibTab::Recent) => self.load_recent(),
            Page::Library(LibTab::Artists) => self.load_library_artists(),
            Page::Library(LibTab::Albums) => self.load_library_albums(),
            Page::Library(LibTab::Songs) => self.load_library_songs(),
            Page::Library(LibTab::MadeForYou) => self.load_made_for_you(),
            Page::Library(LibTab::Playlists) => self.load_library_playlists(),
            Page::Library(LibTab::Downloaded) => self.load_downloads(),
            Page::Album(id) => self.load_album(id),
            Page::Playlist(id) => self.load_playlist(id),
            Page::Artist(id) => self.load_artist(id),
            Page::Settings => {
                self.refresh_media_cache();
                self.refresh_lossless();
                if !self.sync || self.be.mock {
                    self.refresh_output_devices();
                }
            }
        }
    }

    // ── Loads ───────────────────────────────────────────────────────────────

    pub fn load_home(&mut self) {
        if !startup::begin(&mut self.home, self.startup.force_refresh) {
            return;
        }
        let ticket = self.startup.ticket("home");
        let epoch = self.catalog_gen;
        self.spawn(
            "home",
            move |be| startup::remember(ticket, be.catalog.home()),
            move |s, r| s.finish_home(epoch, r),
        );
    }

    fn finish_home(&mut self, epoch: u64, r: lyra_core::Result<Vec<Shelf>>) -> bool {
        if epoch != self.catalog_gen {
            return false;
        }
        if let Ok(shelves) = &r {
            for item in shelves.iter().flat_map(|sh| sh.items.iter()) {
                self.want_art(item.artwork(), crate::art::SMALL);
            }
        }
        let success = r.is_ok();
        let next = self.catalog_load(r);
        if success || self.home.ready().is_none() {
            self.home = next;
        }
        true
    }

    pub fn load_radio(&mut self) {
        if load_kept(&self.radio) {
            return;
        }
        self.radio = Load::Loading;
        self.spawn(
            "radio",
            |be| be.catalog.radio(),
            |s, result| {
                if let Ok(home) = &result {
                    s.prefetch_radio_art(home);
                }
                s.radio = Load::from(result);
                true
            },
        );
    }

    fn prefetch_radio_art(&mut self, home: &RadioHome) {
        let stations = home
            .live
            .iter()
            .chain(home.personal.iter())
            .chain(home.recent.iter());
        for station in stations {
            self.want_art(station.artwork.as_ref(), crate::art::SMALL);
        }
        for genre in &home.genres {
            for station in &genre.stations {
                self.want_art(station.artwork.as_ref(), crate::art::SMALL);
            }
        }
    }

    pub fn load_browse(&mut self) {
        if load_kept(&self.browse) {
            return;
        }
        self.browse = Load::Loading;
        self.spawn(
            "browse",
            |be| be.catalog.browse(),
            |s, r| {
                if let Ok(page) = &r {
                    for item in page.charts.iter().flat_map(|shelf| shelf.items.iter()) {
                        s.want_art(item.artwork(), crate::art::SMALL);
                    }
                    if !matches!(s.genres, Load::Ready(_)) {
                        s.genres = Load::Ready(page.genres.clone());
                    }
                }
                s.browse = s.catalog_load(r);
                true
            },
        );
    }

    pub fn load_genres(&mut self) {
        if load_kept(&self.genres) {
            return;
        }
        self.genres = Load::Loading;
        self.spawn(
            "genres",
            |be| be.catalog.genres(),
            |s, r| {
                s.genres = s.catalog_load(r);
                true
            },
        );
    }

    pub fn load_genre(&mut self, id: &str) {
        self.touch_genre(id);
        if self
            .genre_pages
            .get(id)
            .is_some_and(|load| !matches!(load, Load::Failed(_)))
        {
            return;
        }
        self.genre_pages.insert(id.into(), Load::Loading);
        let key = id.to_string();
        self.spawn(
            "genre",
            move |be| (key.clone(), be.catalog.genre(&key)),
            |s, (id, r)| {
                if let Ok(detail) = &r {
                    for item in detail.shelves.iter().flat_map(|shelf| shelf.items.iter()) {
                        s.want_art(item.artwork(), crate::art::SMALL);
                    }
                }
                let load = s.catalog_load(r);
                s.genre_pages.insert(id.clone(), load);
                s.touch_genre(&id);
                true
            },
        );
    }

    pub fn load_album(&mut self, id: &str) {
        self.touch_album(id);
        if self.albums.get(id).is_some_and(load_kept) {
            return;
        }
        self.albums.insert(id.into(), Load::Loading);
        let key = id.to_string();
        let epoch = self.catalog_gen;
        self.spawn(
            "album",
            move |be| (key.clone(), be.catalog.album(&key)),
            move |s, (id, r)| s.finish_album(epoch, id, r),
        );
    }

    fn finish_album(&mut self, epoch: u64, id: String, r: lyra_core::Result<Album>) -> bool {
        if epoch != self.catalog_gen {
            return false;
        }
        if let Ok(a) = &r {
            self.want_art(a.artwork.as_ref(), crate::art::LARGE);
            for extra in a.more_by.iter().chain(&a.related).chain(&a.other_versions) {
                self.want_art(extra.artwork.as_ref(), crate::art::SMALL);
            }
        }
        let load = self.catalog_load(r);
        self.albums.insert(id.clone(), load);
        self.touch_album(&id);
        self.resume_pending_play();
        true
    }

    pub fn load_playlist(&mut self, id: &str) {
        self.touch_playlist(id);
        if self.playlists.get(id).is_some_and(load_kept) {
            return;
        }
        self.playlists.insert(id.into(), Load::Loading);
        let key = id.to_string();
        let epoch = self.catalog_gen;
        self.spawn(
            "playlist",
            move |be| (key.clone(), be.catalog.playlist(&key)),
            move |s, (id, r)| s.finish_playlist(epoch, id, r),
        );
    }

    fn finish_playlist(
        &mut self,
        epoch: u64,
        id: String,
        mut r: lyra_core::Result<Playlist>,
    ) -> bool {
        if epoch != self.catalog_gen {
            return false;
        }
        if let (Ok(p), Some(order)) = (&mut r, self.track_order.get(&id)) {
            p.tracks = apply_track_order(std::mem::take(&mut p.tracks), order);
        }
        if let Ok(p) = &r {
            self.want_art(p.artwork.as_ref(), crate::art::LARGE);
            for t in p.tracks.iter().take(20) {
                self.want_art(t.artwork.as_ref(), crate::art::SMALL);
            }
        }
        let load = self.catalog_load(r);
        self.playlists.insert(id.clone(), load);
        self.touch_playlist(&id);
        self.resume_pending_play();
        true
    }

    pub fn load_artist(&mut self, id: &str) {
        self.touch_artist(id);
        if self.artists.get(id).is_some_and(load_kept) {
            return;
        }
        self.artists.insert(id.into(), Load::Loading);
        let key = id.to_string();
        let epoch = self.catalog_gen;
        self.spawn(
            "artist",
            move |be| (key.clone(), be.catalog.artist(&key)),
            move |s, (id, r)| s.finish_artist(epoch, id, r),
        );
    }

    fn finish_artist(&mut self, epoch: u64, id: String, r: lyra_core::Result<Artist>) -> bool {
        if epoch != self.catalog_gen {
            return false;
        }
        if let Ok(a) = &r {
            self.want_art(a.banner.as_ref().or(a.artwork.as_ref()), crate::art::LARGE);
            self.want_art(a.artwork.as_ref(), crate::art::LARGE);
            for song in &a.top_songs {
                self.want_art(song.artwork.as_ref(), crate::art::SMALL);
            }
            for al in a
                .albums
                .iter()
                .chain(a.latest_release.as_deref())
                .chain(&a.singles)
                .chain(&a.compilations)
                .chain(&a.appears_on)
            {
                self.want_art(al.artwork.as_ref(), crate::art::SMALL);
            }
            for pl in &a.playlists {
                self.want_art(pl.artwork.as_ref(), crate::art::SMALL);
            }
            for video in &a.music_videos {
                self.want_art(video.artwork.as_ref(), crate::art::SMALL);
            }
            for similar in &a.similar_artists {
                self.want_art(similar.artwork.as_ref(), crate::art::SMALL);
            }
        }
        let load = self.catalog_load(r);
        self.artists.insert(id.clone(), load);
        self.touch_artist(&id);
        true
    }

    pub fn load_library_albums(&mut self) {
        if !startup::begin(&mut self.lib_albums, self.startup.force_refresh) {
            return;
        }
        let ticket = self.startup.ticket("albums");
        let catalog_epoch = self.catalog_gen;
        let library_epoch = self.library_epoch;
        self.spawn(
            "library albums",
            move |be| startup::remember(ticket, be.catalog.library_albums()),
            move |s, r| {
                if catalog_epoch != s.catalog_gen || library_epoch != s.library_epoch {
                    return false;
                }
                if let Ok(list) = &r {
                    for a in list {
                        s.want_art(a.artwork.as_ref(), crate::art::SMALL);
                    }
                }
                s.lib_view_cache.get_mut().clear();
                let success = r.is_ok();
                let next = s.catalog_load(r);
                if success || s.lib_albums.ready().is_none() {
                    s.lib_albums = next;
                }
                true
            },
        );
    }

    pub fn load_library_songs(&mut self) {
        if !startup::begin(&mut self.lib_songs, self.startup.force_refresh) {
            return;
        }
        let ticket = self.startup.ticket("songs");
        let catalog_epoch = self.catalog_gen;
        let library_epoch = self.library_epoch;
        self.spawn(
            "library songs",
            move |be| startup::remember(ticket, be.catalog.library_songs(0)),
            move |s, r| {
                if catalog_epoch != s.catalog_gen || library_epoch != s.library_epoch {
                    return false;
                }
                if let Ok(songs) = &r {
                    for song in songs.iter().take(20) {
                        s.want_art(song.artwork.as_ref(), crate::art::SMALL);
                    }
                }
                s.lib_view_cache.get_mut().clear();
                let success = r.is_ok();
                let next = s.catalog_load(r);
                if success || s.lib_songs.ready().is_none() {
                    s.lib_songs = next;
                }
                true
            },
        );
    }

    pub fn load_library_playlists(&mut self) {
        if !startup::begin(&mut self.lib_playlists, self.startup.force_refresh) {
            return;
        }
        let ticket = self.startup.ticket("playlists");
        let catalog_epoch = self.catalog_gen;
        let library_epoch = self.library_epoch;
        self.spawn(
            "library playlists",
            move |be| startup::remember(ticket, be.catalog.library_playlists()),
            move |s, r| {
                if catalog_epoch != s.catalog_gen || library_epoch != s.library_epoch {
                    return false;
                }
                if r.is_ok() || s.lib_playlists.ready().is_none() {
                    s.store_library_playlists(r);
                } else if let Err(error) = &r {
                    s.note_session_error(error);
                }
                true
            },
        );
    }

    pub fn load_recent(&mut self) {
        if !startup::begin(&mut self.recent, self.startup.force_refresh) {
            return;
        }
        let ticket = self.startup.ticket("recent");
        let catalog_epoch = self.catalog_gen;
        let library_epoch = self.library_epoch;
        self.spawn(
            "recently added",
            move |be| startup::remember(ticket, be.catalog.recently_added()),
            move |s, r| {
                if catalog_epoch != s.catalog_gen || library_epoch != s.library_epoch {
                    return false;
                }
                if let Ok(list) = &r {
                    for i in list {
                        s.want_art(i.artwork(), crate::art::SMALL);
                    }
                }
                let success = r.is_ok();
                let next = s.catalog_load(r);
                if success || s.recent.ready().is_none() {
                    s.recent = next;
                }
                true
            },
        );
    }

    pub fn load_library_artists(&mut self) {
        if !startup::begin(&mut self.lib_artists, self.startup.force_refresh) {
            return;
        }
        let ticket = self.startup.ticket("artists");
        let epoch = self.catalog_gen;
        self.spawn(
            "library artists",
            move |be| startup::remember(ticket, be.catalog.library_artists()),
            move |s, r| {
                if epoch != s.catalog_gen {
                    return false;
                }
                if let Ok(list) = &r {
                    for artist in list {
                        s.want_art(artist.artwork.as_ref(), crate::art::SMALL);
                    }
                }
                s.lib_view_cache.get_mut().clear();
                let success = r.is_ok();
                let next = s.catalog_load(r);
                if success || s.lib_artists.ready().is_none() {
                    s.lib_artists = next;
                }
                let pick = if s.library_artist_id.is_none() {
                    s.lib_artists.ready().and_then(|list| {
                        let mut artists = list.clone();
                        crate::sort::sort_artists(
                            &mut artists,
                            s.library_sort.artists,
                            s.library_sort.artists_desc,
                        );
                        artists.into_iter().next().map(|artist| artist.id)
                    })
                } else {
                    None
                };
                if let Some(id) = pick {
                    s.select_library_artist(&id);
                }
                true
            },
        );
    }

    pub fn select_library_artist(&mut self, id: &str) {
        self.library_artist_id = Some(id.to_string());
        self.load_library_artist(id);
    }

    pub fn load_library_artist(&mut self, id: &str) {
        self.touch_lib_artist(id);
        if self
            .lib_artist_detail
            .get(id)
            .is_some_and(|load| !matches!(load, Load::Failed(_)))
        {
            return;
        }
        self.lib_artist_detail.insert(id.into(), Load::Loading);
        let key = id.to_string();
        self.spawn(
            "library artist",
            move |be| (key.clone(), be.catalog.library_artist(&key)),
            |s, (id, r)| {
                if let Ok(artist) = &r {
                    s.want_art(artist.artwork.as_ref(), crate::art::LARGE);
                    for album in &artist.albums {
                        s.want_art(album.artwork.as_ref(), crate::art::SMALL);
                    }
                }
                s.lib_artist_detail.insert(id.clone(), Load::from(r));
                s.touch_lib_artist(&id);
                true
            },
        );
    }

    pub fn load_made_for_you(&mut self) {
        if !startup::begin(&mut self.made_for_you, self.startup.force_refresh) {
            return;
        }
        let ticket = self.startup.ticket("made-for-you");
        let heavy_ticket = self.startup.ticket("heavy-rotation");
        let epoch = self.catalog_gen;
        self.spawn(
            "made for you",
            move |be| {
                let mixes = startup::remember(ticket, be.catalog.made_for_you());
                let heavy = startup::remember(heavy_ticket, be.catalog.heavy_rotation()).ok();
                (mixes, heavy)
            },
            move |s, (r, heavy)| {
                if epoch != s.catalog_gen {
                    return false;
                }
                if let Ok(mixes) = &r {
                    for mix in mixes {
                        s.want_art(mix.artwork.as_ref(), crate::art::SMALL);
                    }
                }
                if let Some(heavy) = heavy {
                    for item in &heavy {
                        s.want_art(item.artwork(), crate::art::SMALL);
                    }
                    s.heavy_rotation = heavy;
                }
                let success = r.is_ok();
                let next = s.catalog_load(r);
                if success || s.made_for_you.ready().is_none() {
                    s.made_for_you = next;
                }
                true
            },
        );
    }

    pub fn toggle_sort_menu(&mut self, tab: LibTab) {
        self.sort_menu = if self.sort_menu == Some(tab) {
            None
        } else {
            Some(tab)
        };
    }

    pub fn set_album_sort(&mut self, sort: AlbumSort) {
        if self.library_sort.albums == sort {
            self.library_sort.albums_desc = !self.library_sort.albums_desc;
        } else {
            self.library_sort.albums = sort;
            self.library_sort.albums_desc = sort.starts_descending();
        }
        self.sort_menu = None;
        self.save_soon();
    }

    pub fn set_song_sort(&mut self, sort: SongSort) {
        if self.library_sort.songs == sort {
            self.library_sort.songs_desc = !self.library_sort.songs_desc;
        } else {
            self.library_sort.songs = sort;
            self.library_sort.songs_desc = sort.starts_descending();
        }
        self.sort_menu = None;
        self.save_soon();
    }

    pub fn set_artist_sort(&mut self, sort: ArtistSort) {
        self.library_sort.artists_desc = if self.library_sort.artists == sort {
            !self.library_sort.artists_desc
        } else {
            false
        };
        self.library_sort.artists = sort;
        self.sort_menu = None;
        self.save_soon();
    }

    pub fn load_lyrics(&mut self, track_id: &str) {
        if self.lyrics.get(track_id).is_some_and(load_kept) {
            self.note_lyric(track_id);
            return;
        }
        self.lyrics.insert(track_id.into(), Load::Loading);
        self.note_lyric(track_id);
        self.evict_lyrics();
        let key = track_id.to_string();
        let epoch = self.catalog_gen;
        self.spawn(
            "lyrics",
            move |be| (key.clone(), be.catalog.lyrics(&key)),
            move |s, (id, r)| {
                if epoch != s.catalog_gen {
                    return false;
                }
                let load = s.catalog_load(r);
                s.store_lyrics(id, load);
                true
            },
        );
    }

    fn store_lyrics(&mut self, id: String, load: Load<Lyrics>) {
        self.lyrics.insert(id.clone(), load);
        self.note_lyric(&id);
        self.evict_lyrics();
    }

    fn note_lyric(&mut self, id: &str) {
        if let Some(index) = self.lyric_order.iter().position(|existing| existing == id) {
            self.lyric_order.remove(index);
        }
        self.lyric_order.push_back(id.to_string());
    }

    fn evict_lyrics(&mut self) {
        while self.lyric_order.len() > LYRIC_CAP {
            let playing = self.now.as_ref().map(|track| track.id.as_str());
            let Some(index) = self
                .lyric_order
                .iter()
                .position(|id| Some(id.as_str()) != playing)
            else {
                break;
            };
            if let Some(old) = self.lyric_order.remove(index) {
                self.lyrics.remove(&old);
            }
        }
    }

    // ── Artwork ─────────────────────────────────────────────────────────────

    pub fn want_art(&mut self, art: Option<&lyra_core::Artwork>, px: u32) {
        let Some(art) = art.filter(|a| !a.url_template.is_empty()) else {
            return;
        };
        if !self.art.claim(&art.url_template, px) {
            return;
        }
        let template = art.url_template.clone();
        let url = art.url(px);
        let fetch_template = template.clone();
        self.spawn(
            "artwork",
            move |be| crate::art::fetch(be, &fetch_template, &url, px),
            move |s, decoded| {
                s.art.finish(template, px, decoded);
                true
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use lyra_core::{Album, Catalog, Lyrics, Shelf, Track};

    use super::*;
    use crate::app::Saved;
    use crate::backend::Backend;

    fn player() -> Lyra {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app
    }

    fn song(id: &str, dur: u64) -> Track {
        Track {
            id: id.into(),
            title: id.into(),
            duration_ms: dur,
            ..Default::default()
        }
    }

    #[test]
    fn toggle_favorite_reverts_when_the_cloud_call_fails() {
        let mut lyra = Lyra::new(Backend::mock(), Saved::default());
        lyra.sync = true;
        let track = Track {
            id: "907242702".into(),
            title: "Song".into(),
            ..Track::default()
        };
        assert!(!lyra.is_favorite(&track));
        lyra.toggle_favorite(&track);
        assert!(
            !lyra.is_favorite(&track),
            "a failed favorites call must put the mark back"
        );
        lyra.toggle_favorite(&Track::default());
        assert!(lyra.favorites.is_empty());
    }

    #[test]
    fn add_to_library_reverts_when_the_call_fails() {
        let mut lyra = Lyra::new(Backend::mock(), Saved::default());
        lyra.sync = true;
        lyra.add_album_to_library("fail-library");
        assert!(
            !lyra.album_id_in_library("fail-library"),
            "a failed library add must clear the optimistic mark"
        );
        assert!(lyra.recent.is_idle(), "a failed add must not refresh");
        lyra.add_track_to_library(&Track::default());
        assert!(lyra.library_added.is_empty());

        let video = Track {
            id: "fail-library".into(),
            is_music_video: true,
            ..Track::default()
        };
        lyra.add_track_to_library(&video);
        assert!(!lyra.track_in_library(&video));
    }

    #[test]
    fn add_to_library_sticks_and_refreshes_the_matching_lists() {
        let mut lyra = Lyra::new(Backend::mock(), Saved::default());
        lyra.sync = true;
        lyra.load_album("album-3");
        lyra.add_album_to_library("album-3");
        assert!(lyra.album_id_in_library("album-3"));
        let tracks = lyra
            .albums
            .get("album-3")
            .and_then(Load::ready)
            .unwrap()
            .tracks
            .clone();
        assert!(tracks.iter().all(|track| lyra.track_in_library(track)));
        assert_eq!(lyra.recent.ready().unwrap()[0].id(), "album-3");
        assert!(
            lyra.lib_albums
                .ready()
                .unwrap()
                .iter()
                .any(|album| album.id == "album-3" && album.in_library)
        );
        assert!(lyra.lib_songs.ready().is_some());

        let video = Track {
            id: "9002".into(),
            title: "Clip".into(),
            is_music_video: true,
            ..Track::default()
        };
        lyra.add_track_to_library(&video);
        assert!(lyra.track_in_library(&video));
        assert!(
            lyra.recent
                .ready()
                .unwrap()
                .iter()
                .any(|item| item.id() == "9002")
        );

        lyra.add_playlist_to_library("pl-new");
        assert!(lyra.playlist_id_in_library("pl-new"));
        assert!(
            lyra.lib_playlists
                .ready()
                .unwrap()
                .iter()
                .any(|playlist| playlist.id == "pl-new" && playlist.in_library)
        );
        lyra.show_toast("Link copied");
        assert_eq!(
            lyra.toast.as_ref().map(|toast| toast.text.as_str()),
            Some("Link copied")
        );
    }

    #[test]
    fn library_artists_select_the_first_name_and_made_for_you_lists_mixes() {
        let mut lyra = Lyra::new(Backend::mock(), Saved::default());
        lyra.sync = true;
        lyra.load_library_artists();
        assert_eq!(lyra.library_artist_id.as_deref(), Some("artist-1"));
        let detail = lyra
            .lib_artist_detail
            .get("artist-1")
            .and_then(Load::ready)
            .expect("artist");
        assert!(!detail.albums.is_empty());
        assert!(!detail.top_songs.is_empty());
        assert_eq!(detail.name, "Aurelie Vance");
        lyra.load_made_for_you();
        // Heavy Rotation loads with the mixes and lives on this page, not Home.
        assert_eq!(lyra.heavy_rotation.len(), 6);
        let titles: Vec<_> = lyra
            .made_for_you
            .ready()
            .unwrap()
            .iter()
            .map(|mix| mix.title.as_str())
            .collect();
        assert_eq!(
            titles,
            [
                "Favourites Mix",
                "New Music Mix",
                "Chill Mix",
                "Get Up! Mix",
                "Replay",
            ]
        );
    }

    #[test]
    fn library_recent_loads_recently_added() {
        let mut lyra = Lyra::new(Backend::mock(), Saved::default());
        lyra.sync = true;
        lyra.load_recent();
        let shown: Vec<_> = lyra
            .recent
            .ready()
            .unwrap()
            .iter()
            .map(|item| item.id().to_string())
            .collect();
        let added: Vec<_> = lyra_core::mock::MockCatalog::default()
            .recently_added()
            .unwrap()
            .iter()
            .map(|item| item.id().to_string())
            .collect();
        assert_eq!(shown, added);
        assert_ne!(
            shown,
            lyra_core::mock::MockCatalog::default()
                .recently_played()
                .unwrap()
                .iter()
                .map(|item| item.id().to_string())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_failed_page_loads_again_when_it_is_opened() {
        let mut app = player();
        app.home = Load::Failed("offline".into());
        app.page = Page::Search;
        app.go(Page::Home);
        assert!(
            matches!(app.home, Load::Ready(_)),
            "home stayed failed after coming back"
        );

        app.lib_songs = Load::Failed("offline".into());
        app.go(Page::Library(LibTab::Songs));
        assert!(
            matches!(app.lib_songs, Load::Ready(_)),
            "library songs stayed failed after coming back"
        );

        app.lyrics
            .insert("a".into(), Load::Failed("offline".into()));
        app.load_lyrics("a");
        assert!(
            matches!(app.lyrics.get("a"), Some(Load::Ready(_))),
            "lyrics for a song stayed failed on the next play"
        );
    }

    #[test]
    fn an_account_change_drops_stale_catalog_results() {
        let mut app = player();
        app.favorites.insert("song".into());
        app.albums.insert(
            "a".into(),
            Load::Ready(Album {
                id: "a".into(),
                title: "Old".into(),
                ..Album::default()
            }),
        );
        let epoch = app.catalog_gen;
        app.reload_for_account();
        assert!(app.favorites.is_empty());
        assert!(app.albums.is_empty());
        assert_ne!(app.catalog_gen, epoch);
        assert!(!app.finish_home(
            epoch,
            Ok(vec![Shelf {
                id: "personal".into(),
                title: "Personal Mix".into(),
                items: vec![],
            }]),
        ));
        assert!(
            app.home
                .ready()
                .is_some_and(|shelves| shelves.iter().all(|shelf| shelf.title != "Personal Mix"))
        );
        assert!(!app.finish_album(
            epoch,
            "a".into(),
            Ok(Album {
                id: "a".into(),
                title: "Old".into(),
                ..Album::default()
            }),
        ));
        assert!(!app.albums.contains_key("a"));
    }

    #[test]
    fn an_older_favourite_failure_does_not_undo_a_later_toggle() {
        let mut app = player();
        let track = song("1", 1_000);
        app.favorite_gen.insert("1".into(), 2);
        app.favorites.insert("1".into());
        app.finish_favorite("1", 1, true, Err("offline".into()));
        assert!(app.is_favorite(&track));
        app.finish_favorite("1", 2, true, Err("offline".into()));
        assert!(!app.is_favorite(&track));
    }

    #[test]
    fn lyrics_cache_drops_the_oldest_song_and_keeps_the_one_playing() {
        let mut app = player();
        app.now = Some(song("0", 1_000));
        for i in 0..LYRIC_CAP + 4 {
            app.store_lyrics(i.to_string(), Load::Ready(Lyrics::default()));
        }
        assert!(app.lyrics.len() <= LYRIC_CAP);
        assert!(
            app.lyrics.contains_key("0"),
            "the playing song's lyrics were evicted"
        );
        assert!(!app.lyrics.contains_key("1"));
    }

    #[test]
    fn page_cache_keeps_the_visible_page_and_the_back_stack() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.page = Page::Album("visible".into());
        app.back.push(Page::Album("back".into()));
        app.albums
            .insert("visible".into(), Load::Ready(Album::default()));
        app.albums
            .insert("back".into(), Load::Ready(Album::default()));
        app.touch_album("visible");
        app.touch_album("back");
        for i in 0..40 {
            let id = format!("old-{i}");
            app.albums.insert(id.clone(), Load::Ready(Album::default()));
            app.touch_album(&id);
        }
        assert!(app.albums.contains_key("visible"), "visible page evicted");
        assert!(app.albums.contains_key("back"), "back stack evicted");
        assert!(app.albums.len() <= PAGE_CACHE + 2);
        assert!(!app.albums.contains_key("old-0"));
    }
}
