#!/usr/bin/env bash
# install-lyra.sh — install or uninstall Lyra into a user or system prefix.
#
# Usage:
#   scripts/install-lyra.sh [--prefix ~/.local] [--src DIR]
#   scripts/install-lyra.sh [--prefix ~/.local] --uninstall
#
# Also bundled inside release tarballs as ./lyra/install.sh.
# Installs:
#   <prefix>/lib/lyra/                                  runtime payload
#   <prefix>/lib/lyra/android-stubs/                    project-built Android stubs
#   <prefix>/bin/lyra, lyra-cli                         symlinks -> ../lib/lyra/lyra-cli
#   <prefix>/bin/lyra-desktop                           symlink -> ../lib/lyra/lyra
#   <prefix>/share/applications/lyra.desktop            desktop entry
#   <prefix>/share/icons/hicolor/*/apps/lyra.{png,svg}  application icons
# For ~/.local, XDG_DATA_HOME overrides <prefix>/share.
#
# Uninstall removes exactly what was installed and never touches user data in
# ~/.config/lyra.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
PREFIX="${HOME}/.local"
UNINSTALL=0
SRC_OVERRIDE=""

die() {
    echo "error: $*" >&2
    exit 1
}

usage() {
    sed -n '2,19p' "$0" | sed 's/^# \{0,1\}//'
}

