//! Resolve pinned renditions (FairPlay catalog streams and unencrypted library
//! uploads), warm offline FairPlay leases, and open local pinned audio with
//! zero network calls.

use std::{
    sync::{Arc, atomic::Ordering},
    thread,
    time::Duration,
};

use lyra_audio::Decoder;
use lyra_core::{
    Artwork, Error, PlaybackPref, Result,
    downloads::{Collection, Progress},
};
use lyra_fairplay::{Account, FairPlay};
use lyra_stream::{downloads::Store, hls, library, stream::Track};

use super::{NativePlayback, RESTORE_WAIT, audio_err, stream_err, wants_for};

pub use lyra_stream::cache as media_cache;
pub use lyra_stream::downloads::{OFFLINE_LEASE_TTL_SECS, OfflineStatus};

pub(super) const OFFLINE_UNPINNED_MESSAGE: &str =
    "Offline Mode is enabled. Download this song to play it offline.";

pub fn download_store() -> Result<Store> {
    Store::system().map_err(stream_err)
}

pub(super) fn system_store() -> Option<Store> {
    Store::system().ok()
}

pub(super) fn pinned_track_in(store: Option<&Store>, id: &str) -> Result<Option<Track>> {
    store.map_or(Ok(None), |store| store.track(id).map_err(stream_err))
}

/// Opens a pinned unencrypted library file directly from disk with zero network
/// calls, zero catalog credentials, and zero FairPlay requirement.
pub(super) fn open_pinned_library_decoder(
    track: &Track,
    start: Duration,
) -> Option<Result<Decoder>> {
    let path = track.local_file_path()?;
    Some(Decoder::open_at(&path, start).map_err(audio_err))
}

/// Decides whether FairPlay startup should leave the keys kept for downloads in place.
///
/// Preserves the key store when Offline Mode is enabled OR when at least one
/// pinned FairPlay download still has a fresh cached lease in `leases.json`.
pub(super) fn startup_preserve_key_store(store: Option<&Store>, offline_mode: bool) -> bool {
    if offline_mode {
        return true;
    }
    store.is_some_and(Store::has_fresh_drm_lease)
}

/// Verifies that a pinned FairPlay download still has a valid non-expired cached lease before
/// relying on its kept key. Unencrypted library uploads
/// and online playback always pass.
pub(super) fn verify_offline_download_lease(
    store: Option<&Store>,
    track: &Track,
    offline_mode: bool,
) -> Result<()> {
    if !offline_mode || track.is_library_file() || !track.is_downloaded() {
        return Ok(());
    }
    let Some(store) = store else {
        return Ok(());
    };
    if store.offline_status(&track.song.id).is_playable_offline() {
        Ok(())
    } else {
        Err(Error::DownloadKey)
    }
}

/// Keeps every FairPlay key of a downloaded track for offline playback. When the oldest of them
/// was made, or `None` if one is missing.
pub(super) fn keep_download_keys(fairplay: &Arc<FairPlay>, track: &Track) -> Option<u64> {
    if track.is_library_file() || fairplay.offline_mode() {
        return None;
    }
    track
        .media
        .as_ref()?
        .keys()
        .into_iter()
        .filter(|uri| hls::is_fairplay_key(uri))
        .map(|uri| fairplay.save_key(hls::key_adam_id(&track.song.id, uri), uri))
        .reduce(|a, b| Some(a?.min(b?)))?
}

/// Refreshes a downloaded FairPlay track's cached lease timestamp in `leases.json`
/// after opening it online.
pub(super) fn refresh_download_lease_async(
    store: Option<Store>,
    fairplay: Arc<FairPlay>,
    track: Track,
) {
    let Some(store) = store else { return };
    if track.is_library_file() || fairplay.offline_mode() {
        return;
    }
    let _ = thread::Builder::new()
        .name("lyra-lease-warm".into())
        .spawn(move || {
            if let Some(ts) = keep_download_keys(&fairplay, &track) {
                let _ = store.record_lease_at(&track.song.id, true, Some(ts));
            }
        });
}

/// Once the saved session is ready, keeps the keys of downloads that have none: Apple gave none
/// when they were downloaded, or an older Lyra kept none.
pub(super) fn keep_missing_keys_later(store: Store, account: Arc<Account>) {
    let _ = thread::Builder::new()
        .name("lyra-missing-keys".into())
        .spawn(move || {
            if !matches!(account.wait_fairplay(RESTORE_WAIT, || false), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_secs(5));
            keep_missing_keys(&store, |track| {
                // A key request holds up decryption: playback gets its turn before each one.
                thread::sleep(Duration::from_secs(1));
                // None after a sign-out.
                let fairplay = account.fairplay().filter(|_| !account.offline_mode())?;
                keep_download_keys(&fairplay, track)
            });
        });
}

