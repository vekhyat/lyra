//! Lyra's state and everything that changes it. Views (in `ui/`) only read it.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::time::Duration;

use lyra_core::{
    Album, Artist, AudioOutputDevice, BrowseHome, EqualizerSettings, Genre, GenreDetail, Item,
    Lyrics, PlayerStatus, Playlist, QualityPref, RadioHome, SearchResults, SearchSuggestions,
    Shelf, StreamQuality, Track,
};
use rune::{AppHandle, Latest, TextEdit, WindowHandle};
use serde::{Deserialize, Serialize};

use crate::art::ArtCache;
use crate::backend::Backend;
use crate::notify::Notifier;
use crate::progress::Progress;
use crate::queue::{Queue, Start};
use crate::sort::{LibrarySort, LibraryViewCache};
use crate::tray::TrayController;
use crate::ui::add_playlist::AddPlaylistMenu;
use crate::ui::menu::{OpenMenu, RowDrag};
use crate::ui::mini::MiniState;
use crate::ui::new_playlist::NewPlaylistEditor;

mod account;
mod autoplay;
mod catalog;
mod desktop;
pub mod downloads;
mod lyrics;
mod playback;
mod playlist_edit;
mod playlists;
mod prefs;
mod search;
mod sound;
mod startup;
mod station;
mod updates;

pub use account::{AccountUi, DrmUi, SettingsState};
pub use desktop::FrameLaunch;
pub use playlists::{PlaylistDrag, PlaylistMenu, apply_track_order, is_favorite_songs};
pub use prefs::{Appearance, Saved, WindowFrame, load_saved};
pub use sound::TrackInfoSheet;
pub use updates::UpdateUi;

// ── Navigation ───────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LibTab {
    #[default]
    Recent,
    Artists,
    Albums,
    Songs,
    MadeForYou,
    Playlists,
    Downloaded,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Page {
    #[default]
    Home,
    /// Charts and genre categories. Sidebar label is "New".
    Browse,
    Radio,
    Search,
    Genre(String),
    Library(LibTab),
    Album(String),
    Playlist(String),
    Artist(String),
    Settings,
}

impl Page {
    /// A stable key for page presence transitions.
    pub fn key(&self) -> String {
        match self {
            Page::Home => "home".into(),
            Page::Browse => "browse".into(),
            Page::Radio => "radio".into(),
            Page::Search => "search".into(),
            Page::Genre(id) => format!("genre-{id}"),
            Page::Library(t) => format!("library-{t:?}"),
            Page::Album(id) => format!("album-{id}"),
            Page::Playlist(id) => format!("playlist-{id}"),
            Page::Artist(id) => format!("artist-{id}"),
            Page::Settings => "settings".into(),
        }
    }
}

/// What a side drawer in the main window shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Panel {
    #[default]
    None,
    Lyrics,
    Queue,
}

#[derive(Clone, Debug, Default)]
pub enum Load<T> {
    #[default]
    Idle,
    Loading,
    Ready(T),
    Failed(String),
}

impl<T> Load<T> {
    pub fn ready(&self) -> Option<&T> {
        if let Load::Ready(v) = self {
            Some(v)
        } else {
            None
        }
    }
    pub fn is_idle(&self) -> bool {
        matches!(self, Load::Idle)
    }
    fn from(r: lyra_core::Result<T>) -> Self {
        match r {
            Ok(v) => Load::Ready(v),
            Err(e) => Load::Failed(e.to_string()),
        }
    }
}

// ── State ────────────────────────────────────────────────────────────────────

/// Only the latest pending request may replace the active queue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingPlay {
    Album {
        id: String,
        start: Start,
    },
    Playlist {
        id: String,
        start: Start,
    },
    /// The ID is unknown while creating a station from a song or artist.
    Station {
        id: Option<String>,
    },
}

/// A short notice, shown until `until` (a [`Lyra::clock`] time).
#[derive(Clone, Debug, PartialEq)]
pub struct Toast {
    pub text: String,
    pub until: f64,
}

pub struct Lyra {
    pub be: Backend,
    pub handle: Option<AppHandle<Lyra>>,
    pub mpris: Option<lyra_mpris::Mpris>,
    /// Keeps the computer from suspending on its own while a song plays.
    pub keep_awake: crate::keep_awake::KeepAwake,
    /// Headless renders run backend calls inline so snapshots are deterministic.
    pub sync: bool,
    /// Set by inline work so `poll` reports the change.
    pub dirty: bool,
    startup: startup::Snapshots,
    pub downloads: downloads::State,
    pub media_cache_gib: u32,
    pub clock: f64,

