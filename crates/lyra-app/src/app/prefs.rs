//! Persistent user preferences (`~/.config/lyra/prefs.json`), appearance theme choice,
//! and background saving via `rune::prefs`.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use lyra_core::{
    EqualizerSettings, LoudnessSettings, QualityPref, SingAlongSettings, SpatialMode,
    TransitionMode,
};
use rune::prefs::{FromPrefsValue, ToPrefsValue};
use rune::{Tx, rune_json};
use serde::{Deserialize, Serialize};

use crate::sort::LibrarySort;
use crate::ui::mini::MiniStyle;

use super::{Lyra, Page};

const PREFS_ID: &str = "lyra";
const PREFS_DEBOUNCE_SECS: f64 = 0.6;

static PREFS_WRITE_LOCK: Mutex<()> = Mutex::new(());
static PREFS_WRITE_GEN: AtomicU64 = AtomicU64::new(0);

fn should_write_prefs(epoch: u64) -> bool {
    epoch >= PREFS_WRITE_GEN.load(Ordering::Acquire)
}

/// Any serde value in Rune's prefs file, whose own JSON type serde doesn't know: it crosses as
/// JSON text.
struct Json<T>(T);

impl<T: Serialize> ToPrefsValue for Json<T> {
    fn to_prefs_value(&self) -> Result<rune_json::Value, String> {
        let text = serde_json::to_string(&self.0).map_err(|e| e.to_string())?;
        rune_json::parse_owned(&text).map_err(|e| e.to_string())
    }
}

impl<T: serde::de::DeserializeOwned> FromPrefsValue for Json<T> {
    fn from_prefs_value(value: &rune_json::Value) -> Option<Self> {
        let text = rune_json::to_string(value).ok()?;
        serde_json::from_str(&text).ok().map(Self)
    }
}

fn write_prefs(epoch: u64, saved: &Saved) {
    let _guard = PREFS_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !should_write_prefs(epoch) {
        return;
    }
    if let Some(dir) = dirs::config_dir().map(|d| d.join(PREFS_ID))
        && let Err(e) = crate::account::ensure_private_dir(&dir)
    {
        log::warn!("prefs: couldn't secure config directory: {e}");
    }
    let mut prefs = rune::prefs::Prefs::open(PREFS_ID);
    if let Err(e) = prefs.set("lyra", &Json(saved)) {
        log::warn!("prefs: {e}");
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SidebarLogo {
    #[default]
    AppleMusic,
    Lyra,
    None,
}

/// Bottom playback bar visual style.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum PlaybarStyle {
    #[default]
    Floating,
    MacOs,
}

/// Theme preference (`System` follows the OS appearance; default is `Dark`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Appearance {
    System,
    Light,
    #[default]
    Dark,
}

impl Appearance {
    pub fn to_color_scheme(self) -> rune::ColorScheme {
        match self {
            Appearance::System => rune::ColorScheme::System,
            Appearance::Light => rune::ColorScheme::Light,
            Appearance::Dark => rune::ColorScheme::Dark,
        }
    }

    pub fn is_dark(self, system_dark: bool) -> bool {
        match self {
            Appearance::System => system_dark,
            Appearance::Light => false,
            Appearance::Dark => true,
        }
    }
}

/// Who draws the window's frame on Linux, read when the window opens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowFrame {
    /// The default, currently the desktop's frame (`app::desktop::OWN_FRAME_DEFAULT`).
    #[default]
    Auto,
    /// Lyra's own frame, with the window buttons in its top bar.
    Lyra,
    /// The desktop's titlebar and borders, where the desktop draws them.
    Desktop,
}

