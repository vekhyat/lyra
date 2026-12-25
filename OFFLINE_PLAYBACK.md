# Offline Playback in Lyra

This document records the verified technical behavior and DRM boundaries of Lyra's offline download and playback pipeline across `lyra-fairplay`, `lyra-stream`, `lyra-player`, and `lyra-app`.

## What Works with 100% Zero Network

1. **Uploaded / Unencrypted Library Songs (`i.*`)**
   - Personal library uploads in iCloud Music Library are served by Apple's `webPlayback` endpoint as plain unencrypted audio files (AAC, ALAC, or MP3) without FairPlay CBCS encryption.
   - Pinning an uploaded song saves the verified audio file (`songs/<sha256>/media.audio`) and metadata (`song.json`, with `requires_drm: false` and a SHA-256 checksum) into the download store (`~/.local/share/lyra/downloads`).
   - On playback, `NativePlayback` resolves the pinned track directly from disk before touching catalog credentials or HTTP, and opens it via `lyra_audio::Decoder::open_at` with **zero network calls, zero catalog tokens, and no FairPlay session requirement**.
   - These tracks always report **`Available offline`** in the Downloaded view.

2. **Downloaded Library & Local Artwork Browsing**
   - The Downloaded view reads `collections.json` and `leases.json` (`0700` directory / `0600` file permissions) straight from disk without contacting Apple's catalog API.
   - Downloaded cover art (`artwork/<sha256>`) is loaded from `lyra_stream::downloads::Store::artwork` before any HTTP fetch. When **Offline Mode** is enabled, remote image fetches are skipped completely.
   - Playing collections or individual tracks from Downloaded works even when signed out of Apple's catalog web API or fully disconnected.

3. **Offline Mode**
   - Toggling **Offline Mode** on the Downloaded page persists `offline_mode` in `~/.config/lyra/prefs.json` and notifies `NativePlayback` and `lyra_fairplay::Account`.
   - When enabled:
     - `Resolver::resolve_cached` serves only pinned downloads from disk and fails fast for unpinned tracks without touching the network.
     - Prefetching resolves pinned upcoming tracks locally (preserving gapless, crossfade, and AutoMix transitions between downloaded uploads/tracks) without making catalog requests.
     - Background catalog enrichment, lyrics fetches, listening-history/Last.fm now-playing calls, autoplay recommendation fetches, and startup token/catalog refreshes are skipped.
     - `lyra-fairplay` starts with `DrmConfig.offline_only = 1`, skips network lease/token renewal at startup, opens the keys kept in `offline-keys/`, and fails fast on missing keys instead of running multi-second network retry loops.

4. **FairPlay-Protected Catalog Downloads While a Cached Lease Is Active (Short-Term, ~4 Hours)**
   - Pinned Apple Music catalog tracks store the encrypted fMP4 container (`media.mp4`) and sanitized HLS receipt (`song.json`) with SHA-256 integrity verification on write and read. Lyra never stores decrypted samples or forged key material.
   - When downloading or playing a catalog download online, Lyra asks Apple's library for a persistent key per `skd://` URI (`FairPlay::save_key`), keeps it in `offline-keys/` beside the session (`0700` directory, `0600` files), and records when it was made in `leases.json`. The key is opaque and only Apple's library can open it. The key a song was opened with is kept when it is recent enough, so keeping it needs no second request during playback. Signing out, signing in and a key that Apple's library rejects online delete the folder.
   - Apple only allows this on a device that holds one of the account's offline slots (`FairPlay::getSubscriptionStatus` state `2` or `3`). Apple's library asks for one after each lease answer, but on a new device the first time is too early and the next is 15 minutes later. Lyra asks again before it keeps a key (`Client::offline_slot`). Without a slot the library marks every new key as online only, and does not open a downloaded `.m4p` file offline.
   - Downloads that never got a key get one a few seconds after the next start with a connection (`keep_missing_keys_later`). Keys past the limit below are not renewed this way: that happens when the song plays.
   - On restart in Offline Mode (or while any cached lease in `leases.json` is still within `OFFLINE_LEASE_TTL_SECS = 4 hours`), `lyra-fairplay` hands the kept keys back to Apple's library, which then decrypts pinned catalog tracks without network traffic.
   - Songs without an HLS playlist are saved as Apple's `.m4p` file. Their license is part of `song.json`, so they need no separate key, only the offline slot.
   - **Important limitation:** Unlike uploaded unencrypted library tracks (`i.*`), which play offline indefinitely, FairPlay-protected catalog tracks are **not** backed by multi-day/perpetual offline licenses. The 4-hour `OFFLINE_LEASE_TTL_SECS` window is a conservative local heuristic estimating Apple's short-lived streaming key lease, not a server-guaranteed offline expiration.

