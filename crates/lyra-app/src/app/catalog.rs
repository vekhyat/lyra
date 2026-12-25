//! Catalog, library, favorites, lyrics, and artwork loading.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use lyra_core::{Album, Item, LibraryAdd, Lyrics, Playlist, RadioHome, Shelf, Track};

use super::{LibTab, Load, Lyra, Page, apply_track_order, startup};
use crate::sort::{AlbumSort, ArtistSort, SongSort};

const PAGE_CACHE: usize = 24;
/// Screenful cap for eager artwork prefetch; offscreen covers load lazily via `on_visible`.
const ART_PREFETCH_CAP: usize = 24;
/// Cap for the in-memory popular track cache so very long sessions stay bounded.
const MAX_POPULAR_TRACKS: usize = 4_096;
/// `expanded_shelf` value when the artist page's Top Songs section is expanded.
const ARTIST_TOP_SONGS_SHELF: &str = "artist-top-songs";
/// Skip remote `/view/top-songs` fetch when an artist already holds at least this many top songs.
const ARTIST_TOP_SONGS_ENOUGH: usize = 25;

fn artist_top_songs_marker(artist_id: &str) -> String {
    format!("top-songs:{artist_id}")
}

fn has_audio_traits(traits: lyra_core::AudioTraits) -> bool {
    traits.lossless || traits.hi_res_lossless || traits.atmos
}

fn merge_audio_traits(
    a: lyra_core::AudioTraits,
    b: lyra_core::AudioTraits,
) -> lyra_core::AudioTraits {
    lyra_core::AudioTraits {
        lossless: a.lossless || b.lossless,
        hi_res_lossless: a.hi_res_lossless || b.hi_res_lossless,
        atmos: a.atmos || b.atmos,
    }
}

fn is_favorite_songs_playlist(p: &Playlist) -> bool {
    super::is_favorite_songs(p) || p.id == "p.favorites"
}

fn apply_popular_sets(
    album: &mut Album,
    ids: &HashSet<String>,
    keys: &HashSet<(String, String)>,
) -> bool {
    let mut changed = false;
    for tr in &mut album.tracks {
        if tr.popular {
            continue;
        }
        let id = tr.id.trim();
        let matched = (!id.is_empty() && ids.contains(id))
            || (!tr.is_music_video
                && crate::play_stats::normalized_track_key(&tr.title, &tr.artist)
                    .is_some_and(|key| keys.contains(&key)));
        if matched {
            tr.popular = true;
            changed = true;
        }
    }
    changed
}

/// Loading and Ready are kept. Idle and Failed run again the next time the page is opened,
/// so a dropped connection is not stuck until the process restarts.
fn load_kept<T>(load: &Load<T>) -> bool {
    matches!(load, Load::Loading | Load::Ready(_))
}

/// Lyrics kept in memory. Each transcript is the full TTML document, so this is capped.
const LYRIC_CAP: usize = 32;

fn library_prefix(kind: LibraryAdd) -> &'static str {
    match kind {
        LibraryAdd::Song => "song",
        LibraryAdd::Album => "album",
        LibraryAdd::Playlist => "playlist",
        LibraryAdd::MusicVideo => "music-video",
    }
}

fn library_mark(kind: LibraryAdd, id: &str) -> String {
    format!("{}:{}", library_prefix(kind), id.trim())
}

/// Zero-allocation lookup for small session sets (the common case), O(1) fallback for large sets.
fn has_library_mark(set: &HashSet<String>, kind: LibraryAdd, id: &str) -> bool {
    if set.is_empty() {
        return false;
    }
    let id = id.trim();
    if id.is_empty() {
        return false;
    }
    if set.len() <= 32 {
        let prefix = library_prefix(kind);
        let len = prefix.len() + 1 + id.len();
        set.iter().any(|entry| {
            entry.len() == len
                && entry.as_bytes()[prefix.len()] == b':'
                && entry.starts_with(prefix)
                && entry.ends_with(id)
        })
    } else {
        set.contains(&library_mark(kind, id))
    }
}

fn track_kind(track: &Track) -> LibraryAdd {
    if track.is_music_video {
        LibraryAdd::MusicVideo
    } else {
        LibraryAdd::Song
    }
}

fn page_has_id(page: &Page, id: &str) -> bool {
    matches!(page, Page::Album(p) | Page::Playlist(p) | Page::Artist(p) | Page::Genre(p) if p == id)
}

type PageSlot<'a, T> = (
    &'a mut HashMap<String, Load<T>>,
    &'a mut VecDeque<String>,
    &'a Page,
    &'a [Page],
    Option<&'a str>,
);

fn touch_lru<T>(
    map: &mut HashMap<String, Load<T>>,
    order: &mut VecDeque<String>,
    cap: usize,
    id: &str,
    protected: impl Fn(&str) -> bool,
) {
    order.retain(|key| key != id);
    order.push_back(id.to_string());
    let mut spun = 0;
    while order.len() > cap && spun <= order.len() {
        spun += 1;
        let Some(old) = order.pop_front() else {
            break;
        };
        if protected(&old) {
            order.push_back(old);
            if order.iter().all(|key| protected(key)) {
                break;
            }
            continue;
        }
        map.remove(&old);
    }
}

fn touch_page<T>(
    map: &mut HashMap<String, Load<T>>,
    order: &mut VecDeque<String>,
    id: &str,
    page: &Page,
    back: &[Page],
    extra: Option<&str>,
) {
    touch_lru(map, order, PAGE_CACHE, id, |k| {
        extra == Some(k) || page_has_id(page, k) || back.iter().any(|p| page_has_id(p, k))
    });
}

macro_rules! page_slot {
    ($map:ident, $lru:ident) => {
        |s: &mut Self| (&mut s.$map, &mut s.lrus.$lru, &s.page, &s.back, None)
    };
}

const OFFLINE_BROWSE_MSG: &str = "Offline Mode is on. Turn it off in Settings to browse online.";

impl Lyra {
    pub(super) fn catalog_load<T>(&mut self, r: lyra_core::Result<T>) -> Load<T> {
        if let Err(err) = &r {
            self.note_session_error(err);
        }
        Load::from(r)
    }