/// What `rune::prefs` keeps between launches (`~/.config/lyra/prefs.json`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Saved {
    pub page: Page,
    pub volume: f32,
    /// The volume to go back to when unmuting.
    pub unmuted_volume: f32,
    pub autoplay: bool,
    pub listening_history: bool,
    /// Enable Last.fm scrobbling when a Last.fm account is connected.
    pub scrobble_enabled: bool,
    pub quality: QualityPref,
    /// Prefer Dolby Atmos (`ec-3`) when a track offers it, falling back to [`Self::quality`].
    pub dolby_atmos: bool,
    /// Play Dolby Atmos only in surround or as Headphone Spatial Audio.
    pub atmos_spatial_only: bool,
    /// Binaural 7.1.4 HRTF rendering for Dolby Atmos on 2-channel outputs.
    pub spatial_audio: SpatialMode,
    pub sidebar_open: bool,
    pub media_cache_gib: u32,
    /// Play exclusively from pinned downloads, skip network requests, and preserve FairPlay keys.
    pub offline_mode: bool,
    pub reduce_motion: bool,
    /// Opaque chrome instead of Liquid Glass (also follows the system setting).
    pub reduce_transparency: bool,
    pub appearance: Appearance,
    /// Active custom theme ID (`None` = standard System / Light / Dark appearance).
    #[serde(default)]
    pub custom_theme: Option<String>,
    pub accent: crate::theme::Accent,
    pub sidebar_logo: SidebarLogo,
    /// Bottom playback bar style: floating Liquid Glass capsule or macOS Tahoe floating pill.
    #[serde(default)]
    pub playbar_style: PlaybarStyle,
    /// Typography preset for Lyrics sidebar and full-screen Now Playing.
    #[serde(default)]
    pub lyrics_font: crate::theme::LyricsFont,
    #[serde(default)]
    pub lyrics_size: crate::theme::LyricsSize,
    #[serde(default)]
    pub lyrics_weight: crate::theme::LyricsWeight,
    /// Typeface for everything except lyrics.
    #[serde(default)]
    pub interface_font: crate::theme::InterfaceFont,
    /// Window frame: position (x, y) and content size (w, h) in physical pixels, maximized.
    pub window: Option<(i32, i32, u32, u32, bool)>,
    /// Pinned playlist ids, in pin-section order. Missing ids are ignored until they load.
    pub pinned_playlists: Vec<String>,
    /// User order of playlist ids. Pins are drawn first; this order is the rest, then any
    /// library playlists not listed here.
    pub playlist_order: Vec<String>,
    /// Song order chosen in Lyra for library playlists, by playlist id (Apple's API can't
    /// reorder a playlist, so this stays on this computer).
    pub track_order: BTreeMap<String, Vec<String>>,
    /// Search terms the user submitted, newest first. Not Apple's server history.
    pub recent_searches: Vec<String>,
    /// Show the floating search suggestions dialog while typing (off by default; inline Tab
    /// autocomplete remains active in the search box either way).
    #[serde(default)]
    pub search_suggestions_popup: bool,
    /// Library sort for Albums, Songs and Artists. Older prefs omit it.
    #[serde(default)]
    pub library_sort: LibrarySort,
    /// Selected audio output sink id (`None` = system default).
    pub output_device: Option<String>,
    /// 10-band graphic equalizer state and preset.
    pub equalizer: EqualizerSettings,
    /// Track transition mode (gapless, crossfade, or AutoMix).
    pub transition_mode: TransitionMode,
    /// Sound Check / EBU R128 loudness normalisation settings.
    pub loudness_norm: LoudnessSettings,
    /// Real-time stereo vocal reduction ("Sing-Along") settings.
    pub sing_along: SingAlongSettings,
    /// Launch directly in MiniPlayer mode.
    pub miniplayer: bool,
    /// MiniPlayer layout: square artwork (340×340) or compact strip (340×84).
    pub miniplayer_style: MiniStyle,
    /// Float the MiniPlayer above other windows where supported.
    pub miniplayer_on_top: bool,
    /// Show desktop notifications on track change while Lyra is unfocused.
    pub notifications: bool,
    pub discord_presence: bool,
    /// Check GitHub for a newer Lyra automatically.
    pub check_updates: bool,
    /// Who draws the window frame on desktops that can draw one. Applies at the next launch.
    pub window_frame: WindowFrame,
}

impl Default for Saved {
    fn default() -> Self {
        Saved {
            page: Page::Home,
            volume: 0.8,
            unmuted_volume: 0.8,
            autoplay: true,
            listening_history: true,
            scrobble_enabled: true,
            quality: QualityPref::HiResLossless,
            dolby_atmos: false,
            atmos_spatial_only: false,
            spatial_audio: SpatialMode::Auto,
            sidebar_open: true,
            media_cache_gib: 2,
            offline_mode: false,
            reduce_motion: false,
            reduce_transparency: false,
            appearance: Appearance::Dark,
            custom_theme: None,
            accent: Default::default(),
            sidebar_logo: SidebarLogo::default(),
            playbar_style: PlaybarStyle::default(),
            lyrics_font: crate::theme::LyricsFont::default(),
            lyrics_size: Default::default(),
            lyrics_weight: Default::default(),
            interface_font: Default::default(),
            window: None,
            pinned_playlists: Vec::new(),
            playlist_order: Vec::new(),
            track_order: BTreeMap::new(),
            recent_searches: Vec::new(),
            search_suggestions_popup: false,
            library_sort: LibrarySort::default(),
            output_device: None,
            equalizer: EqualizerSettings::default(),
            transition_mode: TransitionMode::Gapless,
            loudness_norm: LoudnessSettings::default(),
            sing_along: SingAlongSettings::default(),
            miniplayer: false,
            miniplayer_style: MiniStyle::Square,
            miniplayer_on_top: false,
            notifications: false,
            discord_presence: false,
            check_updates: true,
            window_frame: WindowFrame::Auto,
        }
    }
}

