# Changelog

All notable changes to Lyra are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this
project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed
- The volume changes while you drag the slider, not only when you let go (#64).

### Fixed
- When Lyra finds that your Apple session is gone, it says so and Settings asks you to sign in again. Until then, songs that need a key from Apple are refused with that message instead of stopping after 15 to 30 seconds (#65).
- High-resolution mouse wheels, such as Logitech MX, scroll smoothly on Linux. The page used to jump on each small step of the wheel (#69).

## [0.7.0] - 2026-12-26

### Added
- Lyra now runs on Windows 10 (version 1809 or later) and Windows 11 on x64 PCs. The installer adds Lyra to the Start menu for your account.

### Fixed
- Lyra verifies Apple Music server certificates during sign-in and playback.
- When the sign-in request cannot reach Apple, Lyra says so instead of "Apple rejected the sign-in" or "That code didn't work".
- Songs downloaded right after you first sign in on a computer play in Offline Mode. Apple has to allow each computer to play offline first, and on a new one Lyra asked too early and not again. The songs had no key for it until you restarted Lyra and played them once.
- Downloads without a key get one when you open Lyra with a connection. You no longer have to play each of them once.

## [0.6.6] - 2026-12-25

### Added
- Click the volume icon or press `M` to mute, and again to go back to the same volume.
- Settings can keep Dolby Atmos for outputs that make it spatial. With "Only with surround or Spatial Audio" on, Atmos plays on 5.1 and 7.1 outputs and on headphones with Headphone Spatial Audio. Stereo outputs get the quality you chose.

### Changed
- All 8 lyrics fonts now come with Lyra, so they look the same on every computer. The default is Inter's display cut in bold, the closest open font to the SF Pro that Apple Music uses. If you have SF Pro installed, Lyra uses that.
- The interface and lyrics fonts are picked from a menu that shows each font, in Settings and over the lyrics.
- The moving cover behind full-screen Now Playing and lyrics looks as it did before 0.6.3 again. It needs more graphics work.

### Fixed
- The Bold lyrics weight works in every built-in font. It did nothing in the default one and in fonts installed with a single weight.
- One lyrics size gives letters of about the same height in every built-in font.
- Album and playlist covers no longer flicker or go blank for a moment when you scroll, stop scrolling or come back to the window.
- Songs that Apple does not offer as a stream now play, in AAC at 256 kbps. Apple only has them as a file, which Lyra can now open. You can also download them (#54, #47).
- Downloaded Apple Music songs play in Offline Mode after you restart Lyra, in every quality. Lyra lost their keys when it closed and asked you to connect again. Songs you downloaded before this update need one more connection.
- A late answer from Apple about the account you just left no longer signs you out of the new one.
- Settings no longer says that Last.fm API keys are free. Last.fm now only lets Pro subscribers create new ones, but keys that already exist keep working (#48).

## [0.6.5] - 2026-12-24

### Fixed
- Lyra no longer crashes on the few songs that Apple does not offer as a stream. It cannot play them, and now says so (#47).
- Lyra no longer crashes with "Illegal instruction" when you sign in, or at start once you are signed in, on processors without AVX2, such as Intel's from before 2013 (#49).

## [0.6.4] - 2026-12-23

### Changed
- The heart no longer offers to undo a favourite, because Apple only lets its own Music apps do that. Lyra tells you when Apple refuses a new favourite.

### Fixed
- Libraries of more than 4,100 songs load completely. Lyra used to leave out the rest without a warning.
- A song whose stream dies continues where it stopped, for example after a very long pause. Play also resumes there instead of starting over.
- Jumping within a song while your internet is down no longer leaves Lyra on Loading for good. After a very long pause, it no longer fails with "not signed in".
- Songs play again as soon as your internet is back after a longer outage or sleep. Apple's copy protection could refuse them for up to 30 seconds.
- Music no longer stops for good when your internet drops at the moment Lyra asks Apple for a song's key.
- The next song plays even if your internet dropped while Lyra was loading its beginning.
- AutoMix no longer cuts off a long, quiet ending.
- Stop also cancels an album, a station or songs requested from a terminal that are still loading.
- After you unplug the audio device you chose, the next song plays on the default device.
- A radio station continues when its next songs arrive after the last one ended.
- Signing out also removes the account's queue, playlists and hidden songs from the window.
- Adding something to your library while Songs is loading no longer leaves Songs loading for good.
- Play Next, Play Last, Add to Playlist and Download work for an album or playlist you have not opened yet.
- A long playlist you start in the terminal player while Lyra is open plays right away. Lyra used to look up every song one by one first.
- Copy Link is no longer offered for playlists and uploads that only your account can open.
- Covers that failed to load come back once your internet does.
- Try Again works for artists in your library, and New, genres and search categories have the button too.

## [0.6.3] - 2026-12-23

### Changed
- Lyra uses much less of the processor and graphics card while music plays. In a test on Intel graphics, Home went from about 120 redraws a second to 4, and full-screen lyrics needed about 40% less graphics work.
- Covers fade from one song to the next, and menus, dialogs, tabs and messages open and close with short animations. With reduced motion on, they switch at once.
- Lyra refreshes the open tab first at startup and builds only the artists you can see, so large libraries open and scroll with less work.
- The terminal player draws only the rows on screen, and only when something changed.

### Fixed
- Songs start quickly after your internet drops for a moment, your Wi-Fi switches networks or your computer sleeps. Lyra used to wait up to 12 seconds on each connection that had died.
- A connection that died no longer counts as a slow network, which made the next songs start in lower quality.

## [0.6.2] - 2026-12-23

### Added
- Search your own library from the Search page, also in Offline Mode. You can filter results by songs, albums, artists, playlists or stations, and catalog results show what you already have in your library.
- The search field completes what you type. Press Tab or the right arrow key to accept.
- Interface font setting: Lyra's bundled Inter, your system font, Rounded, Serif, Mono, or any installed or loaded font.
- Lyrics size and lyrics weight settings.
- While a crossfade or AutoMix (Beta) blends two songs, the next cover moves across the current one in full-screen Now Playing, the playback bar and the MiniPlayer. "Mixing" shows in place of the audio quality while AutoMix blends. With reduced motion on, the covers crossfade instead.

### Changed
- Typing `lyra` in a terminal now opens the terminal player. The new `lyra-desktop` command opens the window. The app menu uses it already, but change your own shortcuts and key bindings that run `lyra`.
- Search results appear on the page as you type, with nothing over them. The suggestions box is off by default, and its entries can be clicked again. Turn it on in Settings under Search.
- Search shows one entry for a song that has several editions, unless you search for an edition by name.
- AutoPlay plays Apple's picks in Apple's order, based on the album or playlist you started from. Lyra no longer reorders them, replaces them after you skip, or fills in from your library and search.
- AutoMix plans each blend from Apple Music's own analysis of both songs. It starts on a phrase, matches tempos up to 16% apart without changing the pitch, swaps the bass on a bar line and avoids two voices at once. Songs that do not match in tempo crossfade or play over the fading ending. Songs Apple marks as unsuitable are left whole.
- Sing-Along keeps more of the band. It finds the singer by frequency and stereo position, so bass, drums and panned instruments stay fuller. If the level was left at 100%, switching it on starts at 15%. Doubled or wide vocals can still be heard.
- Sing-Along and the lyrics font moved into one options button in the lyrics header.
- In full-screen Now Playing, the audio quality sits between the elapsed and remaining time.
- Font settings have their own card in Settings.
- The terminal player shows your first songs as soon as they arrive and adds the rest as they load.

### Fixed
- Search finds up to 25 albums, artists and playlists. Apple had started to leave most of them out of the kind of search Lyra used.
- Lyra plays at the song's own sample rate while another app uses the same output, if your PipeWire settings allow that rate. PipeWire used to keep the other app's rate and resample the music.
- AutoPlay tries again by itself after a network error.
- "No lyrics available" no longer flashes while a new song's lyrics load.
- Libraries with more than 4,000 songs load without repeated pages.
- The terminal player no longer stays blank and ignores keys while your library loads, opens an album or searches.
- A song started in the terminal player while your library loads is followed by all your songs, not only the ones loaded so far.
- Starting Lyra from a terminal no longer prints `__bionic_open_tzdata` or `stopped pagination after 1 pages`. Warnings no longer print over the terminal player. They go to `~/.local/state/lyra/lyra-cli.log`.

## [0.6.1] - 2026-12-22

### Changed
- Lyra's own window frame (Beta) is now off by default on KDE Plasma, because it leaves the window without a shadow and without a resize area outside its edge. You can still turn it on in Settings. Thanks to @dmitthedazed for testing it (#16).

### Fixed
- Song lists in `lyra-cli tui` show each song's length instead of cutting it off.

## [0.6.0] - 2026-12-22

### Added
- True gapless playback, adjustable crossfade, and AutoMix (Beta) beat-aligned transitions between songs.
- Sound Check (EBU R128 loudness normalization) so tracks play at a consistent volume.
- Sing-Along (Beta) real-time vocal reduction right beside synced lyrics in the Lyrics drawer and full-screen Now Playing, with automatic bypass on mono and surround audio.
- Offline Mode (Beta) and offline playback for downloads. Uploaded iCloud Music Library songs, downloaded artwork, and browsing the Downloaded view work with zero internet connection indefinitely, and downloaded Apple Music catalog tracks keep playing offline for about 4 hours while Apple's cached FairPlay key stays valid. See `OFFLINE_PLAYBACK.md`.
- Built-in color themes (Midnight, Nord, Catppuccin Mocha, Catppuccin Latte, Rosé Pine, Gruvbox Dark and Solarized Dark), user JSON theme palettes in `~/.config/lyra/themes/`, and custom `#RRGGBB` accent hex colors with automatic contrast clamping.
- Eight built-in lyrics font presets (Sans, Serif, Poetic, Editorial, Display, Script, Rounded and Mono), plus custom system font selection and local `.ttf`, `.otf` and `.ttc` font loading from `~/.config/lyra/fonts/`.
- Centered floating Apple Music playback bar style modeled on macOS Tahoe Liquid Glass, selectable alongside Lyra's full-width playback bar in Settings under Appearance.
- Rule-based Smart Playlists (Beta) with built-in presets, a rule editor, play-count statistics, and Apple Music export.
- Duplicate Finder (Beta) to spot and clean up repeated songs in playlists and your library.
- Inside-playlist sorting and filtering, plus a Grid and List view toggle on the Playlists page.
- Popular-song star markers on album tracks and unplayed dots on newly added library songs.
- Expandable Top Songs section on artist pages. Thanks to @Riueus (#40).
- Play Next and Play Last actions while a track station is playing. Thanks to @sebacruz1 (#39).
- Last.fm scrobbling (Beta) in Settings with system keyring storage and an offline retry queue.
- `lyra-cli` command-line tool shipped in releases and install scripts, with D-Bus remote control (`org.lyra.Control` and MPRIS2), standalone terminal playback (Beta), and an Interactive TUI (Beta) via `lyra-cli tui`.
- Arch Linux and CachyOS AUR packaging (`lyra-bin` and `lyra-git`) under `packaging/aur/`. Thanks to @Riueus (#38).
- Experimental native Linux ARM64 (`aarch64`) build-from-source support, including AAPCS64 `sret` trampolines and 16 KiB-page `libhybris` support for Apple Silicon Linux. Thanks to @fbocolowski (#33).
- Keyboard shortcuts for full-screen Now Playing (`F`), lyrics toggle (`L`), and reliable `Space` play/pause outside text inputs. Thanks to @fbocolowski (#34).
- Mouse Back and Forward side-button navigation across page history. Thanks to @bambocious (#37).
- Optional Lyra window frame (Beta) that places window buttons inside the top bar on KDE Plasma and other desktops. Thanks to @dmitthedazed (#16).

### Changed
- Improved AutoPlay recommendations with recently played deduplication, artist diversity spacing, skip-triggered re-seeding, and multi-tier fallbacks, plus blended local library and recent suggestions in Search.
- Refined the playback bar, sidebar hierarchy, page heroes, track tables, MiniPlayer strip and square layouts, Equalizer, and Settings cards, and made the ALAC stream quality badge clickable.
- Fixed-palette color themes hide the System, Light and Dark appearance mode toggle in Settings while active so controls match the selected palette.
- Refreshed all documentation screenshots from the live desktop app and rewrote `README.md` for everyday Linux listeners.

### Fixed
- Bounded artwork fetch concurrency with a pooled HTTP client and priority queue to stop startup crashes on large libraries. Thanks to @asamson23 (#31).
- Wired `ALL_PROXY` SOCKS and HTTP proxy environment variables through setup and artwork clients so first-run setup no longer hangs behind a proxy. Thanks to @KoperPlie (#32).
- Kept floating chrome above album artwork transitions when navigating back out of an album view. Thanks to @willco007 (#35).
- Fixed sorting library Songs by Date Added. Thanks to @Kackspn (#36).
- Fixed Lyrics drawer Sing-Along toolbar overlap, Offline Mode error copy, stale FairPlay key eviction when returning online, transition sequence races, radio and duplicate finder edge cases, library audio traits, favorites seeding, MPRIS volume saving, and MiniPlayer strip tiling.
- Fixed distortion with equalizer presets such as Bass Booster, Dance and Electronic. Boosts that would clip are now limited smoothly, and quieter music keeps the full effect. Thanks to @grandsilvergalaxy-hash (#41).
- Switching equalizer presets, moving sliders, or turning the equalizer on or off during playback no longer clicks (#41).

### Security
- Completed a full workspace security audit and hardening pass across all 10 crates, C/assembly FFI shims, and shell scripts (documented in `SECURITY_AUDIT.md`):
  - Replaced the self-updater's external `tar` subprocess with a pure-Rust validated extractor that blocks path traversal, symlinks, special files and decompression bombs, and restricted update downloads to an explicit GitHub HTTPS host allowlist.
  - Hardened Discord IPC socket connections with symlink checks, owner UID validation and `SO_PEERCRED` peer verification. Lyra checks `XDG_RUNTIME_DIR` before `/tmp`.
  - Hardened `install.sh`, `scripts/fetch-fairplay-libs.sh` and `scripts/package-lyra.sh` with strict version and lockfile validation, private `0700` `mktemp` staging directories, exact SHA-256 matching and `--` argument terminators.
  - Hardened fallback DNS lookups with `/dev/urandom` transaction IDs, sender IP/port verification and strict packet bounds checks, plus Bionic FORTIFY `__memchr_chk` bounds checks, C/FFI null guards and password memory zeroing.
  - Enforced `0700` directory and `0600` file permissions across config, credentials, token cache, listening history spool, scrobble queue and FairPlay session storage.
  - Enforced HTTPS-only non-redirecting Last.fm requests, validated external URLs against an HTTPS allowlist, and sanitized terminal control characters in `lyra-cli`.

## [0.5.0] - 2026-12-19

### Added
- Dolby Atmos and 7.1.4 Spatial Audio playback. Turn on **Settings → Playback → Dolby Atmos** and choose **Headphone Spatial Audio** (`Auto`, `On`, or `Off`) for 7.1.4 binaural HRTF on headphones and USB DACs, or discrete 5.1 / 7.1 surround output on multichannel PipeWire sinks.
- Clickable artist and album links in the bottom playbar, Full-Screen Now Playing, track rows, and Track Info sheet, resolving missing catalog IDs on demand.
- Top Picks for You shelf on Home via Apple Music listen-now recommendations.

### Changed
- Faster song startup, seeking, and controls: playback dispatches immediately, audio prefill drops from 125 ms to ~42 ms (two PipeWire quantums), pause/stop/volume/EQ controls wake via PipeWire channels in under 0.05 ms, fallback stream resolution runs in a single pass, and first-packet stream startup is 35% faster with 71% less peak heap.
- Lower CPU, memory, and disk overhead across all crates: 3.87× faster CBCS 1:9 decryption with 9.95× less RAM, 1.63× faster 10-band EQ rendering, 12.5× fewer inactive PipeWire wakeups, zero periodic UI wakeups when paused or idle, virtualized library and tracklist scrolling, streaming Apple Music JSON parsing, debounced settings persistence, and a 48 MiB artwork cache cap.
- Playbar, Full-Screen Now Playing, and MiniPlayer subtitles use a middle dot (`·`) separator instead of an em-dash and keep artist names visible ahead of long album titles.

### Fixed
- Windowed error paths now exit cleanly via `_exit` to avoid native teardown aborts.

## [0.4.4] - 2026-12-18

### Added
- Turn on Discord Rich Presence in Settings → Desktop & MiniPlayer to share the current song, artist, artwork, progress and an Apple Music link. Sharing is off by default and clears when you pause or stop. Uploads without a catalog match stay private.
- Choose Apple Music, Lyra or None under Settings → Appearance → Sidebar logo. None puts Search and the sidebar button on the same row.

### Changed
- The sidebar gives Search more room below the logo and aligns its rounded corners with the panel.

## [0.4.3] - 2026-12-18

### Added
- Choose red, orange, green, blue, purple or pink in Settings → Appearance. Lyra remembers your accent color across restarts and adjusts it for light and dark themes.

### Changed
- The Autoplay infinity button uses your accent color when active and a neutral background when off. Clear Queue sits beside the songs it clears.
- Drag anywhere on an upcoming song to reorder it, just like a playlist in the sidebar. Other songs move aside as you drag. Click to play or use the “…” menu as before.

## [0.4.1] - 2026-12-18

### Added
- Drag a song by its handle to reorder it within Playing Next or AutoPlay without interrupting playback.

## [0.4.0] - 2026-12-18

### Added
- Clear Queue keeps the current song playing and preserves history. It turns off repeat and pauses AutoPlay until you add music. Use the “…” menu to move a song up, down, next or to the end, or remove it from the queue. Station queues stay in order.
- Lyra now reports plays to Apple Music for Recently Played and recommendations. This is on by default. Turn off Use listening history in Settings to stop reporting and clear pending plays.
- Songs uploaded to iCloud Music Library without an Apple Music match now play in AAC, ALAC and MP3 formats.
- Full-screen Now Playing has a "…" button with the same menu as a song row, and the artist and album names under the title open their pages.

### Changed
- The sign-in screen explains how to get a verification code if the prompt doesn’t appear.
- Uploaded songs play as they download and count toward the media cache limit. Seeks fetch only the ranges they need when the server supports them. Otherwise Lyra reads ahead and caches the intervening audio. Lyra prebuffers the next song after an upload too.

### Fixed
- If an upload link expires during playback or a seek, Lyra requests a fresh link once and resumes at the same byte.
- Uploaded songs show their actual codec and ALAC bit depth. Damaged packets preserve playback position, and sustained corruption shows a playback error.
- Lyra skips catalog lyrics, favourite actions, and lossless upgrades for uploads without a catalog match.
- The README and this changelog said Lyra scrobbles to Last.fm. It doesn't yet: the Last.fm code in `lyra-scrobble` isn't used by the app.
- Unreleased and unavailable songs are dimmed and skipped during playback and downloads. Upcoming songs show their release date when known.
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
- Linux desktop integration: MPRIS2 D-Bus media controls (`lyra-mpris`), system tray controls, 10-band equalizer, and fallback WebKitGTK sign-in helper (`lyra-signin`).
- One-line installer (`install.sh`), portable AppImage, release tarball with desktop integration, and automated CI/release verification.
