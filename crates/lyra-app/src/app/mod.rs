//! Lyra's state and everything that changes it. Views (in `ui/`) only read it.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::time::Duration;

use lyra_core::{
    Album, Artist, AudioOutputDevice, BrowseHome, DEFAULT_CROSSFADE_SECS, EqualizerSettings, Genre,
    GenreDetail, Item, LoudnessSettings, Lyrics, PlaybackPref, PlayerStatus, Playlist, QualityPref,
    RadioHome, SearchResults, SearchSuggestions, Shelf, SingAlongSettings, SpatialMode,
    StreamQuality, Track, TransitionMode,
};
use rune::{AppHandle, Latest, TextEdit, WindowHandle};
use serde::{Deserialize, Serialize};

use crate::art::{ArtCache, ArtDeliveryQueue, ArtLoader};
use crate::backend::Backend;
use crate::notify::Notifier;
use crate::progress::Progress;
use crate::queue::{Queue, Start};
use crate::sort::{LibrarySort, LibraryViewCache};
use crate::tray::TrayController;
use crate::ui::add_playlist::AddPlaylistMenu;
use crate::ui::menu::{MenuTarget, OpenMenu, RowDrag};
use crate::ui::mini::MiniState;
use crate::ui::new_playlist::NewPlaylistEditor;

mod account;
mod automix;
mod autoplay;
mod catalog;
mod desktop;
pub mod downloads;
mod duplicates;
mod lyrics;
mod playback;
mod playlist_edit;
mod playlists;
mod prefs;
mod scrobble;
mod search;
mod smart_playlists;
mod sound;
mod startup;
mod station;
mod updates;

pub use account::{AccountUi, DrmUi, SettingsState};
pub use desktop::FrameLaunch;
pub use duplicates::DuplicateState;
pub use playlists::{PlaylistDrag, PlaylistMenu, apply_track_order, is_favorite_songs};
pub use prefs::{Appearance, PlaybarStyle, Saved, SidebarLogo, WindowFrame, load_saved};
pub use scrobble::{LastFmState, LastFmStatus};
pub use smart_playlists::{RulePicker, SmartPlaylistEditor, SmartRuleDraft};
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
    SmartPlaylist(String),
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
            Page::SmartPlaylist(id) => format!("smart-playlist-{id}"),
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
    /// Songs `lyra` in a terminal asked for by ID, still being looked up.
    Remote(u64),
}

type AfterLoad = Box<dyn FnOnce(&mut Lyra) + Send>;

/// Severity / styling category of a transient toast notification.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    #[default]
    Success,
    Error,
}

/// Optional inline action button offered inside a transient toast capsule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastAction {
    UndoDeleteSmartPlaylist,
    UndoHideDuplicates,
}

/// What [`Lyra::shown`] saw before a change.
#[derive(Debug)]
pub struct Shown {
    song: Option<String>,
    /// A message is told apart by when it ends.
    toast: Option<f64>,
}

/// A short notice, shown until `until` (a [`Lyra::clock`] time).
#[derive(Clone, Debug, PartialEq)]
pub struct Toast {
    pub text: String,
    pub kind: ToastKind,
    pub until: f64,
    pub action: Option<ToastAction>,
}

#[derive(Default)]
pub(super) struct PageLrus {
    pub albums: VecDeque<String>,
    pub playlists: VecDeque<String>,
    pub artists: VecDeque<String>,
    pub genres: VecDeque<String>,
    pub lib_artists: VecDeque<String>,
}

impl PageLrus {
    pub fn clear(&mut self) {
        self.albums.clear();
        self.playlists.clear();
        self.artists.clear();
        self.genres.clear();
        self.lib_artists.clear();
    }
}

pub struct Lyra {
    pub be: Backend,
    pub handle: Option<AppHandle<Lyra>>,
    pub mpris: Option<lyra_mpris::Mpris>,
    /// Keeps the computer from suspending on its own while a song plays.
    pub keep_awake: crate::keep_awake::KeepAwake,
    /// Headless renders run backend calls inline so snapshots are deterministic.
    pub sync: bool,
    /// Unit-test hook: capture `spawn()` completion closures so tests can drive arbitrary
    /// callback arrival orders directly against production guards.
    #[cfg(test)]
    defer_spawns: bool,
    #[cfg(test)]
    deferred_spawns: Vec<DeferredSpawn>,
    /// Set by inline work so `poll` reports the change.
    pub dirty: bool,
    startup: startup::Snapshots,
    pub downloads: downloads::State,
    pub media_cache_gib: u32,
    pub offline_mode: bool,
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
    pub queue_drag: Option<crate::ui::menu::QueueDrag>,
    pub track_order: BTreeMap<String, Vec<String>>,

    pub home: Load<Vec<Shelf>>,
    pub browse: Load<BrowseHome>,
    pub genres: Load<Vec<Genre>>,
    pub genre_pages: HashMap<String, Load<GenreDetail>>,
    pub albums: HashMap<String, Load<Album>>,
    pub playlists: HashMap<String, Load<Playlist>>,
    pub artists: HashMap<String, Load<Artist>>,
    /// Cached `(artist_id, album_id)` resolved from `catalog.song()` for tracks whose
    /// source endpoint (e.g. library playlists/songs) omitted catalog relationships.
    track_ids: HashMap<String, (Option<String>, Option<String>)>,
    /// Bumped on every navigation so an in-flight track→artist/album lookup cannot hijack a newer page.
    nav_seq: u64,
    lib_artist_nav_seq: u64,
    pub(super) lrus: PageLrus,
    pub lib_albums: Load<Vec<Album>>,
    pub lib_songs: Load<Vec<Track>>,
    pub lib_playlists: Load<Vec<Playlist>>,
    pub lib_artists: Load<Vec<Artist>>,
    pub lib_artist_detail: HashMap<String, Load<Artist>>,
    /// Fallback catalog artist IDs resolved via name search (kept separate from verified
    /// `Artist::catalog_id` relationships so verified data always takes precedence).
    pub(super) lib_artist_search_ids: HashMap<String, String>,
    pub library_artist_id: Option<String>,
    /// On narrow (`< 720 px`) Library Artists layouts, true once the user taps an artist to view
    /// their detail instead of the artist list.
    pub lib_artist_detail_open: bool,
    pub made_for_you: Load<Vec<Playlist>>,
    /// What the user plays most, shown under the Made for You mixes. Empty until loaded or
    /// when Apple has none.
    pub heavy_rotation: Vec<Item>,
    pub album_filter: TextEdit,
    pub song_filter: TextEdit,
    pub artist_filter: TextEdit,
    pub playlist_filter: TextEdit,
    pub playlists_filter: TextEdit,
    pub sort_menu: Option<LibTab>,
    pub playlist_sort_open: bool,
    pub library_sort: LibrarySort,
    pub(crate) lib_view_cache: RefCell<LibraryViewCache>,
    pub(crate) playlist_order_cache: RefCell<playlists::PlaylistOrderCache>,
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
    /// Rule-based local Smart Playlists (starter presets + user-created).
    pub smart_playlists: Vec<crate::smart_playlist::SmartPlaylist>,
    /// Open Smart Playlist rule-builder modal sheet, if any.
    pub smart_playlist_editor: Option<SmartPlaylistEditor>,
    /// True while exporting a Smart Playlist to Apple Music (prevents duplicate double-click exports).
    pub export_busy: bool,
    /// Most recently deleted Smart Playlist `(original_index, playlist)` for Undo support.
    pub last_deleted_smart_playlist: Option<(usize, crate::smart_playlist::SmartPlaylist)>,
    pub(crate) smart_playlist_cache: RefCell<smart_playlists::SmartPlaylistEvalCache>,
    smart_playlist_path: Option<std::path::PathBuf>,
    smart_playlist_seq: u64,
    pub recent: Load<Vec<Item>>,
    pub radio: Load<RadioHome>,
    /// Identifies requests even when the same station is opened twice.
    station_seq: u64,
    pub listening_history: bool,
    pub lastfm: LastFmState,
    play_tracker: lyra_core::play::PlayTracker,
    pub play_stats: crate::play_stats::PlayStats,
    /// Catalog track IDs known to be popular (from artist top songs and top-songs charts).
    pub(super) popular_track_ids: HashSet<String>,
    /// Normalized `(title, artist)` keys of known popular tracks for cross-edition matching.
    pub(super) popular_track_keys: HashSet<(String, String)>,
    /// Artist IDs whose popular tracks have already been loaded or requested.
    pub(super) popular_artists_fetched: HashSet<String>,
    #[cfg(feature = "real")]
    history: Option<lyra_apple::activity::History>,
    home_request: u64,
    pub autoplay: bool,
    pub recommendations: autoplay::Recommendations,
    pub recommender: crate::recommend::Recommender,
    /// Why a station did not start, shown on Radio and the playbar.
    pub station_notice: Option<String>,
    pub pending_play: Option<PendingPlay>,
    /// What to do with albums and playlists once they are loaded.
    after_load: Vec<(MenuTarget, AfterLoad)>,
    /// Counts what replaces or clears the queue, so songs asked for earlier are not added after.
    pub queue_seq: u64,

    pub query: TextEdit,
    pub recent_searches: Vec<String>,
    pub suggestions: SearchSuggestions,
    pub results: Load<SearchResults>,
    pub results_for: String,
    pub suggest: Latest<(u64, String, Result<SearchSuggestions, String>)>,
    pub searcher: Latest<(u64, String, Result<SearchResults, String>)>,
    pub search_focused: bool,
    /// Optional floating suggestions dialog while typing (persisted in Settings; off by default).
    pub search_suggestions_popup: bool,
    pub suggestions_dismissed: bool,
    /// Highlighted row index inside the open suggestions dialog (terms first, then top hits).
    pub suggestion_cursor: Option<usize>,
    /// Active corpus on the Search page (Apple Music catalog vs instant local Library).
    pub search_scope: crate::search::SearchScope,
    /// Active category filter on the Search results page.
    pub search_filter: crate::search::SearchFilter,
    pub(super) search_cache: VecDeque<(String, SearchResults)>,
    pub(super) suggest_cache: VecDeque<(String, SearchSuggestions)>,
    search_eval_cache: RefCell<search::SearchEvalCache>,