    pub page: Page,
    pub expanded_shelf: Option<String>,
    pub back: Vec<Page>,
    pub fwd: Vec<Page>,
    pub sidebar_open: bool,
    /// Transient overlay state when the window is narrow and the sidebar auto-collapses.
    pub sidebar_overlay: bool,
    /// `matched` id of the artwork flying into the page hero (the card that was clicked).
    pub hero_match: Option<String>,
    /// The in-app "…" menu (where the system has no pop-up menu).
    pub menu: Option<OpenMenu>,
    /// Active playlist track row drag state, when reordering a user playlist.
    pub row_drag: Option<RowDrag>,
    pub track_order: BTreeMap<String, Vec<String>>,

    pub home: Load<Vec<Shelf>>,
    pub browse: Load<BrowseHome>,
    pub genres: Load<Vec<Genre>>,
    pub genre_pages: HashMap<String, Load<GenreDetail>>,
    pub albums: HashMap<String, Load<Album>>,
    pub playlists: HashMap<String, Load<Playlist>>,
    pub artists: HashMap<String, Load<Artist>>,
    album_lru: VecDeque<String>,
    playlist_lru: VecDeque<String>,
    artist_lru: VecDeque<String>,
    genre_lru: VecDeque<String>,
    lib_artist_lru: VecDeque<String>,
    pub lib_albums: Load<Vec<Album>>,
    pub lib_songs: Load<Vec<Track>>,
    pub lib_playlists: Load<Vec<Playlist>>,
    pub lib_artists: Load<Vec<Artist>>,
    pub lib_artist_detail: HashMap<String, Load<Artist>>,
    pub library_artist_id: Option<String>,
    pub made_for_you: Load<Vec<Playlist>>,
    /// What the user plays most, shown under the Made for You mixes. Empty until loaded or
    /// when Apple has none.
    pub heavy_rotation: Vec<Item>,
    pub album_filter: TextEdit,
    pub song_filter: TextEdit,
    pub artist_filter: TextEdit,
    pub sort_menu: Option<LibTab>,
    pub library_sort: LibrarySort,
    pub(crate) lib_view_cache: RefCell<LibraryViewCache>,
    pub pinned_playlists: Vec<String>,
    pub playlist_order: Vec<String>,
    pub playlist_menu: Option<PlaylistMenu>,
    pub playlist_drag: Option<PlaylistDrag>,
    /// The new-playlist sheet, when it is open.
    pub new_playlist: Option<NewPlaylistEditor>,
    /// The Add to Playlist menu, when it is open.
    pub add_playlist: Option<AddPlaylistMenu>,
    playlist_seq: u64,
    /// Playlists created this session. A library refresh keeps them if Apple has
    /// not listed the new resource yet.
    session_playlists: Vec<Playlist>,
    pub recent: Load<Vec<Item>>,
    pub radio: Load<RadioHome>,
    /// Identifies requests even when the same station is opened twice.
    station_seq: u64,
    pub autoplay: bool,
    pub recommendations: autoplay::Recommendations,
    /// Why a station did not start, shown on Radio and the playbar.
    pub station_notice: Option<String>,
    pub pending_play: Option<PendingPlay>,

    pub query: TextEdit,
    pub recent_searches: Vec<String>,
    pub suggestions: SearchSuggestions,
    pub results: Load<SearchResults>,
    pub results_for: String,
    pub suggest: Latest<(u64, String, SearchSuggestions)>,
    pub searcher: Latest<(u64, String, Result<SearchResults, String>)>,
    pub search_focused: bool,

