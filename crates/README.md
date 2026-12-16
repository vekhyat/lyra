# Workspace Architecture

Lyra runs its Rune GPU UI and native playback engine in a single desktop process.
The UI talks only to the `lyra-core` traits (`Catalog` and `Playback`), keeping the
frontend decoupled from Apple's APIs and allowing instant offline development with
`lyra --mock`.

```text
lyra-app (Rune GPU UI)
└── lyra-core (domain types, Catalog & Playback traits, mock backend)
    ├── Catalog  → lyra-apple (Apple Music amp-api)
    └── Playback → lyra-player (NativePlayback, adaptive quality, downloads)
        ├── lyra-stream   (HLS selection, fMP4 parsing, CBCS decryption, cache)
        ├── lyra-fairplay (FairPlay sign-in, leases, and keys via libhybris)
        └── lyra-audio    (Symphonia ALAC/AAC decoder + PipeWire output)

lyra-mpris    (Linux MPRIS2 D-Bus media controls)
lyra-scrobble (Optional Last.fm scrobbling with offline queue)
```

## Crates

| Crate | Role |
|---|---|
| `lyra-core` | Domain types (`Track`, `Album`, `Playlist`, `Lyrics`, `PlayerStatus`, downloads) and the `Catalog` / `Playback` traits, plus `lyra_core::mock` offline stand-ins. |
| [`lyra-audio`](lyra-audio/README.md) | Native Rust ALAC/AAC decoder, PipeWire output, and standalone CLI player for local files and Apple Music streams. |
| `lyra-stream` | Safe Rust (`#![forbid(unsafe_code)]`) catalog playback lookup, HLS variant selection, fMP4 parsing, CBCS sample decryption, throughput metering, encrypted media cache, and pinned downloads. |
| `lyra-fairplay` | FairPlay device setup, Apple ID sign-in, playback leases, account tokens, key contexts, and sample decryption driving Apple's Android libraries through libhybris. |
| `lyra-apple` | `AppleMusic: Catalog` over Apple's amp-api (Home, Radio, Search, Library, Albums, Artists, Playlists, Favorites, synchronized TTML lyrics) using blocking `ureq`. |
| `lyra-player` | `NativePlayback: Playback` coordinating streaming, gapless prefetch, adaptive quality switching, offline downloads, output selection, and FairPlay account control. |
| `lyra-mpris` | Linux MPRIS2 D-Bus media controls (`org.mpris.MediaPlayer2.lyra`) over blocking `zbus`. No-op stub on non-Linux targets. |
| `lyra-scrobble` | Optional Last.fm scrobbling over blocking `ureq` with an offline retry queue in `~/.local/state/lyra`. |
| [`lyra-app`](lyra-app/README.md) | The `lyra` desktop binary and its Rune UI. Talks strictly to `lyra-core` traits; `--mock` runs on `lyra_core::mock`. |

## Design Invariants

- **Non-blocking UI thread:** All trait calls are blocking; `lyra-app` executes them on
  `rune::task::spawn` workers and delivers results via `AppHandle::update`.
- **Credential redaction:** Secrets (`Credentials`, `DrmAccount`, Last.fm session keys)
  use redacting `Debug` implementations and are never written to logs.
- **Zero redistribution of proprietary binaries:** Apple's Android FairPlay libraries are
  downloaded on demand from the SHA-256 pinned lockfile (`android/fairplay-libs.lock`) and
  rejected by packaging scripts and CI if ever staged in a release archive.
- **XDG storage layout:**
  - Config & preferences: `~/.config/lyra/`
  - FairPlay libraries & session: `~/.config/lyra/fairplay/`
  - Encrypted stream cache, artwork & tokens: `~/.cache/lyra/`
  - Offline downloads & scrobble queue: `~/.local/share/lyra/` and `~/.local/state/lyra/`

## Sign-In Flow

One native Apple ID sign-in serves the library, personalized recommendations, and lossless
playback:

1. Enter your Apple ID and password in **Settings → Apple Music**. `Playback::drm_sign_in`
   starts the in-process FairPlay sign-in, and `drm_submit_code` forwards a six-digit
   two-factor verification code if requested.
2. `Playback::drm_account` returns the Media-User-Token and numeric storefront. Lyra pairs
   it with the web developer token and calls `GET /v1/me/storefront` to verify API access
   and resolve the two-letter storefront code.
3. This is the only sign-in: every stream (AAC and lossless) needs the FairPlay session, so
   Settings downloads the FairPlay libraries first when they are missing. Verified
   credentials are stored in the system keyring (or `~/.config/lyra/credentials.json` with
   `0600` permissions).
4. Signing out clears both the library credentials and the FairPlay session files.

## Cross-Crate Contracts

```rust
// lyra-apple
pub struct AppleMusic; // Clone + Send + Sync
impl AppleMusic {
    pub fn new(creds: lyra_core::Credentials) -> Self;
    /// Fetches and caches the web developer JWT in ~/.cache/lyra/devtoken.json until `exp`.
    pub fn fetch_developer_token() -> lyra_core::Result<String>;
    pub fn set_credentials(&self, creds: lyra_core::Credentials);
    pub fn credentials(&self) -> lyra_core::Credentials;
    /// GET /v1/me/storefront → two-letter storefront code (e.g. "us").
    pub fn account_storefront(&self) -> lyra_core::Result<String>;
}
impl lyra_core::Catalog for AppleMusic { /* ... */ }

// lyra-player
pub struct NativePlayback; // Send + Sync
impl NativePlayback {
    /// Creates the playback backend and restores any saved FairPlay session in the background.
    pub fn new() -> Self;
}
impl lyra_core::Playback for NativePlayback { /* ... */ }

```
