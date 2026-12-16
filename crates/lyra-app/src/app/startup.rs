//! The last successful catalog models. The cache contains only typed view data.

use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, BufReader},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use serde::{Serialize, de::DeserializeOwned};

use super::{Load, Lyra};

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
                let file = File::open(dir.join(format!("{name}.json"))).ok()?;
                serde_json::from_reader(BufReader::new(file))
                    .ok()
                    .map(Load::Ready)
            })
            .unwrap_or_default()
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
        serde_json::to_writer(file.as_file_mut(), value)?;
        file.as_file().sync_all()?;
        let sequence = self.sequence.lock().unwrap_or_else(|e| e.into_inner());
        if sequence.get(self.name) == Some(&self.id) {
            file.persist(self.dir.join(format!("{}.json", self.name)))?;
            sync_directory(&self.dir)?;
        }
        Ok(())
    }
}

fn sync_directory(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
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

impl Lyra {
    pub(super) fn refresh_startup_catalog(&mut self) {
        self.catalog_gen = self.catalog_gen.wrapping_add(1);
        self.pending_play = None;
        self.startup.force_refresh = true;
        self.load_home();
        if self.settings.creds.signed_in() {
            self.load_library_playlists();
            self.load_library_artists();
            self.load_library_albums();
            self.load_library_songs();
            self.load_recent();
            self.load_made_for_you();
        }
        self.startup.force_refresh = false;
        self.ensure_page(&self.page.clone());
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
        for art in &artwork {
            self.want_art(Some(art), crate::art::SMALL);
        }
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
}
