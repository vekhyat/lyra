//! Persistent user preferences (`~/.config/lyra/prefs.json`), appearance theme choice,
//! and background saving via `rune::prefs`.

use std::collections::BTreeMap;

use lyra_core::{EqualizerSettings, QualityPref};
use serde::{Deserialize, Serialize};

use crate::sort::LibrarySort;
use crate::ui::mini::MiniStyle;

use super::{Lyra, Page};

const PREFS_ID: &str = "lyra";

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
    /// Lyra's own frame on KDE Plasma, the desktop's elsewhere (`app::desktop::own_frame_default`).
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
    pub autoplay: bool,
    pub quality: QualityPref,
    pub sidebar_open: bool,
    pub media_cache_gib: u32,
    pub reduce_motion: bool,
    /// Opaque chrome instead of Liquid Glass (also follows the system setting).
    pub reduce_transparency: bool,
    pub appearance: Appearance,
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
    /// Library sort for Albums, Songs and Artists. Older prefs omit it.
    #[serde(default)]
    pub library_sort: LibrarySort,
    /// Selected audio output sink id (`None` = system default).
    pub output_device: Option<String>,
    /// 10-band graphic equalizer state and preset.
    pub equalizer: EqualizerSettings,
    /// Launch directly in MiniPlayer mode.
    pub miniplayer: bool,
    /// MiniPlayer layout: square artwork (340×340) or compact strip (340×84).
    pub miniplayer_style: MiniStyle,
    /// Float the MiniPlayer above other windows where supported.
    pub miniplayer_on_top: bool,
    /// Show desktop notifications on track change while Lyra is unfocused.
    pub notifications: bool,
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
            autoplay: true,
            quality: QualityPref::HiResLossless,
            sidebar_open: true,
            media_cache_gib: 2,
            reduce_motion: false,
            reduce_transparency: false,
            appearance: Appearance::Dark,
            window: None,
            pinned_playlists: Vec::new(),
            playlist_order: Vec::new(),
            track_order: BTreeMap::new(),
            recent_searches: Vec::new(),
            library_sort: LibrarySort::default(),
            output_device: None,
            equalizer: EqualizerSettings::default(),
            miniplayer: false,
            miniplayer_style: MiniStyle::Square,
            miniplayer_on_top: false,
            notifications: false,
            check_updates: true,
            window_frame: WindowFrame::Auto,
        }
    }
}

impl Lyra {
    /// Writes prefs on a worker (never the UI thread).
    pub fn save_soon(&mut self) {
        if self.sync {
            return;
        }
        let saved = Saved {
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
            autoplay: self.autoplay,
            quality: self.pref,
            sidebar_open: self.sidebar_open,
            media_cache_gib: self.media_cache_gib,
            reduce_motion: self.reduce_motion,
            reduce_transparency: self.reduce_transparency,
            appearance: self.appearance,
            window: self.window,
            pinned_playlists: self.pinned_playlists.clone(),
            playlist_order: self.playlist_order.clone(),
            track_order: self.track_order.clone(),
            recent_searches: self.recent_searches.clone(),
            library_sort: self.library_sort,
            output_device: self.output_device.clone(),
            equalizer: self.equalizer.clone(),
            miniplayer: self.mini.active,
            miniplayer_style: self.mini.style,
            miniplayer_on_top: self.mini.on_top,
            notifications: self.notifications,
            check_updates: self.auto_update_check,
            window_frame: self.window_frame,
        };
        if saved == self.saved {
            return;
        }
        self.saved = saved.clone();
        let _ = rune::task::spawn("save prefs", move || {
            let mut prefs = rune::prefs::Prefs::open(PREFS_ID);
            if let Err(e) = prefs.set("lyra", &saved) {
                log::warn!("prefs: {e}");
            }
        });
    }
}

/// Loads prefs before the window opens (a small file; `main` calls this before `run`).
///
/// One invalid field does not discard the rest: each field is deserialized on its own.
pub fn load_saved() -> Saved {
    let Some(value) = rune::prefs::Prefs::open(PREFS_ID).get::<serde_json::Value>("lyra") else {
        return Saved::default();
    };
    saved_from_value(&value)
}

pub fn saved_from_value(value: &serde_json::Value) -> Saved {
    if !value.is_object() {
        return Saved::default();
    }
    let fallback = Saved::default();
    Saved {
        page: json_field(value, "page", fallback.page),
        autoplay: json_field(value, "autoplay", fallback.autoplay),
        volume: json_field(value, "volume", fallback.volume).clamp(0.0, 1.0),
        quality: json_field(value, "quality", fallback.quality),
        sidebar_open: json_field(value, "sidebar_open", fallback.sidebar_open),
        media_cache_gib: json_field(value, "media_cache_gib", fallback.media_cache_gib).min(10),
        reduce_motion: json_field(value, "reduce_motion", fallback.reduce_motion),
        reduce_transparency: json_field(value, "reduce_transparency", fallback.reduce_transparency),
        appearance: json_field(value, "appearance", fallback.appearance),
        window: json_field(value, "window", fallback.window),
        pinned_playlists: json_field(value, "pinned_playlists", fallback.pinned_playlists),
        playlist_order: json_field(value, "playlist_order", fallback.playlist_order),
        track_order: json_field(value, "track_order", fallback.track_order),
        recent_searches: json_field(value, "recent_searches", fallback.recent_searches),
        library_sort: json_field(value, "library_sort", fallback.library_sort),
        output_device: json_field(value, "output_device", fallback.output_device),
        equalizer: json_field(value, "equalizer", fallback.equalizer),
        miniplayer: json_field(value, "miniplayer", fallback.miniplayer),
        miniplayer_style: json_field(value, "miniplayer_style", fallback.miniplayer_style),
        miniplayer_on_top: json_field(value, "miniplayer_on_top", fallback.miniplayer_on_top),
        notifications: json_field(value, "notifications", fallback.notifications),
        check_updates: json_field(value, "check_updates", fallback.check_updates),
        window_frame: json_field(value, "window_frame", fallback.window_frame),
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
}
