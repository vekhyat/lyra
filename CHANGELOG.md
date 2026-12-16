# Changelog

All notable changes to Lyra are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this
project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.0] - 2026-12-16

### Added
- In-app updates. Settings has a Software update card that shows your version, checks GitHub for a newer release (at launch and twice a day, or with Check now), and installs it: the AppImage replaces itself and a one-line install reinstalls into the same folder, both after checking the download against the release's SHA256SUMS. Restart Lyra from the card to use the new version. Builds that can't replace themselves (from source, a package manager, or a read-only folder) link to the release instead. Automatic checks can be turned off.

### Changed
- One sign-in: the Apple ID sign-in now covers playback, your library and lossless. Settings shows a single Apple Music account card at the top, which also downloads the FairPlay libraries when they are missing.
- Playing without a FairPlay session says to sign in with your Apple ID in Settings instead of a generic "not signed in" error, and no longer retries a refused lossless stream as AAC. Thanks to SebastianS2502 (#1).

### Removed
- The web sign-in fallback (`lyra-signin`) and its WebKitGTK/GTK build dependencies.

## [0.1.0] - 2026-12-15

### Added
- Native Linux Apple Music desktop client in Rust with a GPU-accelerated [Rune](https://github.com/anomalyco/rune) UI (`lyra-app`), Light/Dark/System themes, MiniPlayer modes, and responsive sidebar.
- Full Apple Music catalog and library support (`lyra-apple`): Home, New, Radio (including live stations), Search, Library (Recently Added, Artists, Albums, Songs, Made for You, Downloaded), Favorite Songs, playlist creation/management, and synchronized word-by-word TTML lyrics.
- Pure-Rust FairPlay driver (`lyra-fairplay`) loading Apple's Android libraries via libhybris for in-process Apple ID + 2FA sign-in, playback leases, key contexts, and CBCS sample decryption.
- Hi-Res Lossless ALAC playback up to 24-bit/192 kHz directly to PipeWire (`lyra-audio`, `lyra-stream`, `lyra-player`), with an audio output picker listing playable sinks and optional exclusive mode.
- Adaptive streaming quality: starts on 256 kbps AAC on slow links and upgrades to lossless when bandwidth recovers, or steps down seamlessly mid-track without stalling, with next-track prefetching.
- Encrypted media caching and offline track/album/playlist downloads with instant cached startup views.
- Guided first-run setup screen that automatically downloads and SHA-256-verifies Apple's FairPlay libraries with live progress.
- Linux desktop integration: MPRIS2 D-Bus media controls (`lyra-mpris`), system tray controls, 10-band equalizer, optional Last.fm scrobbling (`lyra-scrobble`), and fallback WebKitGTK sign-in helper (`lyra-signin`).
- One-line installer (`install.sh`), portable AppImage, release tarball with desktop integration, and automated CI/release verification.