## Verified Apple Android FairPlay `.so` Boundaries

Lyra drives Apple's Android FairPlay libraries (`libstoreservicescore.so`, `libandroidappmusic.so`, `libCoreFP.so`) via `libhybris` using the C++ entry points resolved in `crates/lyra-fairplay/src/android/apple.rs` and `crates/lyra-fairplay/src/android/client.rs`:

- **Key Acquisition & Storage**:
  - `SVFootHillSessionCtrl::getPersistentKey` requests content keys using `"com.apple.streamingkeydelivery"` (`"1"`, `https://play.itunes.apple.com/WebObjects/MZPlay.woa/music/fps`, `"simplified"`, `FAIRPLAY_CERT`) and returns the key as text. The library does not store it: that is up to the app. `SVFootHillSessionCtrl::generateMovieId` takes a kept key back in a later process.
  - `SVFootHillSessionCtrl::decryptContext` + `SVFootHillPContext::kdContext()` produce the handle passed to `NfcRKVnxuKZy04KWbdFu71Ou` for CBCS sample decryption.
  - `SVPlaybackLeaseManager` (`requestLease`, `refreshLeaseAutomatically`, `requestAsset`) and `storeservicescore::PurchaseRequest` (`subDownload` bag key when `FairPlay::getSubscriptionStatus` reports state `2` or `3`) handle playback leases and download-eligible HLS manifests.
- **Short-Lived Key TTL (Hours, Not Perpetual Offline Licenses)**:
  - The `"simplified"` FPS key exchange used by `SVFootHillSessionCtrl::getPersistentKey` returns time-limited streaming leases controlled by Apple's servers (typically valid for a few hours, not 30-day perpetual offline licenses). Lyra does not use a kept key past the limit below, because expired keys can fail decryption.
  - Lyra tracks cached key freshness conservatively using a local **4-hour client-side TTL estimate** (`OFFLINE_LEASE_TTL_SECS = 14_400` seconds) stored in `leases.json`. Because Apple's library does not expose an exact expiry timestamp, actual server-enforced expiry can occur earlier or later depending on Apple's FairPlay policy, device state, or clock skew:
    - Tracks within the 4-hour estimated window show **`Available offline`** (with estimated remaining window).
    - Tracks without a cached lease or past the 4-hour window show **`Needs network to refresh key`**.
    - `client.rs::decrypt` checks the non-zero return status from `NfcRKVnxuKZy04KWbdFu71Ou` (`apple.decrypt_sample`) and propagates decryption failures cleanly through `hybris_backend_decrypt` instead of passing through undecrypted bytes. When decryption fails while back online after such a start, `lyra-fairplay` safely evicts the stale key store (`clear_stale_key_store` — clearing in-memory key caches, deleting the kept keys, and resetting FootHill contexts via `SVFootHillSessionCtrl::resetAllContexts()`), and returns `lyra_stream::Error::StaleKey` so `AudioStream` re-opens and re-authorizes cleanly via Apple's servers.
    - While **Offline Mode** is active, a failed decryption does **not** delete the kept keys (others may still be valid); instead, playback stops cleanly and prompts the user to briefly reconnect online (disable Offline Mode) to refresh the FairPlay key.
- **No DRM Bypass**:
  - Lyra never extracts raw content keys from `libCoreFP.so`, never forges CKC responses, and never writes unencrypted Apple Music catalog audio to disk. Every FairPlay-encrypted track continues to be decrypted exclusively inside Apple's unmodified libraries under an active Apple Music account.
