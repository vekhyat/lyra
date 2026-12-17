//! Headless snapshot scenes (`lyra --scene <name> --snap ...`).

use crate::app::{Appearance, DrmUi, LibTab, Load, Lyra, Page, Panel};
use crate::queue::Start;
use crate::sort::SongSort;
use crate::ui::mini::MiniStyle;

// ── Scenes (headless snapshots) ──────────────────────────────────────────────

type Scene = (&'static str, fn(&mut Lyra));

pub static SCENES: &[Scene] = &[
    ("home", |s| s.boot()),
    ("home-playing", |s| {
        s.boot();
        playing(s, 72_000.0);
    }),
    ("radio", |s| {
        s.boot();
        s.go(Page::Radio);
    }),
    ("radio-playing", |s| {
        s.boot();
        s.go(Page::Radio);
        s.play_station("ra.pop");
        s.seek_ms(48_000.0);
    }),
    ("radio-live", |s| {
        s.boot();
        s.go(Page::Radio);
        s.play_station("ra.am1");
    }),
    ("now-playing-station", |s| {
        s.boot();
        s.play_station("ra.pop");
        s.seek_ms(48_000.0);
        s.fullscreen = true;
    }),
    ("search", |s| {
        s.boot();
        s.recent_searches = vec!["Daft Punk".into(), "Neon".into(), "Lo-fi beats".into()];
        s.go(Page::Search);
    }),
    ("search-results", |s| {
        s.boot();
        s.go(Page::Search);
        s.query = rune::TextEdit::new("Ne");
        s.on_query_changed();
        s.results_for.clear();
    }),
    ("album", |s| {
        s.boot();
        playing(s, 72_000.0);
        s.go(Page::Album("album-0".into()));
    }),
    ("playlist", |s| {
        s.boot();
        s.go(Page::Playlist("pl-1".into()));
    }),
    ("artist", |s| {
        s.boot();
        s.go(Page::Artist("artist-2".into()));
    }),
    ("song-info", |s| {
        s.boot();
        s.go(Page::Album("album-0".into()));
        if let Some(track) = s
            .albums
            .get("album-0")
            .and_then(Load::ready)
            .and_then(|album| album.tracks.first().cloned())
        {
            s.open_track_info(track);
        }
    }),
    ("library-recent", |s| {
        s.boot();
        s.go(Page::Library(LibTab::Recent));
    }),
    ("library-albums", |s| {
        s.boot();
        s.go(Page::Library(LibTab::Albums));
    }),
    ("library-songs", |s| {
        s.boot();
        playing(s, 30_000.0);
        s.go(Page::Library(LibTab::Songs));
    }),
    ("library-artists", |s| {
        s.boot();
        s.go(Page::Library(LibTab::Artists));
    }),
    ("library-songs-sorted", |s| {
        s.boot();
        s.library_sort.songs = SongSort::Artist;
        s.go(Page::Library(LibTab::Songs));
    }),
    ("library-made-for-you", |s| {
        s.boot();
        s.go(Page::Library(LibTab::MadeForYou));
    }),
    ("library-playlists", |s| {
        s.boot();
        s.go(Page::Library(LibTab::Playlists));
    }),
    ("now-playing", |s| {
        s.boot();
        playing(s, 13_000.0);
        s.fullscreen = true;
    }),
    ("now-playing-break", |s| {
        s.boot();
        playing(s, 8_500.0);
        s.fullscreen = true;
    }),
    ("now-playing-queue", |s| {
        s.boot();
        playing(s, 8_500.0);
        s.fullscreen = true;
        s.fs_panel = Panel::Queue;
    }),
    ("queue-drawer", |s| {
        s.boot();
        playing(s, 72_000.0);
        s.panel = Panel::Queue;
    }),
    ("lyrics-drawer", |s| {
        s.boot();
        playing(s, 13_000.0);
        s.go(Page::Album("album-0".into()));
        s.panel = Panel::Lyrics;
    }),
    // Lyra's own frame on KDE Plasma: Breeze buttons over the top bar and over the full-height
    // inspector's header.
    ("caption-kde", |s| {
        kde_frame(s);
        playing(s, 72_000.0);
        s.go(Page::Album("album-0".into()));
    }),
    ("caption-kde-queue", |s| {
        kde_frame(s);
        playing(s, 72_000.0);
        s.panel = Panel::Queue;
    }),
    // GNOME's default layout, Rune's round close button alone. Rune draws it only in a real
    // window, so the scene shows the room Lyra leaves for it.
    ("caption-gnome-lyrics", |s| {
        s.boot();
        s.frame_preview = Some(GNOME_CLOSE);
        playing(s, 13_000.0);
        s.panel = Panel::Lyrics;
    }),
    ("first-run", |s| {
        s.boot();
        s.settings.runtime_missing = true;
        s.settings.installing = true;
        let progress = crate::setup::Shared::default();
        progress
            .total
            .store(65_300_000, std::sync::atomic::Ordering::Release);
        progress
            .done
            .store(24_100_000, std::sync::atomic::Ordering::Release);
        s.settings.install = Some(progress);
    }),
    ("first-run-failed", |s| {
        s.boot();
        s.settings.runtime_missing = true;
        let progress = crate::setup::Shared::default();
        progress
            .total
            .store(65_300_000, std::sync::atomic::Ordering::Release);
        progress
            .done
            .store(41_800_000, std::sync::atomic::Ordering::Release);
        s.settings.install = Some(progress);
        s.settings.drm = DrmUi::Failed(
            "Some files could not be downloaded or verified. Check your connection and try again."
                .into(),
        );
    }),
    ("settings", |s| {
        s.boot();
        playing(s, 72_000.0);
        s.go(Page::Settings);
    }),
    ("settings-signed-in", |s| {
        s.boot();
        playing(s, 72_000.0);
        s.settings.account = crate::app::AccountUi::SignedIn {
            storefront: "us".into(),
        };
        s.go(Page::Settings);
    }),
    ("settings-update", |s| {
        s.boot();
        s.update.install = crate::update::Install::AppImage("/tmp/Lyra.AppImage".into());
        s.update.ui = crate::app::UpdateUi::Available(crate::update::Release::preview("0.3.0"));
        s.go(Page::Settings);
    }),
    ("settings-code", |s| {
        s.boot();
        s.go(Page::Settings);
        s.settings.drm = DrmUi::NeedsCode;
        s.settings.code_step = true;
    }),
    ("sidebar-collapsed", |s| {
        s.boot();
        playing(s, 72_000.0);
        s.sidebar_open = false;
    }),
    ("reduced-motion", |s| {
        s.boot();
        s.reduce_motion = true;
        playing(s, 72_000.0);
    }),
    // Whatever album leads Home on the current backend (use with `--real` for live charts).
    ("album-first", |s| {
        s.boot();
        if let Some(id) = first_album(s) {
            s.go(Page::Album(id));
        }
    }),
    ("album-first-light", |s| {
        s.appearance = Appearance::Light;
        s.boot();
        if let Some(id) = first_album(s) {
            s.go(Page::Album(id));
        }
    }),
    ("home-light", |s| {
        s.appearance = Appearance::Light;
        s.boot();
        if s.be.mock {
            playing(s, 72_000.0);
        }
    }),
    ("album-light", |s| {
        s.appearance = Appearance::Light;
        s.boot();
        playing(s, 72_000.0);
        s.go(Page::Album("album-0".into()));
    }),
    ("now-playing-light", |s| {
        s.appearance = Appearance::Light;
        s.boot();
        playing(s, 13_000.0);
        s.fullscreen = true;
    }),
    ("search-results-light", |s| {
        s.appearance = Appearance::Light;
        s.boot();
        s.go(Page::Search);
        s.query = rune::TextEdit::new("Ne");
        s.on_query_changed();
        s.results_for.clear();
    }),
    ("settings-light", |s| {
        s.appearance = Appearance::Light;
        s.boot();
        playing(s, 72_000.0);
        s.go(Page::Settings);
    }),
    ("playlist-light", |s| {
        s.appearance = Appearance::Light;
        s.boot();
        s.go(Page::Playlist("pl-1".into()));
    }),
    ("queue-drawer-light", |s| {
        s.appearance = Appearance::Light;
        s.boot();
        playing(s, 72_000.0);
        s.panel = Panel::Queue;
    }),
    ("lyrics-drawer-light", |s| {
        s.appearance = Appearance::Light;
        s.boot();
        playing(s, 13_000.0);
        s.go(Page::Album("album-0".into()));
        s.panel = Panel::Lyrics;
    }),
    ("reduced-transparency", |s| {
        s.boot();
        s.reduce_transparency = true;
        playing(s, 72_000.0);
        s.go(Page::Album("album-0".into()));
    }),
    ("library-albums-light", |s| {
        s.appearance = Appearance::Light;
        s.boot();
        playing(s, 72_000.0);
        s.go(Page::Library(LibTab::Albums));
    }),
    ("playlist-long", |s| {
        s.boot();
        playing(s, 72_000.0);
        s.go(Page::Playlist("pl-1".into()));
        if let Some(Load::Ready(p)) = s.playlists.get_mut("pl-1") {
            p.title = "Late Night Ambient & Analog Synthesisers — Extended Studio Sessions Vol. IV"
                .into();
            p.curator = "Lyra Curated Editorial & Spatial Audio Mixes".into();
            if let Some(tr) = p.tracks.first_mut() {
                tr.title =
                    "Midnight Broadcast Across the Harbour (Extended Analog Tape Dub Version)"
                        .into();
                tr.album = "Transmissions from the Northern Observatory (Deluxe Edition)".into();
            }
        }
    }),
    ("sidebar-overlay", |s| {
        s.boot();
        playing(s, 72_000.0);
        s.sidebar_overlay = true;
    }),
    ("output-popover", |s| {
        s.boot();
        playing(s, 72_000.0);
        s.go(Page::Album("album-0".into()));
        s.toggle_output_picker();
    }),
    ("output-popover-light", |s| {
        s.appearance = Appearance::Light;
        s.boot();
        playing(s, 72_000.0);
        s.go(Page::Album("album-0".into()));
        s.toggle_output_picker();
    }),
    ("equalizer", |s| {
        s.boot();
        playing(s, 72_000.0);
        s.go(Page::Settings);
        s.select_equalizer_preset(lyra_core::EqualizerPreset::Electronic);
        s.open_equalizer();
    }),
    ("equalizer-light", |s| {
        s.appearance = Appearance::Light;
        s.boot();
        playing(s, 72_000.0);
        s.go(Page::Settings);
        s.select_equalizer_preset(lyra_core::EqualizerPreset::Electronic);
        s.open_equalizer();
    }),
    ("get-info", |s| {
        s.boot();
        playing(s, 72_000.0);
        s.go(Page::Album("album-0".into()));
        if let Some(tr) = s.now.clone() {
            s.open_track_info(tr);
        }
    }),
    ("get-info-light", |s| {
        s.appearance = Appearance::Light;
        s.boot();
        playing(s, 72_000.0);
        s.go(Page::Album("album-0".into()));
        if let Some(tr) = s.now.clone() {
            s.open_track_info(tr);
        }
    }),
    ("album-in-library", |s| {
        s.boot();
        s.go(Page::Album("album-0".into()));
        if let Some(Load::Ready(album)) = s.albums.get_mut("album-0") {
            album.in_library = true;
            for track in &mut album.tracks {
                track.in_library = true;
            }
        }
    }),
    ("album-share-menu", |s| {
        s.boot();
        s.go(Page::Album("album-1".into()));
        s.menu = Some(crate::ui::menu::OpenMenu {
            target: crate::ui::menu::MenuTarget::Album("album-1".into()),
            anchor: "hero-more-album-1".into(),
        });
    }),
    ("link-copied", |s| {
        s.boot();
        s.go(Page::Album("album-1".into()));
        s.show_toast("Link copied");
        if let Some(toast) = &mut s.toast {
            // Long enough that a headless settle does not expire it, and small
            // enough for `Duration::from_secs_f64`.
            toast.until = s.clock + 86_400.0;
        }
    }),
    ("miniplayer-square", |s| {
        s.boot();
        playing(s, 72_000.0);
        s.mini.active = true;
        s.mini.style = MiniStyle::Square;
    }),
    ("miniplayer-square-controls", |s| {
        s.boot();
        playing(s, 72_000.0);
        s.mini.active = true;
        s.mini.style = MiniStyle::Square;
        s.mini.controls_pinned = true;
        s.mini.on_top = true;
    }),
    ("miniplayer-square-lyrics", |s| {
        s.boot();
        playing(s, 13_000.0);
        s.mini.active = true;
        s.mini.style = MiniStyle::Square;
        s.mini.controls_pinned = true;
        s.mini.panel = Panel::Lyrics;
    }),
    ("miniplayer-square-queue", |s| {
        s.boot();
        playing(s, 72_000.0);
        s.mini.active = true;
        s.mini.style = MiniStyle::Square;
        s.mini.controls_pinned = true;
        s.mini.panel = Panel::Queue;
    }),
    ("miniplayer-strip", |s| {
        s.boot();
        playing(s, 72_000.0);
        s.mini.active = true;
        s.mini.style = MiniStyle::Strip;
    }),
    ("miniplayer-strip-controls", |s| {
        s.boot();
        playing(s, 72_000.0);
        s.mini.active = true;
        s.mini.style = MiniStyle::Strip;
        s.mini.controls_pinned = true;
    }),
    ("playbar-hour", |s| {
        s.boot();
        s.load_album("album-0");
        if let Some(Load::Ready(a)) = s.albums.get_mut("album-0")
            && let Some(tr) = a.tracks.get_mut(1)
        {
            tr.duration_ms = 3_723_000;
        }
        s.play_album("album-0", Start::Track(1));
        s.seek_ms(3_678_000.0);
    }),
    ("focus-rings", |s| {
        s.boot();
        playing(s, 72_000.0);
        s.focus_preview = true;
    }),
    ("new-playlist", |s| {
        s.boot();
        s.open_new_playlist(Vec::new());
        if let Some(editor) = &mut s.new_playlist {
            editor.name = rune::TextEdit::new("Harbour Lights");
            editor.description = rune::TextEdit::new("Night drives along the water.");
        }
    }),
    ("add-to-playlist", |s| {
        s.boot();
        s.toggle_playlist_pin("pl-1");
        s.go(Page::Album("album-0".into()));
        let tracks = s
            .albums
            .get("album-0")
            .and_then(Load::ready)
            .map(|album| album.tracks.clone())
            .unwrap_or_default();
        s.add_playlist = Some(crate::ui::add_playlist::AddPlaylistMenu {
            anchor: "hero-more-album-0".into(),
            tracks,
        });
    }),
    ("browse", |s| {
        s.boot();
        s.go(Page::Browse);
    }),
    ("genre", |s| {
        s.boot();
        s.go(Page::Genre("14".into()));
    }),
    ("search-suggestions", |s| {
        s.boot();
        s.go(Page::Search);
        s.query = rune::TextEdit::new("Ne");
        s.on_query_changed();
        s.results = Load::Idle;
        s.results_for.clear();
    }),
];

/// Room Rune's frame takes for GNOME's default `appmenu:close` layout: one 34-point round button
/// 7 points from the edge.
const GNOME_CLOSE: f32 = 41.0;

fn kde_frame(s: &mut Lyra) {
    s.boot();
    s.frame_launch.kde = true;
    s.frame_preview = Some(0.0);
}

/// The first album on Home (headless runs resolve it inline).
fn first_album(s: &Lyra) -> Option<String> {
    let Load::Ready(shelves) = &s.home else {
        return None;
    };
    shelves
        .iter()
        .flat_map(|sh| sh.items.iter())
        .find_map(|it| match it {
            lyra_core::Item::Album(a) => Some(a.id.clone()),
            _ => None,
        })
}

/// Plays the first album at `at_ms` (headless runs these inline).
fn playing(s: &mut Lyra, at_ms: f64) {
    s.load_album("album-0");
    s.play_album("album-0", Start::Track(1));
    s.seek_ms(at_ms);
}
