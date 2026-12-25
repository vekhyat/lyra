//! The last successful catalog models. The cache contains only typed view data.

use std::{
    collections::HashMap,
    fs,
    io::{self, BufWriter, Write},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use lyra_core::{Album, Artist, Item, Playlist, Shelf, Track};
use serde::{Serialize, de::DeserializeOwned};

use super::{LibTab, Load, Lyra, Page};

/// Time between refreshing one library tab and the next after launch.
const REFRESH_STEP: Duration = Duration::from_millis(400);

#[derive(Default)]
pub(super) struct Loaded {
    pub home: Load<Vec<Shelf>>,
    pub albums: Load<Vec<Album>>,
    pub songs: Load<Vec<Track>>,
    pub playlists: Load<Vec<Playlist>>,
    pub artists: Load<Vec<Artist>>,
    pub made_for_you: Load<Vec<Playlist>>,
    pub heavy_rotation: Vec<Item>,
    pub recent: Load<Vec<Item>>,
}

#[derive(Default)]
pub(super) struct Snapshots {
    directory: Option<PathBuf>,
    sequence: Arc<Mutex<HashMap<&'static str, u64>>>,
    pub force_refresh: bool,
}

impl Snapshots {
    pub fn new(enabled: bool) -> Self {
        Self {
            directory: enabled
                .then(dirs::cache_dir)
                .flatten()
                .map(|dir| dir.join("lyra/startup")),
            ..Self::default()
        }
    }

    pub fn read<T: DeserializeOwned>(&self, name: &str) -> Load<T> {
        self.directory
            .as_ref()
            .and_then(|dir| {
                let bytes = fs::read(dir.join(format!("{name}.json"))).ok()?;
                serde_json::from_slice(&bytes).ok().map(Load::Ready)
            })
            .unwrap_or_default()
    }

    /// Reads all startup snapshots in parallel when the cache directory exists.
    pub fn load_all(&self) -> Loaded {
        if !self.directory.as_ref().is_some_and(|dir| dir.is_dir()) {
            return Loaded::default();
        }
        std::thread::scope(|s| {
            let (songs, albums) = (
                s.spawn(|| self.read("songs")),
                s.spawn(|| self.read("albums")),
            );
            let (playlists, artists) = (
                s.spawn(|| self.read("playlists")),
                s.spawn(|| self.read("artists")),
            );
            Loaded {
                home: self.read("home"),
                made_for_you: self.read("made-for-you"),
                heavy_rotation: self
                    .read::<Vec<Item>>("heavy-rotation")
                    .ready()
                    .cloned()
                    .unwrap_or_default(),
                recent: self.read("recent"),
                albums: albums.join().unwrap_or_default(),
                songs: songs.join().unwrap_or_default(),
                playlists: playlists.join().unwrap_or_default(),
                artists: artists.join().unwrap_or_default(),
            }
        })
    }

    pub fn ticket(&self, name: &'static str) -> Option<Ticket> {
        let dir = self.directory.clone()?;
        let mut sequence = self.sequence.lock().unwrap_or_else(|e| e.into_inner());
        let current = sequence.entry(name).or_default();
        *current = current.wrapping_add(1);
        Some(Ticket {
            dir,
            sequence: self.sequence.clone(),
            name,
            id: *current,
        })
    }

    /// Clear snapshots when the catalog account changes. In-flight responses from the
    /// previous account cannot recreate these files.
    pub fn clear(&self) {
        let Some(dir) = &self.directory else {
            return;
        };
        let mut sequence = self.sequence.lock().unwrap_or_else(|e| e.into_inner());
        for counter in sequence.values_mut() {
            *counter = counter.wrapping_add(1);
        }
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                if entry.path().extension().is_some_and(|ext| ext == "json") {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }
}

pub(super) struct Ticket {
    dir: PathBuf,
    sequence: Arc<Mutex<HashMap<&'static str, u64>>>,
    name: &'static str,
    id: u64,
}

impl Ticket {
    fn write<T: Serialize>(&self, value: &T) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let mut file = tempfile::NamedTempFile::new_in(&self.dir)?;
        {
            let mut writer = BufWriter::with_capacity(64 * 1024, file.as_file_mut());
            serde_json::to_writer(&mut writer, value)?;
            writer.flush()?;
        }
        let sequence = self.sequence.lock().unwrap_or_else(|e| e.into_inner());
        if sequence.get(self.name) == Some(&self.id) {
            // Not `persist`: on Windows that fails while anything has the old file open.
            let path = self.dir.join(format!("{}.json", self.name));
            std::fs::rename(file.into_temp_path(), path)?;
        }
        Ok(())
    }
}

pub(super) fn remember<T: Serialize>(
    ticket: Option<Ticket>,
    result: lyra_core::Result<T>,
) -> lyra_core::Result<T> {
    if let (Some(ticket), Ok(value)) = (ticket, &result) {
        let _ = ticket.write(value);
    }
    result
}

pub(super) fn begin<T>(load: &mut Load<T>, force: bool) -> bool {
    if !force && matches!(load, Load::Ready(_) | Load::Loading) {
        return false;
    }
    if !matches!(load, Load::Ready(_)) {
        *load = Load::Loading;
    }
    true
}

pub(super) fn reset_loading<T>(load: &mut Load<T>) {
    if matches!(load, Load::Loading) {
        *load = Load::Idle;
    }
}

fn reset_loading_map<T>(map: &mut std::collections::HashMap<String, Load<T>>) {
    map.retain(|_, v| !matches!(v, Load::Loading));
}

impl Lyra {
    pub(super) fn refresh_startup_catalog(&mut self) {
        self.catalog_gen = self.catalog_gen.wrapping_add(1);
        self.pending_play = None;
        // Any in-flight loads from the previous `catalog_gen` will drop their responses, so
        // reset `Loading` slots back to `Idle` before re-evaluating `ensure_page` (preventing
        // New, Radio, Genres, or detail pages from sticking on a loading skeleton forever).
        reset_loading(&mut self.home);
        reset_loading(&mut self.browse);
        reset_loading(&mut self.radio);
        reset_loading(&mut self.genres);
        reset_loading(&mut self.recent);
        reset_loading(&mut self.made_for_you);
        reset_loading(&mut self.lib_albums);
        reset_loading(&mut self.lib_songs);
        reset_loading(&mut self.lib_playlists);
        reset_loading(&mut self.lib_artists);
        reset_loading(&mut self.results);
        reset_loading_map(&mut self.albums);
        reset_loading_map(&mut self.playlists);
        reset_loading_map(&mut self.artists);
        reset_loading_map(&mut self.genre_pages);
        reset_loading_map(&mut self.lib_artist_detail);
        reset_loading_map(&mut self.lyrics);

        self.startup.force_refresh = true;
        self.load_home();
        if self.settings.creds.signed_in() {
            self.load_library_playlists();
            self.refresh_library_tabs();
        }
        self.startup.force_refresh = false;
        self.ensure_page(&self.page.clone());
    }

    /// Refreshes the library tab on screen at once and the others one after another, so they do
    /// not hold up the page the user is looking at.
    fn refresh_library_tabs(&mut self) {
        let mut tabs = [
            LibTab::Recent,
            LibTab::Albums,
            LibTab::Artists,
            LibTab::Songs,
            LibTab::MadeForYou,
        ];
        let on_screen = |tab: &LibTab| match &self.page {
            Page::Library(open) => open == tab,
            Page::SmartPlaylist(_) => *tab == LibTab::Songs,
            _ => false,
        };
        tabs.sort_by_key(|tab| !on_screen(tab));
        let first_waits = !on_screen(&tabs[0]);
        let handle = self.handle.clone().filter(|_| !self.sync);
        let epoch = self.catalog_gen;
        for (i, tab) in tabs.into_iter().enumerate() {
            let step = i as u32 + u32::from(first_waits);
            // Without a saved list there is nothing to replace: opening the tab meanwhile already
            // loads it.
            let replace = self.has_library_tab(tab);
            let later = handle.clone().filter(|_| step > 0);
            let scheduled = later.is_some_and(|handle| {
                rune::task::spawn_after("startup refresh", REFRESH_STEP * step, move || {
                    handle.update_if(move |s, _| {
                        if s.catalog_gen == epoch {
                            let before = std::mem::replace(&mut s.startup.force_refresh, replace);
                            s.refresh_library_tab(tab);
                            s.startup.force_refresh = before;
                        }
                        false
                    });
                })
                .is_ok()
            });
            if !scheduled {
                self.refresh_library_tab(tab);
            }
        }
    }

    fn has_library_tab(&self, tab: LibTab) -> bool {
        match tab {
            LibTab::Recent => self.recent.ready().is_some(),
            LibTab::Albums => self.lib_albums.ready().is_some(),
            LibTab::Artists => self.lib_artists.ready().is_some(),
            LibTab::Songs => self.lib_songs.ready().is_some(),
            LibTab::MadeForYou => self.made_for_you.ready().is_some(),
            LibTab::Playlists | LibTab::Downloaded => false,
        }
    }

    fn refresh_library_tab(&mut self, tab: LibTab) {
        match tab {
            LibTab::Recent => self.load_recent(),
            LibTab::Albums => self.load_library_albums(),
            LibTab::Artists => self.load_library_artists(),
            LibTab::Songs => self.load_library_songs(),
            LibTab::MadeForYou => self.load_made_for_you(),
            LibTab::Playlists | LibTab::Downloaded => {}
        }
    }

    pub(super) fn prefetch_startup_art(&mut self) {
        let artwork: Vec<_> = self
            .home
            .ready()
            .into_iter()
            .flatten()
            .flat_map(|shelf| shelf.items.iter().take(12))
            .filter_map(|item| item.artwork().cloned())
            .take(20)
            .collect();
        self.want_arts(artwork.iter().map(Some), crate::art::SMALL, 20);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_response_survives_reopen_and_ignores_obsolete_writes() {
        let temp = tempfile::tempdir().unwrap();
        let cache = Snapshots {
            directory: Some(temp.path().to_owned()),
            ..Snapshots::default()
        };
        let old = cache.ticket("songs").unwrap();
        cache.ticket("songs").unwrap().write(&vec!["new"]).unwrap();
        old.write(&vec!["obsolete"]).unwrap();
        let reopened = Snapshots {
            directory: cache.directory.clone(),
            ..Snapshots::default()
        };
        assert_eq!(
            reopened.read::<Vec<String>>("songs").ready().unwrap(),
            &["new"]
        );
        let expired = cache.ticket("songs").unwrap();
        cache.clear();
        expired.write(&vec!["obsolete account"]).unwrap();
        assert!(reopened.read::<Vec<String>>("songs").is_idle());
    }

    #[test]
    fn a_delayed_refresh_replaces_saved_lists_only() {
        let mut app = Lyra::new(crate::backend::Backend::mock(), Default::default());
        app.defer_spawns = true;
        app.lib_songs = Load::Loading;
        app.startup.force_refresh = app.has_library_tab(LibTab::Songs);
        app.refresh_library_tab(LibTab::Songs);
        assert!(app.deferred_spawns.is_empty(), "songs were requested twice");
        app.lib_songs = Load::Ready(Vec::new());
        app.startup.force_refresh = app.has_library_tab(LibTab::Songs);
        app.refresh_library_tab(LibTab::Songs);
        assert_eq!(app.deferred_spawns.len(), 1);
    }
}