    pub queue: Queue,
    pub now: Option<Track>,
    pub status: PlayerStatus,
    pub quality: Option<StreamQuality>,
    pub pref: QualityPref,
    pub progress: Progress,
    pub volume: f32,
    pub output_picker_open: bool,
    pub output_devices: Load<Vec<AudioOutputDevice>>,
    pub output_device: Option<String>,
    pub output_error: Option<String>,
    pub eq_open: bool,
    pub eq_preset_menu_open: bool,
    pub equalizer: EqualizerSettings,
    /// Song "Get Info" sheet. Holds the track, including its composer credit.
    pub info_sheet: Option<TrackInfoSheet>,
    pub fullscreen: bool,
    /// Headless scene: draw every focus ring so the accent stroke can be checked on glass.
    pub focus_preview: bool,
    /// Ctrl/Cmd+L asked to reveal the playing song. Stays set until its row exists.
    pub reveal_current: bool,
    pub fs_panel: Panel,
    pub panel: Panel,
    pub lyrics: HashMap<String, Load<Lyrics>>,
    /// Least recently played lyric ids. The cap evicts from the front.
    lyric_order: VecDeque<String>,
    pub lyric_line: Option<usize>,
    /// Playback position the active line's word fill is painted at; `None` when the active
    /// line has no word timing or no lyrics are on screen (so the view isn't rebuilt for it).
    pub lyric_fill_ms: Option<f64>,
    /// Set when the active line moved and the scroller has not caught up yet.
    lyric_scroll_pending: bool,
    lyric_glide: Option<lyrics::Glide>,
    /// True after a tick that saw a hand-scroll hold, so the next quiet tick follows again.
    lyric_was_held: bool,
    /// Full-screen lyric viewport, in points, from its layout. Zero until it has been laid out.
    fs_lyric_w: f32,
    fs_lyric_h: f32,
    pub lyric_hand: crate::ui::lyrics::HandScroll,
    pub art: ArtCache,
    status_in_flight: bool,
    last_status: f64,
    ended_handled: bool,
    play_seq: u64,
    /// Bumped when the Apple account changes. In-flight catalog calls carry the old
    /// value and their results are dropped.
    catalog_gen: u64,
    /// Session expiry is applied once. A following 401 must not sign out again.
    session_expired: bool,
    /// Consecutive `status()` failures for the current `play_seq`.
    status_failures: u8,
    /// Only retry AAC that opened before the saved lossless session was ready.
    lossless_upgrade_pending: bool,

    /// Catalog song ids marked favourite in this session. The public favorites API
    /// has no read call, so this starts empty and only tracks toggles.
    pub favorites: HashSet<String>,
    /// How many times each song's favourite mark was toggled. A failed request only
    /// reverts the mark when it is still the latest toggle.
    favorite_gen: HashMap<String, u64>,
    /// Resources added this session (`album:id`, `song:id`, …). Combined with
    /// each model's `in_library` flag, which comes from `include=library`.
    pub library_added: HashSet<String>,
    /// Bumped when a library list is refreshed so an older fetch cannot overwrite it.
    library_epoch: u64,
    /// Transient "Link copied" notice. `until` is a `clock` timestamp.
    pub toast: Option<Toast>,
    pub settings: SettingsState,
    pub reduce_motion: bool,
    pub reduce_transparency: bool,
    pub appearance: Appearance,
    pub saved: Saved,
    /// The window moved or resized since prefs were last written.
    pub placement_dirty: bool,
    /// The window's current frame, as `Saved::window`.
    pub window: Option<(i32, i32, u32, u32, bool)>,
    /// Native window handle for runtime window-level changes (always-on-top).
    pub window_handle: Option<WindowHandle>,
    /// Whether Lyra's window currently has focus (suppresses track-change notifications).
    pub window_focused: bool,
    /// Compact MiniPlayer state (square artwork or strip, always-on-top, drawer).
    pub mini: MiniState,
    /// Desktop track-change notifications toggle (off by default).
    pub notifications: bool,
    notifier: Notifier,
    last_notified_track: Option<String>,
    last_window_title: String,
    tray: Option<TrayController>,
    /// Software Update: the latest release and any install in progress.
    pub update: updates::UpdateState,
    /// Check GitHub for a newer Lyra at launch and twice a day.
    pub auto_update_check: bool,
    /// Settings choice: who draws the window frame (next launch).
    pub window_frame: WindowFrame,
    /// How the window asked for its frame when it opened (the frame can't change while open).
    pub frame_launch: FrameLaunch,
    /// Headless scenes only: draw as if Rune had drawn its own frame with this much room for its
    /// caption buttons at the trailing edge (`ui::view`).
    pub frame_preview: Option<f32>,
    /// The Breeze window button under the pointer.
    pub caption_hover: Option<crate::ui::caption::CaptionButton>,
    /// How far the page has scrolled content up under the top bar, 0 to 1 over its first
    /// points: the window buttons' backdrop follows it (`ui::caption`).
    pub scroll_shade: rune::Live<f32>,
}