impl Lyra {
    fn snapshot_saved(&self) -> Saved {
        Saved {
            page: match &self.page {
                // Detail pages need their data; come back to where they live.
                Page::Search => Page::Search,
                p @ (Page::Home
                | Page::Browse
                | Page::Radio
                | Page::Library(_)
                | Page::Settings) => p.clone(),
                _ => Page::Home,
            },
            volume: self.volume,
            unmuted_volume: self.unmuted_volume,
            autoplay: self.autoplay,
            listening_history: self.listening_history,
            scrobble_enabled: self.lastfm.enabled,
            quality: self.pref,
            dolby_atmos: self.dolby_atmos,
            atmos_spatial_only: self.atmos_spatial_only,
            spatial_audio: self.spatial_audio,
            sidebar_open: self.sidebar_open,
            media_cache_gib: self.media_cache_gib,
            offline_mode: self.offline_mode,
            reduce_motion: self.reduce_motion,
            reduce_transparency: self.reduce_transparency,
            appearance: self.appearance,
            custom_theme: self.custom_theme.clone(),
            accent: self.accent,
            sidebar_logo: self.sidebar_logo,
            playbar_style: self.playbar_style,
            lyrics_font: self.lyrics_font,
            lyrics_size: self.lyrics_size,
            lyrics_weight: self.lyrics_weight,
            interface_font: self.interface_font,
            window: self.window,
            pinned_playlists: self.pinned_playlists.clone(),
            playlist_order: self.playlist_order.clone(),
            track_order: self.track_order.clone(),
            recent_searches: self.recent_searches.clone(),
            search_suggestions_popup: self.search_suggestions_popup,
            library_sort: self.library_sort,
            output_device: self.output_device.clone(),
            equalizer: self.equalizer.clone(),
            transition_mode: self.transition_mode,
            loudness_norm: self.loudness_norm,
            sing_along: self.sing_along,
            miniplayer: self.mini.active,
            miniplayer_style: self.mini.style,
            miniplayer_on_top: self.mini.on_top,
            notifications: self.notifications,
            discord_presence: self.discord_presence,
            check_updates: self.auto_update_check,
            window_frame: self.window_frame,
        }
    }

    fn persist_if_changed(&mut self, inline: bool) {
        let saved = self.snapshot_saved();
        if saved == self.saved {
            return;
        }
        self.saved = saved;
        let epoch = PREFS_WRITE_GEN.fetch_add(1, Ordering::AcqRel) + 1;
        if inline {
            write_prefs(epoch, &self.saved);
        } else {
            let copy = self.saved.clone();
            let _ = rune::task::spawn("save prefs", move || write_prefs(epoch, &copy));
        }
    }

    /// Schedules a debounced prefs write off the UI thread, coalescing rapid edits.
    pub fn save_soon(&mut self) {
        if self.sync {
            return;
        }
        self.prefs_save_at = Some(self.clock + PREFS_DEBOUNCE_SECS);
    }

    /// Dispatches a debounced prefs write once the quiet window elapses.
    pub fn tick_prefs(&mut self, t: f64, tx: &mut Tx) {
        let Some(at) = self.prefs_save_at else {
            return;
        };
        if t < at {
            tx.wake_after(Duration::from_secs_f64((at - t).max(0.05)));
            return;
        }
        self.prefs_save_at = None;
        self.persist_if_changed(false);
    }

    /// Flushes any pending prefs synchronously on exit so recent edits are not dropped,
    /// and waits for any in-flight background write to finish before `_exit()`.
    pub(crate) fn flush_prefs(&mut self) {
        if self.sync {
            return;
        }
        if self.prefs_save_at.take().is_some() {
            self.persist_if_changed(true);
        }
        let _guard = PREFS_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    }
}

/// Loads prefs before the window opens (a small file; `main` calls this before `run`).
///
/// One invalid field does not discard the rest: each field is deserialized on its own.
pub fn load_saved() -> Saved {
    load_from(&rune::prefs::Prefs::open(PREFS_ID))
}