    fn album_slot(s: &mut Self) -> PageSlot<'_, Album> {
        (&mut s.albums, &mut s.lrus.albums, &s.page, &s.back, None)
    }

    fn on_library_tab(&self, tab: LibTab) -> bool {
        self.sync || self.page == Page::Library(tab)
    }

    fn want_shelf_art(&mut self, shelves: &[Shelf]) {
        self.want_arts(
            shelves
                .iter()
                .flat_map(|sh| sh.items.iter().take(8))
                .map(Item::artwork),
            crate::art::SMALL,
            ART_PREFETCH_CAP,
        );
    }

    /// Re-runs the load for the page that failed. Failed slots are not kept, so this
    /// is also what a later visit would do.
    pub fn retry_load(&mut self) {
        let page = self.page.clone();
        match &page {
            Page::Home => self.home = Load::Idle,
            Page::Search => {
                if matches!(self.genres, Load::Failed(_)) {
                    self.genres = Load::Idle;
                    self.load_genres();
                }
                self.results = Load::Idle;
                self.search_now(true);
                return;
            }
            Page::Library(LibTab::Recent) => self.recent = Load::Idle,
            Page::Library(LibTab::Albums) => self.lib_albums = Load::Idle,
            Page::Library(LibTab::Songs) => self.lib_songs = Load::Idle,
            Page::Library(LibTab::Downloaded) => self.downloads.collections = Load::Idle,
            Page::Library(LibTab::Playlists) => self.lib_playlists = Load::Idle,
            // The list, or only the artist beside it.
            Page::Library(LibTab::Artists) if load_kept(&self.lib_artists) => {}
            Page::Library(LibTab::Artists) => self.lib_artists = Load::Idle,
            Page::Library(LibTab::MadeForYou) => self.made_for_you = Load::Idle,
            Page::Album(id) => {
                self.albums.insert(id.clone(), Load::Idle);
            }
            Page::Playlist(id) => {
                self.playlists.insert(id.clone(), Load::Idle);
            }
            Page::SmartPlaylist(_) => self.lib_songs = Load::Idle,
            Page::Artist(id) => {
                self.artists.insert(id.clone(), Load::Idle);
            }
            Page::Settings => {
                self.settings.lossless = Load::Idle;
                self.refresh_lossless();
                return;
            }
            Page::Radio => self.radio = Load::Idle,
            Page::Browse => self.browse = Load::Idle,
            Page::Genre(id) => {
                self.genre_pages.insert(id.clone(), Load::Idle);
            }
        }
        self.ensure_page(&page);
    }

    pub fn can_favorite(&self, track: &Track) -> bool {
        let id = track.id.trim();
        !id.is_empty() && !lyra_core::is_library_song_id(id)
    }

    /// Whether this session has marked the track's catalog id as a favourite.
    ///
    /// Cloud state cannot be read: Apple documents no favorites GET. A song favorited
    /// only in Apple Music, and not toggled here, reports false.
    pub fn is_favorite(&self, track: &Track) -> bool {
        let id = track.id.trim();
        self.can_favorite(track) && self.favorites.contains(id)
    }

    /// Marks the song as a favourite at once, then tells Apple (`POST /v1/me/favorites`). Apple
    /// offers no way to take that back.
    pub fn favorite(&mut self, track: &Track) {
        if !self.can_favorite(track) {
            return;
        }
        if self.is_favorite(track) {
            self.show_info_toast("Only Apple's own Music apps can undo a favourite.");
            return;
        }
        if self.offline_mode {
            self.show_info_toast("Turn off Offline Mode to update favorites.");
            return;
        }
        let id = track.id.trim().to_owned();
        self.favorites.insert(id.clone());
        self.recommender.note_favorite(track, true);
        self.persist_recommender();
        self.spawn(
            "favorite",
            {
                let id = id.clone();
                move |be| be.add_favorite_song(&id)
            },
            move |s, result| {
                let Err(err) = result else { return true };
                s.note_session_error(&err);
                log::warn!("could not sync favourite: {err}");
                s.favorites.remove(&id);
                s.show_error_toast(format!("Could not add the favourite: {err}"));
                true
            },
        );
    }

    pub fn track_in_library(&self, track: &Track) -> bool {
        track.in_library || has_library_mark(&self.library_added, track_kind(track), &track.id)
    }

    pub fn album_in_library(&self, album: &Album) -> bool {
        album.in_library || self.album_id_in_library(&album.id)
    }

    pub fn album_id_in_library(&self, id: &str) -> bool {
        let id = id.trim();
        if id.is_empty() {
            return false;
        }
        has_library_mark(&self.library_added, LibraryAdd::Album, id)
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
            || has_library_mark(&self.library_added, LibraryAdd::Playlist, id)
            || self
                .playlists
                .get(id)
                .and_then(Load::ready)
                .is_some_and(|playlist| playlist.is_library || playlist.in_library)
    }

    pub fn add_track_to_library(&mut self, track: &Track) {
        if !self.track_in_library(track) {
            self.add_library(
                track_kind(track),
                &track.id,
                Vec::new(),
                vec![track.clone()],
            );
        }
    }

    pub fn add_album_to_library(&mut self, id: &str) {
        let (extra, added_tracks) = self
            .albums
            .get(id)
            .and_then(Load::ready)
            .map(|album| {
                let extra = album
                    .tracks
                    .iter()
                    .filter(|t| !t.id.trim().is_empty())
                    .map(|t| (track_kind(t), t.id.clone()))
                    .collect();
                let added_tracks = album
                    .tracks
                    .iter()
                    .filter(|t| !t.id.trim().is_empty())
                    .cloned()
                    .collect();
                (extra, added_tracks)
            })
            .unwrap_or_default();
        self.add_library(LibraryAdd::Album, id, extra, added_tracks);
    }

    pub fn add_playlist_to_library(&mut self, id: &str) {
        self.add_library(LibraryAdd::Playlist, id, Vec::new(), Vec::new());
    }

    /// Marks the resource immediately, then posts `POST /v1/me/library`. A failed
    /// call removes only the marks this attempt added. Success reloads Recently
    /// Added and the matching library list.
    fn add_library(
        &mut self,
        kind: LibraryAdd,
        id: &str,
        extra: Vec<(LibraryAdd, String)>,
        added_tracks: Vec<Track>,
    ) {
        let id = id.trim();
        if id.is_empty() || self.already_in_library(kind, id) {
            return;
        }
        if self.offline_mode {
            self.show_info_toast("Turn off Offline Mode to add to your library.");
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
                    if !added_tracks.is_empty() {
                        let now = crate::recommend::now_unix_secs();
                        let mut noted = false;
                        for tr in &added_tracks {
                            noted |= s.play_stats.note_added_to_library(tr, now);
                        }
                        if noted {
                            s.persist_play_stats();
                        }
                    }
                    s.refresh_library_lists(kind);
                }
                true
            },
        );
    }

    // ── Popular track tracking ───────────────────────────────────────────────

    /// Whether `track` should display the Apple Music-style popular track marker on its album.
    pub fn is_popular_track(&self, track: &Track) -> bool {
        if track.popular {
            return true;
        }
        let id = track.id.trim();
        if !id.is_empty() && self.popular_track_ids.contains(id) {
            return true;
        }
        if !track.is_music_video
            && let Some(key) = crate::play_stats::normalized_track_key(&track.title, &track.artist)
            && self.popular_track_keys.contains(&key)
        {
            return true;
        }
        false
    }

    pub(super) fn record_popular_tracks<'a>(
        &mut self,
        tracks: impl IntoIterator<Item = &'a Track>,
    ) -> bool {
        let mut added = false;
        for tr in tracks {
            let id = tr.id.trim();
            if !id.is_empty()
                && self.popular_track_ids.len() < MAX_POPULAR_TRACKS
                && self.popular_track_ids.insert(id.to_string())
            {
                added = true;
            }
            if !tr.is_music_video
                && self.popular_track_keys.len() < MAX_POPULAR_TRACKS
                && let Some(key) = crate::play_stats::normalized_track_key(&tr.title, &tr.artist)
                && self.popular_track_keys.insert(key)
            {
                added = true;
            }
        }
        added
    }

    pub(super) fn record_popular_shelves(&mut self, shelves: &[Shelf]) {
        let mut added = false;
        for sh in shelves {
            let is_top_songs =
                sh.id.starts_with("songs-") || sh.title.to_ascii_lowercase().contains("top song");
            for item in &sh.items {
                if let Item::Track(tr) = item
                    && (is_top_songs || tr.popular)
                {
                    added |= self.record_popular_tracks(std::iter::once(tr));
                }
            }
        }
        if added {
            self.propagate_popular_to_loaded_albums();
        }
    }

    pub(super) fn record_popular_search(&mut self, res: &lyra_core::SearchResults) {
        let mut added = false;
        for item in &res.top {
            match item {
                Item::Track(tr) => added |= self.record_popular_tracks(std::iter::once(tr)),
                Item::Artist(a) => added |= self.record_popular_tracks(&a.top_songs),
                _ => {}
            }
        }
        for tr in &res.songs {
            if tr.popular {
                added |= self.record_popular_tracks(std::iter::once(tr));
            }
        }
        for artist in &res.artists {
            added |= self.record_popular_tracks(&artist.top_songs);
        }
        if added {
            self.propagate_popular_to_loaded_albums();
        }
    }

    fn propagate_popular_to_loaded_albums(&mut self) -> bool {
        let mut changed = false;
        for load in self.albums.values_mut() {
            if let Load::Ready(album) = load {
                changed |=
                    apply_popular_sets(album, &self.popular_track_ids, &self.popular_track_keys);
            }
        }
        changed
    }

    fn seed_play_stats_from_shelves(&mut self, shelves: &[Shelf]) {
        let mut recent_tracks = Vec::new();
        for sh in shelves {
            let is_recent = sh.id == "recently-played"
                || sh.id == "recent"
                || sh.title.eq_ignore_ascii_case("recently played");
            if !is_recent {
                continue;
            }
            for item in &sh.items {
                if let Item::Track(tr) = item {
                    recent_tracks.push(tr.clone());
                }
            }
        }
        if !recent_tracks.is_empty() {
            let now = crate::recommend::now_unix_secs();
            if self.play_stats.seed_recently_played(&recent_tracks, now) {
                self.persist_play_stats();
            }
        }
    }

    fn already_in_library(&self, kind: LibraryAdd, id: &str) -> bool {
        match kind {
            LibraryAdd::Song | LibraryAdd::MusicVideo => {
                has_library_mark(&self.library_added, kind, id)
            }
            LibraryAdd::Album => self.album_id_in_library(id),
            LibraryAdd::Playlist => self.playlist_id_in_library(id),
        }
    }

    fn revert_library(&mut self, marks: &[(LibraryAdd, String)]) {
        for (kind, id) in marks {
            self.library_added.remove(&library_mark(*kind, id));
        }
    }

    /// The library changed, so lists asked for before are out of date and get dropped when they
    /// arrive. Those that were still loading start over.
    pub(super) fn library_changed(&mut self) {
        self.library_epoch = self.library_epoch.wrapping_add(1);
        startup::reset_loading(&mut self.recent);
        startup::reset_loading(&mut self.lib_albums);
        startup::reset_loading(&mut self.lib_songs);
        startup::reset_loading(&mut self.lib_playlists);
        if matches!(self.page, Page::Library(_) | Page::SmartPlaylist(_)) {
            self.ensure_page(&self.page.clone());
        }
    }

    fn refresh_library_lists(&mut self, kind: LibraryAdd) {
        self.library_changed();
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
            Page::Library(LibTab::Artists) => {
                self.load_library_artists();
                self.open_first_library_artist();
                if let Some(id) = self.library_artist_id.clone() {
                    self.load_library_artist(&id);
                }
            }
            Page::Library(LibTab::Albums) => self.load_library_albums(),
            Page::Library(LibTab::Songs) => self.load_library_songs(),
            Page::Library(LibTab::MadeForYou) => self.load_made_for_you(),
            Page::Library(LibTab::Playlists) => self.load_library_playlists(),
            Page::Library(LibTab::Downloaded) => self.refresh_downloads(),
            Page::Album(id) => self.load_album(id),
            Page::Playlist(id) => self.load_playlist(id),
            Page::SmartPlaylist(id) => self.ensure_smart_playlist_sources(id),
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
        #[cfg(feature = "real")]
        let reported = self.history.as_ref().is_some_and(|h| h.take_home_refresh());
        #[cfg(not(feature = "real"))]
        let reported = false;
        self.load_home_if_needed(reported);
    }

    fn load_home_if_needed(&mut self, reported: bool) {
        if self.offline_mode {
            if self.home.ready().is_none() {
                self.home = Load::Failed(OFFLINE_BROWSE_MSG.into());
            }
            return;
        }
        if !startup::begin(&mut self.home, reported || self.startup.force_refresh) {
            return;
        }
        self.home_request = self.home_request.wrapping_add(1);
        let request = self.home_request;
        let ticket = self.startup.ticket("home");
        let epoch = self.catalog_gen;
        self.spawn(
            "home",
            move |be| startup::remember(ticket, be.catalog.home()),
            move |s, r| s.finish_home(epoch, request, r),
        );
    }

    fn finish_home(&mut self, epoch: u64, request: u64, r: lyra_core::Result<Vec<Shelf>>) -> bool {
        if epoch != self.catalog_gen || request != self.home_request {
            return false;
        }
        if let Ok(shelves) = &r {
            self.record_popular_shelves(shelves);
            self.seed_play_stats_from_shelves(shelves);
            if self.sync || self.page == Page::Home {
                self.want_shelf_art(shelves);
            }
        }
        let success = r.is_ok();
        let next = self.catalog_load(r);
        if success || self.home.ready().is_none() {
            self.home = next;
        }
        true
    }

    fn spawn_slot<T: Send + 'static>(
        &mut self,
        name: &'static str,
        slot: fn(&mut Self) -> &mut Load<T>,
        fetch: fn(&crate::backend::Backend) -> lyra_core::Result<T>,
        on_ready: fn(&mut Self, &T),
    ) {
        if load_kept(slot(self)) {
            return;
        }
        if self.offline_mode {
            *slot(self) = Load::Failed(OFFLINE_BROWSE_MSG.into());
            return;
        }
        let epoch = self.catalog_gen;
        *slot(self) = Load::Loading;
        self.spawn(name, fetch, move |s, r| {
            if epoch != s.catalog_gen {
                return false;
            }
            if let Ok(v) = &r {
                on_ready(s, v);
            }
            *slot(s) = s.catalog_load(r);
            true
        });
    }

    pub fn load_radio(&mut self) {
        self.spawn_slot(
            "radio",
            |s| &mut s.radio,
            |be| be.catalog.radio(),
            |s, home: &RadioHome| {
                let stations = home
                    .live
                    .iter()
                    .chain(&home.personal)
                    .chain(&home.recent)
                    .chain(home.genres.iter().flat_map(|g| g.stations.iter()));
                s.want_arts(
                    stations.map(|st| st.artwork.as_ref()),
                    crate::art::SMALL,
                    ART_PREFETCH_CAP,
                );
            },
        );
    }

    pub fn load_browse(&mut self) {
        self.spawn_slot(
            "browse",
            |s| &mut s.browse,
            |be| be.catalog.browse(),
            |s, page| {
                s.record_popular_shelves(&page.charts);
                s.want_shelf_art(&page.charts);
                if !matches!(s.genres, Load::Ready(_)) {
                    s.genres = Load::Ready(page.genres.clone());
                }
            },
        );
    }

    pub fn load_genres(&mut self) {
        self.spawn_slot(
            "genres",
            |s| &mut s.genres,
            |be| be.catalog.genres(),
            |_, _| {},
        );
    }

    fn finish_cached<T>(
        &mut self,
        epoch: u64,
        id: String,
        mut r: lyra_core::Result<T>,
        slot: fn(&mut Self) -> PageSlot<'_, T>,
        on_ready: impl FnOnce(&mut Self, &str, &mut T),
    ) -> bool {
        if epoch != self.catalog_gen {
            return false;
        }
        if let Ok(v) = &mut r {
            on_ready(self, &id, v);
        }
        let load = self.catalog_load(r);
        let (map, order, page, back, extra) = slot(self);
        map.insert(id.clone(), load);
        touch_page(map, order, &id, page, back, extra);
        true
    }

    fn spawn_cached_load<T: Send + 'static>(
        &mut self,
        name: &'static str,
        id: &str,
        slot: fn(&mut Self) -> PageSlot<'_, T>,
        fetch: fn(&crate::backend::Backend, &str) -> lyra_core::Result<T>,
        on_ready: fn(&mut Self, &str, &mut T),
        after: fn(&mut Self),
    ) {
        let offline = self.offline_mode;
        {
            let (map, order, page, back, extra) = slot(self);
            touch_page(map, order, id, page, back, extra);
            if map.get(id).is_some_and(load_kept) {
                return;
            }
            if offline {
                map.insert(id.into(), Load::Failed(OFFLINE_BROWSE_MSG.into()));
                return;
            }
            map.insert(id.into(), Load::Loading);
        }
        let key = id.to_string();
        let epoch = self.catalog_gen;
        self.spawn(
            name,
            move |be| {
                let res = fetch(be, &key);
                (key, res)
            },
            move |s, (id, r)| {
                let ok = s.finish_cached(epoch, id, r, slot, on_ready);
                if ok {
                    after(s);
                }
                ok
            },
        );
    }

    pub fn load_genre(&mut self, id: &str) {
        self.spawn_cached_load(
            "genre",
            id,
            page_slot!(genre_pages, genres),
            |be, k| be.catalog.genre(k),
            |s, _, detail| {
                s.record_popular_shelves(&detail.shelves);
                s.want_shelf_art(&detail.shelves);
            },
            |_| {},
        );
    }

    pub fn load_album(&mut self, id: &str) {
        self.spawn_cached_load(
            "album",
            id,
            Self::album_slot,
            |be, k| be.catalog.album(k),
            Self::on_album_ready,
            Self::resume_pending_play,
        );
    }

    fn on_album_ready(&mut self, _: &str, a: &mut Album) {
        self.record_popular_tracks(a.tracks.iter().filter(|t| t.popular));
        apply_popular_sets(a, &self.popular_track_ids, &self.popular_track_keys);
        if !a.tracks.is_empty()
            && !a.tracks.iter().any(|t| t.popular)
            && let Some(artist_id) = a
                .artist_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty() && !id.starts_with("r."))
        {
            if let Some(cached) = self.artists.get(artist_id).and_then(Load::ready) {
                let top_songs = cached.top_songs.clone();
                self.record_popular_tracks(&top_songs);
                apply_popular_sets(a, &self.popular_track_ids, &self.popular_track_keys);
            } else if !self.offline_mode
                && !self.popular_artists_fetched.contains(artist_id)
                && (self.sync || self.handle.is_some())
            {
                let aid = artist_id.to_string();
                let epoch = self.catalog_gen;
                self.popular_artists_fetched.insert(aid.clone());
                self.spawn(
                    "album popular tracks",
                    move |be| be.catalog.artist(&aid),
                    move |s, res| {
                        if epoch != s.catalog_gen {
                            return false;
                        }
                        if let Ok(artist) = res {
                            let added = s.record_popular_tracks(&artist.top_songs);
                            let updated = s.propagate_popular_to_loaded_albums();
                            return added || updated;
                        }
                        false
                    },
                );
                apply_popular_sets(a, &self.popular_track_ids, &self.popular_track_keys);
            }
        }
        self.want_art(a.artwork.as_ref(), crate::art::LARGE);
        self.want_arts(
            a.more_by
                .iter()
                .chain(&a.related)
                .chain(&a.other_versions)
                .map(|extra| extra.artwork.as_ref()),
            crate::art::SMALL,
            16,
        );
    }

    #[cfg(test)]
    fn finish_album(&mut self, epoch: u64, id: String, r: lyra_core::Result<Album>) -> bool {
        let ok = self.finish_cached(epoch, id, r, Self::album_slot, Self::on_album_ready);
        if ok {
            self.resume_pending_play();
        }
        ok
    }

    pub fn load_playlist(&mut self, id: &str) {
        self.spawn_cached_load(
            "playlist",
            id,
            page_slot!(playlists, playlists),
            |be, k| be.catalog.playlist(k),
            |s, id, p| {
                if let Some(order) = s.track_order.get(id) {
                    p.tracks = apply_track_order(std::mem::take(&mut p.tracks), order);
                }
                s.seed_favorites_from_playlist(p);
                if s.sync || matches!(&s.page, Page::Playlist(cur) if cur == id) {
                    s.want_art(p.artwork.as_ref(), crate::art::LARGE);
                    s.want_arts(
                        p.tracks.iter().map(|t| t.artwork.as_ref()),
                        crate::art::THUMB,
                        16,
                    );
                }
            },
            Self::resume_pending_play,
        );
    }

    /// Seeds `self.favorites` from the user's Apple-managed Favorite Songs playlist so
    /// favorite indicators and Smart Playlists (`RuleField::Favorite`) reflect synced favorites.
    pub(super) fn seed_favorites_from_playlist(&mut self, playlist: &Playlist) -> bool {
        if !is_favorite_songs_playlist(playlist) {
            return false;
        }
        let mut added = false;
        for tr in &playlist.tracks {
            let id = tr.id.trim();
            if !id.is_empty() {
                added |= self.favorites.insert(id.to_string());
            }
            if let Some(cid) = tr.cloud_id.as_deref().map(str::trim)
                && !cid.is_empty()
            {
                added |= self.favorites.insert(cid.to_string());
            }
        }
        added
    }

    /// Locates the user's Favorite Songs library playlist in `self.lib_playlists`, seeds
    /// `self.favorites` from any already-present tracks, and triggers a quiet background
    /// `load_playlist` if it is not already `Load::Ready` or `Load::Loading`.
    pub(super) fn maybe_load_favorite_songs_playlist(&mut self) {
        let found = self
            .lib_playlists
            .ready()
            .and_then(|list| list.iter().find(|p| is_favorite_songs_playlist(p)).cloned());
        let Some(fav) = found else {
            return;
        };
        if !fav.tracks.is_empty() {
            self.seed_favorites_from_playlist(&fav);
        }
        if let Some(Load::Ready(loaded)) = self.playlists.get(&fav.id).cloned() {
            self.seed_favorites_from_playlist(&loaded);
            return;
        }
        if self.playlists.get(&fav.id).is_some_and(load_kept) {
            return;
        }
        if !self.offline_mode && (self.sync || self.handle.is_some()) {
            self.load_playlist(&fav.id);
        }
    }

    /// Seeds `self.favorites` from any already-loaded Favorite Songs playlist, or triggers
    /// loading it via `lib_playlists` when not yet loaded.
    pub(super) fn ensure_favorites_seeded(&mut self) {
        let loaded_favs: Vec<Playlist> = self
            .playlists
            .values()
            .filter_map(Load::ready)
            .filter(|p| is_favorite_songs_playlist(p))
            .cloned()
            .collect();
        for fav in &loaded_favs {
            self.seed_favorites_from_playlist(fav);
        }
        if self.lib_playlists.ready().is_some() {
            self.maybe_load_favorite_songs_playlist();
        } else if !load_kept(&self.lib_playlists)
            && !self.offline_mode
            && (self.sync || self.handle.is_some())
        {
            self.load_library_playlists();
        }
    }

    pub fn load_artist(&mut self, id: &str) {
        self.spawn_cached_load(
            "artist",
            id,
            page_slot!(artists, artists),
            |be, k| be.catalog.artist(k),
            |s, key, a| {
                s.popular_artists_fetched.insert(a.id.clone());
                s.popular_artists_fetched
                    .remove(&artist_top_songs_marker(key));
                if s.record_popular_tracks(&a.top_songs) {
                    s.propagate_popular_to_loaded_albums();
                }
                s.want_art(a.banner.as_ref().or(a.artwork.as_ref()), crate::art::LARGE);
                s.want_art(a.artwork.as_ref(), crate::art::LARGE);
                let arts = a
                    .top_songs
                    .iter()
                    .map(|t| t.artwork.as_ref())
                    .chain(
                        a.latest_release
                            .as_deref()
                            .into_iter()
                            .chain(&a.albums)
                            .chain(&a.singles)
                            .chain(&a.compilations)
                            .chain(&a.appears_on)
                            .map(|al| al.artwork.as_ref()),
                    )
                    .chain(a.playlists.iter().map(|pl| pl.artwork.as_ref()))
                    .chain(a.music_videos.iter().map(|v| v.artwork.as_ref()))
                    .chain(a.similar_artists.iter().map(|x| x.artwork.as_ref()));
                s.want_arts(arts, crate::art::SMALL, ART_PREFETCH_CAP);
            },
            |_| {},
        );
    }

    /// Toggles the Top Songs section on an artist page between its compact preview and full
    /// expanded list. When expanding a catalog artist, kicks off a deduplicated background fetch
    /// for the artist's full Top Songs catalog and merges any additional tracks into cache.
    pub fn toggle_artist_top_songs(&mut self, artist_id: &str) {
        let expanding = self.expanded_shelf.as_deref() != Some(ARTIST_TOP_SONGS_SHELF);
        self.expanded_shelf = expanding.then(|| ARTIST_TOP_SONGS_SHELF.to_string());
        if !expanding {
            return;
        }
        let aid = artist_id.trim();
        if aid.is_empty() || aid.starts_with("r.") || self.offline_mode {
            return;
        }
        let already_full = self
            .artists
            .get(aid)
            .and_then(Load::ready)
            .is_none_or(|artist| artist.top_songs.len() >= ARTIST_TOP_SONGS_ENOUGH);
        if already_full {
            return;
        }
        let marker = artist_top_songs_marker(aid);
        if self.popular_artists_fetched.contains(&marker) {
            return;
        }
        if !self.sync && self.handle.is_none() {
            return;
        }
        self.popular_artists_fetched.insert(marker.clone());
        let id = aid.to_string();
        let epoch = self.catalog_gen;
        self.spawn(
            "artist top songs",
            {
                let id = id.clone();
                move |be| be.catalog.artist_top_songs(&id)
            },
            move |s, res| s.finish_artist_top_songs(epoch, &id, &marker, res),
        );
    }

    fn finish_artist_top_songs(
        &mut self,
        epoch: u64,
        artist_id: &str,
        marker: &str,
        res: lyra_core::Result<Vec<Track>>,
    ) -> bool {
        if epoch != self.catalog_gen {
            return false;
        }
        let tracks = match res {
            Ok(tracks) => tracks,
            Err(err) => {
                self.popular_artists_fetched.remove(marker);
                self.note_session_error(&err);
                log::warn!("artist top songs unavailable for {artist_id}: {err}");
                return false;
            }
        };
        if tracks.is_empty() {
            return false;
        }
        let Some(Load::Ready(artist)) = self.artists.get_mut(artist_id) else {
            return false;
        };
        let mut existing: HashSet<String> = artist
            .top_songs
            .iter()
            .filter(|t| !t.id.trim().is_empty())
            .map(|t| t.id.trim().to_string())
            .collect();
        let mut added = Vec::new();
        for mut track in tracks {
            let tid = track.id.trim();
            if tid.is_empty() || !existing.insert(tid.to_string()) {
                continue;
            }
            if track
                .artist_id
                .as_deref()
                .is_none_or(|id| id.trim().is_empty())
            {
                track.artist_id = Some(artist_id.to_string());
            }
            if track.source.is_none() {
                track.source = Some(lyra_core::PlaySource::Artist);
            }
            track.popular = true;
            added.push(track);
        }
        if added.is_empty() {
            return false;
        }
        artist.top_songs.extend(added.iter().cloned());
        if self.record_popular_tracks(&added) {
            self.propagate_popular_to_loaded_albums();
        }
        if self.sync || matches!(&self.page, Page::Artist(cur) if cur == artist_id) {
            self.want_arts(
                added.iter().map(|t| t.artwork.as_ref()),
                crate::art::THUMB,
                ART_PREFETCH_CAP,
            );
        }
        true
    }

    fn store_startup<T>(
        &mut self,
        result: lyra_core::Result<T>,
        slot: impl FnOnce(&mut Self) -> &mut Load<T>,
    ) {
        let ok = result.is_ok();
        let next = self.catalog_load(result);
        let target = slot(self);
        if ok || target.ready().is_none() {
            *target = next;
        }
    }

    fn spawn_startup_load<T: serde::Serialize + Send + 'static>(
        &mut self,
        (name, snapshot, check_lib_epoch): (&'static str, &'static str, bool),
        slot: fn(&mut Self) -> &mut Load<T>,
        fetch: fn(&crate::backend::Backend) -> lyra_core::Result<T>,
        on_ready: fn(&mut Self, &T),
        after: fn(&mut Self),
    ) {
        if self.offline_mode {
            let target = slot(self);
            if target.ready().is_none() {
                *target = Load::Failed(OFFLINE_BROWSE_MSG.into());
            }
            return;
        }
        let force = self.startup.force_refresh;
        if !startup::begin(slot(self), force) {
            return;
        }
        let ticket = self.startup.ticket(snapshot);
        let (catalog_epoch, library_epoch) = (self.catalog_gen, self.library_epoch);
        self.spawn(
            name,
            move |be| startup::remember(ticket, fetch(be)),
            move |s, r| {
                if catalog_epoch != s.catalog_gen
                    || (check_lib_epoch && library_epoch != s.library_epoch)
                {
                    return false;
                }
                if let Ok(v) = &r {
                    on_ready(s, v);
                }
                s.store_startup(r, slot);
                after(s);
                true
            },
        );
    }

    pub fn load_library_albums(&mut self) {
        self.spawn_startup_load(
            ("library albums", "albums", true),
            |s| &mut s.lib_albums,
            |be| be.catalog.library_albums(),
            |s, list| {
                if s.on_library_tab(LibTab::Albums) {
                    s.want_arts(
                        list.iter().map(|a| a.artwork.as_ref()),
                        crate::art::SMALL,
                        ART_PREFETCH_CAP,
                    );
                }
            },
            |s| {
                s.backfill_song_dates_from_albums();
                s.backfill_song_traits_from_albums();
                s.lib_view_cache.get_mut().clear();
            },
        );
    }

    pub fn load_library_songs(&mut self) {
        self.spawn_startup_load(
            ("library songs", "songs", true),
            |s| &mut s.lib_songs,
            |be| be.catalog.library_songs(0),
            |s, songs| {
                if s.on_library_tab(LibTab::Songs) {
                    s.want_arts(
                        songs.iter().map(|t| t.artwork.as_ref()),
                        crate::art::THUMB,
                        20,
                    );
                }
            },
            |s| {
                s.apply_hidden_library_duplicates();
                s.backfill_song_dates_from_albums();
                s.backfill_song_traits_from_albums();
                s.lib_view_cache.get_mut().clear();
            },
        );
    }

    /// Fills missing `Track::date_added` values on loaded library songs from loaded library
    /// albums (which carry `dateAdded` on Apple's API). Ensures Date Added sorting works even
    /// on cached pre-fix `songs.json` snapshots or fallback responses without album relations.
    pub(super) fn backfill_song_dates_from_albums(&mut self) {
        let (Load::Ready(songs), Load::Ready(albums)) = (&mut self.lib_songs, &self.lib_albums)
        else {
            return;
        };
        if !songs
            .iter()
            .any(|t| t.date_added.as_deref().is_none_or(|d| d.trim().is_empty()))
        {
            return;
        }
        let mut by_id: HashMap<&str, &str> = HashMap::new();
        let mut by_title_artist: HashMap<(String, String), &str> = HashMap::new();
        let mut by_title_unique: HashMap<String, Option<&str>> = HashMap::new();
        for album in albums {
            let Some(date) = album
                .date_added
                .as_deref()
                .map(str::trim)
                .filter(|d| !d.is_empty())
            else {
                continue;
            };
            let id = album.id.trim();
            if !id.is_empty() {
                by_id.entry(id).or_insert(date);
            }
            let title = crate::sort::music_fold(album.title.trim());
            if !title.is_empty() {
                let artist = crate::sort::music_fold(album.artist.trim());
                if !artist.is_empty() {
                    by_title_artist
                        .entry((title.clone(), artist))
                        .and_modify(|cur| {
                            if date > *cur {
                                *cur = date;
                            }
                        })
                        .or_insert(date);
                }
                by_title_unique
                    .entry(title)
                    .and_modify(|slot| {
                        if *slot != Some(date) {
                            *slot = None;
                        }
                    })
                    .or_insert(Some(date));
            }
        }
        if by_id.is_empty() && by_title_artist.is_empty() && by_title_unique.is_empty() {
            return;
        }
        let mut changed = false;
        for track in songs.iter_mut() {
            if track
                .date_added
                .as_deref()
                .is_some_and(|d| !d.trim().is_empty())
            {
                continue;
            }
            let found = track
                .album_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .and_then(|id| by_id.get(id).copied())
                .or_else(|| {
                    let title = crate::sort::music_fold(track.album.trim());
                    if title.is_empty() {
                        return None;
                    }
                    let artist = crate::sort::music_fold(track.artist.trim());
                    if !artist.is_empty()
                        && let Some(&date) = by_title_artist.get(&(title.clone(), artist))
                    {
                        return Some(date);
                    }
                    by_title_unique.get(&title).copied().flatten()
                });
            if let Some(date) = found {
                track.date_added = Some(date.to_string());
                changed = true;
            }
        }
        if changed {
            self.lib_view_cache.get_mut().clear();
        }
    }

    /// Fills missing `Track::traits` on loaded library songs from matching loaded library
    /// albums so pre-fix cached `songs.json` startup snapshots inherit Lossless / Hi-Res /
    /// Dolby Atmos traits until the fresh API response arrives.
    pub(super) fn backfill_song_traits_from_albums(&mut self) {
        let (Load::Ready(songs), Load::Ready(albums)) = (&mut self.lib_songs, &self.lib_albums)
        else {
            return;
        };
        if !songs.iter().any(|t| !has_audio_traits(t.traits)) {
            return;
        }
        let mut by_id: HashMap<&str, lyra_core::AudioTraits> = HashMap::new();
        let mut by_title_artist: HashMap<(String, String), lyra_core::AudioTraits> = HashMap::new();
        let mut by_title_unique: HashMap<String, Option<lyra_core::AudioTraits>> = HashMap::new();
        for album in albums {
            if !has_audio_traits(album.traits) {
                continue;
            }
            let id = album.id.trim();
            if !id.is_empty() {
                by_id
                    .entry(id)
                    .and_modify(|cur| *cur = merge_audio_traits(*cur, album.traits))
                    .or_insert(album.traits);
            }
            let title = crate::sort::music_fold(album.title.trim());
            if !title.is_empty() {
                let artist = crate::sort::music_fold(album.artist.trim());
                if !artist.is_empty() {
                    by_title_artist
                        .entry((title.clone(), artist))
                        .and_modify(|cur| *cur = merge_audio_traits(*cur, album.traits))
                        .or_insert(album.traits);
                }
                by_title_unique
                    .entry(title)
                    .and_modify(|slot| {
                        if *slot != Some(album.traits) {
                            *slot = None;
                        }
                    })
                    .or_insert(Some(album.traits));
            }
        }
        if by_id.is_empty() && by_title_artist.is_empty() && by_title_unique.is_empty() {
            return;
        }
        let mut changed = false;
        for track in songs.iter_mut() {
            if has_audio_traits(track.traits) {
                continue;
            }
            let found = track
                .album_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .and_then(|id| by_id.get(id).copied())
                .or_else(|| {
                    let title = crate::sort::music_fold(track.album.trim());
                    if title.is_empty() {
                        return None;
                    }
                    let artist = crate::sort::music_fold(track.artist.trim());
                    if !artist.is_empty()
                        && let Some(&traits) = by_title_artist.get(&(title.clone(), artist))
                    {
                        return Some(traits);
                    }
                    by_title_unique.get(&title).copied().flatten()
                });
            if let Some(traits) = found {
                track.traits = traits;
                changed = true;
            }
        }
        if changed {
            self.lib_view_cache.get_mut().clear();
        }
    }

    pub fn load_library_playlists(&mut self) {
        if self.lib_playlists.ready().is_some() {
            self.maybe_load_favorite_songs_playlist();
        }
        self.spawn_startup_load(
            ("library playlists", "playlists", true),
            |s| &mut s.lib_playlists,
            |be| be.catalog.library_playlists(),
            |s, list| {
                if s.on_library_tab(LibTab::Playlists) {
                    s.want_arts(
                        list.iter().map(|pl| pl.artwork.as_ref()),
                        crate::art::SMALL,
                        ART_PREFETCH_CAP,
                    );
                }
            },
            |s| {
                s.reconcile_library_playlists();
                s.maybe_load_favorite_songs_playlist();
            },
        );
    }

    pub fn load_recent(&mut self) {
        self.spawn_startup_load(
            ("recently added", "recent", true),
            |s| &mut s.recent,
            |be| be.catalog.recently_added(),
            |s, list| {
                if s.on_library_tab(LibTab::Recent) {
                    s.want_arts(
                        list.iter().map(Item::artwork),
                        crate::art::SMALL,
                        ART_PREFETCH_CAP,
                    );
                }
            },
            |_| {},
        );
    }

    pub fn load_library_artists(&mut self) {
        self.spawn_startup_load(
            ("library artists", "artists", false),
            |s| &mut s.lib_artists,
            |be| be.catalog.library_artists(),
            |s, list| {
                if s.on_library_tab(LibTab::Artists) {
                    s.want_arts(
                        list.iter().map(|a| a.artwork.as_ref()),
                        crate::art::THUMB,
                        ART_PREFETCH_CAP,
                    );
                }
            },
            |s| {
                s.lib_view_cache.get_mut().clear();
                s.open_first_library_artist();
            },
        );
    }

    fn open_first_library_artist(&mut self) {
        let sort = &self.library_sort;
        let first = self.library_artist_id.is_none().then(|| {
            let list = self.lib_artists.ready()?;
            crate::sort::first_artist_id(list, sort.artists, sort.artists_desc).map(str::to_string)
        });
        if let Some(Some(id)) = first {
            self.select_library_artist(&id);
        }
    }

    pub fn select_library_artist(&mut self, id: &str) {
        if self.library_artist_id.as_deref() != Some(id) {
            self.lib_artist_nav_seq = self.lib_artist_nav_seq.wrapping_add(1);
        }
        self.library_artist_id = Some(id.to_string());
        self.load_library_artist(id);
    }

    /// Selects a library artist from user interaction and reveals their detail view on narrow
    /// (`< 720 px`) stacked layouts.
    pub fn open_library_artist(&mut self, id: &str) {
        self.lib_artist_detail_open = true;
        self.select_library_artist(id);
    }

    pub fn load_library_artist(&mut self, id: &str) {
        self.spawn_cached_load(
            "library artist",
            id,
            |s| {
                (
                    &mut s.lib_artist_detail,
                    &mut s.lrus.lib_artists,
                    &s.page,
                    &s.back,
                    s.library_artist_id.as_deref(),
                )
            },
            |be, k| be.catalog.library_artist(k),
            |s, _, artist| {
                if s.sync || s.page == Page::Library(LibTab::Artists) {
                    s.want_art(artist.artwork.as_ref(), crate::art::LARGE);
                    s.want_arts(
                        artist.albums.iter().map(|al| al.artwork.as_ref()),
                        crate::art::SMALL,
                        16,
                    );
                }
            },
            |_| {},
        );
    }

    pub fn load_made_for_you(&mut self) {
        if self.offline_mode {
            if self.made_for_you.ready().is_none() {
                self.made_for_you = Load::Failed(OFFLINE_BROWSE_MSG.into());
            }
            return;
        }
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
                let on_page = s.sync || s.page == Page::Library(LibTab::MadeForYou);
                if let Ok(mixes) = &r
                    && on_page
                {
                    s.want_arts(
                        mixes.iter().map(|mix| mix.artwork.as_ref()),
                        crate::art::SMALL,
                        ART_PREFETCH_CAP,
                    );
                }
                if let Some(heavy) = heavy {
                    let heavy_tracks: Vec<Track> = heavy
                        .iter()
                        .filter_map(|it| match it {
                            Item::Track(tr) => Some(tr.clone()),
                            _ => None,
                        })
                        .collect();
                    if !heavy_tracks.is_empty()
                        && s.play_stats
                            .seed_recently_played(&heavy_tracks, crate::recommend::now_unix_secs())
                    {
                        s.persist_play_stats();
                    }
                    if on_page {
                        s.want_arts(heavy.iter().map(Item::artwork), crate::art::SMALL, 16);
                    }
                    s.heavy_rotation = heavy;
                }
                s.store_startup(r, |s| &mut s.made_for_you);
                true
            },
        );
    }

    pub fn toggle_sort_menu(&mut self, tab: LibTab) {
        self.sort_menu = (self.sort_menu != Some(tab)).then_some(tab);
    }

    fn set_sort<T: Copy + Eq>(
        &mut self,
        pick: fn(&mut crate::sort::LibrarySort) -> (&mut T, &mut bool),
        next: T,
        default_desc: bool,
    ) {
        let (cur, desc) = pick(&mut self.library_sort);
        if *cur == next {
            *desc = !*desc;
        } else {
            *cur = next;
            *desc = default_desc;
        }
        self.sort_menu = None;
        self.save_soon();
    }

    pub fn set_album_sort(&mut self, sort: AlbumSort) {
        self.set_sort(
            |s| (&mut s.albums, &mut s.albums_desc),
            sort,
            sort.starts_descending(),
        );
    }

    pub fn set_song_sort(&mut self, sort: SongSort) {
        if sort == SongSort::DateAdded {
            self.backfill_song_dates_from_albums();
        }
        self.set_sort(
            |s| (&mut s.songs, &mut s.songs_desc),
            sort,
            sort.starts_descending(),
        );
    }

    pub fn set_artist_sort(&mut self, sort: ArtistSort) {
        self.set_sort(|s| (&mut s.artists, &mut s.artists_desc), sort, false);
    }

    pub fn load_lyrics(&mut self, track_id: &str) {
        if self.lyrics.get(track_id).is_some_and(load_kept) {
            self.touch_lyrics(track_id);
            return;
        }
        if self.offline_mode {
            return;
        }
        self.store_lyrics(track_id.into(), Load::Loading);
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
        self.touch_lyrics(&id);
    }

    fn touch_lyrics(&mut self, id: &str) {
        let playing = self.now.as_ref().map(|t| t.id.as_str());
        touch_lru(
            &mut self.lyrics,
            &mut self.lyric_order,
            LYRIC_CAP,
            id,
            |k| playing == Some(k),
        );
    }

    // ── Artwork ─────────────────────────────────────────────────────────────

    /// Drops queued background (`SMALL`) artwork fetches that no longer belong to persistent UI
    /// chrome (Now Playing, visible sidebar playlists, or open Queue panel) when navigating away,
    /// releasing their `Loading` slots so revisiting the page can load them again.
    pub(super) fn cancel_stale_art(&mut self) {
        if self.art_loader.queued_normal_count() == 0 {
            return;
        }
        let mut keep: HashSet<String> = HashSet::new();
        if let Some(tpl) = self
            .now
            .as_ref()
            .and_then(|t| t.artwork.as_ref())
            .map(|a| &a.url_template)
            .filter(|t| !t.is_empty())
        {
            keep.insert(tpl.clone());
        }
        if self.sidebar_open && self.lib_playlists.ready().is_some() {
            for pl in self.ordered_playlists().into_iter().take(32) {
                if let Some(art) = pl.artwork.as_ref()
                    && !art.url_template.is_empty()
                {
                    keep.insert(art.url_template.clone());
                }
            }
        }
        if self.panel == super::Panel::Queue {
            for tr in self.queue.upcoming_refs(24) {
                if let Some(art) = tr.artwork.as_ref()
                    && !art.url_template.is_empty()
                {
                    keep.insert(art.url_template.clone());
                }
            }
        }
        let cancelled = self
            .art_loader
            .cancel_normal_except(|tpl| keep.contains(tpl));
        for (tpl, px) in cancelled {
            self.art.cancel(&tpl, px);
        }
    }

    /// Drops every queued artwork request (e.g. on account switch) and releases their `Loading`
    /// slots in [`crate::art::ArtCache`].
    pub(super) fn cancel_all_queued_art(&mut self) {
        for (tpl, px) in self.art_loader.cancel_all_queued() {
            self.art.cancel(&tpl, px);
        }
    }

    pub(super) fn want_arts<'a>(
        &mut self,
        arts: impl IntoIterator<Item = Option<&'a lyra_core::Artwork>>,
        px: u32,
        cap: usize,
    ) {
        if cap == 0 {
            return;
        }
        let mut seen = HashSet::new();
        let mut batch = Vec::with_capacity(cap.min(32));
        for art in arts.into_iter().flatten() {
            if batch.len() >= cap {
                break;
            }
            if !art.url_template.is_empty() && seen.insert(art.url_template.as_str()) {
                batch.push(art.clone());
            }
        }
        if self.sync {
            for art in batch {
                self.want_art(Some(&art), px);
            }
        } else {
            // Push in reverse so the LIFO worker queue pops the first visible cards/rows first
            // while later scroll bursts still jump ahead of offscreen items.
            for art in batch.into_iter().rev() {
                self.want_art(Some(&art), px);
            }
        }
    }

    /// Takes in the covers that finished loading. True when any of them changes the view.
    pub fn drain_art(&mut self) -> bool {
        self.art.finish_batch(self.art_queue.drain()) > 0
    }

    pub fn want_art(&mut self, art: Option<&lyra_core::Artwork>, px: u32) {
        let Some(art) = art.filter(|a| !a.url_template.is_empty()) else {
            return;
        };
        if !self.sync && self.handle.is_none() {
            return;
        }
        if !self.art.claim(&art.url_template, px) {
            return;
        }
        let template = art.url_template.clone();
        let url = art.url(px);
        let offline = self.offline_mode;
        let check_downloads = !self.be.mock
            && (offline
                || !matches!(&self.downloads.collections, Load::Ready(items) if items.is_empty()));
        if self.sync {
            let decoded =
                crate::art::fetch(&self.be, &template, &url, px, check_downloads, offline);
            self.art.finish(template, px, decoded);
            self.dirty = true;
            return;
        }
        let Some(handle) = self.handle.clone() else {
            self.art.cancel(&template, px);
            return;
        };
        let req = crate::art::ArtRequest {
            template: template.clone(),
            url,
            px,
            check_downloads,
            offline_mode: offline,
        };
        let outcome =
            self.art_loader
                .enqueue(req, Some(self.be.clone()), move |tpl, side, decoded| {
                    // Covers that arrive together are shown together, in one redraw.
                    handle.update_if(move |s, tx| {
                        let first = s.art_queue.push(tpl, side, decoded);
                        if side >= crate::art::LARGE {
                            tx.wake_after(Duration::ZERO);
                        } else if first {
                            tx.wake_after(Duration::from_millis(16));
                        }
                        false
                    });
                });
        for (evicted_tpl, evicted_px) in outcome.evicted {
            self.art.cancel(&evicted_tpl, evicted_px);
        }
        if !outcome.accepted {
            self.art.cancel(&template, px);
        }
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
    fn a_favorite_apple_refuses_is_taken_back_and_reported() {
        let mut lyra = player();
        let track = Track {
            id: "907242702".into(),
            title: "Song".into(),
            ..Track::default()
        };
        assert!(!lyra.is_favorite(&track));
        lyra.favorite(&track);
        assert!(
            !lyra.is_favorite(&track),
            "a failed favorites call must put the mark back"
        );
        assert!(lyra.toast.take().is_some());
        lyra.favorites.insert(track.id.clone());
        lyra.favorite(&track);
        assert!(lyra.is_favorite(&track) && lyra.toast.is_some());
        lyra.favorites.clear();
        lyra.favorite(&Track::default());
        assert!(lyra.favorites.is_empty());
    }

    #[test]
    fn upload_does_not_change_favorites_or_offer_the_action() {
        use crate::ui::menu::{Line, MenuTarget, lines};

        let mut app = Lyra::new(Backend::mock(), Saved::default());
        let track = Track {
            id: "i.Uploaded".into(),
            ..Track::default()
        };
        app.favorites.insert(track.id.clone());
        assert!(!app.is_favorite(&track));
        app.favorite(&track);
        assert!(app.favorites.contains(&track.id));

        let target = MenuTarget::Track {
            track: Box::new(track.clone()),
            playlist: None,
        };
        app.now = Some(track);
        for target in [target, MenuTarget::Player] {
            assert!(lines(&app, &target).iter().any(|line| matches!(
                line,
                Line::Item {
                    id: "fav",
                    enabled: false,
                    ..
                }
            )));
        }
    }

    #[test]
    fn add_to_library_reverts_when_the_call_fails() {
        let mut lyra = player();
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
        let mut lyra = player();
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
        let mut lyra = player();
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
        let mut lyra = player();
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
    fn reported_play_refreshes_cached_home_once_and_ignores_an_older_request() {
        let mut app = player();
        #[cfg(feature = "real")]
        assert!(app.history.is_none(), "mock playback must never report");
        app.home = Load::Ready(Vec::new());
        app.load_home();
        let previous = app.home_request;
        assert!(app.home.ready().unwrap().is_empty());
        app.load_home_if_needed(true);
        assert_ne!(app.home_request, previous);
        assert!(!app.finish_home(app.catalog_gen, previous, Ok(Vec::new())));
        assert_eq!(app.home.ready().unwrap()[0].title, "Recently played");
        let refreshed = app.home_request;
        app.load_home();
        assert_eq!(app.home_request, refreshed);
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
            app.home_request,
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
        let mut app = player();
        app.page = Page::Album("visible".into());
        app.back.push(Page::Album("back".into()));
        app.albums
            .insert("visible".into(), Load::Ready(Album::default()));
        app.albums
            .insert("back".into(), Load::Ready(Album::default()));
        let touch = |app: &mut Lyra, id: &str| {
            let (map, order, page, back, extra) = Lyra::album_slot(app);
            touch_page(map, order, id, page, back, extra);
        };
        touch(&mut app, "visible");
        touch(&mut app, "back");
        for i in 0..40 {
            let id = format!("old-{i}");
            app.albums.insert(id.clone(), Load::Ready(Album::default()));
            touch(&mut app, &id);
        }
        assert!(app.albums.contains_key("visible"), "visible page evicted");
        assert!(app.albums.contains_key("back"), "back stack evicted");
        assert!(app.albums.len() <= PAGE_CACHE + 2);
        assert!(!app.albums.contains_key("old-0"));
    }

    #[test]
    fn library_adds_mark_unplayed_and_home_recently_played_seeds_play_stats() {
        let mut app = player();
        app.load_album("album-3");
        let track = app
            .albums
            .get("album-3")
            .and_then(Load::ready)
            .unwrap()
            .tracks[0]
            .clone();
        assert!(!app.play_stats.is_unplayed(&track));

        // Adding the album marks its tracks as added in play_stats -> unplayed.
        app.add_album_to_library("album-3");
        assert!(app.play_stats.is_unplayed(&track));

        // Failed add does not record unplayed.
        let fail = Track {
            id: "fail-library".into(),
            title: "Fail".into(),
            artist: "Nobody".into(),
            ..Track::default()
        };
        app.add_track_to_library(&fail);
        assert!(!app.play_stats.is_unplayed(&fail));

        // Recently Played shelf on Home seeds play_stats so synced plays clear unplayed dot.
        let req = app.home_request;
        assert!(app.finish_home(
            app.catalog_gen,
            req,
            Ok(vec![Shelf {
                id: "recently-played".into(),
                title: "Recently Played".into(),
                items: vec![Item::Track(track.clone())],
            }]),
        ));
        assert!(!app.play_stats.is_unplayed(&track));
        assert_eq!(app.play_stats.play_count(&track), 1);
    }

    #[test]
    fn album_without_popular_flags_enriches_from_artist_top_songs_and_charts() {
        let mut app = player();
        let mut unflagged = lyra_core::mock::album(0);
        for tr in &mut unflagged.tracks {
            tr.popular = false;
        }
        assert!(app.finish_album(app.catalog_gen, "album-0".into(), Ok(unflagged)));
        let ready = app.albums.get("album-0").and_then(Load::ready).unwrap();
        assert_eq!(
            ready
                .tracks
                .iter()
                .filter(|t| app.is_popular_track(t))
                .count(),
            3,
            "missing popular flags should be enriched from artist top songs"
        );

        // Chart shelves also populate popular_track_ids / popular_track_keys.
        let chart_song = Track {
            id: "chart-hit-99".into(),
            title: "Chart Hit".into(),
            artist: "Chart Artist".into(),
            ..Track::default()
        };
        app.record_popular_shelves(&[Shelf {
            id: "songs-most-played".into(),
            title: "Top Songs".into(),
            items: vec![Item::Track(chart_song.clone())],
        }]);
        assert!(app.is_popular_track(&chart_song));
        let library_edition = Track {
            id: "i.otherCopy".into(),
            title: "Chart Hit (Deluxe Edition)".into(),
            artist: "Chart Artist".into(),
            ..Track::default()
        };
        assert!(app.is_popular_track(&library_edition));
    }

    #[test]
    fn set_song_sort_date_added_backfills_missing_song_dates_from_library_albums() {
        let mut app = player();
        app.lib_albums = Load::Ready(vec![
            Album {
                id: "alb-old".into(),
                title: "First Album".into(),
                artist: "Artist A".into(),
                date_added: Some("2022-01-01T00:00:00Z".into()),
                ..Album::default()
            },
            Album {
                id: "alb-new".into(),
                title: "Latest Album".into(),
                artist: "Artist B".into(),
                date_added: Some("2026-04-01T00:00:00Z".into()),
                ..Album::default()
            },
            Album {
                id: "alb-comp".into(),
                title: "Unique Compilation".into(),
                artist: "Various Artists".into(),
                date_added: Some("2024-06-15T00:00:00Z".into()),
                ..Album::default()
            },
        ]);
        app.lib_songs = Load::Ready(vec![
            Track {
                id: "t-old".into(),
                title: "Alpha".into(),
                artist: "Artist A".into(),
                album: "First Album".into(),
                date_added: None,
                ..Track::default()
            },
            Track {
                id: "t-new".into(),
                title: "Zebra".into(),
                artist: "Artist B".into(),
                album: "Latest Album".into(),
                date_added: None,
                ..Track::default()
            },
            Track {
                id: "t-comp".into(),
                title: "Middle".into(),
                artist: "Guest Artist".into(),
                album: "Unique Compilation".into(),
                date_added: None,
                ..Track::default()
            },
            Track {
                id: "t-keep".into(),
                title: "Keep Date".into(),
                artist: "Artist A".into(),
                album: "First Album".into(),
                date_added: Some("2025-12-25T00:00:00Z".into()),
                ..Track::default()
            },
        ]);

        let gen_before = app.lib_view_cache.borrow().generation();
        app.set_song_sort(SongSort::DateAdded);
        assert_eq!(app.library_sort.songs, SongSort::DateAdded);
        assert!(app.library_sort.songs_desc);
        assert!(app.lib_view_cache.borrow().generation() > gen_before);

        let songs = app.lib_songs.ready().unwrap();
        assert_eq!(songs[0].date_added.as_deref(), Some("2022-01-01T00:00:00Z"));
        assert_eq!(songs[1].date_added.as_deref(), Some("2026-04-01T00:00:00Z"));
        assert_eq!(songs[2].date_added.as_deref(), Some("2024-06-15T00:00:00Z"));
        assert_eq!(
            songs[3].date_added.as_deref(),
            Some("2025-12-25T00:00:00Z"),
            "existing song date_added must not be overwritten"
        );
    }

    #[test]
    fn backfill_song_traits_from_albums_populates_missing_traits_and_preserves_existing() {
        use lyra_core::AudioTraits;

        let mut app = player();
        app.lib_albums = Load::Ready(vec![
            Album {
                id: "alb-hires".into(),
                title: "Random Access Memories".into(),
                artist: "Daft Punk".into(),
                traits: AudioTraits {
                    lossless: true,
                    hi_res_lossless: true,
                    atmos: true,
                },
                ..Album::default()
            },
            Album {
                id: "alb-lossless".into(),
                title: "Unique Soundtrack".into(),
                artist: "Various Artists".into(),
                traits: AudioTraits {
                    lossless: true,
                    hi_res_lossless: false,
                    atmos: false,
                },
                ..Album::default()
            },
        ]);
        app.lib_songs = Load::Ready(vec![
            Track {
                id: "t-by-id".into(),
                title: "Give Life Back to Music".into(),
                artist: "Daft Punk".into(),
                album: "Other Name".into(),
                album_id: Some("alb-hires".into()),
                traits: AudioTraits::default(),
                ..Track::default()
            },
            Track {
                id: "t-by-title-artist".into(),
                title: "Get Lucky".into(),
                artist: "Daft Punk".into(),
                album: "Random Access Memories".into(),
                album_id: None,
                traits: AudioTraits::default(),
                ..Track::default()
            },
            Track {
                id: "t-by-unique-title".into(),
                title: "Theme".into(),
                artist: "Guest Composer".into(),
                album: "Unique Soundtrack".into(),
                album_id: None,
                traits: AudioTraits::default(),
                ..Track::default()
            },
            Track {
                id: "t-keep".into(),
                title: "Already Tagged".into(),
                artist: "Daft Punk".into(),
                album: "Random Access Memories".into(),
                traits: AudioTraits {
                    lossless: true,
                    hi_res_lossless: false,
                    atmos: false,
                },
                ..Track::default()
            },
        ]);

        let gen_before = app.lib_view_cache.borrow().generation();
        app.backfill_song_traits_from_albums();
        assert!(app.lib_view_cache.borrow().generation() > gen_before);

        let songs = app.lib_songs.ready().unwrap();
        assert!(
            songs[0].traits.lossless && songs[0].traits.hi_res_lossless && songs[0].traits.atmos
        );
        assert!(
            songs[1].traits.lossless && songs[1].traits.hi_res_lossless && songs[1].traits.atmos
        );
        assert!(
            songs[2].traits.lossless && !songs[2].traits.hi_res_lossless && !songs[2].traits.atmos
        );
        assert!(
            songs[3].traits.lossless && !songs[3].traits.hi_res_lossless && !songs[3].traits.atmos,
            "existing song traits must not be overwritten"
        );
    }

    #[test]
    fn toggle_artist_top_songs_expands_merges_popular_tracks_dedupes_and_collapses() {
        let mut app = player();
        app.go(Page::Artist("artist-2".into()));
        let initial_len = app
            .artists
            .get("artist-2")
            .and_then(Load::ready)
            .unwrap()
            .top_songs
            .len();
        assert_eq!(initial_len, 9);
        assert_eq!(app.expanded_shelf, None);

        // First toggle expands and merges additional non-duplicate songs from artist_top_songs.
        app.toggle_artist_top_songs("artist-2");
        assert_eq!(app.expanded_shelf.as_deref(), Some(ARTIST_TOP_SONGS_SHELF));
        let expanded_tracks = app
            .artists
            .get("artist-2")
            .and_then(Load::ready)
            .unwrap()
            .top_songs
            .clone();
        assert_eq!(expanded_tracks.len(), 15);
        let unique_ids: HashSet<&str> = expanded_tracks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(unique_ids.len(), expanded_tracks.len());
        assert!(expanded_tracks.iter().all(|t| app.is_popular_track(t)));
        assert!(
            app.popular_artists_fetched
                .contains(&artist_top_songs_marker("artist-2"))
        );

        // Collapsing resets expanded_shelf without losing the merged top songs.
        app.toggle_artist_top_songs("artist-2");
        assert_eq!(app.expanded_shelf, None);
        assert_eq!(
            app.artists
                .get("artist-2")
                .and_then(Load::ready)
                .unwrap()
                .top_songs
                .len(),
            15
        );

        // Re-expanding does not duplicate songs or spam fetches.
        app.toggle_artist_top_songs("artist-2");
        assert_eq!(app.expanded_shelf.as_deref(), Some(ARTIST_TOP_SONGS_SHELF));
        assert_eq!(
            app.artists
                .get("artist-2")
                .and_then(Load::ready)
                .unwrap()
                .top_songs
                .len(),
            15
        );

        // Failed fetch clears the dedupe marker so a subsequent expand can retry.
        let marker = artist_top_songs_marker("artist-9");
        app.popular_artists_fetched.insert(marker.clone());
        assert!(!app.finish_artist_top_songs(
            app.catalog_gen,
            "artist-9",
            &marker,
            Err(lyra_core::Error::Network("timeout".into())),
        ));
        assert!(!app.popular_artists_fetched.contains(&marker));

        // Navigating away resets expanded_shelf automatically.
        app.go(Page::Home);
        assert_eq!(app.expanded_shelf, None);
    }

    #[test]
    fn a_library_change_restarts_the_lists_still_loading() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.defer_spawns = true;
        app.go(Page::Library(LibTab::Songs));
        assert!(matches!(app.lib_songs, Load::Loading));
        app.go(Page::Home);
        app.refresh_library_lists(LibraryAdd::Playlist);
        app.go(Page::Library(LibTab::Songs));
        while !app.deferred_spawns.is_empty() {
            app.deferred_spawns.remove(0)(&mut app);
        }
        assert!(app.lib_songs.ready().is_some(), "Songs never loaded");
    }

    #[test]
    fn try_again_loads_the_part_that_failed() {
        let failed = || "offline".to_string();
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        // The saved list of the last run is there before Apple answers.
        app.lib_artists = Load::Ready(app.be.catalog.library_artists().unwrap());
        app.go(Page::Library(LibTab::Artists));
        let id = app.library_artist_id.clone().unwrap();
        app.lib_artist_detail
            .insert(id.clone(), Load::Failed(failed()));
        app.retry_load();
        assert!(app.lib_artist_detail[&id].ready().is_some());

        app.go(Page::Search);
        app.genres = Load::Failed(failed());
        app.retry_load();
        assert!(app.genres.ready().is_some());

        app.go(Page::Browse);
        app.browse = Load::Failed(failed());
        app.go(Page::Browse);
        assert!(app.browse.ready().is_some());
    }

    #[test]
    fn refresh_startup_catalog_resets_in_flight_loading_slots_so_stale_responses_cannot_strand_them()
     {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.defer_spawns = true;
        app.page = Page::Radio;

        // Start loading Radio before startup account restoration bumps `catalog_gen`.
        app.load_radio();
        assert!(matches!(app.radio, Load::Loading));
        assert_eq!(app.deferred_spawns.len(), 1);
        let stale_radio_cb = app.deferred_spawns.remove(0);

        // `refresh_startup_catalog` bumps `catalog_gen`, resets `Loading` slots to `Idle`, and
        // re-triggers `ensure_page(&Page::Radio)`.
        app.refresh_startup_catalog();
        assert!(matches!(app.radio, Load::Loading));

        // Delivering the stale response from the previous epoch must be dropped safely.
        stale_radio_cb(&mut app);
        assert!(matches!(app.radio, Load::Loading));

        // Draining the refreshed spawns loads Radio to `Load::Ready` instead of sticking forever!
        while !app.deferred_spawns.is_empty() {
            let cb = app.deferred_spawns.remove(0);
            cb(&mut app);
        }
        assert!(
            matches!(app.radio, Load::Ready(_)),
            "radio must load after refresh_startup_catalog instead of sticking on Loading"
        );
    }

    #[test]
    fn offline_mode_marks_uncached_pages_failed_instead_of_infinite_loading_skeleton() {
        let mut app = Lyra::new(
            Backend::mock(),
            Saved {
                offline_mode: true,
                ..Saved::default()
            },
        );
        app.sync = true;

        app.load_home();
        app.load_browse();
        app.load_radio();
        app.load_album("album-0");

        assert!(matches!(app.home, Load::Failed(_)));
        assert!(matches!(app.browse, Load::Failed(_)));
        assert!(matches!(app.radio, Load::Failed(_)));
        assert!(matches!(app.albums.get("album-0"), Some(Load::Failed(_))));
    }
}