impl Lyra {
    pub fn new(be: Backend, saved: Saved) -> Self {
        // Catalog retries sleep. This constructor runs on the UI thread.
        #[cfg(feature = "real")]
        lyra_apple::forbid_retries_on_this_thread();
        let startup = startup::Snapshots::new(!be.mock);
        Lyra {
            home: startup.read("home"),
            lib_albums: startup.read("albums"),
            lib_songs: startup.read("songs"),
            lib_playlists: startup.read("playlists"),
            lib_artists: startup.read("artists"),
            made_for_you: startup.read("made-for-you"),
            heavy_rotation: startup
                .read("heavy-rotation")
                .ready()
                .cloned()
                .unwrap_or_default(),
            recent: startup.read("recent"),
            startup,
            be,
            handle: None,
            mpris: None,
            keep_awake: Default::default(),
            sync: false,
            dirty: false,
            downloads: downloads::State::default(),
            media_cache_gib: saved.media_cache_gib,
            clock: 0.0,
            page: saved.page.clone(),
            expanded_shelf: None,
            back: Vec::new(),
            fwd: Vec::new(),
            sidebar_open: saved.sidebar_open,
            sidebar_overlay: false,
            hero_match: None,
            menu: None,
            row_drag: None,
            track_order: saved.track_order.clone(),
            browse: Load::Idle,
            genres: Load::Idle,
            genre_pages: HashMap::new(),
            albums: HashMap::new(),
            playlists: HashMap::new(),
            artists: HashMap::new(),
            album_lru: VecDeque::new(),
            playlist_lru: VecDeque::new(),
            artist_lru: VecDeque::new(),
            genre_lru: VecDeque::new(),
            lib_artist_lru: VecDeque::new(),
            lib_artist_detail: HashMap::new(),
            library_artist_id: None,
            album_filter: TextEdit::new(""),
            song_filter: TextEdit::new(""),
            artist_filter: TextEdit::new(""),
            sort_menu: None,
            library_sort: saved.library_sort,
            lib_view_cache: RefCell::new(LibraryViewCache::default()),
            pinned_playlists: saved.pinned_playlists.clone(),
            playlist_order: saved.playlist_order.clone(),
            playlist_menu: None,
            playlist_drag: None,
            new_playlist: None,
            add_playlist: None,
            playlist_seq: 0,
            session_playlists: Vec::new(),
            radio: Load::Idle,
            station_seq: 0,
            autoplay: saved.autoplay,
            recommendations: Default::default(),
            station_notice: None,
            pending_play: None,
            query: TextEdit::new(""),
            recent_searches: saved.recent_searches.clone(),
            suggestions: SearchSuggestions::default(),
            results: Load::Idle,
            results_for: String::new(),
            suggest: Latest::default().debounce(Duration::from_millis(90)),
            searcher: Latest::default().debounce(Duration::from_millis(260)),
            search_focused: false,
            queue: Queue::default(),
            now: None,
            status: PlayerStatus::default(),
            quality: None,
            pref: saved.quality,
            progress: Progress::default(),
            volume: saved.volume.clamp(0.0, 1.0),
            output_picker_open: false,
            output_devices: Load::Idle,
            output_device: saved.output_device.clone(),
            output_error: None,
            eq_open: false,
            eq_preset_menu_open: false,
            equalizer: saved.equalizer.clone(),
            info_sheet: None,
            fullscreen: false,
            focus_preview: false,
            reveal_current: false,
            fs_panel: Panel::Lyrics,
            panel: Panel::None,
            lyrics: HashMap::new(),
            lyric_order: VecDeque::new(),
            lyric_line: None,
            lyric_fill_ms: None,
            lyric_scroll_pending: false,
            lyric_glide: None,
            lyric_was_held: false,
            fs_lyric_w: 0.0,
            fs_lyric_h: 0.0,
            lyric_hand: crate::ui::lyrics::HandScroll::new(),
            art: ArtCache::default(),
            status_in_flight: false,
            last_status: -1.0,
            ended_handled: false,
            play_seq: 0,
            catalog_gen: 0,
            session_expired: false,
            status_failures: 0,
            lossless_upgrade_pending: false,
            favorites: HashSet::new(),
            favorite_gen: HashMap::new(),
            library_added: HashSet::new(),
            library_epoch: 0,
            toast: None,
            settings: SettingsState::default(),
            reduce_motion: saved.reduce_motion,
            reduce_transparency: saved.reduce_transparency,
            appearance: saved.appearance,
            window: saved.window,
            mini: MiniState {
                active: saved.miniplayer,
                style: saved.miniplayer_style,
                on_top: saved.miniplayer_on_top,
                panel: Panel::None,
                controls_pinned: false,
            },
            notifications: saved.notifications,
            auto_update_check: saved.check_updates,
            window_frame: saved.window_frame,
            frame_launch: FrameLaunch::detect(saved.window_frame),
            frame_preview: None,
            caption_hover: None,
            scroll_shade: rune::Live::new(0.0),
            saved,
            placement_dirty: false,
            window_handle: None,
            window_focused: true,
            notifier: Notifier::default(),
            last_notified_track: None,
            last_window_title: "Lyra".into(),
            tray: None,
            update: updates::UpdateState::default(),
        }
    }