fn load_from(prefs: &rune::prefs::Prefs) -> Saved {
    let Some(Json(value)) = prefs.get::<Json<serde_json::Value>>("lyra") else {
        return Saved::default();
    };
    saved_from_value(&value)
}

pub fn saved_from_value(value: &serde_json::Value) -> Saved {
    if !value.is_object() {
        return Saved::default();
    }
    let fb = Saved::default();
    macro_rules! field {
        ($k:ident) => {
            json_field(value, stringify!($k), fb.$k)
        };
    }
    let default_logo = if json_field(value, "lyra_wordmark", false) {
        SidebarLogo::Lyra
    } else {
        fb.sidebar_logo
    };
    Saved {
        page: field!(page),
        autoplay: field!(autoplay),
        listening_history: field!(listening_history),
        scrobble_enabled: field!(scrobble_enabled),
        volume: field!(volume).clamp(0.0, 1.0),
        unmuted_volume: field!(unmuted_volume).clamp(0.0, 1.0),
        quality: field!(quality),
        dolby_atmos: field!(dolby_atmos),
        atmos_spatial_only: field!(atmos_spatial_only),
        spatial_audio: field!(spatial_audio),
        sidebar_open: field!(sidebar_open),
        media_cache_gib: field!(media_cache_gib).min(10),
        offline_mode: field!(offline_mode),
        reduce_motion: field!(reduce_motion),
        reduce_transparency: field!(reduce_transparency),
        appearance: field!(appearance),
        custom_theme: field!(custom_theme).filter(|id| !id.trim().is_empty()),
        accent: field!(accent),
        sidebar_logo: json_field(value, "sidebar_logo", default_logo),
        playbar_style: field!(playbar_style),
        lyrics_font: field!(lyrics_font),
        lyrics_size: field!(lyrics_size),
        lyrics_weight: field!(lyrics_weight),
        interface_font: field!(interface_font),
        window: field!(window),
        pinned_playlists: field!(pinned_playlists),
        playlist_order: field!(playlist_order),
        track_order: field!(track_order),
        recent_searches: field!(recent_searches),
        search_suggestions_popup: field!(search_suggestions_popup),
        library_sort: field!(library_sort),
        output_device: field!(output_device),
        equalizer: field!(equalizer),
        transition_mode: field!(transition_mode).normalized(),
        loudness_norm: field!(loudness_norm).normalized(),
        sing_along: field!(sing_along).normalized(),
        miniplayer: field!(miniplayer),
        miniplayer_style: field!(miniplayer_style),
        miniplayer_on_top: field!(miniplayer_on_top),
        notifications: field!(notifications),
        discord_presence: json_field(value, "discord_presence", false),
        check_updates: field!(check_updates),
        window_frame: field!(window_frame),
    }
}