/// Asks once per download, and no further once one fails: without a connection the others would
/// fail too. The next start goes on, in another order.
fn keep_missing_keys(store: &Store, mut keep: impl FnMut(&Track) -> Option<u64>) {
    for id in store.without_keys() {
        let Ok(Some(track)) = store.track(&id) else {
            continue;
        };
        let Some(kept_at) = keep(&track) else { return };
        let _ = store.record_lease_at(&id, true, Some(kept_at));
    }
}

impl NativePlayback {
    pub fn set_offline_mode(&self, offline: bool) {
        self.offline_mode.store(offline, Ordering::Release);
        if let Some(account) = super::lock(&self.account).clone() {
            account.set_offline_mode(offline);
        }
    }

    pub fn offline_mode(&self) -> bool {
        self.offline_mode.load(Ordering::Acquire)
    }

    pub fn download(
        &self,
        collection: Collection,
        pref: PlaybackPref,
        image: impl FnMut(&Artwork) -> Option<Vec<u8>>,
        progress: impl FnMut(Progress),
    ) -> Result<()> {
        if self.offline_mode() {
            return Err(Error::Engine(
                "Turn off Offline Mode to download new music.".into(),
            ));
        }
        let store = match &self.store {
            Some(store) => store.clone(),
            None => Store::system().map_err(stream_err)?,
        };
        let account = self.account_opt();
        let credentials = self.tokens();
        let wants = wants_for(self.pref_for_output(pref, || false));
        store
            .pin_with_lease(
                &self.agent,
                collection,
                |id| {
                    let (dev, user, storefront) = credentials
                        .as_ref()
                        .map_err(|_| lyra_stream::Error::Status(401))?;
                    if library::is_library_id(id) {
                        return library::resolve(&self.agent, dev, user, id)
                            .map(|track| (track, None));
                    }
                    Track::resolve_with_playlists_fallbacks(
                        &self.agent,
                        dev,
                        user,
                        storefront,
                        id,
                        &wants,
                        |id| {
                            account
                                .as_ref()?
                                .wait_fairplay(RESTORE_WAIT, || false)
                                .ok()??
                                .hls_url(id)
                        },
                    )
                    .map(|(track, master, _)| (track, Some(master)))
                },
                image,
                progress,
                |track| {
                    account
                        .as_ref()
                        .and_then(|acct| {
                            acct.fairplay().or_else(|| {
                                acct.wait_fairplay(Duration::from_secs(10), || false)
                                    .ok()
                                    .flatten()
                            })
                        })
                        .and_then(|fp| keep_download_keys(&fp, track))
                },
            )
            .map_err(stream_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        OpenStamp, PlaybackPref, PlaybackState, QualityPref, Renditions, TrackMeta, lock,
        prebuffer::Prebuffer,
    };
    use lyra_core::{
        Playback,
        downloads::{Collection, Kind, Pin},
    };
    use lyra_stream::{
        catalog::Song,
        stream::{Selected, Want},
    };
    use std::path::PathBuf;
    use std::sync::{Mutex, atomic::AtomicUsize};

    fn fixture_m4a() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../lyra-audio/tests/fixtures/44100-16.m4a")
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lyra-player-offline-{}-{name}-{:?}",
            std::process::id(),
            thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn pin_fixture_upload(store: &Store, id: &str) -> lyra_core::Track {
        let src_url = format!("file://{}", fixture_m4a().display());
        let core_track = lyra_core::Track {
            id: id.to_owned(),
            title: "Uploaded Demo".into(),
            artist: "Local Artist".into(),
            album: "Local Album".into(),
            duration_ms: 1_000,
            ..Default::default()
        };
        let collection = Collection {
            pin: Pin {
                kind: Kind::Song,
                id: id.to_owned(),
            },
            title: core_track.title.clone(),
            artwork: None,
            tracks: vec![core_track.clone()],
            expected: 1,
        };
        store
            .pin(
                &lyra_stream::agent(),
                collection,
                |song_id| {
                    Ok((
                        Track {
                            song: Song {
                                id: song_id.to_owned(),
                                name: String::new(),
                                artist: String::new(),
                                album: String::new(),
                                duration_ms: 0,
                                enhanced_hls: None,
                                audio_traits: Vec::new(),
                            },
                            variant: Selected::File {
                                url: src_url.clone(),
                            },
                            media: None,
                            aac: None,
                        },
                        None,
                    ))
                },
                |_| None,
                |_| {},
            )
            .unwrap();
        core_track
    }

    #[test]
    fn pinned_unencrypted_upload_opens_from_disk_with_zero_network_and_no_credentials() {
        let root = temp_dir("pinned-upload");
        let store = Store::in_dir(root.clone());
        let core_track = pin_fixture_upload(&store, "i.OfflineUpload1");

        // No FairPlay account, empty Credentials, Offline Mode enabled.
        let pb = NativePlayback::with_store(store);
        pb.set_offline_mode(true);
        assert!(pb.offline_mode());

        let pref = PlaybackPref::new(QualityPref::HiResLossless, false);
        let resolver = pb.resolver();
        let (resolved, cached) = resolver
            .resolve_cached(&core_track.id, pref)
            .unwrap()
            .expect("pinned upload resolved directly from disk");
        assert!(!cached);
        assert!(resolved.is_library_file());
        assert!(resolved.is_downloaded());
        assert!(resolved.local_file_path().is_some());

        // Open directly via NativePlayback::open_library_file without network or FairPlay.
        let renditions = Renditions::new(pref, Want::Alac { hi_res: true }, resolved);
        let opened = pb
            .open_library_file(
                &core_track.id,
                renditions,
                Duration::ZERO,
                OpenStamp { track: 0, seek: 0 },
                None,
            )
            .expect("not superseded")
            .expect("pinned upload opens cleanly from local disk");
        assert!(opened.downloaded);
        assert_eq!(opened.quality.codec, "alac");
        assert_eq!(opened.quality.sample_rate, Some(44_100));
        assert_eq!(opened.quality.bit_depth, Some(16));
        assert!(opened.supervised.is_none());

        let mut decoder = opened.decoder;
        assert_eq!(decoder.format().rate, 44_100);
        let samples = decoder.next_block().unwrap().expect("decoded PCM frames");
        assert!(!samples.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pinned_track_resolution_short_circuits_catalog_http_requests() {
        let root = temp_dir("short-circuit");
        let store = Store::in_dir(root.clone());
        let core_track = pin_fixture_upload(&store, "i.ShortCircuit1");

        let pb = NativePlayback::with_store(store);
        let pref = PlaybackPref::new(QualityPref::Lossless, false);
        let network_calls = Arc::new(AtomicUsize::new(0));
        let seen = network_calls.clone();

        // Playing at start_ms past end exercises play_with_lookup without requiring PipeWire.
        let result = pb.play_with_lookup(&core_track, pref, 5_000, move |_, _, _, _| {
            seen.fetch_add(1, Ordering::SeqCst);
            panic!("catalog HTTP lookup must not run for a pinned download");
        });
        assert!(result.is_ok());
        assert_eq!(network_calls.load(Ordering::SeqCst), 0);
        assert!(matches!(&*lock(&pb.state), PlaybackState::Ended(_)));

        // Unpinned track in Offline Mode fails fast with zero catalog calls.
        pb.set_offline_mode(true);
        let unpinned = lyra_core::Track {
            id: "999999".into(),
            duration_ms: 10_000,
            ..Default::default()
        };
        let err = pb
            .play_with_lookup(&unpinned, pref, 0, move |_, _, _, _| {
                panic!("catalog HTTP lookup must not run in Offline Mode");
            })
            .unwrap_err();
        assert!(err.to_string().contains("Offline Mode"), "{err}");

        // Prefetch in Offline Mode resolves pinned tracks with zero credentials and skips unpinned ones.
        pb.prefetch(&[core_track.clone(), unpinned], pref).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !lock(&pb.resolved)
            .tracks
            .contains_key(&(core_track.id.clone(), pref))
        {
            assert!(
                std::time::Instant::now() < deadline,
                "offline prefetch should resolve pinned track from disk"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !lock(&pb.resolved)
                .tracks
                .contains_key(&("999999".into(), pref))
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn offline_prebuffer_promotes_pinned_upload_with_zero_network() {
        let root = temp_dir("promote-pinned");
        let store = Store::in_dir(root.clone());
        let first = pin_fixture_upload(&store, "i.First1");
        let second = pin_fixture_upload(&store, "i.Second2");
        let track1 = store.track(&first.id).unwrap().unwrap();
        let track2 = store.track(&second.id).unwrap().unwrap();

        let pb = NativePlayback::with_store(store);
        pb.set_offline_mode(true);
        let pref = PlaybackPref::new(QualityPref::Lossless, false);
        let mut decoder = open_pinned_library_decoder(&track1, Duration::ZERO)
            .unwrap()
            .unwrap();
        let prebuf = Prebuffer {
            resolver: pb.resolver(),
            fairplay: None,
            live: Arc::new(Mutex::new(crate::adapt::Live {
                want: Want::Alac { hi_res: false },
                quality: lyra_core::StreamQuality::default(),
                renditions: Renditions::new(pref, Want::Alac { hi_res: false }, track1),
                download: None,
            })),
            decoded: decoder.handoff(),
            cancels: Arc::default(),
            remaining: Duration::from_secs(1),
            offset: Duration::ZERO,
            duration: Duration::from_secs(1),
            current_meta: TrackMeta::default(),
            settings: Arc::default(),
            loudness_cache: Arc::new(Mutex::new(crate::loudness_cache::LoudnessCache::in_memory())),
            loudness_saver: Arc::default(),
            bridge: None,
        };
        let promoted = prebuf
            .promote_library_file(0, &second.id, pref, track2, Duration::from_secs(1))
            .expect("pinned upload promotes cleanly offline");
        assert!(promoted.downloaded);
        assert_eq!(promoted.quality.codec, "alac");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn startup_preserve_key_store_honors_offline_mode_and_fresh_leases() {
        let root = temp_dir("preserve-policy");
        let store = Store::in_dir(root.clone());

        // Online with no leases -> clears key store.
        assert!(!startup_preserve_key_store(Some(&store), false));
        // Offline Mode -> always preserves key store even with no leases.
        assert!(startup_preserve_key_store(Some(&store), true));

        // Fresh DRM lease -> preserves key store even when starting online.
        store.record_lease("42", true, true).unwrap();
        assert!(startup_preserve_key_store(Some(&store), false));

        // Expired DRM lease -> clears key store.
        store.record_lease_at("42", true, Some(1)).unwrap();
        assert!(!startup_preserve_key_store(Some(&store), false));
        assert_eq!(store.offline_status("42"), OfflineStatus::NeedsOnlineKey);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn downloads_without_a_key_get_one_and_a_failure_ends_the_round() {
        let root = temp_dir("missing-keys");
        let store = Store::in_dir(root.clone());
        for id in ["1", "2", "3"] {
            pin_fixture_upload(&store, id);
            store.record_lease_at(id, true, None).unwrap();
        }
        // An expired key is asked for again when the song plays, not here.
        store.record_lease_at("3", true, Some(1)).unwrap();

        let mut asked = 0;
        keep_missing_keys(&store, |_| {
            asked += 1;
            None
        });
        assert_eq!(asked, 1);
        assert_eq!(store.without_keys().len(), 2);

        let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
        let mut asked = Vec::new();
        keep_missing_keys(&store, |track| {
            asked.push(track.song.id.clone());
            Some(now)
        });
        asked.sort();
        assert_eq!(asked, ["1", "2"]);
        assert!(store.without_keys().is_empty());
        assert!(store.offline_status("1").is_playable_offline());

        // The next start leaves the expired key alone too.
        assert!(startup_preserve_key_store(Some(&store), false));
        store.record_lease_at("1", true, Some(1)).unwrap();
        store.record_lease_at("2", true, Some(1)).unwrap();
        assert!(!startup_preserve_key_store(Some(&store), false));
        assert!(store.without_keys().is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn verify_offline_download_lease_checks_lease_age_before_relying_on_preserved_key() {
        let root = temp_dir("verify-lease-age");
        let store = Store::in_dir(root.clone());
        let drm_track = Track {
            song: Song {
                id: "42".into(),
                name: "Catalog".into(),
                artist: String::new(),
                album: String::new(),
                duration_ms: 120_000,
                enhanced_hls: None,
                audio_traits: Vec::new(),
            },
            variant: Selected::Aac(lyra_stream::hls::AacVariant {
                url: "https://example.com/media.m3u8".into(),
                bitrate_kbps: 256,
            }),
            media: Some(lyra_stream::hls::CbcsMedia {
                file_url: "file:///tmp/fake-download.mp4".into(),
                init_range: None,
                ranges: vec![(0, 100)],
                durations: vec![4.0],
                key_uris: vec!["skd://itunes.apple.com/42".into()],
            }),
            aac: None,
        };

        // Missing or expired lease in Offline Mode -> rejected with DownloadKey.
        assert!(matches!(
            verify_offline_download_lease(Some(&store), &drm_track, true),
            Err(Error::DownloadKey)
        ));
        store.record_lease_at("42", true, Some(1)).unwrap();
        assert!(matches!(
            verify_offline_download_lease(Some(&store), &drm_track, true),
            Err(Error::DownloadKey)
        ));
        // Online mode still allows opening (can re-authorize online).
        assert!(verify_offline_download_lease(Some(&store), &drm_track, false).is_ok());

        // Fresh lease -> allowed in Offline Mode.
        store.record_lease("42", true, true).unwrap();
        assert!(verify_offline_download_lease(Some(&store), &drm_track, true).is_ok());

        // Unencrypted pinned upload -> always allowed offline regardless of leases.
        let upload = pin_fixture_upload(&store, "i.UploadOfflineCheck");
        let upload_track = store.track(&upload.id).unwrap().unwrap();
        assert!(verify_offline_download_lease(Some(&store), &upload_track, true).is_ok());

        let _ = std::fs::remove_dir_all(&root);
    }
}