    // ── Background work ─────────────────────────────────────────────────────

    /// Runs `work` against the backend on a `rune::task` worker and applies its answer on the
    /// UI thread (`AppHandle::update_if`); `apply` returns whether the view changed. Headless
    /// renders run it inline.
    pub fn spawn<T: Send + 'static>(
        &mut self,
        name: &'static str,
        work: impl FnOnce(&Backend) -> T + Send + 'static,
        apply: impl FnOnce(&mut Lyra, T) -> bool + Send + 'static,
    ) {
        let be = self.be.clone();
        install_panic_capture();
        if self.sync {
            let changed = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&be)))
            {
                Ok(out) => apply(self, out),
                Err(payload) => {
                    let msg = panic_message(name, &payload);
                    log::error!("{msg}");
                    self.fail_inflight(&msg);
                    true
                }
            };
            self.dirty |= changed;
            return;
        }
        let Some(handle) = self.handle.clone() else {
            return;
        };
        if let Err(e) = rune::task::spawn(name, move || {
            let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&be)));
            handle.update_if(move |s, _| match out {
                Ok(value) => apply(s, value),
                Err(payload) => {
                    let msg = panic_message(name, &payload);
                    log::error!("{msg}");
                    s.fail_inflight(&msg);
                    true
                }
            });
        }) {
            log::warn!("could not start {name}: {e}");
        }
    }

    /// A panicked worker never returns, so the apply callback cannot run. Mark every
    /// slot it might have left `Loading` as `Failed` so the page can be retried.
    fn fail_inflight(&mut self, msg: &str) {
        fail_slot(&mut self.home, msg);
        fail_slot(&mut self.browse, msg);
        fail_slot(&mut self.genres, msg);
        fail_slot(&mut self.radio, msg);
        fail_slot(&mut self.recent, msg);
        fail_slot(&mut self.lib_albums, msg);
        fail_slot(&mut self.lib_songs, msg);
        fail_slot(&mut self.lib_playlists, msg);
        fail_slot(&mut self.lib_artists, msg);
        fail_slot(&mut self.made_for_you, msg);
        fail_slot(&mut self.results, msg);
        fail_slot(&mut self.settings.lossless, msg);
        self.settings.lossless_request = None;
        for slot in self.albums.values_mut() {
            fail_slot(slot, msg);
        }
        for slot in self.playlists.values_mut() {
            fail_slot(slot, msg);
        }
        for slot in self.artists.values_mut() {
            fail_slot(slot, msg);
        }
        for slot in self.lyrics.values_mut() {
            fail_slot(slot, msg);
        }
    }

    pub fn show_toast(&mut self, text: impl Into<String>) {
        self.toast = Some(Toast {
            text: text.into(),
            until: self.clock + 2.2,
        });
    }

    /// First data: stored credentials (or a signed-out developer token), then Home.
    /// Catalog loads run after credentials are applied so signed-out charts use the
    /// developer token instead of racing it.
    pub fn boot(&mut self) {
        #[cfg(feature = "real")]
        if let (Some(native), Some(handle)) = (&self.be.native, self.handle.clone()) {
            native.set_end_waker(move || {
                handle.update_if(|s, tx| {
                    // A late wake from a retired track is harmless: fetch the
                    // current status under the usual sequence and seek guards.
                    s.last_status = -1.0;
                    tx.wake_after(Duration::ZERO);
                    false
                });
            });
        }
        // Lossless status initializes the playback backend. Headless real renders only need the catalog.
        if !self.sync || self.be.mock {
            self.refresh_lossless();
            self.restore_audio_prefs();
        }
        // A fresh install: fetch the FairPlay libraries before anything else, with progress.
        if !self.sync && !self.be.mock && !crate::setup::installed() {
            self.settings.runtime_missing = true;
            self.install_runtime();
        }
        self.prefetch_startup_art();
        self.boot_downloads();
        self.restore_account();
        self.boot_updates();
    }

    // ── Navigation ──────────────────────────────────────────────────────────

    pub fn go(&mut self, page: Page) {
        if page == self.page {
            return;
        }
        self.note_search_in_use();
        self.reveal_current = false;
        self.expanded_shelf = None;
        self.sort_menu = None;
        let prev = std::mem::replace(&mut self.page, page.clone());
        push_history(&mut self.back, prev);
        self.fwd.clear();
        self.ensure_page(&page);
        self.save_soon();
    }

    /// Navigate with the clicked artwork flying into the destination's hero.
    pub fn go_from(&mut self, page: Page, matched: String) {
        self.hero_match = Some(matched);
        self.go(page);
    }

    pub fn go_back(&mut self) {
        if let Some(p) = self.back.pop() {
            let cur = std::mem::replace(&mut self.page, p.clone());
            self.fwd.push(cur);
            self.hero_match = None;
            self.ensure_page(&p);
        }
    }

    pub fn go_forward(&mut self) {
        if let Some(p) = self.fwd.pop() {
            let cur = std::mem::replace(&mut self.page, p.clone());
            push_history(&mut self.back, cur);
            self.hero_match = None;
            self.ensure_page(&p);
        }
    }

    pub fn open_item(&mut self, item: &Item, matched: String) {
        match item {
            Item::Album(a) => self.go_from(Page::Album(a.id.clone()), matched),
            Item::Playlist(p) => self.go_from(Page::Playlist(p.id.clone()), matched),
            Item::Artist(a) => self.go_from(Page::Artist(a.id.clone()), matched),
            Item::Station(st) => self.open_station(st.clone()),
            Item::Track(t) => {
                let t = t.clone();
                self.play_tracks(vec![t], Start::Track(0));
            }
        }
    }
}

