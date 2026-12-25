//! The two services the UI talks to, behind `lyra_core`'s traits.
//!
//! `--mock` (and every build without the `real` feature) runs on `lyra_core::mock`. With
//! `real`, [`Backend::real`] is the one place that names `lyra_apple` and `lyra_player`; it
//! uses exactly the signatures in `crates/README.md`.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use lyra_core::{Catalog, Credentials, Playback};

#[derive(Clone)]
pub struct Backend {
    pub catalog: Arc<dyn Catalog>,
    pub playback: Arc<dyn Playback>,
    pub mock: bool,
    volume: Arc<Volume>,
    #[cfg(feature = "real")]
    apple: Option<lyra_apple::AppleMusic>,
    #[cfg(feature = "real")]
    pub native: Option<Arc<lyra_player::NativePlayback>>,
}

/// The volume last chosen, in percent. Each change is applied on a thread of its own, and those
/// can run in any order, so each one applies whatever is chosen by then.
#[derive(Default)]
struct Volume {
    chosen: AtomicU8,
    applying: Mutex<()>,
}

impl Backend {
    pub fn choose_volume(&self, percent: u8) {
        self.volume.chosen.store(percent, Ordering::Release);
    }

    /// Blocking: call it on a worker.
    pub fn apply_volume(&self) -> lyra_core::Result<()> {
        let _one_at_a_time = self
            .volume
            .applying
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.playback
            .set_volume(self.volume.chosen.load(Ordering::Acquire))
    }

    pub fn mock() -> Self {
        Self {
            catalog: Arc::new(lyra_core::mock::MockCatalog::default()),
            playback: Arc::new(lyra_core::mock::MockPlayback::default()),
            mock: true,
            volume: Arc::default(),
            #[cfg(feature = "real")]
            apple: None,
            #[cfg(feature = "real")]
            native: None,
        }
    }

    /// The mock catalog with a test's own playback (no keyring, no real player).
    #[cfg(test)]
    pub fn with_playback(playback: Arc<dyn Playback>) -> Self {
        Self {
            playback,
            ..Self::mock()
        }
    }

    /// Apple Music + native playback. Cheap: a saved FairPlay session restores on a
    /// background thread, so the window never waits for it.
    #[cfg(feature = "real")]
    pub fn real(creds: Credentials, offline_mode: bool) -> Self {
        let apple = lyra_apple::AppleMusic::new(creds);
        let native = Arc::new(lyra_player::NativePlayback::new_with_offline(offline_mode));
        Self {
            catalog: Arc::new(apple.clone()),
            playback: native.clone(),
            mock: false,
            volume: Arc::default(),
            apple: Some(apple),
            native: Some(native),
        }
    }

    /// Picks the backend for this launch: mock with `--mock` or without the `real` feature.
    pub fn for_launch(mock_flag: bool, offline_mode: bool) -> Self {
        #[cfg(feature = "real")]
        if !mock_flag {
            return Self::real(Credentials::default(), offline_mode);
        }
        let _ = (mock_flag, offline_mode);
        Self::mock()
    }

    #[cfg(feature = "real")]
    pub fn history(&self) -> Option<lyra_apple::activity::History> {
        self.apple
            .clone()
            .and_then(lyra_apple::activity::History::new)
    }

    /// Hands new credentials to both catalog and playback. Blocking: call it on a worker.
    pub fn apply_credentials(&self, creds: &Credentials) -> lyra_core::Result<()> {
        #[cfg(feature = "real")]
        if let Some(apple) = &self.apple {
            apple.set_credentials(creds.clone());
        }
        self.playback.set_credentials(creds)
    }

    /// Signed-out catalog access needs only the developer token Apple's web player uses.
    /// Blocking.
    pub fn developer_token(&self) -> lyra_core::Result<String> {
        #[cfg(feature = "real")]
        if self.apple.is_some() {
            return lyra_apple::AppleMusic::fetch_developer_token();
        }
        Ok(if self.mock {
            "mock".into()
        } else {
            String::new()
        })
    }

    /// Adds one catalog resource to the signed-in library. Blocking.
    ///
    /// Mock catalogs record the add so a later library fetch includes it.
    /// `fail-library` is the mock failure id used by tests.
    pub fn add_to_library(&self, kind: lyra_core::LibraryAdd, id: &str) -> lyra_core::Result<()> {
        self.catalog.add_to_library(kind, id)
    }

    /// Adds a catalog song to the signed-in user's favorites. Blocking. Mock builds have no
    /// Apple client.
    pub fn add_favorite_song(&self, catalog_id: &str) -> lyra_core::Result<()> {
        #[cfg(feature = "real")]
        if let Some(apple) = &self.apple {
            return apple.add_favorite_song(catalog_id);
        }
        let _ = catalog_id;
        Err(lyra_core::Error::Other(
            "apple music favorites unavailable".into(),
        ))
    }

    /// The account's storefront once signed in. Blocking.
    pub fn account_storefront(&self) -> lyra_core::Result<String> {
        #[cfg(feature = "real")]
        if let Some(apple) = &self.apple {
            return apple.account_storefront();
        }
        Ok("us".into())
    }
}

impl crate::account::AccountServices for Backend {
    fn drm_account(&self) -> lyra_core::Result<lyra_core::DrmAccount> {
        self.playback.drm_account()
    }
    fn developer_token(&self) -> lyra_core::Result<String> {
        Backend::developer_token(self)
    }
    fn apply_credentials(&self, creds: &Credentials) -> lyra_core::Result<()> {
        Backend::apply_credentials(self, creds)
    }
    fn account_storefront(&self) -> lyra_core::Result<String> {
        Backend::account_storefront(self)
    }
}
