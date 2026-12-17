# Changelog

All notable changes to Lyra are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this
project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed
- On KDE Plasma, Lyra draws its own window frame, so KWin no longer adds a titlebar above Lyra's top bar. The minimize, maximize and close buttons sit in the top bar, drawn like Breeze's, and a button the window manager doesn't allow is left out. To get KWin's titlebar back, turn off Settings › Desktop & MiniPlayer › Draw Lyra's own window frame and restart Lyra. On Sway, Hyprland, niri and X11 window managers the window keeps its frame as before, and the same setting turns Lyra's frame on.
- When a page scrolls under the top bar, a glass capsule fades in behind the window buttons so they stay readable over artwork. This works with GNOME's buttons too.

### Fixed
- The window buttons no longer cover the lyrics and queue panel's close button.
- Shuffle now picks a random first song and stays on when you select a song. Play on an album or playlist restores the listed order.
- The GNOME dock can match Lyra to its name and icon even when the desktop session cannot find the launcher on its PATH.
- The computer no longer suspends on its own while a song is playing. The screen still turns off and locks as usual, and choosing Suspend or closing the lid still works. This covers GNOME, KDE Plasma, Xfce and systemd's idle action.
- Library songs whose album was re-released by its label play again. Lyra used the song's original catalog id, which Apple removes, instead of the id of the current release.

## [0.3.0] - 2026-12-16

### Added
- The play button on album, playlist and station cards plays the item instead of opening it. Albums and playlists you have not opened yet load first. Play and Shuffle in their context menus now work too.
- Lyra pauses when the output it is playing on is unplugged, such as wired or Bluetooth headphones or a USB DAC, and shows which output was disconnected. Press play to continue from the same spot on the output that is available.
- Each recent search has a button that removes it.
- The README has a roadmap of planned features.

### Changed
- Songs start sooner. Lyra decrypts and decodes audio as it downloads instead of waiting for each whole fragment, and it loads the track license after the first seconds are buffered.
- The next track starts downloading once the current one has 30 seconds buffered. Previous, repeat and replaying a recent song reuse the track lookup instead of asking Apple again.
- Playback uses less CPU and memory. The decoder wakes 25 times a second instead of 500, Lyra buffers about a minute of audio ahead instead of up to 32 MiB, and it skips lyric updates while the lyrics are hidden.
- With no output chosen in Settings, Lyra follows the system default output, including when it changes in the middle of a song.
- Recent searches are saved when you open or play a result, not only when you press Enter.
- Lyra has a new app icon.

### Fixed
- Lyra could play to two PipeWire outputs at once.
- A slow PipeWire no longer delays the start of a song when an output is chosen in Settings.
- The README no longer says that downloads play offline or that the app has an exclusive DAC mode.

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