const HISTORY_CAP: usize = 64;

fn push_history(stack: &mut Vec<Page>, page: Page) {
    stack.push(page);
    if stack.len() > HISTORY_CAP {
        stack.drain(..stack.len() - HISTORY_CAP);
    }
}

thread_local! {
    static LAST_PANIC: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

fn fail_slot<T>(slot: &mut Load<T>, msg: &str) {
    if matches!(slot, Load::Loading) {
        *slot = Load::Failed(msg.to_string());
    }
}

fn panic_message(name: &str, payload: &(dyn std::any::Any + Send)) -> String {
    let captured = LAST_PANIC.with(|slot| slot.borrow_mut().take());
    let detail = captured
        .or_else(|| {
            payload
                .downcast_ref::<&str>()
                .map(|msg| (*msg).to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
        })
        .unwrap_or_else(|| "background task panicked".into());
    let detail = redact_panic(&detail);
    format!("{name} failed: {detail}")
}

fn install_panic_capture() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let msg = info
                .payload_as_str()
                .map(str::to_string)
                .unwrap_or_else(|| info.to_string());
            LAST_PANIC.with(|slot| *slot.borrow_mut() = Some(msg));
            prev(info);
        }));
    });
}

fn redact_panic(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("eyJ") {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let end = tail
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.'))
            .unwrap_or(tail.len());
        if end >= 8 && tail[..end].matches('.').count() == 2 {
            out.push_str("<redacted>");
            rest = &tail[end..];
        } else {
            out.push_str("eyJ");
            rest = &tail[3..];
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panicked_load_becomes_failed_and_can_retry() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.home = Load::Loading;
        app.spawn(
            "home",
            |_| panic!("boom eyJhbGciOiJub25lIn0.eyJleHAiOjF9.e30"),
            |_: &mut Lyra, _: ()| {
                panic!("apply must not run after a panic");
            },
        );
        match &app.home {
            Load::Failed(msg) => {
                assert!(msg.contains("boom"), "{msg}");
                assert!(!msg.contains("eyJ"), "{msg}");
            }
            other => panic!("slot stuck: {other:?}"),
        }
        app.retry_load();
        assert!(matches!(app.home, Load::Ready(_)));
    }
}
