<div align="center">

<img src="packaging/lyra.svg" width="96" height="96" alt="Lyra icon" />

# Lyra

**A native Apple Music app for Linux — fast, clean, and Hi-Res Lossless.**

[![Latest Release](https://img.shields.io/github/v/release/vekhyat/lyra?style=for-the-badge&color=FA233B&label=Download)](https://github.com/vekhyat/lyra/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/vekhyat/lyra/ci.yml?branch=main&style=for-the-badge&label=CI)](https://github.com/vekhyat/lyra/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue?style=for-the-badge)](LICENSE)
[![Platform](https://img.shields.io/badge/Linux-x86__64-1f2937?style=for-the-badge)](#install)

[Install](#install) · [Getting Started](#getting-started) · [Features](#features) ·
[Screenshots](#screenshots) · [FAQ](#faq) · [For Developers](#for-developers)

<br />

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/screenshots/home-playing.png" />
  <source media="(prefers-color-scheme: light)" srcset="assets/screenshots/home-light.png" />
  <img src="assets/screenshots/home-playing.png" alt="Lyra Home view playing 24-bit/192 kHz ALAC" width="100%" />
</picture>

</div>

---

**Lyra** is a native desktop app for Apple Music on Linux. It plays Lossless and Hi-Res
Lossless audio up to **24-bit / 192 kHz** directly to PipeWire, with synchronized
word-by-word lyrics, offline downloads, and a smooth GPU-accelerated interface — no
browser wrapper, no Electron, and no complicated setup.

> [!IMPORTANT]
> Lyra is an independent, unofficial client and is not affiliated with or endorsed by
> Apple Inc. An active Apple Music subscription is required to stream music. Lyra is
> provided "as is", without warranty.

## Install

Works on any modern Linux `x86_64` desktop with PipeWire (Ubuntu 24.04+, Fedora, Arch,
Linux Mint, Pop!_OS, and more).

### Option 1: One-Line Install (Recommended)

Open a terminal, paste this command, and press Enter. It downloads the latest verified
release, installs Lyra into your home folder, and adds **Lyra** to your application menu:

```bash
curl -fsSL https://raw.githubusercontent.com/vekhyat/lyra/main/install.sh | bash
```

Lyra updates itself: when a new release is out, **Settings → Software update** downloads it, checks it against the release's SHA256SUMS and puts it in place (AppImage or one-line install). Running the install command again also updates. To uninstall (keeps your account and settings safe):

```bash
curl -fsSL https://raw.githubusercontent.com/vekhyat/lyra/main/install.sh | bash -s -- --uninstall
```

### Option 2: AppImage (No Terminal Needed)

1. Go to the [**Latest Release**](https://github.com/vekhyat/lyra/releases/latest) page
   and download **`Lyra-...-x86_64.AppImage`**.
2. Right-click the downloaded file → **Properties** → turn on **Executable as Program**
   (or *Allow executing file as program*).
3. Double-click the file to open Lyra. *(No `libfuse2` required.)*

## Getting Started

1. **Launch Lyra** from your application menu (or double-click the AppImage).
2. **First-run setup (~10 seconds):** On your very first launch, Lyra automatically downloads
   and verifies the audio playback libraries (~65 MB) with a live progress bar — no extra steps needed.
3. **Sign in:** Open **Settings → Apple Music**, enter your Apple ID and password (plus the
   6-digit code from your Apple device if prompted), and start listening!

## Features

- **Hi-Res Lossless Audio** — Streams up to 24-bit/192 kHz ALAC directly to PipeWire with
  a built-in audio output picker and optional exclusive DAC mode.
- **Smooth Native Interface** — GPU-rendered Wayland & X11 app with Light, Dark, and System
  themes, compact MiniPlayer modes, and reduced-motion / reduced-transparency options.
- **Complete Apple Music Library** — Browse Home, New, Radio (including live stations),
  Search, Artists, Albums, Songs, Made for You, Favorite Songs, and manage playlists.
- **Live Word-by-Word Lyrics** — Real-time synchronized lyrics in both a side drawer and a
  full-screen Now Playing view with dynamic album-art colours.
- **Smart Quality & Offline Downloads** — Automatically adapts to slow connections without
  stalling, preloads the next track, caches streams, and lets you download tracks and albums.
- **Desktop Native** — Media keys and lock-screen controls (MPRIS2), system tray controls,
  desktop track notifications, 10-band equalizer with presets, and optional Last.fm scrobbling.

## Screenshots

<table>
  <tr>
    <td width="50%">
      <img src="assets/screenshots/now-playing.png" alt="Full-screen Now Playing with synced word-by-word lyrics" />
      <p align="center"><sub>Full-screen Now Playing with synchronized word-by-word lyrics</sub></p>
    </td>
    <td width="50%">
      <img src="assets/screenshots/lyrics-drawer.png" alt="Album view with Hi-Res Lossless badge and live lyrics drawer" />
      <p align="center"><sub>Album view with Hi-Res Lossless metadata and live lyrics drawer</sub></p>
    </td>
  </tr>
  <tr>
    <td width="50%">
      <img src="assets/screenshots/equalizer.png" alt="Settings and 10-band equalizer" />
      <p align="center"><sub>Settings and 10-band equalizer</sub></p>
    </td>
    <td width="50%">
      <img src="assets/screenshots/home-light.png" alt="Light theme" />
      <p align="center"><sub>Light theme</sub></p>
    </td>
  </tr>
</table>

## FAQ

<details>
<summary><strong>Why does Lyra download ~65 MB on first launch?</strong></summary>

Apple Music lossless streams are decrypted by Apple's Android FairPlay libraries, which
Lyra cannot legally bundle in its release downloads. On first launch, Lyra fetches them
automatically from the commit-pinned source in [`android/fairplay-libs.lock`](android/fairplay-libs.lock),
verifies every file's SHA-256 checksum, and saves them to `~/.config/lyra/fairplay/rootfs/system/lib64`.
You can also repair them anytime by running `~/.local/lib/lyra/fetch-fairplay-libs.sh`.

</details>

<details>
<summary><strong>Where are my login and settings stored?</strong></summary>

- Library credentials are saved in your system keyring (Secret Service), falling back to
  `~/.config/lyra/credentials.json` with owner-only (`0600`) permissions.
- Your Apple Music playback session lives in `~/.config/lyra/fairplay/files`.
- Uninstalling Lyra never deletes `~/.config/lyra`.

</details>

<details>
<summary><strong>How do I verify Hi-Res sample rates reaching my DAC?</strong></summary>

Run `pw-top` while playing a lossless track to compare Lyra's stream format against your
audio sink, or inspect `/proc/asound/card*/pcm*p/sub*/hw_params` for a USB DAC. Another
app playing on the same shared output can hold PipeWire at a different rate unless
exclusive mode is enabled.

</details>

---

## For Developers

Lyra is written in Rust (Edition 2024) using [Rune](https://github.com/anomalyco/rune) for
GPU UI rendering, [Symphonia](https://github.com/pdeljanov/Symphonia) for ALAC/AAC decoding,
[PipeWire](https://pipewire.org) for native audio output, and
[libhybris](https://github.com/libhybris/libhybris) to drive Apple's Android FairPlay
libraries in-process.

<details>
<summary><strong>Building from source (Ubuntu/Debian, Arch, Fedora)</strong></summary>

Install the Rust toolchain pinned in [`rust-toolchain.toml`](rust-toolchain.toml) and your
distro's native libraries:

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

Clone and build:

```bash
git clone https://github.com/vekhyat/lyra.git
cd lyra

make build     # build release binaries into dist/lyra/
make run       # launch ./dist/lyra/lyra
make install   # install into ~/.local (override with PREFIX=/usr/local)
make package   # create dist/Lyra-<version>-x86_64.tar.gz and .AppImage
make dev       # run on offline mock data (no Apple account needed)
make clean     # remove build output (scripts/clean.sh --all also cleans target/)
```

Run `scripts/lint.sh` to check C formatting, `rustfmt`, `clippy -D warnings`, and shell
syntax before opening a PR.

</details>

<details>
<summary><strong>Workspace architecture</strong></summary>

```text
crates/
  lyra-core       Domain types, Catalog and Playback traits, offline mock data
  lyra-apple      Apple Music API: catalog, search, library, radio, lyrics, artwork
  lyra-player     Playback coordinator, adaptive quality, downloads, FairPlay control
  lyra-stream     Safe-Rust HLS selection, fMP4 parsing, CBCS decryption, media cache
  lyra-fairplay   In-process FairPlay driver over libhybris
  lyra-audio      Symphonia ALAC/AAC decoder, PipeWire output, standalone CLI
  lyra-mpris      MPRIS2 D-Bus media controls
  lyra-scrobble   Optional Last.fm scrobbling with offline queue
  lyra-app        The `lyra` binary and GPU-accelerated Rune UI
android/          libhybris runtime, linker shim, Android stubs, pinned FairPlay lockfile
packaging/        Linux desktop entry and scalable SVG app icon
scripts/          Build, packaging, installation, FairPlay setup, and lint scripts
install.sh        One-line release installer for end users
```

See [`crates/README.md`](crates/README.md) and
[`crates/lyra-audio/README.md`](crates/lyra-audio/README.md) for crate contracts and the
standalone audio CLI.

</details>

### Contributing, Security & License

- Contributions are welcome — see [CONTRIBUTING.md](CONTRIBUTING.md).
- Report security issues privately via [SECURITY.md](SECURITY.md).
- Release notes live in [CHANGELOG.md](CHANGELOG.md).
- Licensed under the [MIT License](LICENSE). `android/libhybris-core.so` and
  `android/hybris-linker/q.so` are Apache-2.0 ([`android/NOTICE`](android/NOTICE)).
