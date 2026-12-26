<div align="center">

<img src="packaging/lyra.svg" width="96" height="96" alt="Lyra icon" />

# Lyra: lossless Apple Music for Linux and Windows

**A native desktop player with Hi-Res Lossless audio and synced lyrics.**

[![Latest Release](https://img.shields.io/github/v/release/vekhyat/lyra?style=for-the-badge&color=FA233B&label=Download)](https://github.com/vekhyat/lyra/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/vekhyat/lyra/ci.yml?branch=main&style=for-the-badge&label=CI)](https://github.com/vekhyat/lyra/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue?style=for-the-badge)](LICENSE)
[![Windows x64](https://img.shields.io/badge/Windows-x64-1f2937?style=for-the-badge)](#windows)
[![Platform](https://img.shields.io/badge/Linux-x86__64%20%7C%20aarch64%20(experimental)-1f2937?style=for-the-badge)](#install)
[![Support Lyra on Buy Me a Coffee](https://img.shields.io/badge/Support_Lyra-41414A?style=for-the-badge&logo=buymeacoffee&logoColor=FFDD00)](https://buymeacoffee.com/vekhyat)

[Website](https://vekhyat.github.io/lyra/) · [Install](#install) · [Getting started](#getting-started) · [Features](#features) ·
[Roadmap](#roadmap) · [FAQ](#faq) · [For developers](#for-developers)

<br />

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/screenshots/home-dark.webp" />
  <source media="(prefers-color-scheme: light)" srcset="assets/screenshots/home-light.webp" />
  <img src="assets/screenshots/home-dark.webp" alt="Lyra's Home page with the library sidebar, a Hi-Res Lossless song playing and synced lyrics alongside" width="100%" />
</picture>

<sub>Images show Lyra's built-in sample library.</sub>

</div>

---

Lyra plays Apple Music on Linux and Windows. Stream Lossless and Hi-Res Lossless
audio at up to 24-bit/192 kHz, follow synced lyrics word by word, and browse,
search or download your music. Lyra uses PipeWire on Linux and WASAPI on Windows.

The guide to [playing Apple Music lossless on Linux](https://vekhyat.github.io/lyra/apple-music-lossless-linux/)
compares the available apps and shows how to check the sample rate reaching your DAC.

> [!IMPORTANT]
> Lyra is an independent, unofficial client. Apple Inc. does not make, support or
> endorse it. You need an active Apple Music subscription to stream music. Lyra comes
> with no warranty.

## Install

### Windows

1. On Windows 10 (version 1809 or later) or Windows 11, open the
   [latest release](https://github.com/vekhyat/lyra/releases/latest).
2. Under **Assets**, download `Lyra-<version>-x86_64-setup.exe` for x64 PCs.
3. Run the installer and open **Lyra** from the Start menu. It installs for your
   account without administrator rights.

The installer is unsigned, so Windows may show an unknown publisher warning.
You can compare the file's SHA-256 hash with `SHA256SUMS` on the release page.
To update, run the installer from the new release. To uninstall, use Windows Settings → Apps.

### Linux

Prebuilt releases target 64-bit `x86_64` Linux desktops running PipeWire, such as
Ubuntu 24.04 or newer, Fedora, Arch Linux, CachyOS, Linux Mint and Pop!_OS.

> [!NOTE]
> Linux ARM64 (`aarch64`) support is experimental and build-from-source only until
> prebuilt CI releases are published. Experimental source builds include 16 KiB-page
> kernels such as Apple Silicon Linux. See [`android/aarch64/README.md`](android/aarch64/README.md)
> and [For developers](#for-developers).

#### One-line install

This is the easiest way to install Lyra. Open a terminal, paste the command below and
press Enter.

```bash
curl -fsSL https://raw.githubusercontent.com/vekhyat/lyra/main/install.sh | bash
```

The script downloads the latest release, verifies it against the release `SHA256SUMS`
file, installs Lyra in your home folder, and adds it to your application menu. Typing
`lyra` in a terminal opens the terminal player, and `lyra-desktop` opens the window.

On Linux, open Settings and go to Software
update to download, verify and install the update in place. This works for both the
one-line install and the AppImage. Running the install command again also updates Lyra.

To uninstall Lyra, run the command below. Your account and settings stay in
`~/.config/lyra`.

```bash
curl -fsSL https://raw.githubusercontent.com/vekhyat/lyra/main/install.sh | bash -s -- --uninstall
```

#### AppImage

The AppImage needs no terminal.

1. Download `Lyra-<version>-x86_64.AppImage` from the
   [latest release](https://github.com/vekhyat/lyra/releases/latest) page.
2. Right-click the file, open Properties, and turn on Executable as Program. Some file
   managers call this Allow executing file as program.
3. Double-click the file to open Lyra. You do not need to install `libfuse2`.

#### Arch Linux and CachyOS (AUR)

AUR packaging for Arch Linux, CachyOS, EndeavourOS and other Arch-based distributions
lives in [`packaging/aur/`](packaging/aur/README.md). Choose `lyra-bin` for prebuilt
`x86_64` releases or `lyra-git` to build from source on `x86_64` and experimental
`aarch64`. Read [`packaging/aur/README.md`](packaging/aur/README.md) for `makepkg -si`
steps and dependency details.

## Getting started

1. Open Lyra from Start or your application menu, or double-click the AppImage.
2. On first launch, Lyra downloads about 65 MB of Apple playback libraries and verifies
   every file. A progress bar tracks the download, which usually takes about 10 seconds.
3. Open Settings, go to Apple Music account, and sign in with your Apple ID and
   password. If Apple asks for a verification code, enter the 6-digit code from your
   trusted Apple device.

## Features

### Sound and playback

<img src="assets/screenshots/sound.webp" alt="Audio quality details showing Hi-Res Lossless ALAC at 24-bit/192 kHz, next to the 10-band equalizer" width="100%" />

- **Lossless and Hi-Res audio.** Stream ALAC at up to 24-bit/192 kHz through
  PipeWire on Linux or WASAPI on Windows. Click the audio format badge to check or
  change your stream quality.
- **Dolby Atmos and spatial audio.** Turn on Dolby Atmos in Settings for discrete 5.1
  and 7.1 surround output on multichannel receivers, or enable Headphone Spatial Audio
  (Beta) for 7.1.4 binaural rendering on stereo headphones and USB DACs.
- **Gapless, crossfade and AutoMix.** Play live albums and DJ sets with no silence
  between tracks, blend songs with an adjustable crossfade, or try AutoMix (Beta) to
  beat-align transitions between songs.
- **Sound Check and 10-band equalizer.** Keep volume consistent across tracks with
  Sound Check loudness normalization, and shape your sound with a 10-band equalizer
  and presets.
- **Audio output picker and adaptive quality.** Switch speakers, headphones or
  USB DACs directly inside Lyra. On a slow network, Lyra steps down to a lighter stream
  instead of stopping and returns to lossless when your connection recovers.

### Synced lyrics and Sing-Along

<img src="assets/screenshots/now-playing.webp" alt="Full-screen Now Playing with word-by-word lyrics and Sing-Along lowering the vocals" width="100%" />

- **Word-by-word lyrics.** Follow lyrics line by line and word by word in the side
  drawer or in full-screen Now Playing, which colors its background from the album art.
- **Sing-Along (Beta).** Lower the vocals in real time right beside the synced lyrics
  so you can sing along. Mono and surround tracks bypass vocal reduction automatically.
- **Fonts.** Pick from 8 lyrics fonts (Sans, Serif, Poetic, Editorial, Display, Script,
  Rounded and Mono) and set their size and weight. They all come with Lyra. Change the
  font of the rest of Lyra too. Both accept any installed font by name, or `.ttf`, `.otf` and `.ttc` files from
  `~/.config/lyra/fonts/`.

### Themes and appearance

<img src="assets/screenshots/themes.webp" alt="Lyra in six color themes: Nord, Catppuccin Mocha, Rosé Pine, Catppuccin Latte, Gruvbox Dark and Solarized Dark" width="100%" />

<img src="assets/screenshots/miniplayer.webp" alt="The MiniPlayer as a square, as a strip and with lyrics open" width="100%" />

- **Light, dark and built-in color palettes.** Follow your desktop theme or pick from 7
  built-in palettes (Midnight, Nord, Catppuccin Mocha, Catppuccin Latte, Rosé Pine,
  Gruvbox Dark and Solarized Dark). You can also load custom JSON themes from
  `~/.config/lyra/themes/`.
- **Custom accent colors.** Choose one of 6 preset accent dots or enter any `#RRGGBB`
  hex color. Lyra adjusts text contrast automatically so labels stay readable.
- **Playback bar styles and MiniPlayer.** Switch between Lyra's full-width playback bar
  and a centered floating Apple Music playback bar modeled on macOS Tahoe Liquid Glass.
  Shrink the app into a square or strip MiniPlayer with `Ctrl+Alt+M`.
- **Motion, transparency and window frame.** Turn on Reduce motion to use simple
  crossfades and stop background movement in Now Playing, or Reduce transparency to
  replace blurred glass with solid panels. You can also try the optional Lyra window
  frame (Beta) to put window buttons inside the top bar on KDE Plasma and other
  desktops.

### Library, playlists and discovery

<table>
  <tr>
    <td width="50%"><img src="assets/screenshots/artist.webp" alt="Artist page with the full Top Songs list open" /></td>
    <td width="50%"><img src="assets/screenshots/smart-playlist.webp" alt="Smart Playlist editor with genre, year and lossless rules matching 20 songs" /></td>
  </tr>
</table>

- **Catalog and library views.** Browse Home, New, Radio with live stations, Search
  with results as you type in the catalog or your own library, Artists, Albums, Songs,
  Made for You, Favorite Songs and Playlists.
- **Browsing and sorting.** Albums mark popular songs with a star, newly added songs
  show an unplayed dot until you listen, artist pages let you expand the full Top Songs
  list, and the Songs tab sorts by Date Added.
- **Queue and playlist tools.** Use Play Next and Play Last even while a track station
  is playing, drag songs to reorder your queue or playlists, filter and sort inside any
  playlist, and switch the Playlists page between Grid and List views.
- **Smart Playlists (Beta) and Duplicate Finder (Beta).** Build automatic playlists
  from rules such as genre, artist, play count or date added, and scan your library or
  playlists to clean up repeated tracks.
- **AutoPlay and Last.fm (Beta).** When your queue ends, AutoPlay continues with the songs
  Apple Music picks, in Apple's order. Optional Last.fm scrobbling (Beta) is available in
  Settings with keyring credential storage and offline queuing.

### Downloads and offline mode

- **Download your music.** Pin songs, albums, playlists and uploaded library tracks to
  your computer from their menus.
- **Offline Mode (Beta).** Personal uploaded songs from your iCloud Music Library,
  downloaded cover art, and browsing the Downloaded page work with zero internet
  connection indefinitely. Downloaded Apple Music catalog songs keep playing offline
  for about 4 hours while Apple's playback key stays valid, then need a brief internet
  connection to refresh the key. Read [`OFFLINE_PLAYBACK.md`](OFFLINE_PLAYBACK.md) for
  full details.

### Terminal and desktop

<img src="assets/screenshots/terminal.webp" alt="The lyra-cli terminal interface playing a song from the library" width="100%" />

- **Terminal player and command-line tool (Beta).** Type `lyra` to browse and play your
  library in the terminal. It controls the Lyra window if one is open and plays on its own
  if not. Scripts can use `lyra status`, `play`, `pause`, `next`, `seek` and `vol`.
  `lyra-cli` is the same command.
- **Desktop integration.** Media keys, lock-screen controls, system tray controls,
  track notifications and automatic idle suspend inhibition work out of the box. Turn
  on Discord Rich Presence in Settings under Desktop & MiniPlayer to show the current
  track on your Discord profile. Sharing is off by default and stops when you pause.
- **Keyboard and mouse shortcuts.** Press `Space` to play or pause, `F` for full-screen
  Now Playing, `L` to toggle lyrics, `/` or `Ctrl+F` to search, `Ctrl+L` to jump to the
  current song's album, `Left` and `Right` to seek 10 seconds, `Ctrl+Left` and
  `Ctrl+Right` to skip tracks, `Up` and `Down` to change volume, `M` to mute, and
  mouse Back and Forward side buttons to move through pages.

## Roadmap

Items checked below are available today. Remaining items have no release date yet and
may change order. Open a [feature request](https://github.com/vekhyat/lyra/issues/new?template=feature_request.yml)
to suggest something new or vote on upcoming work.

### Playback and sound

- [x] True gapless playback with no silence between tracks.
- [x] Adjustable crossfade between songs.
- [x] AutoMix (Beta) beat-aligned transitions.
- [x] Sound Check loudness normalization.
- [x] Dolby Atmos and Headphone Spatial Audio (Beta).

### Listening and discovery

- [x] AutoPlay with Apple Music's own picks.
- [x] Sing-Along (Beta) vocal reduction alongside synced lyrics.
- [x] Last.fm scrobbling (Beta) in Settings with keyring storage and offline queuing.

### Library and playlists

- [x] Rule-based Smart Playlists (Beta).
- [x] Duplicate Finder (Beta) for playlists and library songs.
- [x] Unplayed dots on newly added songs and popular-song star markers on albums.
- [x] Sorting and filtering inside playlists, plus Grid and List views on Playlists.

### Offline and platforms

- [x] Offline Mode (Beta) with zero-network playback for uploaded tracks and short-term
  (~4 hour) offline playback for downloaded Apple Music catalog tracks.
- [x] Terminal player (`lyra`), D-Bus remote control and standalone terminal playback
  (Beta).
- [ ] Prebuilt Linux ARM64 (`aarch64`) CI releases (experimental build-from-source today).
- [x] Windows x64 installer.

### Customization and security

- [x] Built-in color themes, custom JSON palettes, custom accent hex colors and custom
  interface and lyrics fonts.
- [x] Full security audit and hardening pass (see [`SECURITY_AUDIT.md`](SECURITY_AUDIT.md)).

## FAQ

<details>
<summary><strong>Why does Lyra download about 65 MB on first launch?</strong></summary>

Lyra uses Apple's Android FairPlay libraries to decrypt Apple Music streams. Lyra
cannot legally bundle those libraries inside its release downloads. On first launch,
Lyra downloads them from the commit pinned in
[`android/fairplay-libs.lock`](android/fairplay-libs.lock), checks every file's
SHA-256 hash, and stores them in `~/.config/lyra/fairplay/rootfs/system/lib64`. To
repair them later, run `~/.local/lib/lyra/fetch-fairplay-libs.sh`.

</details>

<details>
<summary><strong>Where does Lyra store my login and settings?</strong></summary>

- Lyra stores your Apple Music and Last.fm credentials in your system keyring through
  the Secret Service API. If no keyring is available, Lyra stores them in
  `~/.config/lyra/credentials.json` with mode `0600`, readable only by your user.
- Lyra keeps your FairPlay playback session in `~/.config/lyra/fairplay/files` with
  private user-only permissions.
- Uninstalling Lyra does not delete `~/.config/lyra`.

</details>

<details>
<summary><strong>Can I listen without an internet connection?</strong></summary>

Yes, depending on whether the song is a personal upload or from the Apple Music
catalog. Songs you uploaded to your iCloud Music Library, downloaded cover art, and
browsing your Downloaded view work completely offline with no time limit. Downloaded
Apple Music catalog tracks keep playing offline while Apple's FairPlay playback key
stays valid (typically about 4 hours), after which you need to reconnect briefly so
Apple can refresh the key. See [`OFFLINE_PLAYBACK.md`](OFFLINE_PLAYBACK.md) for the
full technical breakdown.

</details>

<details>
<summary><strong>How do I check the sample rate reaching my DAC?</strong></summary>

On Linux, while a lossless song plays, run `pw-top` in a terminal and compare Lyra's stream
format with your audio output format. For a USB DAC, you can also check
`/proc/asound/card*/pcm*p/sub*/hw_params`. Lyra asks PipeWire for each
song's own sample rate, also while another app plays on the same device. PipeWire agrees
if the rate is in `default.clock.allowed-rates`, and resamples otherwise. The standalone
`lyra-audio` tool supports `--exclusive`, while the Linux desktop app uses PipeWire.
On Windows, shared mode uses the output format selected in Windows sound settings.

</details>

## Support Lyra

Lyra is free and open source under the MIT License. If Lyra works well for you and you
want to support development, you can send a tip on
[Buy Me a Coffee](https://buymeacoffee.com/vekhyat).

You can also help by reporting bugs, suggesting features or opening a pull request.

---

## For developers

<details>
<summary><strong>Architecture and tech stack</strong></summary>

Lyra is written in Rust (edition 2024). It draws the interface on the GPU with
[Rune](https://github.com/anomalyco/rune), decodes ALAC, AAC and E-AC-3 Dolby Atmos
with [Symphonia](https://github.com/pdeljanov/Symphonia) and OpenJOC, outputs audio
through [PipeWire](https://pipewire.org) on Linux or WASAPI on Windows, and runs
Apple's Android FairPlay libraries in-process.

Security findings and workspace hardening details are documented in
[`SECURITY_AUDIT.md`](SECURITY_AUDIT.md).

</details>

<details>
<summary><strong>Building from source on Ubuntu, Debian, Arch and Fedora</strong></summary>

Install the Rust toolchain pinned in [`rust-toolchain.toml`](rust-toolchain.toml), then
install your distribution's native development libraries.

```bash
# Ubuntu / Debian
sudo apt-get install -y build-essential pkg-config \
  libpipewire-0.3-dev libclang-dev libxkbcommon-dev libwayland-dev libx11-dev \
  libvulkan-dev libfontconfig1-dev

# Arch Linux
sudo pacman -S base-devel pipewire clang libxkbcommon wayland libx11 \
  vulkan-icd-loader fontconfig

# Fedora
sudo dnf install gcc gcc-c++ make pkg-config \
  pipewire-devel clang-devel libxkbcommon-devel wayland-devel libX11-devel \
  vulkan-loader-devel fontconfig-devel
```

Clone the repository and build it.

```bash
git clone https://github.com/vekhyat/lyra.git
cd lyra

make build     # build release binaries into dist/lyra/
make run       # launch ./dist/lyra/lyra
make install   # install into ~/.local (override with PREFIX=/usr/local)
make package   # create dist/Lyra-<version>-<arch>.tar.gz and .AppImage
make dev       # run on offline mock data (no Apple account needed)
make clean     # remove build output (scripts/clean.sh --all also cleans target/)
```

Before opening a pull request, run `scripts/lint.sh`. It checks C formatting,
`rustfmt`, `clippy -D warnings` and shell syntax.

</details>

<details>
<summary><strong>Workspace layout</strong></summary>

```text
crates/
  lyra-core       Domain types, Catalog and Playback traits, offline mock data
  lyra-apple      Apple Music API: catalog, search, library, radio, lyrics, artwork
  lyra-player     Playback coordinator, adaptive quality, downloads, FairPlay control
  lyra-stream     Safe-Rust HLS selection, fMP4 parsing, CBCS decryption, media cache
  lyra-fairplay   In-process FairPlay driver over libhybris
  lyra-audio      Symphonia ALAC/AAC/EC-3 decoder, PipeWire and WASAPI output, standalone CLI
  lyra-mpris      MPRIS2 and org.lyra.Control D-Bus media controls
  lyra-scrobble   Last.fm API 2.0 scrobbling with offline queue (Beta)
  lyra-app        The `lyra` binary and GPU-accelerated Rune UI
  lyra-cli        The `lyra-cli` D-Bus controller, headless player, and Interactive TUI (Beta)
android/          libhybris runtime, linker shim, Android stubs, FairPlay lockfiles
packaging/        Windows installer, Linux desktop entry, scalable SVG icon, and Arch/CachyOS AUR PKGBUILDs
scripts/          Build, packaging, installation, FairPlay setup, and lint scripts
site/             Website published to vekhyat.github.io/lyra
install.sh        One-line release installer for end users
```

[`crates/README.md`](crates/README.md) describes each crate.
[`crates/lyra-audio/README.md`](crates/lyra-audio/README.md) documents the standalone
audio CLI.

</details>

<details>
<summary><strong>References, contributing, security and license</strong></summary>

- [Adam](https://github.com/silentone12725/Adam-desktop) (MIT, © 2026 SilentOne): the
  FairPlay library lockfile, fetch script and Apple sign-in attempt limiter are derived
  from Adam. See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
- [SADIE II Database](https://zenodo.org/records/10886409) (Apache-2.0, University of
  York Audio Lab) and OpenJOC (Apache-2.0): used for E-AC-3 Dolby Atmos JOC decoding
  and 7.1.4 binaural HRTF rendering. See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
- The bundled fonts use the SIL Open Font License. See
  [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
- To contribute, read [CONTRIBUTING.md](CONTRIBUTING.md).
- To report a security issue privately, follow [SECURITY.md](SECURITY.md).
- Release notes live in [CHANGELOG.md](CHANGELOG.md).
- Lyra uses the [MIT License](LICENSE). `android/libhybris-core.so` and
  `android/hybris-linker/q.so` use the Apache-2.0 license, as explained in
  [`android/NOTICE`](android/NOTICE).

</details>