expand_tilde() {
    case "$1" in
        \~) printf '%s\n' "$HOME" ;;
        \~/*) printf '%s/%s\n' "$HOME" "${1#\~/}" ;;
        *) printf '%s\n' "$1" ;;
    esac
}

while [ $# -gt 0 ]; do
    case "$1" in
        --prefix)
            [ $# -ge 2 ] || die "--prefix requires a directory argument"
            PREFIX="$(expand_tilde "$2")"
            shift 2
            ;;
        --prefix=*)
            PREFIX="$(expand_tilde "${1#--prefix=}")"
            shift
            ;;
        --src)
            [ $# -ge 2 ] || die "--src requires a directory argument"
            SRC_OVERRIDE="$(expand_tilde "$2")"
            shift 2
            ;;
        --src=*)
            SRC_OVERRIDE="$(expand_tilde "${1#--src=}")"
            shift
            ;;
        --uninstall)
            UNINSTALL=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            die "unknown option: $1 (see --help)"
            ;;
    esac
done

[ -n "$PREFIX" ] || die "--prefix cannot be empty"
# Strip trailing slash unless PREFIX is "/".
if [ "$PREFIX" != "/" ]; then
    PREFIX="${PREFIX%/}"
fi

# Respect the XDG data home for user installs. Other prefixes own their share tree.
LEGACY_DATA_DIR="$PREFIX/share"
DATA_DIR="$LEGACY_DATA_DIR"
if [[ "$PREFIX" == "$HOME/.local" && ${XDG_DATA_HOME:-} == /* ]]; then
    DATA_DIR="$XDG_DATA_HOME"
fi

LIB_DIR="$PREFIX/lib/lyra"
BIN_DIR="$PREFIX/bin"
APPS_DIR="$DATA_DIR/applications"
ICON_THEME_DIR="$DATA_DIR/icons/hicolor"
ICON_SIZES=(64 128 256 512)

# Removes Lyra's desktop entry and icons from one share tree, refreshes its
# caches, and prunes the directories this script created there.
remove_data_assets() {
    local data="$1"
    local apps="$data/applications"
    local icons="$data/icons/hicolor"

    rm -f -- "$apps/lyra.desktop"
    rm -f -- "$icons/scalable/apps/lyra.svg"
    for sz in "${ICON_SIZES[@]}"; do
        rm -f -- "$icons/${sz}x${sz}/apps/lyra.png"
    done

    if [ -d "$apps" ]; then
        if [ -n "$(find "$apps" -maxdepth 1 -type f -name '*.desktop' -print -quit 2>/dev/null)" ]; then
            if command -v update-desktop-database >/dev/null 2>&1; then
                update-desktop-database "$apps" 2>/dev/null || true
            fi
        else
            rm -f "$apps/mimeinfo.cache"
        fi
    fi

    if [ -d "$icons" ]; then
        if [ -n "$(find "$icons" -type f ! -name 'icon-theme.cache' -print -quit 2>/dev/null)" ]; then
            if command -v gtk-update-icon-cache >/dev/null 2>&1; then
                gtk-update-icon-cache -f -t "$icons" 2>/dev/null || true
            fi
        else
            rm -f "$icons/icon-theme.cache"
        fi
    fi

    # Prune empty directories without touching non-empty shared ones.
    for sz in "${ICON_SIZES[@]}"; do
        rmdir "$icons/${sz}x${sz}/apps" 2>/dev/null || true
        rmdir "$icons/${sz}x${sz}" 2>/dev/null || true
    done
    rmdir "$icons/scalable/apps" 2>/dev/null || true
    rmdir "$icons/scalable" 2>/dev/null || true
    rmdir "$icons" 2>/dev/null || true
    rmdir "$data/icons" 2>/dev/null || true
    rmdir "$apps" 2>/dev/null || true
}

# Installs before XDG_DATA_HOME was honoured put the desktop entry and icons
# under <prefix>/share. Clean that tree too when it is no longer the target,
# so an upgrade or uninstall never leaves a stale launcher behind.
remove_legacy_data_assets() {
    if [ "${LEGACY_DATA_DIR%/}" != "${DATA_DIR%/}" ] \
        && [ -f "$LEGACY_DATA_DIR/applications/lyra.desktop" ]; then
        remove_data_assets "$LEGACY_DATA_DIR"
    fi
}

do_uninstall() {
    echo "Uninstalling Lyra from $PREFIX ..."

    rm -rf -- "$LIB_DIR"
    rm -f -- "$BIN_DIR/lyra" "$BIN_DIR/lyra-cli" "$BIN_DIR/lyra-desktop"
    remove_data_assets "$DATA_DIR"
    remove_legacy_data_assets

    rmdir "$PREFIX/share" 2>/dev/null || true
    rmdir "$PREFIX/lib" 2>/dev/null || true
    rmdir "$BIN_DIR" 2>/dev/null || true

    echo "Lyra uninstalled from $PREFIX."
    echo "User data in ~/.config/lyra was not touched."
}

if [ "$UNINSTALL" -eq 1 ]; then
    do_uninstall
    exit 0
fi

render_png() {
    local svg="$1"
    local size="$2"
    local out="$3"
    if command -v rsvg-convert >/dev/null 2>&1; then
        rsvg-convert -w "$size" -h "$size" "$svg" -o "$out"
    elif command -v magick >/dev/null 2>&1; then
        magick -background none -density 384 "$svg" -resize "${size}x${size}" "$out"
    elif command -v convert >/dev/null 2>&1; then
        convert -background none -density 384 "$svg" -resize "${size}x${size}" "$out"
    else
        return 1
    fi
}

# Copy the three project-built stubs next to fetch-fairplay-libs.sh. Prefer the
# payload (build output or tarball), then a tarball staged beside install.sh,
# then the source tree's android/stubs/out.
install_android_stubs() {
    local src="" stub
    if [ -d "$PAYLOAD_DIR/android-stubs" ]; then
        src="$PAYLOAD_DIR/android-stubs"
    elif [ -d "$SCRIPT_DIR/android-stubs" ]; then
        src="$SCRIPT_DIR/android-stubs"
    elif [ -n "$REPO_DIR" ] && [ -d "$REPO_DIR/android/stubs/out" ]; then
        src="$REPO_DIR/android/stubs/out"
    fi
    if [ -z "$src" ]; then
        echo "note: Android stubs not found; lossless setup will need a C compiler." >&2
        return 0
    fi
    mkdir -p "$LIB_DIR/android-stubs"
    for stub in libandroid.so libOpenSLES.so libdl.so; do
        [ -f "$src/$stub" ] || die "missing project-built stub: $src/$stub"
        install -m 644 "$src/$stub" "$LIB_DIR/android-stubs/$stub"
    done
}

# Detect whether we are running from an extracted tarball (./lyra/install.sh)
# or from a source checkout (scripts/install-lyra.sh).
PKG_DIR=""
PAYLOAD_DIR=""
FETCH_SCRIPT=""
FAIRPLAY_LOCK=""
LICENSE_FILE=""
NOTICES_FILE=""
REPO_DIR=""

if [ -f "$SCRIPT_DIR/packaging/lyra.desktop" ]; then
    # Extracted tarball layout
    PKG_DIR="$SCRIPT_DIR/packaging"
    PAYLOAD_DIR="${SRC_OVERRIDE:-$SCRIPT_DIR}"
    FETCH_SCRIPT="$SCRIPT_DIR/fetch-fairplay-libs.sh"
    FAIRPLAY_LOCK="$SCRIPT_DIR/fairplay-libs.lock"
    LICENSE_FILE="$SCRIPT_DIR/LICENSE"
    NOTICES_FILE="$SCRIPT_DIR/THIRD_PARTY_NOTICES.md"
elif [ -f "$SCRIPT_DIR/../packaging/lyra.desktop" ]; then
    # Source checkout layout
    REPO_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
    PKG_DIR="$REPO_DIR/packaging"
    PAYLOAD_DIR="${SRC_OVERRIDE:-$REPO_DIR/dist/lyra}"
    FETCH_SCRIPT="$REPO_DIR/scripts/fetch-fairplay-libs.sh"
    FAIRPLAY_LOCK="$REPO_DIR/android/fairplay-libs.lock"
    if [ "$(uname -m)" = "aarch64" ] && [ -f "$REPO_DIR/android/fairplay-libs-aarch64.lock" ]; then
        FAIRPLAY_LOCK="$REPO_DIR/android/fairplay-libs-aarch64.lock"
    fi
    LICENSE_FILE="$REPO_DIR/LICENSE"
    NOTICES_FILE="$REPO_DIR/THIRD_PARTY_NOTICES.md"
else
    die "could not locate packaging/lyra.desktop relative to $SCRIPT_DIR"
fi

[ -d "$PAYLOAD_DIR" ] || die "payload directory not found: $PAYLOAD_DIR (run 'make build' first)"
for req in lyra libhybris-core.so NOTICE.libhybris; do
    [ -f "$PAYLOAD_DIR/$req" ] || die "missing required file '$req' in $PAYLOAD_DIR"
done
[ -f "$PKG_DIR/lyra.svg" ] || die "missing icon file: $PKG_DIR/lyra.svg"

echo "Installing Lyra into $PREFIX ..."

mkdir -p "$LIB_DIR" "$BIN_DIR" "$APPS_DIR" "$ICON_THEME_DIR/scalable/apps"

# Refresh $LIB_DIR cleanly so stale files from an older version do not linger.
rm -rf -- "$LIB_DIR"
mkdir -p -- "$LIB_DIR"

for item in lyra libhybris-core.so NOTICE.libhybris; do
    cp -a "$PAYLOAD_DIR/$item" "$LIB_DIR/"
done
if [ -f "$PAYLOAD_DIR/lyra-cli" ]; then
    cp -a "$PAYLOAD_DIR/lyra-cli" "$LIB_DIR/"
    chmod +x "$LIB_DIR/lyra-cli"
fi
if [ -d "$PAYLOAD_DIR/hybris-linker" ]; then
    cp -a "$PAYLOAD_DIR/hybris-linker" "$LIB_DIR/"
fi
if [ -f "$FETCH_SCRIPT" ]; then
    install -m 755 "$FETCH_SCRIPT" "$LIB_DIR/fetch-fairplay-libs.sh"
fi
# Beside the helper. fetch-fairplay-libs.sh uses ./android-stubs when it is not
# running from a source tree, so lossless setup does not need a compiler.
install_android_stubs
if [ -f "$FAIRPLAY_LOCK" ]; then
    install -m 644 "$FAIRPLAY_LOCK" "$LIB_DIR/fairplay-libs.lock"
fi
if [ -f "$LICENSE_FILE" ]; then
    install -m 644 "$LICENSE_FILE" "$LIB_DIR/LICENSE"
fi
if [ -f "$NOTICES_FILE" ]; then
    install -m 644 "$NOTICES_FILE" "$LIB_DIR/THIRD_PARTY_NOTICES.md"
fi
chmod +x "$LIB_DIR/lyra"

# Launcher symlinks: Linux resolves /proc/self/exe into $LIB_DIR so sibling
# dependencies such as libhybris-core.so resolve automatically. `lyra` typed in a
# terminal opens the terminal player; the app menu starts `lyra-desktop`.
ln -sfn "../lib/lyra/lyra" "$BIN_DIR/lyra-desktop"
if [ -x "$LIB_DIR/lyra-cli" ]; then
    ln -sfn "../lib/lyra/lyra-cli" "$BIN_DIR/lyra"
    ln -sfn "../lib/lyra/lyra-cli" "$BIN_DIR/lyra-cli"
else
    ln -sfn "../lib/lyra/lyra" "$BIN_DIR/lyra"
fi

# An older install may have put its launcher under <prefix>/share.
remove_legacy_data_assets

# The desktop session and portal may not have the user's shell PATH. Quote
# the absolute launcher for Exec, then escape backslashes for the key file.
launcher="$(cd "$BIN_DIR" && pwd)/lyra-desktop"
if [[ "$launcher" == *[=%]* || "$launcher" == *[$'\r\n']* ]]; then
    echo "note: unusual prefix, using PATH to find lyra-desktop in the desktop session" >&2
    install -m 644 "$PKG_DIR/lyra.desktop" "$APPS_DIR/lyra.desktop"
else
    quoted="$(printf '%s' "$launcher" | sed 's/["`$\\]/\\&/g; s/\\/\\\\/g')"
    while IFS= read -r line; do
        if [[ "$line" == Exec=* ]]; then
            printf 'Exec="%s" %%U\n' "$quoted"
        else
            printf '%s\n' "$line"
        fi
    done < "$PKG_DIR/lyra.desktop" | install -m 644 /dev/stdin "$APPS_DIR/lyra.desktop"
fi

# Hicolor icons (scalable SVG + 64/128/256/512 PNGs)
install -m 644 "$PKG_DIR/lyra.svg" "$ICON_THEME_DIR/scalable/apps/lyra.svg"
warned_png=0
for sz in "${ICON_SIZES[@]}"; do
    dest_dir="$ICON_THEME_DIR/${sz}x${sz}/apps"
    prebuilt="$PKG_DIR/icons/hicolor/${sz}x${sz}/apps/lyra.png"
    mkdir -p "$dest_dir"
    if [ -f "$prebuilt" ]; then
        install -m 644 "$prebuilt" "$dest_dir/lyra.png"
    elif render_png "$PKG_DIR/lyra.svg" "$sz" "$dest_dir/lyra.png"; then
        chmod 644 "$dest_dir/lyra.png"
    else
        rmdir "$dest_dir" 2>/dev/null || true
        rmdir "$ICON_THEME_DIR/${sz}x${sz}" 2>/dev/null || true
        if [ "$warned_png" -eq 0 ]; then
            echo "note: neither rsvg-convert nor ImageMagick found; skipped PNG icon renders (SVG icon installed)." >&2
            warned_png=1
        fi
    fi
done

if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$APPS_DIR" 2>/dev/null || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -f -t "$ICON_THEME_DIR" 2>/dev/null || true
fi

echo ""
echo "Lyra installed to $LIB_DIR"
echo "  Window   : $BIN_DIR/lyra-desktop"
if [ -L "$BIN_DIR/lyra-cli" ]; then
    echo "  Terminal : $BIN_DIR/lyra (also lyra-cli)"
fi
echo "  Desktop  : $APPS_DIR/lyra.desktop"
echo "  Icons    : $ICON_THEME_DIR"

case ":${XDG_DATA_HOME:-$HOME/.local/share}:${XDG_DATA_DIRS:-/usr/local/share:/usr/share}:" in
    *":${DATA_DIR%/}:"*|*":${DATA_DIR%/}/:"*) ;;
    *) echo "Note: add $DATA_DIR to XDG_DATA_DIRS in your desktop session so it can find Lyra." ;;
esac

case ":${PATH:-}:" in
    *":$BIN_DIR:"*) ;;
    *)
        echo ""
        echo "Note: $BIN_DIR is not on your PATH. Add this to ~/.bashrc or ~/.zshrc:"
        echo "  export PATH=\"$BIN_DIR:\$PATH\""
        ;;
esac

if [ -x "$LIB_DIR/fetch-fairplay-libs.sh" ]; then
    echo ""
    echo "Lossless (ALAC) playback requires Apple's FairPlay libraries (not redistributed)."
    echo "Fetch them into ~/.config/lyra/fairplay/rootfs/system/lib64 with:"
    echo "  $LIB_DIR/fetch-fairplay-libs.sh"
fi