    pub queue: Queue,
    pub now: Option<Track>,
    pub status: PlayerStatus,
    pub quality: Option<StreamQuality>,
    pub pref: QualityPref,
    pub dolby_atmos: bool,
    pub atmos_spatial_only: bool,
    pub spatial_audio: SpatialMode,
    pub progress: Progress,
    /// The AutoMix overlap being heard, while it lasts.
    pub mix: Option<crate::automix::Mix>,
    /// The status poll in flight left before the overlap was cut short.
    mix_stale: bool,
    pub volume: f32,
    /// The last volume that was not silent, which unmuting goes back to.
    pub unmuted_volume: f32,
    pub output_picker_open: bool,
    pub quality_popover_open: bool,
    /// Sing-Along and text options of the lyrics view.
    pub lyrics_options_open: bool,
    pub font_menu: Option<crate::ui::font_menu::FontMenu>,
    pub output_devices: Load<Vec<AudioOutputDevice>>,
    pub output_device: Option<String>,
    pub output_error: Option<String>,
    pub eq_open: bool,
    pub eq_preset_menu_open: bool,
    pub equalizer: EqualizerSettings,
    pub transition_mode: TransitionMode,
    pub loudness_norm: LoudnessSettings,
    pub sing_along: SingAlongSettings,
    pub vocals_live: crate::ui::lyrics_options::VocalsLive,
    /// Last configured crossfade duration (retained when switching temporarily to Gapless/AutoMix).
    pub crossfade_secs: f32,
    /// Last configured album-preservation flag for Crossfade mode.
    pub crossfade_preserve_albums: bool,
    /// Song "Get Info" sheet. Holds the track, including its composer credit.
    pub info_sheet: Option<TrackInfoSheet>,
    /// Duplicate Finder modal state, when open.
    pub duplicates: Option<DuplicateState>,
    /// Hidden Library Songs duplicate identifiers persisted to `~/.local/state/lyra/hidden-duplicates.json`.
    pub hidden_duplicates: crate::duplicates::HiddenDuplicates,
    /// Keys hidden in the most recent `hide_selected_duplicates` action (for Undo).
    pub last_hidden_duplicates: Option<Vec<String>>,
    /// Exact store snapshot and removed tracks for `undo_hide_duplicates`.
    pub(super) last_hidden_undo: Option<(
        crate::duplicates::HiddenDuplicatesStore,
        Vec<(usize, Track)>,
    )>,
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
    /// Drawer / MiniPlayer lyric viewport width & height, in logical points, from its layout.
    drawer_lyric_w: f32,
    drawer_lyric_h: f32,
    pub lyric_hand: crate::ui::lyrics::HandScroll,
    pub art: ArtCache,
    pub(super) art_loader: ArtLoader,
    /// Covers that finished loading since the last poll.
    pub(super) art_queue: ArtDeliveryQueue,
    status_in_flight: bool,
    status_wake: bool,
    last_status: f64,
    ended_handled: bool,
    /// Bumped by every seek, so only the newest one reports a failure.
    seek_seq: u64,
    /// Where the current song was last reopened after its stream died, in milliseconds.
    reopened_at: Option<f64>,
    play_seq: u64,
    /// Baseline engine `PlayerStatus::transition_seq` observed for the active play
    /// (`None` until the first `Playing`/`Paused` poll establishes the engine's monotonic counter).
    last_transition_seq: Option<u64>,
    /// Track IDs prefetched during the active song (used to reconcile late queue edits).
    last_prefetched_ids: Vec<String>,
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
    pub custom_theme: Option<String>,
    pub available_themes: Vec<crate::custom_theme::CustomTheme>,
    pub accent: crate::theme::Accent,
    pub accent_hex_input: TextEdit,
    pub accent_hex_error: Option<String>,
    pub sidebar_logo: SidebarLogo,
    pub playbar_style: PlaybarStyle,
    pub lyrics_font: crate::theme::LyricsFont,
    pub lyrics_size: crate::theme::LyricsSize,
    pub lyrics_weight: crate::theme::LyricsWeight,
    pub interface_font: crate::theme::InterfaceFont,
    /// Font name typed in Settings, used for the interface or for lyrics.
    pub custom_font_input: TextEdit,
    pub custom_font_error: Option<String>,
    /// Custom font families registered at runtime from `~/.config/lyra/fonts/`.
    pub custom_font_families: Vec<&'static str>,
    /// Most recently applied custom lyrics font (kept in quick-cycle rotation).
    pub last_custom_lyrics_font: Option<&'static str>,
    pub(crate) custom_fonts_loaded: bool,
    pub saved: Saved,
    /// Earliest `clock` time to flush coalesced prefs changes (`None` when clean).
    pub(super) prefs_save_at: Option<f64>,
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
    pub discord_presence: bool,
    discord: crate::discord::Presence,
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
        let mut loaded = startup.load_all();
        let mut hidden_duplicates = if be.mock || rune::is_headless() {
            crate::duplicates::HiddenDuplicates::in_memory()
        } else {
            crate::duplicates::HiddenDuplicates::load_default()
        };
        if let Load::Ready(songs) = &mut loaded.songs
            && !hidden_duplicates.is_empty()
        {
            let current = std::mem::take(songs);
            *songs = hidden_duplicates.filter_and_stash(current);
        }
        let recommender = if be.mock || rune::is_headless() {
            crate::recommend::Recommender::in_memory()
        } else {
            crate::recommend::Recommender::load_default()
        };
        let play_stats = if be.mock || rune::is_headless() {
            crate::play_stats::PlayStats::in_memory()
        } else {
            crate::play_stats::PlayStats::load_default()
        };
        let (smart_playlists, smart_playlist_path) = if be.mock || rune::is_headless() {
            (crate::smart_playlist::default_smart_playlists(), None)
        } else {
            (
                crate::smart_playlist::load_default(),
                crate::smart_playlist::default_path(),
            )
        };
        let transition_mode = saved.transition_mode.normalized();
        let loudness_norm = saved.loudness_norm.normalized();
        let sing_along = saved.sing_along.normalized();
        let (crossfade_secs, crossfade_preserve_albums) = match transition_mode {
            TransitionMode::Crossfade {
                secs,
                preserve_albums,
            } => (secs, preserve_albums),
            _ => (DEFAULT_CROSSFADE_SECS, true),
        };
        let available_themes = crate::custom_theme::load_all_themes();
        let accent_hex_initial = match saved.accent {
            crate::theme::Accent::Custom(rgb) => crate::theme::format_accent_hex(rgb),
            _ => String::new(),
        };
        Lyra {
            home: loaded.home,
            lib_albums: loaded.albums,
            lib_songs: loaded.songs,
            lib_playlists: loaded.playlists,
            lib_artists: loaded.artists,
            made_for_you: loaded.made_for_you,
            heavy_rotation: loaded.heavy_rotation,
            recent: loaded.recent,
            startup,
            listening_history: saved.listening_history,
            lastfm: LastFmState::new(saved.scrobble_enabled),
            play_tracker: Default::default(),
            play_stats,
            popular_track_ids: HashSet::new(),
            popular_track_keys: HashSet::new(),
            popular_artists_fetched: HashSet::new(),
            #[cfg(feature = "real")]
            history: be.history(),
            home_request: 0,
            be,
            handle: None,
            mpris: None,
            keep_awake: Default::default(),
            sync: false,
            #[cfg(test)]
            defer_spawns: false,
            #[cfg(test)]
            deferred_spawns: Vec::new(),
            dirty: false,
            downloads: downloads::State::default(),
            media_cache_gib: saved.media_cache_gib,
            offline_mode: saved.offline_mode,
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
            queue_drag: None,
            track_order: saved.track_order.clone(),
            browse: Load::Idle,
            genres: Load::Idle,
            genre_pages: HashMap::new(),
            albums: HashMap::new(),
            playlists: HashMap::new(),
            artists: HashMap::new(),
            track_ids: HashMap::new(),
            nav_seq: 0,
            lib_artist_nav_seq: 0,
            lrus: PageLrus::default(),
            lib_artist_detail: HashMap::new(),
            lib_artist_search_ids: HashMap::new(),
            library_artist_id: None,
            lib_artist_detail_open: false,
            album_filter: TextEdit::new(""),
            song_filter: TextEdit::new(""),
            artist_filter: TextEdit::new(""),
            playlist_filter: TextEdit::new(""),
            playlists_filter: TextEdit::new(""),
            sort_menu: None,
            playlist_sort_open: false,
            library_sort: saved.library_sort,
            lib_view_cache: RefCell::new(LibraryViewCache::default()),
            playlist_order_cache: RefCell::new(playlists::PlaylistOrderCache::default()),
            pinned_playlists: saved.pinned_playlists.clone(),
            playlist_order: saved.playlist_order.clone(),
            playlist_menu: None,
            playlist_drag: None,
            new_playlist: None,
            add_playlist: None,
            playlist_seq: 0,
            session_playlists: Vec::new(),
            smart_playlists,
            smart_playlist_editor: None,
            export_busy: false,
            last_deleted_smart_playlist: None,
            smart_playlist_cache: RefCell::new(smart_playlists::SmartPlaylistEvalCache::default()),
            smart_playlist_path,
            smart_playlist_seq: 0,
            radio: Load::Idle,
            station_seq: 0,
            autoplay: saved.autoplay,
            recommendations: Default::default(),
            recommender,
            station_notice: None,
            pending_play: None,
            after_load: Vec::new(),
            queue_seq: 0,
            query: TextEdit::new(""),
            recent_searches: saved.recent_searches.clone(),
            suggestions: SearchSuggestions::default(),
            results: Load::Idle,
            results_for: String::new(),
            suggest: Latest::default().debounce(Duration::from_millis(75)),
            searcher: Latest::default().debounce(Duration::from_millis(180)),
            search_focused: false,
            search_suggestions_popup: saved.search_suggestions_popup,
            suggestions_dismissed: false,
            suggestion_cursor: None,
            search_scope: crate::search::SearchScope::AppleMusic,
            search_filter: crate::search::SearchFilter::All,
            search_cache: VecDeque::new(),
            suggest_cache: VecDeque::new(),
            search_eval_cache: RefCell::new(search::SearchEvalCache::default()),
            queue: Queue::default(),
            now: None,
            status: PlayerStatus::default(),
            quality: None,
            pref: saved.quality,
            dolby_atmos: saved.dolby_atmos,
            atmos_spatial_only: saved.atmos_spatial_only,
            spatial_audio: saved.spatial_audio,
            progress: Progress::default(),
            mix: None,
            mix_stale: false,
            volume: saved.volume.clamp(0.0, 1.0),
            unmuted_volume: [saved.volume, saved.unmuted_volume]
                .into_iter()
                .find(|v| *v > 0.0)
                .unwrap_or(0.8),
            output_picker_open: false,
            quality_popover_open: false,
            lyrics_options_open: false,
            font_menu: None,
            output_devices: Load::Idle,
            output_device: saved.output_device.clone(),
            output_error: None,
            eq_open: false,
            eq_preset_menu_open: false,
            equalizer: saved.equalizer.clone(),
            transition_mode,
            loudness_norm,
            sing_along,
            vocals_live: Default::default(),
            crossfade_secs,
            crossfade_preserve_albums,
            info_sheet: None,
            duplicates: None,
            hidden_duplicates,
            last_hidden_duplicates: None,
            last_hidden_undo: None,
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
            drawer_lyric_w: 0.0,
            drawer_lyric_h: 0.0,
            lyric_hand: crate::ui::lyrics::HandScroll::new(),
            art: ArtCache::default(),
            art_loader: ArtLoader::new(saved.offline_mode),
            art_queue: ArtDeliveryQueue::default(),
            status_in_flight: false,
            status_wake: false,
            last_status: -1.0,
            ended_handled: false,
            seek_seq: 0,
            reopened_at: None,
            play_seq: 0,
            last_transition_seq: None,
            last_prefetched_ids: Vec::new(),
            catalog_gen: 0,
            session_expired: false,
            status_failures: 0,
            lossless_upgrade_pending: false,
            favorites: HashSet::new(),
            library_added: HashSet::new(),
            library_epoch: 0,
            toast: None,
            settings: SettingsState::default(),
            reduce_motion: saved.reduce_motion,
            reduce_transparency: saved.reduce_transparency,
            appearance: saved.appearance,
            custom_theme: saved.custom_theme.clone(),
            available_themes,
            accent: saved.accent,
            accent_hex_input: TextEdit::new(&accent_hex_initial),
            accent_hex_error: None,
            sidebar_logo: saved.sidebar_logo,
            playbar_style: saved.playbar_style,
            lyrics_font: saved.lyrics_font,
            lyrics_size: saved.lyrics_size,
            lyrics_weight: saved.lyrics_weight,
            interface_font: saved.interface_font,
            custom_font_input: TextEdit::new(
                saved
                    .lyrics_font
                    .custom_name()
                    .or(saved.interface_font.custom_name())
                    .unwrap_or(""),
            ),
            custom_font_error: None,
            custom_font_families: Vec::new(),
            last_custom_lyrics_font: saved.lyrics_font.custom_name(),
            custom_fonts_loaded: false,
            window: saved.window,
            mini: MiniState {
                active: saved.miniplayer,
                style: saved.miniplayer_style,
                on_top: saved.miniplayer_on_top,
                panel: Panel::None,
                controls_pinned: false,
            },
            notifications: saved.notifications,
            discord_presence: saved.discord_presence,
            discord: Default::default(),
            auto_update_check: saved.check_updates,
            window_frame: saved.window_frame,
            frame_launch: FrameLaunch::detect(saved.window_frame),
            frame_preview: None,
            caption_hover: None,
            scroll_shade: rune::Live::new(0.0),
            saved,
            prefs_save_at: None,
            window_handle: None,
            window_focused: true,
            notifier: Notifier::default(),
            last_notified_track: None,
            last_window_title: "Lyra".into(),
            tray: None,
            update: updates::UpdateState::default(),
        }
    }

    /// Current streaming preference combining stereo quality, Dolby Atmos, and Spatial Audio.
    pub fn playback_pref(&self) -> PlaybackPref {
        PlaybackPref {
            spatial_only: self.atmos_spatial_only,
            ..PlaybackPref::with_spatial(self.pref, self.dolby_atmos, self.spatial_audio)
        }
    }

    // ── Appearance & custom themes ───────────────────────────────────────────

    /// Active custom theme palette if one is selected and still present in [`Self::available_themes`].
    pub fn active_custom_theme(&self) -> Option<&crate::custom_theme::CustomTheme> {
        let id = self.custom_theme.as_deref()?;
        self.available_themes.iter().find(|t| t.id == id)
    }

    /// Resolves the active [`crate::theme::Theme`] for the window, honoring any selected custom
    /// palette and falling back cleanly to [`crate::theme::Theme::resolve`] if removed from disk.
    pub fn active_theme(&self, dark: bool, scale: f32) -> crate::theme::Theme {
        if let Some(palette) = self.active_custom_theme() {
            crate::theme::Theme::resolve_custom(palette, scale, self.accent)
        } else {
            crate::theme::Theme::resolve(dark, scale, self.accent)
        }
    }

    /// Switches between Lyra's floating Liquid Glass capsule and Apple Music's Tahoe floating pill.
    pub fn set_playbar_style(&mut self, style: PlaybarStyle) {
        if self.playbar_style == style {
            return;
        }
        self.playbar_style = style;
        self.save_soon();
    }

    /// The lyrics font, size and weight together.
    pub fn lyrics_type(&self) -> crate::theme::LyricsType {
        crate::theme::LyricsType {
            font: self.lyrics_font,
            size: self.lyrics_size,
            weight: self.lyrics_weight,
        }
    }

    pub fn set_lyrics_size(&mut self, size: crate::theme::LyricsSize, tx: &mut rune::Tx) {
        self.lyrics_size = size;
        self.lyric_scroll_pending = true;
        self.save_soon();
        self.follow_lyrics(tx);
    }

    pub fn set_lyrics_weight(&mut self, weight: crate::theme::LyricsWeight, tx: &mut rune::Tx) {
        self.lyrics_weight = weight;
        self.lyric_scroll_pending = true;
        self.save_soon();
        self.follow_lyrics(tx);
    }

    /// Redraws the whole interface in `font`.
    pub fn set_interface_font(&mut self, font: crate::theme::InterfaceFont, tx: &mut rune::Tx) {
        self.custom_font_error = None;
        if let Some(name) = font.custom_name() {
            self.custom_font_input = TextEdit::new(name);
        }
        self.interface_font = font;
        let (sans, mono) = font.families();
        tx.set_font_families(sans, mono);
        self.save_soon();
    }

    /// Uses the font named in [`Self::custom_font_input`] for the interface.
    pub fn apply_custom_interface_font(&mut self, tx: &mut rune::Tx) {
        match crate::theme::InterfaceFont::custom(&self.custom_font_input.text) {
            Ok(font) => self.set_interface_font(font, tx),
            Err(msg) => self.custom_font_error = Some(msg.to_string()),
        }
    }

    /// Sets the font preset or custom family used for synced and plain lyrics.
    pub fn set_lyrics_font(&mut self, font: crate::theme::LyricsFont) {
        self.custom_font_error = None;
        if let Some(name) = font.custom_name() {
            self.custom_font_input = TextEdit::new(name);
            self.last_custom_lyrics_font = Some(name);
        }
        if self.lyrics_font == font {
            return;
        }
        self.lyrics_font = font;
        self.lyric_scroll_pending = true;
        self.save_soon();
    }

    /// Sets the lyrics font preset/custom family and immediately recalculates auto-follow scroll.
    pub fn set_lyrics_font_tx(&mut self, font: crate::theme::LyricsFont, tx: &mut rune::Tx) {
        if self.lyrics_font == font && self.custom_font_error.is_none() {
            return;
        }
        self.set_lyrics_font(font);
        self.follow_lyrics(tx);
    }

    /// Parses [`Self::custom_font_input`] and activates it as a custom lyrics font family.
    pub fn apply_custom_lyrics_font(&mut self, tx: &mut rune::Tx) {
        match crate::theme::LyricsFont::custom(&self.custom_font_input.text) {
            Ok(font) => {
                self.set_lyrics_font_tx(font, tx);
            }
            Err(msg) => {
                self.custom_font_error = Some(msg.to_string());
            }
        }
    }

    /// Loads `.ttf`, `.otf`, and `.ttc` custom font files from `~/.config/lyra/fonts/` into Rune.
    pub fn load_custom_fonts(&mut self, tx: &mut rune::Tx, notify: bool) {
        self.custom_fonts_loaded = true;
        if !notify && (self.be.mock || rune::is_headless()) {
            return;
        }
        let Some(dir) = crate::custom_fonts::fonts_dir() else {
            if notify {
                self.show_error_toast("Could not locate your config directory for custom fonts.");
            }
            return;
        };
        if notify {
            let _ = crate::custom_fonts::ensure_fonts_dir(&dir);
        }
        let (loaded, skipped) = self.load_custom_fonts_from(&dir, tx);
        if notify {
            if loaded > 0 {
                let suffix = if skipped > 0 {
                    format!(" ({skipped} skipped)")
                } else {
                    String::new()
                };
                self.show_toast(format!(
                    "Loaded {loaded} custom font{}{} from {}.",
                    if loaded == 1 { "" } else { "s" },
                    suffix,
                    settings_folder!("fonts")
                ));
            } else if skipped > 0 {
                self.show_info_toast(format!(
                    "No valid font files loaded ({skipped} skipped) from {}.",
                    settings_folder!("fonts")
                ));
            } else {
                self.show_info_toast(format!(
                    "No font files found — drop .ttf, .otf, or .ttc files into {}.",
                    settings_folder!("fonts")
                ));
            }
        }
    }

    pub(crate) fn load_custom_fonts_from(
        &mut self,
        dir: &std::path::Path,
        tx: &mut rune::Tx,
    ) -> (usize, usize) {
        let (files, skipped) = crate::custom_fonts::read_custom_font_files(dir);
        let mut families: Vec<&'static str> = Vec::new();
        for (_name, bytes) in files {
            for fam in tx.add_font(bytes) {
                if let Ok(interned) = crate::theme::intern_custom_font_family(&fam)
                    && !families.contains(&interned)
                {
                    families.push(interned);
                }
            }
        }
        families.sort_unstable();
        let count = families.len();
        self.custom_font_families = families;
        (count, skipped)
    }

    /// Closes the lyrics options and font menus whose page or panel went away, by key or by
    /// remote, so that they don't open again by themselves.
    pub fn close_hidden_menus(&mut self) {
        self.lyrics_options_open = crate::ui::lyrics_options::is_shown(self);
        self.font_menu = self.font_menu.filter(|menu| menu.is_shown(self));
    }

    /// Applies the active custom theme's suggested accent color when defined.
    pub fn apply_theme_default_accent(&mut self, tx: &mut rune::Tx) {
        let Some(rgb) = self.active_custom_theme().and_then(|p| p.default_accent) else {
            return;
        };
        self.accent = crate::theme::Accent::custom(rgb);
        self.accent_hex_input = TextEdit::new(crate::theme::format_accent_hex(rgb));
        self.accent_hex_error = None;
        tx.color_motion(crate::theme::SNAP);
        self.save_soon();
    }

    /// Switches to standard System / Light / Dark appearance and clears any active custom theme.
    pub fn select_appearance(&mut self, appearance: Appearance, tx: &mut rune::Tx) {
        self.appearance = appearance;
        self.custom_theme = None;
        tx.set_color_scheme(appearance.to_color_scheme());
        tx.color_motion(crate::theme::SNAP);
        self.save_soon();
    }

    /// Selects a built-in or user custom theme (`None` returns to standard appearance).
    pub fn select_custom_theme(&mut self, id: Option<String>, tx: &mut rune::Tx) {
        let chosen = id.filter(|target| self.available_themes.iter().any(|t| t.id == *target));
        let scheme = match chosen
            .as_deref()
            .and_then(|target| self.available_themes.iter().find(|t| t.id == target))
        {
            Some(palette) if palette.dark => rune::ColorScheme::Dark,
            Some(_) => rune::ColorScheme::Light,
            None => self.appearance.to_color_scheme(),
        };
        self.custom_theme = chosen;
        tx.set_color_scheme(scheme);
        tx.color_motion(crate::theme::SNAP);
        self.save_soon();
    }

    /// Selects one of the preset accent dots.
    pub fn select_preset_accent(&mut self, color: crate::theme::Accent, tx: &mut rune::Tx) {
        self.accent = color;
        self.accent_hex_error = None;
        tx.color_motion(crate::theme::SNAP);
        self.save_soon();
    }

    /// Parses [`Self::accent_hex_input`] and applies it as `Accent::Custom(rgb)`.
    pub fn apply_custom_accent_hex(&mut self, tx: &mut rune::Tx) {
        match crate::theme::parse_accent_hex(&self.accent_hex_input.text) {
            Some(rgb) => {
                self.accent = crate::theme::Accent::custom(rgb);
                self.accent_hex_input = TextEdit::new(crate::theme::format_accent_hex(rgb));
                self.accent_hex_error = None;
                tx.color_motion(crate::theme::SNAP);
                self.save_soon();
            }
            None => {
                self.accent_hex_error =
                    Some("Enter a valid hex color like #3B82F6 or #F0A.".into());
            }
        }
    }

    /// Reloads built-in palettes and user JSON themes from `~/.config/lyra/themes/`.
    pub fn reload_custom_themes(&mut self) {
        let dir = crate::custom_theme::themes_dir();
        let user_count = self.reload_custom_themes_from(dir.as_deref());
        let msg = match user_count {
            0 => "Themes reloaded (no user JSON files found).".into(),
            1 => "Reloaded 1 user theme.".into(),
            n => format!("Reloaded {n} user themes."),
        };
        self.show_toast(msg);
    }

    /// Reloads built-in palettes and user JSON themes from `dir`, returning the user theme count.
    pub fn reload_custom_themes_from(&mut self, dir: Option<&std::path::Path>) -> usize {
        self.available_themes = crate::custom_theme::load_all_themes_in(dir);
        if let Some(id) = self.custom_theme.as_deref()
            && !self.available_themes.iter().any(|t| t.id == id)
        {
            self.custom_theme = None;
            self.save_soon();
        }
        self.available_themes.iter().filter(|t| !t.builtin).count()
    }

    /// Creates a starter JSON theme in `~/.config/lyra/themes/`, reloads themes, and shows a toast.
    pub fn create_sample_theme(&mut self) {
        let Some(dir) = crate::custom_theme::themes_dir() else {
            self.show_error_toast("Could not locate config directory.");
            return;
        };
        self.create_sample_theme_in(&dir);
    }

    /// Creates a starter JSON theme inside `dir` and reloads [`Self::available_themes`].
    pub fn create_sample_theme_in(&mut self, dir: &std::path::Path) {
        match crate::custom_theme::write_sample_theme(dir) {
            Ok(path) => {
                self.reload_custom_themes_from(Some(dir));
                self.show_toast(format!("Created theme template: {}", path.display()));
            }
            Err(e) => {
                log::warn!("themes: failed to write sample theme: {e}");
                self.show_error_toast(format!("Could not create theme template: {e}"));
            }
        }
    }

    // ── Background work ─────────────────────────────────────────────────────

    /// Runs `work` against the backend on a `rune::task` worker and applies its answer on the
    /// UI thread (`AppHandle::update_if`); `apply` returns whether the view changed. Headless
    /// renders run it inline.
    fn handle_panic(&mut self, name: &'static str, payload: Box<dyn std::any::Any + Send>) -> bool {
        let msg = panic_message(name, &payload);
        log::error!("{msg}");
        self.fail_inflight(&msg);
        true
    }

    pub(super) fn can_spawn(&self) -> bool {
        #[cfg(test)]
        if self.defer_spawns {
            return true;
        }
        self.sync || self.handle.is_some()
    }

    pub fn spawn<T: Send + 'static>(
        &mut self,
        name: &'static str,
        work: impl FnOnce(&Backend) -> T + Send + 'static,
        apply: impl FnOnce(&mut Lyra, T) -> bool + Send + 'static,
    ) {
        let be = self.be.clone();
        install_panic_capture();
        #[cfg(test)]
        if self.defer_spawns {
            let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&be)));
            self.deferred_spawns.push(Box::new(move |s: &mut Lyra| {
                let changed = match out {
                    Ok(value) => apply(s, value),
                    Err(payload) => s.handle_panic(name, payload),
                };
                s.dirty |= changed;
            }));
            return;
        }
        if self.sync {
            let changed = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&be)))
            {
                Ok(out) => apply(self, out),
                Err(payload) => self.handle_panic(name, payload),
            };
            self.dirty |= changed;
            return;
        }
        let Some(handle) = self.handle.clone() else {
            return;
        };
        if let Err(e) = rune::task::spawn(name, move || {
            let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&be)));
            handle.update_if(move |s, tx| {
                let shown = s.shown();
                let changed = match out {
                    Ok(value) => apply(s, value),
                    Err(payload) => s.handle_panic(name, payload),
                };
                s.animate_since(shown, tx);
                changed
            });
        }) {
            log::warn!("could not start {name}: {e}");
            self.fail_inflight(&format!("Could not start {name}: {e}"));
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
        fail_slot(&mut self.output_devices, msg);
        self.settings.lossless_request = None;
        if self.settings.installing {
            self.settings.installing = false;
            self.settings.drm = DrmUi::Failed(msg.to_string());
        }
        self.downloads.clear_busy(msg);
        self.recommendations.loading = false;
        if let Some(session) = self.queue.station_mut() {
            session.loading = false;
        }
        if matches!(
            self.pending_play,
            Some(PendingPlay::Station { .. } | PendingPlay::Remote(_))
        ) {
            self.pending_play = None;
        }
        self.export_busy = false;
        self.status_in_flight = false;
        if let Some(sheet) = &mut self.info_sheet {
            sheet.loading = false;
        }
        self.lastfm.busy = false;
        self.lastfm.flushing = false;
        if let Some(d) = &mut self.duplicates {
            d.busy = false;
        }
        fail_map(&mut self.albums, msg);
        fail_map(&mut self.playlists, msg);
        fail_map(&mut self.artists, msg);
        fail_map(&mut self.genre_pages, msg);
        fail_map(&mut self.lib_artist_detail, msg);
        fail_map(&mut self.lyrics, msg);
    }

    /// True while any modal sheet or dialog is currently open above the main window.
    pub fn has_open_modal(&self) -> bool {
        self.duplicates.is_some()
            || self.smart_playlist_editor.is_some()
            || self.new_playlist.is_some()
            || self.add_playlist.is_some()
            || self.info_sheet.is_some()
            || self.eq_open
    }

    /// The song and message on screen, to pass to [`Self::animate_since`].
    pub fn shown(&self) -> Shown {
        Shown {
            song: self.now.as_ref().map(|tr| tr.id.clone()),
            toast: self.toast.as_ref().map(|toast| toast.until),
        }
    }

    /// Animates a change that no click or key press caused, which Rune applies at once: the next
    /// song starting on its own, or a message coming or going. During an overlap the covers are
    /// already moving (`ui::automix`).
    pub fn animate_since(&self, before: Shown, tx: &mut rune::Tx) {
        let now = self.shown();
        let next_song = before.song.is_some() && now.song != before.song && self.mix.is_none();
        if next_song || now.toast != before.toast {
            tx.animated();
        }
    }

    pub fn show_toast(&mut self, text: impl Into<String>) {
        self.toast = Some(Toast {
            text: text.into(),
            kind: ToastKind::Success,
            until: self.clock + 2.2,
            action: None,
        });
    }

    pub fn show_undo_toast(&mut self, text: impl Into<String>, action: ToastAction) {
        self.toast = Some(Toast {
            text: text.into(),
            kind: ToastKind::Success,
            until: self.clock + 5.5,
            action: Some(action),
        });
    }

    pub fn show_info_toast(&mut self, text: impl Into<String>) {
        self.toast = Some(Toast {
            text: text.into(),
            kind: ToastKind::Info,
            until: self.clock + 2.6,
            action: None,
        });
    }

    pub fn show_error_toast(&mut self, text: impl Into<String>) {
        self.toast = Some(Toast {
            text: text.into(),
            kind: ToastKind::Error,
            until: self.clock + 4.5,
            action: None,
        });
    }

    /// First data: stored credentials (or a signed-out developer token), then Home.
    /// Catalog loads run after credentials are applied so signed-out charts use the
    /// developer token instead of racing it.
    pub fn boot(&mut self) {
        #[cfg(feature = "real")]
        if let (Some(native), Some(handle)) = (&self.be.native, self.handle.clone()) {
            let session = handle.clone();
            native.set_session_waker(move || {
                session.update_if(|s, _| {
                    s.refresh_lossless();
                    false
                });
            });
            native.set_end_waker(move || {
                handle.update_if(|s, tx| {
                    // A late wake from a retired track is harmless: fetch the
                    // current status under the usual sequence and seek guards.
                    s.status_wake = true;
                    s.last_status = -1.0;
                    tx.wake_after(Duration::ZERO);
                    false
                });
            });
        }
        // Lossless status initializes the playback backend and checks FairPlay runtime
        // availability off the UI thread. Headless real renders only need the catalog.
        if !self.sync || self.be.mock {
            self.refresh_lossless();
            self.restore_audio_prefs();
        }
        self.prefetch_startup_art();
        self.boot_downloads();
        self.restore_account();
        self.boot_scrobble();
        self.boot_updates();
        self.persist_play_stats();
    }

    // ── Navigation ──────────────────────────────────────────────────────────

    /// Opens `page`. Pages show only outside Now Playing, so this always leaves full screen,
    /// even when `page` is already the current one.
    pub fn go(&mut self, page: Page) {
        self.nav_seq = self.nav_seq.wrapping_add(1);
        self.lib_artist_nav_seq = self.lib_artist_nav_seq.wrapping_add(1);
        self.fullscreen = false;
        self.sidebar_overlay = false;
        if page == self.page {
            // Loads again what failed. Anything loaded or loading stays.
            self.ensure_page(&page);
            return;
        }
        self.note_search_in_use();
        self.reveal_current = false;
        self.expanded_shelf = None;
        let prev = std::mem::replace(&mut self.page, page.clone());
        self.reset_page_transient(&prev, &page);
        push_history(&mut self.back, prev);
        self.fwd.clear();
        self.ensure_page(&page);
        self.save_soon();
    }

    fn reset_page_transient(&mut self, leaving: &Page, entering: &Page) {
        self.sidebar_overlay = false;
        self.sort_menu = None;
        self.playlist_sort_open = false;
        self.quality_popover_open = false;
        self.lyrics_options_open = false;
        self.font_menu = None;
        if *entering != Page::Search {
            self.search_focused = false;
            self.suggestion_cursor = None;
        }
        if *entering != Page::Library(LibTab::Artists) {
            self.lib_artist_detail_open = false;
        }
        if leaving != entering {
            self.cancel_stale_art();
            if matches!(leaving, Page::Playlist(_)) || matches!(entering, Page::Playlist(_)) {
                self.playlist_filter = TextEdit::new("");
            }
        }
    }

    /// Navigate with the clicked artwork flying into the destination's hero.
    pub fn go_from(&mut self, page: Page, matched: String) {
        self.hero_match = Some(matched);
        self.go(page);
    }

    pub fn go_back(&mut self) {
        if let Some(p) = self.back.pop() {
            self.nav_seq = self.nav_seq.wrapping_add(1);
            self.lib_artist_nav_seq = self.lib_artist_nav_seq.wrapping_add(1);
            let cur = std::mem::replace(&mut self.page, p.clone());
            self.reset_page_transient(&cur, &p);
            self.fwd.push(cur);
            self.hero_match = None;
            self.ensure_page(&p);
        }
    }

    pub fn go_forward(&mut self) {
        if let Some(p) = self.fwd.pop() {
            self.nav_seq = self.nav_seq.wrapping_add(1);
            self.lib_artist_nav_seq = self.lib_artist_nav_seq.wrapping_add(1);
            let cur = std::mem::replace(&mut self.page, p.clone());
            self.reset_page_transient(&cur, &p);
            push_history(&mut self.back, cur);
            self.hero_match = None;
            self.ensure_page(&p);
        }
    }

    /// True when `id` is a valid catalog artist ID reachable right now (respecting offline mode).
    pub fn can_open_catalog_artist_id(&self, id: &str) -> bool {
        let id = id.trim();
        is_catalog_artist_id(id)
            && (!self.offline_mode || self.artists.get(id).and_then(Load::ready).is_some())
    }

    pub fn can_open_track_artist(&self, track: &Track) -> bool {
        if let Some(id) = track
            .artist_id
            .as_deref()
            .filter(|id| is_catalog_artist_id(id))
            .or_else(|| {
                self.track_ids
                    .get(&track.id)
                    .and_then(|(artist_id, _)| artist_id.as_deref())
                    .filter(|id| is_catalog_artist_id(id))
            })
        {
            return self.can_open_catalog_artist_id(id);
        }
        !self.offline_mode && !track.artist.trim().is_empty() && is_catalog_song_id(&track.id)
    }

    pub fn can_open_track_album(&self, track: &Track) -> bool {
        if let Some(id) = track.album_id.as_deref().or_else(|| {
            self.track_ids
                .get(&track.id)
                .and_then(|(_, album_id)| album_id.as_deref())
        }) {
            return !self.offline_mode || self.albums.get(id).and_then(Load::ready).is_some();
        }
        !self.offline_mode && !track.album.trim().is_empty() && is_catalog_song_id(&track.id)
    }

    /// Resolves a catalog artist ID for a library artist (`r.*` or catalog ID) without
    /// making any network request. Precedence:
    /// 1. Direct catalog ID
    /// 2. Verified `catalog_id` relationship on `lib_artist_detail` or `lib_artists`
    /// 3. Unambiguous album/track artist ID inference (`Ambiguous` rejects conflicting IDs)
    /// 4. Separate fallback search cache (`lib_artist_search_ids`)
    fn resolve_library_artist_catalog_id(&self, id: &str) -> ArtistCatalogResolution {
        if is_catalog_artist_id(id) {
            return ArtistCatalogResolution::Resolved(id.trim().to_string());
        }
        let detail = self.lib_artist_detail.get(id).and_then(Load::ready);
        if let Some(cid) = detail
            .and_then(|d| d.catalog_id.as_deref())
            .filter(|cid| is_catalog_artist_id(cid))
        {
            return ArtistCatalogResolution::Resolved(cid.trim().to_string());
        }
        if let Some(cid) = self
            .lib_artists
            .ready()
            .and_then(|list| list.iter().find(|a| a.id == id))
            .and_then(|a| a.catalog_id.as_deref())
            .filter(|cid| is_catalog_artist_id(cid))
        {
            return ArtistCatalogResolution::Resolved(cid.trim().to_string());
        }
        match detail.map_or(ArtistCatalogResolution::Missing, infer_artist_catalog_id) {
            ArtistCatalogResolution::Resolved(cid) => ArtistCatalogResolution::Resolved(cid),
            ArtistCatalogResolution::Ambiguous => ArtistCatalogResolution::Ambiguous,
            ArtistCatalogResolution::Missing => self
                .lib_artist_search_ids
                .get(id)
                .map(String::as_str)
                .map(str::trim)
                .filter(|cid| is_catalog_artist_id(cid))
                .map_or(ArtistCatalogResolution::Missing, |cid| {
                    ArtistCatalogResolution::Resolved(cid.to_string())
                }),
        }
    }

    /// Resolves a verified or uniquely inferred catalog artist ID for a library artist (`r.*` or
    /// catalog ID) without making any network request.
    #[cfg(test)]
    pub fn library_artist_catalog_id(&self, id: &str) -> Option<String> {
        match self.resolve_library_artist_catalog_id(id) {
            ArtistCatalogResolution::Resolved(cid) => Some(cid),
            ArtistCatalogResolution::Ambiguous | ArtistCatalogResolution::Missing => None,
        }
    }

    /// Whether "View Artist Page" can currently succeed for library artist `id`.
    /// Offline mode allows only already-cached catalog artist destinations; conflicting local
    /// evidence (`Ambiguous`) disables navigation rather than falling back to name search.
    pub fn can_open_library_artist_page(&self, id: &str, artist: &lyra_core::Artist) -> bool {
        match self.resolve_library_artist_catalog_id(id) {
            ArtistCatalogResolution::Resolved(cat_id) => {
                !self.offline_mode || self.artists.get(&cat_id).and_then(Load::ready).is_some()
            }
            ArtistCatalogResolution::Ambiguous => false,
            ArtistCatalogResolution::Missing => {
                !self.offline_mode && !artist.name.trim().is_empty()
            }
        }
    }

    /// Navigates to the track's artist page, resolving the catalog artist id on demand
    /// when the track came from a library endpoint that omits it.
    pub fn open_track_artist(&mut self, track: &Track) {
        self.open_track_page(track, true);
    }

    /// Opens the Apple Music catalog artist page for a library artist (`r.*` or catalog ID).
    /// Prefers verified `catalog_id` relationships, respects offline mode, rejects conflicting
    /// local evidence without searching, and requires a unique exact name match for fallback search.
    pub fn open_library_artist_page(&mut self, id: &str, name: &str) {
        match self.resolve_library_artist_catalog_id(id) {
            ArtistCatalogResolution::Resolved(cat_id) => {
                if self.offline_mode && self.artists.get(&cat_id).and_then(Load::ready).is_none() {
                    self.show_error_toast("Artist page isn't available offline.");
                    return;
                }
                self.go(Page::Artist(cat_id));
                return;
            }
            ArtistCatalogResolution::Ambiguous => {
                let label = name.trim();
                if label.is_empty() {
                    self.show_error_toast("Artist page isn't available.");
                } else {
                    self.show_error_toast(format!("Artist page isn't available for {label}."));
                }
                return;
            }
            ArtistCatalogResolution::Missing => {}
        }
        if self.offline_mode {
            self.show_error_toast("Artist page isn't available offline.");
            return;
        }
        let query = name.trim();
        if query.is_empty() {
            return;
        }
        // Sync selected ID when triggered from a filter-fallback detail pane (`shown[0]`).
        // Bump BOTH sequence counters so any competing pending track/album or artist lookup is cancelled.
        self.library_artist_id = Some(id.to_string());
        self.nav_seq = self.nav_seq.wrapping_add(1);
        self.lib_artist_nav_seq = self.lib_artist_nav_seq.wrapping_add(1);
        let nav = self.nav_seq;
        let seq = self.lib_artist_nav_seq;
        let epoch = self.catalog_gen;
        let lib_id = id.to_string();
        let search_query = query.to_string();
        self.spawn(
            "library artist page",
            move |be| (search_query.clone(), be.catalog.search(&search_query)),
            move |s, (query, res)| {
                if epoch != s.catalog_gen
                    || nav != s.nav_seq
                    || seq != s.lib_artist_nav_seq
                    || s.page != Page::Library(LibTab::Artists)
                    || s.library_artist_id.as_deref() != Some(lib_id.as_str())
                {
                    return false;
                }
                // Recheck live resolution before applying search results: a verified catalog
                // relationship or conflicting detail may have arrived while search was in flight.
                match s.resolve_library_artist_catalog_id(&lib_id) {
                    ArtistCatalogResolution::Resolved(existing_id) => {
                        if s.offline_mode
                            && s.artists.get(&existing_id).and_then(Load::ready).is_none()
                        {
                            s.show_error_toast("Artist page isn't available offline.");
                            return true;
                        }
                        s.go(Page::Artist(existing_id));
                        return true;
                    }
                    ArtistCatalogResolution::Ambiguous => {
                        s.show_error_toast(format!("Artist page isn't available for {query}."));
                        return true;
                    }
                    ArtistCatalogResolution::Missing => {}
                }
                match res {
                    Ok(results) => {
                        if let Some(cat_id) = unique_catalog_artist_match(&results, &query) {
                            if s.lib_artist_search_ids.len() >= 256
                                && !s.lib_artist_search_ids.contains_key(&lib_id)
                            {
                                s.lib_artist_search_ids.clear();
                            }
                            s.lib_artist_search_ids
                                .insert(lib_id.clone(), cat_id.clone());
                            if s.offline_mode
                                && s.artists.get(&cat_id).and_then(Load::ready).is_none()
                            {
                                s.show_error_toast("Artist page isn't available offline.");
                                return true;
                            }
                            s.go(Page::Artist(cat_id));
                            true
                        } else {
                            s.show_error_toast(format!("Artist page isn't available for {query}."));
                            true
                        }
                    }
                    Err(e) => {
                        s.show_error_toast(format!("Couldn't open artist page: {e}"));
                        true
                    }
                }
            },
        );
    }

    /// Navigates to the track's album page, resolving the catalog album id on demand
    /// when the track came from a library endpoint that omits it.
    pub fn open_track_album(&mut self, track: &Track) {
        self.open_track_page(track, false);
    }

    fn open_track_page(&mut self, track: &Track, want_artist: bool) {
        let known = if want_artist {
            track
                .artist_id
                .as_deref()
                .filter(|id| is_catalog_artist_id(id))
                .map(str::to_string)
                .or_else(|| {
                    self.track_ids
                        .get(&track.id)
                        .and_then(|(artist_id, _)| artist_id.as_deref())
                        .filter(|id| is_catalog_artist_id(id))
                        .map(str::to_string)
                })
        } else {
            track.album_id.clone().or_else(|| {
                self.track_ids
                    .get(&track.id)
                    .and_then(|(_, album_id)| album_id.clone())
            })
        };
        if let Some(id) = known {
            if self.offline_mode {
                let cached = if want_artist {
                    self.artists.get(&id).and_then(Load::ready).is_some()
                } else {
                    self.albums.get(&id).and_then(Load::ready).is_some()
                };
                if !cached {
                    return;
                }
            }
            self.go(if want_artist {
                Page::Artist(id)
            } else {
                Page::Album(id)
            });
            return;
        }
        if self.offline_mode || !is_catalog_song_id(&track.id) {
            return;
        }
        self.nav_seq = self.nav_seq.wrapping_add(1);
        self.lib_artist_nav_seq = self.lib_artist_nav_seq.wrapping_add(1);
        let seq = self.nav_seq;
        let epoch = self.catalog_gen;
        let id = track.id.clone();
        self.spawn(
            "track page",
            move |be| (id.clone(), be.catalog.song(&id)),
            move |s, (id, res)| {
                if epoch != s.catalog_gen {
                    return false;
                }
                match res {
                    Ok(full) => {
                        s.remember_track_ids(&id, &full);
                        if seq != s.nav_seq {
                            return true;
                        }
                        let target = if want_artist {
                            full.artist_id
                                .filter(|cid| s.can_open_catalog_artist_id(cid))
                        } else {
                            full.album_id.filter(|aid| {
                                !s.offline_mode || s.albums.get(aid).and_then(Load::ready).is_some()
                            })
                        };
                        if let Some(target_id) = target {
                            s.go(if want_artist {
                                Page::Artist(target_id)
                            } else {
                                Page::Album(target_id)
                            });
                        } else {
                            s.show_error_toast(if want_artist {
                                "Artist page unavailable."
                            } else {
                                "Album page unavailable."
                            });
                        }
                    }
                    Err(err) => {
                        s.note_session_error(&err);
                        if seq == s.nav_seq {
                            s.show_error_toast(if want_artist {
                                "Could not open artist page."
                            } else {
                                "Could not open album page."
                            });
                        }
                    }
                }
                true
            },
        );
    }

    pub(super) fn apply_cached_track_ids(&self, track: &mut Track) {
        if let Some((artist_id, album_id)) = self.track_ids.get(&track.id) {
            if track.artist_id.is_none() {
                track.artist_id = artist_id.clone();
            }
            if track.album_id.is_none() {
                track.album_id = album_id.clone();
            }
        }
    }

    pub(super) fn remember_track_ids(&mut self, id: &str, full: &Track) {
        if full.artist_id.is_some() || full.album_id.is_some() {
            if self.track_ids.len() >= 512 && !self.track_ids.contains_key(id) {
                self.track_ids.clear();
            }
            self.track_ids.insert(
                id.to_string(),
                (full.artist_id.clone(), full.album_id.clone()),
            );
        }
        if let Some(now) = &mut self.now
            && now.id == id
        {
            if now.artist_id.is_none() {
                now.artist_id = full.artist_id.clone();
            }
            if now.album_id.is_none() {
                now.album_id = full.album_id.clone();
            }
            if now.composer.is_none() {
                now.composer = full.composer.clone();
            }
            if now.genre.is_none() {
                now.genre = full.genre.clone();
            }
            if now.release_date.is_none() {
                now.release_date = full.release_date.clone();
            }
            if now.isrc.is_none() {
                now.isrc = full.isrc.clone();
            }
            if now.track_number.is_none() {
                now.track_number = full.track_number;
            }
            if now.disc_number.is_none() {
                now.disc_number = full.disc_number;
            }
        }
        if let Some(sheet) = &mut self.info_sheet
            && sheet.track.id == id
        {
            if sheet.track.artist_id.is_none() {
                sheet.track.artist_id = full.artist_id.clone();
            }
            if sheet.track.album_id.is_none() {
                sheet.track.album_id = full.album_id.clone();
            }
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

/// True when `id` is a catalog adamId (all ASCII digits) that `catalog.song()` can
/// resolve for missing `artist_id` / `album_id` relationships.
pub(crate) fn is_catalog_song_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
}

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

fn fail_map<T>(map: &mut HashMap<String, Load<T>>, msg: &str) {
    for slot in map.values_mut() {
        fail_slot(slot, msg);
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

/// True when `id` is a non-empty Apple Music catalog artist ID (rejecting `r.*` library IDs).
pub(crate) fn is_catalog_artist_id(id: &str) -> bool {
    let id = id.trim();
    !id.is_empty() && !id.starts_with("r.")
}

fn same_artist_name(a: &str, b: &str) -> bool {
    let a = a.trim();
    let b = b.trim();
    !a.is_empty() && !b.is_empty() && a.eq_ignore_ascii_case(b)
}

#[cfg(test)]
type DeferredSpawn = Box<dyn FnOnce(&mut Lyra)>;

#[derive(Debug, Clone, PartialEq, Eq)]
enum ArtistCatalogResolution {
    Resolved(String),
    Ambiguous,
    Missing,
}

/// Infers a catalog artist ID from matching albums/top songs ONLY when all matching items
/// agree on a single distinct catalog ID. Distinguishes conflicting homonym IDs (`Ambiguous`)
/// from absent local evidence (`Missing`).
fn infer_artist_catalog_id(artist: &lyra_core::Artist) -> ArtistCatalogResolution {
    let mut unique: Option<String> = None;
    for (name, cid) in artist
        .albums
        .iter()
        .map(|al| (al.artist.as_str(), al.artist_id.as_deref()))
        .chain(
            artist
                .top_songs
                .iter()
                .map(|tr| (tr.artist.as_str(), tr.artist_id.as_deref())),
        )
    {
        if !same_artist_name(name, &artist.name) {
            continue;
        }
        let Some(cid) = cid.map(str::trim).filter(|id| is_catalog_artist_id(id)) else {
            continue;
        };
        match unique.as_deref() {
            None => unique = Some(cid.to_string()),
            Some(prev) if prev == cid => {}
            Some(_) => return ArtistCatalogResolution::Ambiguous,
        }
    }
    match unique {
        Some(id) => ArtistCatalogResolution::Resolved(id),
        None => ArtistCatalogResolution::Missing,
    }
}

/// Returns `Some(id)` ONLY when catalog search yields exactly one distinct catalog artist ID
/// whose name matches `query` (case-insensitive). Rejects ambiguous homonyms (`>= 2` distinct IDs).
fn unique_catalog_artist_match(results: &lyra_core::SearchResults, query: &str) -> Option<String> {
    let mut unique: Option<String> = None;
    let mut consider = |a: &lyra_core::Artist| -> bool {
        if !same_artist_name(&a.name, query) || !is_catalog_artist_id(&a.id) {
            return true;
        }
        let id = a.id.trim();
        match unique.as_deref() {
            None => {
                unique = Some(id.to_string());
                true
            }
            Some(prev) if prev == id => true,
            Some(_) => false,
        }
    };
    for a in &results.artists {
        if !consider(a) {
            return None;
        }
    }
    for item in &results.top {
        if let lyra_core::Item::Artist(a) = item
            && !consider(a)
        {
            return None;
        }
    }
    unique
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

    #[test]
    fn go_always_leaves_fullscreen_and_closes_sidebar_overlay() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.fullscreen = true;
        app.sidebar_overlay = true;
        app.go(Page::Album("album-0".into()));
        assert!(!app.fullscreen);
        assert!(!app.sidebar_overlay);
        assert_eq!(app.page, Page::Album("album-0".into()));

        // Asking for the page already behind Now Playing still leaves fullscreen & closes overlay.
        let back = app.back.len();
        app.fullscreen = true;
        app.sidebar_overlay = true;
        app.go(Page::Album("album-0".into()));
        assert!(!app.fullscreen);
        assert!(!app.sidebar_overlay);
        assert_eq!(app.back.len(), back);
    }

    #[test]
    fn toast_kinds_and_fail_inflight_reset_all_busy_flags() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.clock = 10.0;
        app.show_toast("Saved");
        assert_eq!(app.toast.as_ref().unwrap().kind, ToastKind::Success);
        assert!((app.toast.as_ref().unwrap().until - 12.2).abs() < 1e-6);

        app.show_info_toast("Info");
        assert_eq!(app.toast.as_ref().unwrap().kind, ToastKind::Info);
        assert!((app.toast.as_ref().unwrap().until - 12.6).abs() < 1e-6);

        app.show_error_toast("Failed");
        assert_eq!(app.toast.as_ref().unwrap().kind, ToastKind::Error);
        assert!((app.toast.as_ref().unwrap().until - 14.5).abs() < 1e-6);

        // fail_inflight clears downloads, autoplay, station, and export busy flags.
        app.downloads.collections = Load::Loading;
        app.recommendations.loading = true;
        app.export_busy = true;
        app.queue.set_station(
            crate::station::StationSession {
                station: lyra_core::Station::default(),
                generation: 1,
                next_offset: 0,
                has_more: true,
                loading: true,
            },
            vec![Track {
                id: "s1".into(),
                ..Default::default()
            }],
        );
        app.pending_play = Some(PendingPlay::Station {
            id: Some("ra.pop".into()),
        });
        app.fail_inflight("worker panicked");
        assert!(matches!(app.downloads.collections, Load::Failed(_)));
        assert!(!app.downloads.busy());
        assert!(!app.recommendations.loading);
        assert!(!app.queue.station().unwrap().loading);
        assert!(app.pending_play.is_none());
        assert!(!app.export_busy);
    }

    #[test]
    fn unique_catalog_artist_match_rejects_ambiguous_homonyms_and_dedupes_same_id() {
        let mk = |id: &str, name: &str| lyra_core::Artist {
            id: id.into(),
            name: name.into(),
            ..Default::default()
        };
        let deduped = lyra_core::SearchResults {
            artists: vec![mk("42", "Genesis")],
            top: vec![lyra_core::Item::Artist(mk("42", "Genesis"))],
            ..Default::default()
        };
        assert_eq!(
            unique_catalog_artist_match(&deduped, "genesis").as_deref(),
            Some("42")
        );

        let ambiguous = lyra_core::SearchResults {
            artists: vec![mk("42", "Genesis"), mk("99", "Genesis")],
            ..Default::default()
        };
        assert_eq!(unique_catalog_artist_match(&ambiguous, "Genesis"), None);

        let library_only = lyra_core::SearchResults {
            artists: vec![mk("r.42", "Genesis")],
            ..Default::default()
        };
        assert_eq!(unique_catalog_artist_match(&library_only, "Genesis"), None);
    }

    #[test]
    fn select_library_artist_does_not_clobber_unrelated_nav_seq() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        let nav_before = app.nav_seq;
        let lib_before = app.lib_artist_nav_seq;
        app.select_library_artist("artist-0");
        assert_eq!(
            app.nav_seq, nav_before,
            "background library artist selection must not cancel unrelated page nav_seq"
        );
        assert_ne!(app.lib_artist_nav_seq, lib_before);
    }

    struct NavRaceCatalog {
        inner: lyra_core::mock::MockCatalog,
        search_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl NavRaceCatalog {
        fn new() -> (Self, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
            let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            (
                Self {
                    inner: lyra_core::mock::MockCatalog::default(),
                    search_calls: std::sync::Arc::clone(&calls),
                },
                calls,
            )
        }
    }

    impl lyra_core::Catalog for NavRaceCatalog {
        fn home(&self) -> lyra_core::Result<Vec<lyra_core::Shelf>> {
            self.inner.home()
        }
        fn album(&self, id: &str) -> lyra_core::Result<lyra_core::Album> {
            self.inner.album(id)
        }
        fn playlist(&self, id: &str) -> lyra_core::Result<lyra_core::Playlist> {
            self.inner.playlist(id)
        }
        fn artist(&self, id: &str) -> lyra_core::Result<lyra_core::Artist> {
            self.inner.artist(id)
        }
        fn lyrics(&self, track_id: &str) -> lyra_core::Result<lyra_core::Lyrics> {
            self.inner.lyrics(track_id)
        }
        fn library_playlists(&self) -> lyra_core::Result<Vec<lyra_core::Playlist>> {
            self.inner.library_playlists()
        }
        fn library_albums(&self) -> lyra_core::Result<Vec<lyra_core::Album>> {
            self.inner.library_albums()
        }
        fn library_songs(&self, offset: usize) -> lyra_core::Result<Vec<Track>> {
            self.inner.library_songs(offset)
        }
        fn recently_played(&self) -> lyra_core::Result<Vec<lyra_core::Item>> {
            self.inner.recently_played()
        }
        fn recently_added(&self) -> lyra_core::Result<Vec<lyra_core::Item>> {
            self.inner.recently_added()
        }
        fn add_to_library(&self, kind: lyra_core::LibraryAdd, id: &str) -> lyra_core::Result<()> {
            self.inner.add_to_library(kind, id)
        }
        fn library_artists(&self) -> lyra_core::Result<Vec<lyra_core::Artist>> {
            self.inner.library_artists()
        }
        fn library_artist(&self, id: &str) -> lyra_core::Result<lyra_core::Artist> {
            self.inner.library_artist(id)
        }
        fn made_for_you(&self) -> lyra_core::Result<Vec<lyra_core::Playlist>> {
            self.inner.made_for_you()
        }
        fn song(&self, id: &str) -> lyra_core::Result<Track> {
            if id == "1700000100" {
                return Ok(Track {
                    id: id.into(),
                    title: "Signal".into(),
                    artist: "Other Band".into(),
                    artist_id: Some("artist-track".into()),
                    ..Default::default()
                });
            }
            self.inner.song(id)
        }
        fn search(&self, query: &str) -> lyra_core::Result<lyra_core::SearchResults> {
            self.search_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if query.eq_ignore_ascii_case("Genesis") {
                return Ok(lyra_core::SearchResults {
                    artists: vec![lyra_core::Artist {
                        id: "7777".into(),
                        name: "Genesis".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                });
            }
            Ok(lyra_core::SearchResults {
                artists: vec![lyra_core::Artist {
                    id: "artist-lib".into(),
                    name: query.into(),
                    ..Default::default()
                }],
                ..Default::default()
            })
        }
        fn suggestions(&self, query: &str) -> lyra_core::Result<Vec<String>> {
            self.inner.suggestions(query)
        }
        fn image(&self, url: &str) -> lyra_core::Result<Vec<u8>> {
            self.inner.image(url)
        }
    }

    #[test]
    fn explicit_track_and_library_artist_navigations_mutually_cancel_in_both_orders() {
        let catalog_song = Track {
            id: "1700000100".into(),
            title: "Signal".into(),
            artist: "Other Band".into(),
            ..Default::default()
        };

        let make_app = || {
            let (cat, _) = NavRaceCatalog::new();
            let mut be = Backend::mock();
            be.catalog = std::sync::Arc::new(cat);
            let mut app = Lyra::new(be, Saved::default());
            app.page = Page::Library(LibTab::Artists);
            app.lib_artists = Load::Ready(vec![lyra_core::Artist {
                id: "r.pending".into(),
                name: "Neon Tides".into(),
                ..Default::default()
            }]);
            app.lib_artist_detail.insert(
                "r.pending".into(),
                Load::Ready(lyra_core::Artist {
                    id: "r.pending".into(),
                    name: "Neon Tides".into(),
                    ..Default::default()
                }),
            );
            app.defer_spawns = true;
            app
        };

        // Case 1a: Track starts first, LibraryArtist starts second; stale Track completes first,
        // then winning LibraryArtist completes.
        let mut app = make_app();
        app.open_track_artist(&catalog_song);
        app.open_library_artist_page("r.pending", "Neon Tides");
        assert_eq!(app.deferred_spawns.len(), 2);
        let stale_track = app.deferred_spawns.remove(0);
        let win_lib = app.deferred_spawns.remove(0);
        stale_track(&mut app);
        assert_eq!(app.page, Page::Library(LibTab::Artists));
        win_lib(&mut app);
        assert_eq!(app.page, Page::Artist("artist-lib".into()));

        // Case 1b: Track starts first, LibraryArtist starts second; winning LibraryArtist completes
        // first, then stale Track completes.
        let mut app = make_app();
        app.open_track_artist(&catalog_song);
        app.open_library_artist_page("r.pending", "Neon Tides");
        let stale_track = app.deferred_spawns.remove(0);
        let win_lib = app.deferred_spawns.remove(0);
        win_lib(&mut app);
        assert_eq!(app.page, Page::Artist("artist-lib".into()));
        stale_track(&mut app);
        assert_eq!(app.page, Page::Artist("artist-lib".into()));

        // Case 2a: LibraryArtist starts first, Track starts second; stale LibraryArtist completes
        // first (must not navigate or cache catalog_id), then winning Track completes.
        let mut app = make_app();
        app.open_library_artist_page("r.pending", "Neon Tides");
        app.open_track_artist(&catalog_song);
        assert_eq!(app.deferred_spawns.len(), 2);
        let stale_lib = app.deferred_spawns.remove(0);
        let win_track = app.deferred_spawns.remove(0);
        stale_lib(&mut app);
        assert_eq!(app.page, Page::Library(LibTab::Artists));
        assert_eq!(
            app.lib_artist_search_ids.get("r.pending"),
            None,
            "stale library artist search must not cache search ID"
        );
        assert_eq!(
            app.lib_artist_detail
                .get("r.pending")
                .and_then(Load::ready)
                .and_then(|a| a.catalog_id.as_deref()),
            None,
            "stale library artist search must not mutate verified catalog_id"
        );
        win_track(&mut app);
        assert_eq!(app.page, Page::Artist("artist-track".into()));

        // Case 2b: LibraryArtist starts first, Track starts second; winning Track completes first,
        // then stale LibraryArtist completes (must not hijack or cache).
        let mut app = make_app();
        app.open_library_artist_page("r.pending", "Neon Tides");
        app.open_track_artist(&catalog_song);
        let stale_lib = app.deferred_spawns.remove(0);
        let win_track = app.deferred_spawns.remove(0);
        win_track(&mut app);
        assert_eq!(app.page, Page::Artist("artist-track".into()));
        stale_lib(&mut app);
        assert_eq!(app.page, Page::Artist("artist-track".into()));
        assert_eq!(app.lib_artist_search_ids.get("r.pending"), None);
        assert_eq!(
            app.lib_artist_detail
                .get("r.pending")
                .and_then(Load::ready)
                .and_then(|a| a.catalog_id.as_deref()),
            None
        );

        // Case 3: Background select_library_artist does NOT cancel an in-flight track lookup.
        let mut app = make_app();
        app.open_track_artist(&catalog_song);
        let track_cb = app.deferred_spawns.remove(0);
        app.select_library_artist("r.pending");
        track_cb(&mut app);
        assert_eq!(app.page, Page::Artist("artist-track".into()));
    }

    #[test]
    fn in_flight_artist_search_prefers_newly_arrived_verified_id_and_rejects_ambiguity() {
        let make_app = || {
            let (cat, _) = NavRaceCatalog::new();
            let mut be = Backend::mock();
            be.catalog = std::sync::Arc::new(cat);
            let mut app = Lyra::new(be, Saved::default());
            app.page = Page::Library(LibTab::Artists);
            app.lib_artists = Load::Ready(vec![lyra_core::Artist {
                id: "r.race".into(),
                catalog_id: None,
                name: "Neon Tides".into(),
                ..Default::default()
            }]);
            app.lib_artist_detail.insert(
                "r.race".into(),
                Load::Ready(lyra_core::Artist {
                    id: "r.race".into(),
                    catalog_id: None,
                    name: "Neon Tides".into(),
                    ..Default::default()
                }),
            );
            app.defer_spawns = true;
            app
        };

        // Case A: A verified catalog relationship arrives on lib_artists while fallback search
        // (returning "artist-lib") is in flight. Callback must prefer "1001" and never overwrite
        // catalog_id or cache "artist-lib".
        let mut app = make_app();
        app.open_library_artist_page("r.race", "Neon Tides");
        assert_eq!(app.deferred_spawns.len(), 1);
        let search_cb = app.deferred_spawns.remove(0);
        if let Load::Ready(list) = &mut app.lib_artists {
            list[0].catalog_id = Some("1001".into());
        }
        search_cb(&mut app);
        assert_eq!(app.page, Page::Artist("1001".into()));
        assert_eq!(app.lib_artist_search_ids.get("r.race"), None);
        if let Load::Ready(list) = &app.lib_artists {
            assert_eq!(list[0].catalog_id.as_deref(), Some("1001"));
        }

        // Case B: Conflicting album artist IDs arrive on lib_artist_detail while search is in
        // flight. Callback must reject ambiguity, stay put, and cache nothing.
        let mut app = make_app();
        app.open_library_artist_page("r.race", "Neon Tides");
        let search_cb = app.deferred_spawns.remove(0);
        if let Some(Load::Ready(detail)) = app.lib_artist_detail.get_mut("r.race") {
            detail.albums = vec![
                lyra_core::Album {
                    id: "a1".into(),
                    artist: "Neon Tides".into(),
                    artist_id: Some("1001".into()),
                    ..Default::default()
                },
                lyra_core::Album {
                    id: "a2".into(),
                    artist: "Neon Tides".into(),
                    artist_id: Some("2002".into()),
                    ..Default::default()
                },
            ];
        }
        search_cb(&mut app);
        assert_eq!(app.page, Page::Library(LibTab::Artists));
        assert_eq!(app.lib_artist_search_ids.get("r.race"), None);
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("isn't available"))
        );

        // Case C: Normal search fallback stores only in lib_artist_search_ids (never mutates
        // verified catalog_id), so a later verified refresh immediately wins.
        let mut app = make_app();
        app.open_library_artist_page("r.race", "Neon Tides");
        let search_cb = app.deferred_spawns.remove(0);
        search_cb(&mut app);
        assert_eq!(app.page, Page::Artist("artist-lib".into()));
        assert_eq!(
            app.lib_artist_search_ids.get("r.race").map(String::as_str),
            Some("artist-lib")
        );
        assert_eq!(
            app.lib_artist_detail
                .get("r.race")
                .and_then(Load::ready)
                .and_then(|a| a.catalog_id.as_deref()),
            None
        );
        if let Load::Ready(list) = &mut app.lib_artists {
            assert_eq!(list[0].catalog_id, None);
            list[0].catalog_id = Some("1001".into());
        }
        assert_eq!(
            app.library_artist_catalog_id("r.race").as_deref(),
            Some("1001"),
            "verified relationship must always override cached fallback search ID"
        );
    }

    #[test]
    fn library_artist_catalog_id_prefers_verified_relationship_and_blocks_ambiguous_search() {
        let (cat, search_calls) = NavRaceCatalog::new();
        let mut be = Backend::mock();
        be.catalog = std::sync::Arc::new(cat);
        let mut app = Lyra::new(be, Saved::default());
        app.sync = true;
        app.page = Page::Library(LibTab::Artists);

        // Verified catalog_id from lib_artists beats inferred detail album artist_id.
        let list_entry = lyra_core::Artist {
            id: "r.verified".into(),
            catalog_id: Some("1001".into()),
            name: "Genesis".into(),
            ..Default::default()
        };
        let detail_with_different_inferred = lyra_core::Artist {
            id: "r.verified".into(),
            catalog_id: None,
            name: "Genesis".into(),
            albums: vec![lyra_core::Album {
                id: "alb-1".into(),
                artist: "Genesis".into(),
                artist_id: Some("9999".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        app.lib_artists = Load::Ready(vec![
            list_entry,
            lyra_core::Artist {
                id: "r.conflict".into(),
                catalog_id: None,
                name: "Genesis".into(),
                ..Default::default()
            },
        ]);
        app.lib_artist_detail.insert(
            "r.verified".into(),
            Load::Ready(detail_with_different_inferred),
        );
        assert_eq!(
            app.library_artist_catalog_id("r.verified").as_deref(),
            Some("1001")
        );

        // Conflicting inferred IDs across albums/tracks resolve as Ambiguous:
        // must NOT enable View Artist Page, must NOT trigger name search, and must NOT cache.
        let conflicting = lyra_core::Artist {
            id: "r.conflict".into(),
            catalog_id: None,
            name: "Genesis".into(),
            albums: vec![
                lyra_core::Album {
                    id: "a1".into(),
                    artist: "Genesis".into(),
                    artist_id: Some("1001".into()),
                    ..Default::default()
                },
                lyra_core::Album {
                    id: "a2".into(),
                    artist: "Genesis".into(),
                    artist_id: Some("2002".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        app.lib_artist_detail
            .insert("r.conflict".into(), Load::Ready(conflicting.clone()));
        assert_eq!(
            app.resolve_library_artist_catalog_id("r.conflict"),
            ArtistCatalogResolution::Ambiguous
        );
        assert_eq!(app.library_artist_catalog_id("r.conflict"), None);
        assert!(!app.can_open_library_artist_page("r.conflict", &conflicting));

        app.open_library_artist_page("r.conflict", "Genesis");
        assert_eq!(
            search_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "conflicting local artist IDs must never trigger fallback name search"
        );
        assert_eq!(app.page, Page::Library(LibTab::Artists));
        assert_eq!(
            app.lib_artist_detail
                .get("r.conflict")
                .and_then(Load::ready)
                .and_then(|a| a.catalog_id.as_deref()),
            None
        );
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("isn't available")),
            "ambiguous artist click should inform user without searching"
        );
    }
}
