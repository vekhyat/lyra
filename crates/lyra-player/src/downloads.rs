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
use lyra_fairplay::{FairPlay, WarmKeyResult};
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

/// Decides whether FairPlay startup should preserve `mpl_db/kvs.sqlitedb`.
///
/// Preserves the key store when Offline Mode is enabled OR when at least one
/// pinned FairPlay download still has a fresh cached lease in `leases.json`.
/// Otherwise clears stale DRM lease markers so UI status stays accurate.
pub(super) fn startup_preserve_key_store(store: Option<&Store>, offline_mode: bool) -> bool {
    if offline_mode {
        return true;
    }
    if store.is_some_and(Store::has_fresh_drm_lease) {
        return true;
    }
    if let Some(store) = store {
        let _ = store.clear_drm_leases();
    }
    false
}

/// Verifies that a pinned FairPlay download still has a valid non-expired cached lease before
/// relying on a preserved offline key in `mpl_db/kvs.sqlitedb`. Unencrypted library uploads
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

/// Computes the lease timestamp to record in `leases.json` from per-key `(is_prefetch, outcome)`
/// results:
/// - Every key (prefetch AND track) must succeed (`!= WarmKeyResult::Failed`).
/// - The shared prefetch key (`P000000000/s1/e1`) is opened once at session start and pinned for
///   the whole session, so its age (including `None`) is ignored when computing the track's lease
///   timestamp — otherwise every download after 4 hours of uptime would be stamped expired!
/// - Returns the OLDEST online acquisition timestamp among the track's own non-prefetch keys so:
///   * Playing a song online and then downloading it stamps a valid lease at its actual online
///     acquisition time (never refusing a valid offline download).
///   * Replaying an already-cached in-memory track key never falsely extends its 4-hour TTL.
///   * Any failed key or offline-only track key refuses stamping (`None`).
fn lease_timestamp_from_outcomes(outcomes: &[(bool, WarmKeyResult)]) -> Option<u64> {
    if outcomes.is_empty() {
        return None;
    }
    let mut oldest_track_ts: Option<u64> = None;
    let mut saw_track_key = false;
    let mut oldest_prefetch_ts: Option<u64> = None;
    for &(is_prefetch, outcome) in outcomes {
        if outcome == WarmKeyResult::Failed {
            return None;
        }
        if is_prefetch {
            if let Some(ts) = outcome.online_acquired_at_unix() {
                oldest_prefetch_ts = Some(oldest_prefetch_ts.map_or(ts, |prev| prev.min(ts)));
            }
        } else {
            saw_track_key = true;
            let ts = outcome.online_acquired_at_unix()?;
            oldest_track_ts = Some(oldest_track_ts.map_or(ts, |prev| prev.min(ts)));
        }
    }
    if saw_track_key {
        oldest_track_ts
    } else {
        oldest_prefetch_ts
    }
}

/// Pre-authorizes every FairPlay key of a pinned FairPlay track while online so
/// Apple's `SVFootHillSessionCtrl::getPersistentKey` caches the lease in `kvs.sqlitedb`.
/// Returns `Some(oldest_track_key_online_acquired_at_unix)` when every key succeeded and
/// every track key was acquired online (ignoring the session-pinned prefetch key's age), or
/// `None` on failure / Offline Mode.
pub(super) fn warm_download_lease(fairplay: &Arc<FairPlay>, track: &Track) -> Option<u64> {
    if track.is_library_file() || fairplay.offline_mode() {
        return None;
    }
    let media = track.media.as_ref()?;
    let keys: Vec<&str> = media
        .keys()
        .into_iter()
        .filter(|k| hls::is_fairplay_key(k))
        .collect();
    if keys.is_empty() {
        return None;
    }
    let outcomes: Vec<(bool, WarmKeyResult)> = keys
        .into_iter()
        .map(|uri| {
            let is_prefetch = uri.eq_ignore_ascii_case(hls::PREFETCH_KEY);
            let res = fairplay.warm_key_sync_fresh(hls::key_adam_id(&track.song.id, uri), uri);
            (is_prefetch, res)
        })
        .collect();
    lease_timestamp_from_outcomes(&outcomes)
}

/// Refreshes a downloaded FairPlay track's cached lease timestamp in `leases.json`
/// after opening it online, stamping the actual oldest online key acquisition time (never
/// extending an aged in-memory key's TTL).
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
            if let Some(ts) = warm_download_lease(&fairplay, &track) {
                let _ = store.record_lease_at(&track.song.id, true, Some(ts));
            }
        });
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
        let wants = wants_for(pref);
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
                        .and_then(|fp| warm_download_lease(&fp, track))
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

        // Expired DRM lease -> clears key store and drops stale cached timestamps.
        store.record_lease_at("42", true, Some(1)).unwrap();
        assert!(!startup_preserve_key_store(Some(&store), false));
        assert_eq!(store.offline_status("42"), OfflineStatus::NeedsOnlineKey);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn lease_timestamp_ignores_prefetch_key_age_and_uses_oldest_track_key_online_time() {
        // 5-hour-old session-pinned prefetch key (T0 = 1_000) + fresh track key (T0 + 5h = 19_000):
        // must stamp 19_000 so tracks downloaded after 4+ hours of uptime stay playable offline!
        assert_eq!(
            lease_timestamp_from_outcomes(&[
                (true, WarmKeyResult::ReusedInMemory(Some(1_000))),
                (false, WarmKeyResult::AcquiredFresh(19_000)),
            ]),
            Some(19_000)
        );
        // Prefetch key opened with `None` timestamp (e.g. restored offline) + fresh track key
        // still succeeds and stamps the track key's online timestamp.
        assert_eq!(
            lease_timestamp_from_outcomes(&[
                (true, WarmKeyResult::ReusedInMemory(None)),
                (false, WarmKeyResult::AcquiredFresh(19_000)),
            ]),
            Some(19_000)
        );
        // Multiple non-prefetch track keys already acquired online earlier in this session
        // (e.g. played online, then downloaded) -> stamps the OLDEST track key timestamp (1_200).
        assert_eq!(
            lease_timestamp_from_outcomes(&[
                (true, WarmKeyResult::ReusedInMemory(Some(500))),
                (false, WarmKeyResult::ReusedInMemory(Some(1_500))),
                (false, WarmKeyResult::ReusedInMemory(Some(1_200))),
            ]),
            Some(1_200)
        );
        // Failed prefetch key still refuses stamping.
        assert_eq!(
            lease_timestamp_from_outcomes(&[
                (true, WarmKeyResult::Failed),
                (false, WarmKeyResult::AcquiredFresh(19_000)),
            ]),
            None
        );
        // Track key opened while offline (`None`) -> must NOT stamp a lease.
        assert_eq!(
            lease_timestamp_from_outcomes(&[
                (true, WarmKeyResult::ReusedInMemory(Some(1_000))),
                (false, WarmKeyResult::ReusedInMemory(None)),
                (false, WarmKeyResult::AcquiredFresh(2_000)),
            ]),
            None
        );
        // Any track key failure -> never stamp a lease.
        assert_eq!(
            lease_timestamp_from_outcomes(&[
                (false, WarmKeyResult::AcquiredFresh(2_000)),
                (false, WarmKeyResult::Failed),
            ]),
            None
        );
        assert_eq!(lease_timestamp_from_outcomes(&[]), None);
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