fn json_field<T: serde::de::DeserializeOwned>(
    value: &serde_json::Value,
    key: &str,
    fallback: T,
) -> T {
    value
        .get(key)
        .and_then(|field| serde_json::from_value(field.clone()).ok())
        .unwrap_or(fallback)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prefs_file_written_by_serde_json_loads_and_survives_a_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prefs.json");
        let mut saved = Saved {
            volume: 0.37,
            offline_mode: true,
            recent_searches: vec!["Beyoncé \"live\" \\ 東京 🎧".into()],
            ..Saved::default()
        };
        saved.equalizer.bands[0] = -3.7;
        let want = serde_json::to_value(&saved).unwrap();
        // The file Lyra 0.7 and older wrote, with a key this version doesn't know.
        let file = serde_json::json!({ "lyra": want, "other": { "n": 9007199254740993_i64 } });
        std::fs::write(&path, serde_json::to_vec_pretty(&file).unwrap()).unwrap();

        let mut prefs = rune::prefs::Prefs::at(&path);
        let loaded = load_from(&prefs);
        assert_eq!(serde_json::to_value(&loaded).unwrap(), want);

        prefs.set("lyra", &Json(&loaded)).unwrap();
        let text = std::fs::read(&path).unwrap();
        let after: serde_json::Value = serde_json::from_slice(&text).unwrap();
        // 0.37 or 0.3700000047683716: the same f32, so compare what Lyra reads.
        let reread = saved_from_value(&after["lyra"]);
        assert_eq!(serde_json::to_value(&reread).unwrap(), want);
        assert_eq!(
            after["other"], file["other"],
            "other keys stay as they were"
        );
    }

    #[test]
    fn discord_is_opt_in_and_remembers_the_choice() {
        assert!(!saved_from_value(&serde_json::json!({})).discord_presence);
        assert!(
            !saved_from_value(&serde_json::json!({"discord_presence": "true"})).discord_presence
        );
        let saved = Saved {
            discord_presence: true,
            ..Saved::default()
        };
        assert!(saved_from_value(&serde_json::to_value(saved).unwrap()).discord_presence);
    }

    #[test]
    fn listening_history_defaults_on_and_preserves_opt_out() {
        assert!(saved_from_value(&serde_json::json!({})).listening_history);
        let saved = Saved {
            listening_history: false,
            ..Saved::default()
        };
        assert!(!saved_from_value(&serde_json::to_value(saved).unwrap()).listening_history);
    }

    #[test]
    fn scrobble_enabled_defaults_on_and_round_trips() {
        assert!(saved_from_value(&serde_json::json!({})).scrobble_enabled);
        assert!(saved_from_value(&serde_json::json!({"scrobble_enabled": "yes"})).scrobble_enabled);
        let bare: Saved = serde_json::from_str("{}").unwrap();
        assert!(bare.scrobble_enabled);
        let saved = Saved {
            scrobble_enabled: false,
            ..Saved::default()
        };
        assert!(!saved_from_value(&serde_json::to_value(saved).unwrap()).scrobble_enabled);
    }

    #[test]
    fn sidebar_logo_defaults_and_round_trips() {
        assert_eq!(
            saved_from_value(&serde_json::json!({})).sidebar_logo,
            SidebarLogo::AppleMusic
        );
        assert_eq!(
            saved_from_value(&serde_json::json!({"lyra_wordmark": true})).sidebar_logo,
            SidebarLogo::Lyra
        );
        for sidebar_logo in [
            SidebarLogo::AppleMusic,
            SidebarLogo::Lyra,
            SidebarLogo::None,
        ] {
            let saved = Saved {
                sidebar_logo,
                ..Saved::default()
            };
            assert_eq!(
                saved_from_value(&serde_json::to_value(saved).unwrap()).sidebar_logo,
                sidebar_logo
            );
        }
    }

    #[test]
    fn accent_round_trips_and_unknown_colors_fall_back_to_red() {
        use crate::theme::Accent;
        let saved = Saved {
            accent: Accent::Blue,
            ..Saved::default()
        };
        assert_eq!(
            saved_from_value(&serde_json::to_value(saved).unwrap()).accent,
            Accent::Blue
        );
        for raw in [
            serde_json::json!({}),
            serde_json::json!({"accent":"unknown"}),
        ] {
            assert_eq!(saved_from_value(&raw).accent, Accent::Red);
        }
    }

    #[test]
    fn custom_theme_and_custom_accent_round_trip() {
        use crate::theme::Accent;
        assert_eq!(saved_from_value(&serde_json::json!({})).custom_theme, None);
        assert_eq!(
            saved_from_value(&serde_json::json!({"custom_theme": ""})).custom_theme,
            None
        );
        assert_eq!(
            saved_from_value(&serde_json::json!({"custom_theme": 42})).custom_theme,
            None
        );

        let saved = Saved {
            custom_theme: Some("catppuccin-mocha".into()),
            accent: Accent::Custom(0x3B82F6),
            ..Saved::default()
        };
        let val = serde_json::to_value(&saved).unwrap();
        assert_eq!(val["accent"], serde_json::json!("#3B82F6"));
        assert_eq!(val["custom_theme"], serde_json::json!("catppuccin-mocha"));

        let back = saved_from_value(&val);
        assert_eq!(back.custom_theme.as_deref(), Some("catppuccin-mocha"));
        assert_eq!(back.accent, Accent::Custom(0x3B82F6));

        let bare: Saved = serde_json::from_str("{}").unwrap();
        assert_eq!(bare.custom_theme, None);
        assert_eq!(bare.accent, Accent::Red);
    }

    #[test]
    fn saved_library_sort_defaults_when_the_field_is_missing() {
        let bare: Saved = serde_json::from_str(r#"{"volume":0.5}"#).unwrap();
        assert_eq!(bare.library_sort, crate::sort::LibrarySort::default());
        assert!((bare.volume - 0.5).abs() < f32::EPSILON);
        let stored = Saved {
            library_sort: crate::sort::LibrarySort {
                songs: crate::sort::SongSort::Artist,
                songs_desc: true,
                ..crate::sort::LibrarySort::default()
            },
            ..Saved::default()
        };
        let json = serde_json::to_string(&stored).unwrap();
        let back: Saved = serde_json::from_str(&json).unwrap();
        assert_eq!(back.library_sort.songs, crate::sort::SongSort::Artist);
        assert!(back.library_sort.songs_desc);
        assert_eq!(back.library_sort.albums, crate::sort::AlbumSort::Title);
    }

    #[test]
    fn dolby_atmos_defaults_off_and_round_trips() {
        assert!(!saved_from_value(&serde_json::json!({})).dolby_atmos);
        assert!(!saved_from_value(&serde_json::json!({})).atmos_spatial_only);
        assert!(!saved_from_value(&serde_json::json!({"dolby_atmos": "yes"})).dolby_atmos);
        assert_eq!(
            saved_from_value(&serde_json::json!({})).spatial_audio,
            SpatialMode::Auto
        );
        assert_eq!(
            saved_from_value(&serde_json::json!({"spatial_audio": "invalid"})).spatial_audio,
            SpatialMode::Auto
        );
        let saved = Saved {
            dolby_atmos: true,
            atmos_spatial_only: true,
            spatial_audio: SpatialMode::On,
            ..Saved::default()
        };
        let back = saved_from_value(&serde_json::to_value(saved).unwrap());
        assert!(back.dolby_atmos && back.atmos_spatial_only);
        assert_eq!(back.spatial_audio, SpatialMode::On);
    }

    #[test]
    fn corrupt_pref_fields_do_not_discard_the_rest() {
        let raw = serde_json::json!({
            "page": 12,
            "volume": "loud",
            "sidebar_open": false,
            "quality": "High",
            "pinned_playlists": ["p1"],
        });
        let saved = saved_from_value(&raw);
        assert_eq!(saved.page, Page::Home);
        assert_eq!(saved.volume, 0.8);
        assert!(!saved.sidebar_open);
        assert_eq!(saved.quality, QualityPref::High);
        assert_eq!(saved.pinned_playlists, vec!["p1".to_string()]);
        assert_eq!(saved.window_frame, WindowFrame::Auto);
    }

    #[test]
    fn window_frame_round_trips() {
        let raw = serde_json::json!({ "window_frame": "Desktop" });
        assert_eq!(saved_from_value(&raw).window_frame, WindowFrame::Desktop);
        let raw = serde_json::json!({ "window_frame": "sideways" });
        assert_eq!(saved_from_value(&raw).window_frame, WindowFrame::Auto);
        let json = serde_json::to_value(Saved {
            window_frame: WindowFrame::Lyra,
            ..Saved::default()
        })
        .unwrap();
        assert_eq!(saved_from_value(&json).window_frame, WindowFrame::Lyra);
    }

    #[test]
    fn stale_prefs_generation_is_skipped() {
        let older = PREFS_WRITE_GEN.fetch_add(1, Ordering::AcqRel) + 1;
        let newer = PREFS_WRITE_GEN.fetch_add(1, Ordering::AcqRel) + 1;
        assert!(!should_write_prefs(older));
        assert!(should_write_prefs(newer));
    }

    #[test]
    fn transition_mode_defaults_to_gapless_clamps_and_round_trips() {
        assert_eq!(
            saved_from_value(&serde_json::json!({})).transition_mode,
            TransitionMode::Gapless
        );
        assert_eq!(
            saved_from_value(&serde_json::json!({"transition_mode": "invalid"})).transition_mode,
            TransitionMode::Gapless
        );
        assert_eq!(
            saved_from_value(&serde_json::json!({
                "transition_mode": {"Crossfade": {"secs": 99.0, "preserve_albums": false}}
            }))
            .transition_mode,
            TransitionMode::Crossfade {
                secs: lyra_core::MAX_CROSSFADE_SECS,
                preserve_albums: false,
            }
        );

        for mode in [
            TransitionMode::Gapless,
            TransitionMode::crossfade(5.5, true),
            TransitionMode::crossfade(2.0, false),
            TransitionMode::AutoMix,
        ] {
            let saved = Saved {
                transition_mode: mode,
                ..Saved::default()
            };
            let json = serde_json::to_string(&saved).unwrap();
            let back: Saved = serde_json::from_str(&json).unwrap();
            assert_eq!(back.transition_mode, mode);
            let from_val = saved_from_value(&serde_json::to_value(saved).unwrap());
            assert_eq!(from_val.transition_mode, mode);
        }

        // Backwards-compatible default for preserve_albums when omitted in Crossfade JSON.
        let partial: TransitionMode =
            serde_json::from_str(r#"{"Crossfade":{"secs":5.0}}"#).unwrap();
        assert_eq!(
            partial,
            TransitionMode::Crossfade {
                secs: 5.0,
                preserve_albums: true,
            }
        );
    }

    #[test]
    fn loudness_norm_and_sing_along_prefs_default_clamp_and_round_trip() {
        assert_eq!(
            saved_from_value(&serde_json::json!({})).loudness_norm,
            LoudnessSettings::default()
        );
        assert_eq!(
            saved_from_value(&serde_json::json!({})).sing_along,
            SingAlongSettings::default()
        );
        assert_eq!(
            saved_from_value(&serde_json::json!({
                "loudness_norm": {"enabled": true, "target_lufs": -40.0},
                "sing_along": {"enabled": true, "vocal_level": 2.5},
            }))
            .loudness_norm,
            LoudnessSettings {
                enabled: true,
                target_lufs: lyra_core::MIN_TARGET_LUFS,
            }
        );
        assert_eq!(
            saved_from_value(&serde_json::json!({
                "sing_along": {"enabled": true, "vocal_level": 2.5},
            }))
            .sing_along,
            SingAlongSettings {
                enabled: true,
                vocal_level: 1.0,
            }
        );

        let saved = Saved {
            loudness_norm: LoudnessSettings {
                enabled: true,
                target_lufs: -14.0,
            },
            sing_along: SingAlongSettings {
                enabled: true,
                vocal_level: 0.25,
            },
            ..Saved::default()
        };
        let json = serde_json::to_string(&saved).unwrap();
        let back: Saved = serde_json::from_str(&json).unwrap();
        assert_eq!(back.loudness_norm, saved.loudness_norm);
        assert_eq!(back.sing_along, saved.sing_along);
        let from_val = saved_from_value(&serde_json::to_value(&saved).unwrap());
        assert_eq!(from_val.loudness_norm, saved.loudness_norm);
        assert_eq!(from_val.sing_along, saved.sing_along);

        // Old prefs JSON lacking the new fields deserializes cleanly to defaults.
        let bare: Saved = serde_json::from_str(r#"{"volume":0.6}"#).unwrap();
        assert_eq!(bare.loudness_norm, LoudnessSettings::default());
        assert_eq!(bare.sing_along, SingAlongSettings::default());
    }

    #[test]
    fn offline_mode_defaults_off_and_round_trips() {
        assert!(!saved_from_value(&serde_json::json!({})).offline_mode);
        assert!(!saved_from_value(&serde_json::json!({"offline_mode": "yes"})).offline_mode);
        let bare: Saved = serde_json::from_str("{}").unwrap();
        assert!(!bare.offline_mode);
        let saved = Saved {
            offline_mode: true,
            ..Saved::default()
        };
        assert!(saved_from_value(&serde_json::to_value(&saved).unwrap()).offline_mode);
        let back: Saved = serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();
        assert!(back.offline_mode);
    }

    #[test]
    fn playlist_sort_and_view_mode_default_and_round_trip_with_old_prefs() {
        use crate::sort::{LibrarySort, PlaylistSort, PlaylistsSort, PlaylistsViewMode};

        // Old prefs JSON that only stored albums/songs/artists sort fields deserializes cleanly.
        let legacy_json = serde_json::json!({
            "volume": 0.7,
            "library_sort": {
                "albums": "artist",
                "songs": "duration",
                "artists": "name",
                "albums_desc": false,
                "songs_desc": true,
                "artists_desc": false
            }
        });
        let legacy = saved_from_value(&legacy_json);
        assert_eq!(legacy.library_sort.playlist_tracks, PlaylistSort::Manual);
        assert!(!legacy.library_sort.playlist_tracks_desc);
        assert_eq!(legacy.library_sort.playlists, PlaylistsSort::Default);
        assert!(!legacy.library_sort.playlists_desc);
        assert_eq!(legacy.library_sort.playlists_view, PlaylistsViewMode::Grid);
        assert_eq!(legacy.library_sort.songs, crate::sort::SongSort::Duration);
        assert!(legacy.library_sort.songs_desc);

        // Bare prefs JSON without library_sort at all also uses defaults.
        let bare: Saved = serde_json::from_str("{}").unwrap();
        assert_eq!(bare.library_sort.playlist_tracks, PlaylistSort::Manual);
        assert_eq!(bare.library_sort.playlists, PlaylistsSort::Default);
        assert_eq!(bare.library_sort.playlists_view, PlaylistsViewMode::Grid);

        // Round-trip non-default PlaylistSort, PlaylistsSort, and PlaylistsViewMode.
        let stored = Saved {
            library_sort: LibrarySort {
                playlist_tracks: PlaylistSort::DateAdded,
                playlist_tracks_desc: true,
                playlists: PlaylistsSort::Curator,
                playlists_desc: true,
                playlists_view: PlaylistsViewMode::List,
                ..LibrarySort::default()
            },
            ..Saved::default()
        };
        let json = serde_json::to_string(&stored).unwrap();
        let back: Saved = serde_json::from_str(&json).unwrap();
        assert_eq!(back.library_sort, stored.library_sort);
        let from_val = saved_from_value(&serde_json::to_value(&stored).unwrap());
        assert_eq!(from_val.library_sort, stored.library_sort);
    }

    #[test]
    fn playbar_style_defaults_to_floating_and_round_trips() {
        assert_eq!(
            saved_from_value(&serde_json::json!({})).playbar_style,
            PlaybarStyle::Floating
        );
        assert_eq!(
            saved_from_value(&serde_json::json!({"playbar_style": "unknown"})).playbar_style,
            PlaybarStyle::Floating
        );
        let bare: Saved = serde_json::from_str("{}").unwrap();
        assert_eq!(bare.playbar_style, PlaybarStyle::Floating);

        for playbar_style in [PlaybarStyle::Floating, PlaybarStyle::MacOs] {
            let saved = Saved {
                playbar_style,
                ..Saved::default()
            };
            let json = serde_json::to_string(&saved).unwrap();
            let back: Saved = serde_json::from_str(&json).unwrap();
            assert_eq!(back.playbar_style, playbar_style);
            let from_val = saved_from_value(&serde_json::to_value(&saved).unwrap());
            assert_eq!(from_val.playbar_style, playbar_style);
        }
    }

    #[test]
    fn font_settings_round_trip_and_one_bad_value_keeps_the_rest() {
        use crate::theme::{InterfaceFont, LyricsSize, LyricsWeight};
        let saved = Saved {
            lyrics_size: LyricsSize::Large,
            lyrics_weight: LyricsWeight::Bold,
            interface_font: InterfaceFont::custom("Fira Sans").unwrap(),
            ..Saved::default()
        };
        let mut value = serde_json::to_value(&saved).unwrap();
        assert!(saved_from_value(&value) == saved);
        value["interface_font"] = "unknown".into();
        let back = saved_from_value(&value);
        assert_eq!(back.interface_font, InterfaceFont::Default);
        assert_eq!(back.lyrics_size, LyricsSize::Large);
        assert_eq!(back.lyrics_weight, LyricsWeight::Bold);
    }

    #[test]
    fn lyrics_font_defaults_to_sans_and_round_trips() {
        use crate::theme::LyricsFont;
        assert_eq!(
            saved_from_value(&serde_json::json!({})).lyrics_font,
            LyricsFont::Sans
        );
        assert_eq!(
            saved_from_value(&serde_json::json!({"lyrics_font": "unknown"})).lyrics_font,
            LyricsFont::Sans
        );
        let bare: Saved = serde_json::from_str("{}").unwrap();
        assert_eq!(bare.lyrics_font, LyricsFont::Sans);
        for font in LyricsFont::OPTIONS {
            let saved = Saved {
                lyrics_font: font,
                ..Saved::default()
            };
            let json = serde_json::to_string(&saved).unwrap();
            let back: Saved = serde_json::from_str(&json).unwrap();
            assert_eq!(back.lyrics_font, font);
            let from_val = saved_from_value(&serde_json::to_value(&saved).unwrap());
            assert_eq!(from_val.lyrics_font, font);
        }

        // Custom font families round-trip cleanly; invalid ones fall back to Sans.
        let custom = LyricsFont::custom("EB Garamond").unwrap();
        let saved = Saved {
            lyrics_font: custom,
            ..Saved::default()
        };
        let json = serde_json::to_string(&saved).unwrap();
        let back: Saved = serde_json::from_str(&json).unwrap();
        assert_eq!(back.lyrics_font, custom);
        let from_val = saved_from_value(&serde_json::to_value(&saved).unwrap());
        assert_eq!(from_val.lyrics_font, custom);
        assert_eq!(
            saved_from_value(&serde_json::json!({"lyrics_font": {"Custom": "Bad;Name"}}))
                .lyrics_font,
            LyricsFont::Sans
        );
    }
}
