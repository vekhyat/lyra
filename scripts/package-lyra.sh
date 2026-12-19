#!/usr/bin/env bash
# package-lyra.sh — package a built dist/lyra/ tree into release artifacts:
#   - dist/Lyra-<version>-<arch>.tar.gz   (contains lyra/ with install.sh)
#   - dist/Lyra-<version>-<arch>.AppImage (portable AppImage with static type2 runtime)
#
# Usage:
#   scripts/package-lyra.sh [--appimage] [--tar] [--src DIR] [--out DIR] [--cache-dir DIR]
#
# Defaults to building both formats when neither --appimage nor --tar is passed.
# Version is read from the root Cargo.toml [workspace.package] version.

set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
ARCH="$(uname -m)"
SRC_DIR="$REPO/dist/lyra"
OUT_DIR="$REPO/dist"
CACHE_DIR="${XDG_CACHE_HOME:-$HOME/.cache}/lyra-packaging"
BUILD_TAR=0
BUILD_APPIMAGE=0

# Pinned AppImage tooling (verified by SHA-256 before use).
APPIMAGETOOL_URL="https://github.com/AppImage/appimagetool/releases/download/1.9.1/appimagetool-x86_64.AppImage"
APPIMAGETOOL_SHA256="ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0"
RUNTIME_URL="https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-x86_64"
RUNTIME_SHA256="2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d"

ICON_SIZES=(64 128 256 512)

die() {
    echo "error: $*" >&2
    exit 1
}

usage() {
    sed -n '2,10p' "$0" | sed 's/^# \{0,1\}//'
}

while [ $# -gt 0 ]; do
    case "$1" in
        --tar)
            BUILD_TAR=1
            shift
            ;;
        --appimage)
            BUILD_APPIMAGE=1
            shift
            ;;
        --src)
            [ $# -ge 2 ] || die "--src requires a directory argument"
            SRC_DIR="$2"
            shift 2
            ;;
        --src=*)
            SRC_DIR="${1#--src=}"
            shift
            ;;
        --out)
            [ $# -ge 2 ] || die "--out requires a directory argument"
            OUT_DIR="$2"
            shift 2
            ;;
        --out=*)
            OUT_DIR="${1#--out=}"
            shift
            ;;
        --cache-dir)
            [ $# -ge 2 ] || die "--cache-dir requires a directory argument"
            CACHE_DIR="$2"
            shift 2
            ;;
        --cache-dir=*)
            CACHE_DIR="${1#--cache-dir=}"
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

if [ "$BUILD_TAR" -eq 0 ] && [ "$BUILD_APPIMAGE" -eq 0 ]; then
    BUILD_TAR=1
    BUILD_APPIMAGE=1
fi

# ── 1. Read version from Cargo.toml [workspace.package] ──────────────────────
read_workspace_version() {
    awk '
        /^\[workspace\.package\]/ { in_sec = 1; next }
        /^\[/ { if (in_sec) exit }
        in_sec && /^[[:space:]]*version[[:space:]]*=/ {
            line = $0
            sub(/^[^"]*"/, "", line)
            sub(/".*$/, "", line)
            print line
            exit
        }
    ' "$REPO/Cargo.toml"
}

VERSION="$(read_workspace_version)"
[ -n "$VERSION" ] || die "could not read [workspace.package] version from $REPO/Cargo.toml"

# ── 2. Validate inputs & guard against FairPlay redistribution ───────────────
[ -d "$SRC_DIR" ] || die "source payload directory not found: $SRC_DIR (run 'make build' first)"
SRC_DIR="$(cd "$SRC_DIR" && pwd)"

for req in lyra libhybris-core.so NOTICE.libhybris; do
    [ -f "$SRC_DIR/$req" ] || die "missing required payload file: $SRC_DIR/$req"
done

DESKTOP_SRC="$REPO/packaging/lyra.desktop"
SVG_SRC="$REPO/packaging/lyra.svg"
INSTALL_SRC="$REPO/scripts/install-lyra.sh"
FETCH_SRC="$REPO/scripts/fetch-fairplay-libs.sh"
LOCK_SRC="$REPO/android/fairplay-libs.lock"
if [ "$ARCH" = "aarch64" ] && [ -f "$REPO/android/fairplay-libs-aarch64.lock" ]; then
    LOCK_SRC="$REPO/android/fairplay-libs-aarch64.lock"
fi

for f in "$DESKTOP_SRC" "$SVG_SRC" "$INSTALL_SRC" "$LOCK_SRC"; do
    [ -f "$f" ] || die "missing required file: $f"
done

if command -v desktop-file-validate >/dev/null 2>&1; then
    desktop-file-validate "$DESKTOP_SRC"
fi

# Apple's FairPlay libraries and user DRM session files must never be packaged.
check_no_fairplay() {
    local root="$1"
    if [ -e "$root/rootfs" ]; then
        die "refusing to package '$root/rootfs' (Apple FairPlay libraries must not be redistributed)"
    fi
    local fp_name found
    while IFS= read -r fp_name; do
        [ -n "$fp_name" ] || continue
        found="$(find "$root" -name "$fp_name" -print -quit 2>/dev/null || true)"
        if [ -n "$found" ]; then
            die "refusing to package proprietary FairPlay library found at: $found"
        fi
    done < <(awk '/^[0-9a-f]{64}[[:space:]]+/ { print $2 }' "$LOCK_SRC")

    for secret in MUSIC_TOKEN STOREFRONT_ID adi.pb fsi.pdat IC-Info.sids; do
        found="$(find "$root" -name "$secret" -print -quit 2>/dev/null || true)"
        if [ -n "$found" ]; then
            die "refusing to package DRM session credential file: $found"
        fi
    done
}

check_no_fairplay "$SRC_DIR"

# ── 3. Render PNG icons (64/128/256/512) ─────────────────────────────────────
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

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
        die "need rsvg-convert (librsvg2-bin) or ImageMagick (magick/convert) to render PNG icons"
    fi
}

ICON_STAGE="$WORK/icons/hicolor"
echo "==> Rendering PNG icons (${ICON_SIZES[*]}) from packaging/lyra.svg..."
for sz in "${ICON_SIZES[@]}"; do
    mkdir -p "$ICON_STAGE/${sz}x${sz}/apps"
    render_png "$SVG_SRC" "$sz" "$ICON_STAGE/${sz}x${sz}/apps/lyra.png"
done

mkdir -p "$OUT_DIR"
OUT_DIR="$(cd "$OUT_DIR" && pwd)"

# Project-built libandroid/libOpenSLES/libdl. The helper copies these from
# android-stubs next to itself and must not need a compiler in installed layouts.
stage_android_stubs() {
    local dest="$1"
    local src=""
    if [ -d "$SRC_DIR/android-stubs" ]; then
        src="$SRC_DIR/android-stubs"
    elif [ -d "$REPO/android/stubs/out" ]; then
        src="$REPO/android/stubs/out"
    else
        die "missing Android stubs (looked in $SRC_DIR/android-stubs and $REPO/android/stubs/out)"
    fi
    mkdir -p "$dest/android-stubs"
    local stub
    for stub in libandroid.so libOpenSLES.so libdl.so; do
        [ -f "$src/$stub" ] || die "missing project-built stub: $src/$stub"
        install -m 644 "$src/$stub" "$dest/android-stubs/$stub"
    done
}

copy_runtime_payload() {
    local dest="$1"
    mkdir -p "$dest"
    for item in lyra libhybris-core.so NOTICE.libhybris; do
        cp -a "$SRC_DIR/$item" "$dest/"
    done
    if [ -d "$SRC_DIR/hybris-linker" ]; then
        cp -a "$SRC_DIR/hybris-linker" "$dest/"
    fi
    if [ -f "$FETCH_SRC" ]; then
        install -m 755 "$FETCH_SRC" "$dest/fetch-fairplay-libs.sh"
    fi
    # Beside the helper: it looks for ./android-stubs when not run from a source tree.
    stage_android_stubs "$dest"
    install -m 644 "$LOCK_SRC" "$dest/fairplay-libs.lock"
    if [ -f "$REPO/LICENSE" ]; then
        install -m 644 "$REPO/LICENSE" "$dest/LICENSE"
    fi
    if [ -f "$REPO/THIRD_PARTY_NOTICES.md" ]; then
        install -m 644 "$REPO/THIRD_PARTY_NOTICES.md" "$dest/THIRD_PARTY_NOTICES.md"
    fi
    chmod +x "$dest/lyra"
}

# ── 4. Build release tarball ─────────────────────────────────────────────────
TAR_OUT=""
if [ "$BUILD_TAR" -eq 1 ]; then
    TAR_OUT="$OUT_DIR/Lyra-${VERSION}-${ARCH}.tar.gz"
    TAR_ROOT="$WORK/tar/lyra"
    echo "==> Building tarball → $TAR_OUT ..."

    copy_runtime_payload "$TAR_ROOT"
    install -m 755 "$INSTALL_SRC" "$TAR_ROOT/install.sh"
    mkdir -p "$TAR_ROOT/packaging/icons"
    install -m 644 "$DESKTOP_SRC" "$TAR_ROOT/packaging/lyra.desktop"
    install -m 644 "$SVG_SRC" "$TAR_ROOT/packaging/lyra.svg"
    cp -a "$ICON_STAGE" "$TAR_ROOT/packaging/icons/hicolor"

    check_no_fairplay "$TAR_ROOT"
    tar -czf "$TAR_OUT" -C "$WORK/tar" lyra
fi

# ── 5. Fetch & verify cached AppImage tools ──────────────────────────────────
fetch_verified() {
    local url="$1"
    local sha="$2"
    local dest="$3"

    if [ -f "$dest" ] && echo "$sha  $dest" | sha256sum -c --status 2>/dev/null; then
        return 0
    fi

    mkdir -p "$(dirname "$dest")"
    local tmp="${dest}.part.$$"
    echo "    downloading $(basename "$dest") ..."
    if command -v curl >/dev/null 2>&1; then
        curl --proto '=https' --tlsv1.2 -fsSL --retry 3 -o "$tmp" "$url"
    elif command -v wget >/dev/null 2>&1; then
        wget -q --https-only --tries=3 -O "$tmp" "$url"
    else
        rm -f "$tmp"
        die "need curl or wget to download $(basename "$dest")"
    fi

    if ! echo "$sha  $tmp" | sha256sum -c --status; then
        rm -f "$tmp"
        die "SHA-256 verification failed for $url"
    fi
    mv -f "$tmp" "$dest"
}

# ── 6. Build AppImage ────────────────────────────────────────────────────────
APPIMAGE_OUT=""
if [ "$BUILD_APPIMAGE" -eq 1 ]; then
    APPIMAGE_OUT="$OUT_DIR/Lyra-${VERSION}-${ARCH}.AppImage"
    APPDIR="$WORK/Lyra.AppDir"
    echo "==> Building AppImage → $APPIMAGE_OUT ..."

    APPIMAGETOOL_BIN=""
    APPIMAGETOOL_IS_APPIMAGE=0
    if [ -n "${APPIMAGETOOL:-}" ]; then
        [ -x "$APPIMAGETOOL" ] || die "APPIMAGETOOL=$APPIMAGETOOL is not executable"
        APPIMAGETOOL_BIN="$APPIMAGETOOL"
    elif command -v appimagetool >/dev/null 2>&1; then
        APPIMAGETOOL_BIN="$(command -v appimagetool)"
    elif [ "$ARCH" = "x86_64" ]; then
        APPIMAGETOOL_BIN="$CACHE_DIR/appimagetool-x86_64.AppImage"
        fetch_verified "$APPIMAGETOOL_URL" "$APPIMAGETOOL_SHA256" "$APPIMAGETOOL_BIN"
        chmod +x "$APPIMAGETOOL_BIN"
        APPIMAGETOOL_IS_APPIMAGE=1
    else
        die "AppImage packaging on $ARCH requires APPIMAGETOOL in PATH or env (or pass --tar)"
    fi

    if [ -n "${RUNTIME_FILE:-}" ]; then
        [ -f "$RUNTIME_FILE" ] || die "RUNTIME_FILE=$RUNTIME_FILE does not exist"
    elif [ "$ARCH" = "x86_64" ]; then
        RUNTIME_FILE="$CACHE_DIR/runtime-x86_64"
        fetch_verified "$RUNTIME_URL" "$RUNTIME_SHA256" "$RUNTIME_FILE"
    else
        die "AppImage packaging on $ARCH requires RUNTIME_FILE pointing to type2 runtime-$ARCH (or pass --tar)"
    fi

    copy_runtime_payload "$APPDIR/usr/lib/lyra"

    mkdir -p "$APPDIR/usr/bin" "$APPDIR/usr/share/applications" "$APPDIR/usr/share/icons/hicolor/scalable/apps"
    ln -sfn "../lib/lyra/lyra" "$APPDIR/usr/bin/lyra"

    install -m 644 "$DESKTOP_SRC" "$APPDIR/lyra.desktop"
    install -m 644 "$DESKTOP_SRC" "$APPDIR/usr/share/applications/lyra.desktop"
    install -m 644 "$ICON_STAGE/256x256/apps/lyra.png" "$APPDIR/lyra.png"
    ln -sfn "lyra.png" "$APPDIR/.DirIcon"

    install -m 644 "$SVG_SRC" "$APPDIR/usr/share/icons/hicolor/scalable/apps/lyra.svg"
    for sz in "${ICON_SIZES[@]}"; do
        mkdir -p "$APPDIR/usr/share/icons/hicolor/${sz}x${sz}/apps"
        install -m 644 "$ICON_STAGE/${sz}x${sz}/apps/lyra.png" \
            "$APPDIR/usr/share/icons/hicolor/${sz}x${sz}/apps/lyra.png"
    done

    cat > "$APPDIR/AppRun" <<'EOF'
#!/bin/sh
set -eu

SELF="$0"
if command -v readlink >/dev/null 2>&1; then
    RESOLVED="$(readlink -f "$SELF" 2>/dev/null || true)"
    if [ -n "$RESOLVED" ]; then
        SELF="$RESOLVED"
    fi
fi
HERE="$(CDPATH='' cd -- "$(dirname -- "$SELF")" && pwd)"
LYRA_DIR="$HERE/usr/lib/lyra"

export LD_LIBRARY_PATH="$LYRA_DIR${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
export PATH="$LYRA_DIR${PATH:+:$PATH}"

exec "$LYRA_DIR/lyra" "$@"
EOF
    chmod 755 "$APPDIR/AppRun"

    check_no_fairplay "$APPDIR"

    TOOL_ARGS=(--no-appstream --runtime-file "$RUNTIME_FILE")
    if [ "$APPIMAGETOOL_IS_APPIMAGE" -eq 1 ]; then
        TOOL_ARGS=(--appimage-extract-and-run "${TOOL_ARGS[@]}")
    fi
    ARCH="$ARCH" "$APPIMAGETOOL_BIN" "${TOOL_ARGS[@]}" "$APPDIR" "$APPIMAGE_OUT"
    chmod +x "$APPIMAGE_OUT"
fi

# ── 7. Summary ───────────────────────────────────────────────────────────────
echo ""
echo "==> Packaging complete (Lyra $VERSION):"
if [ -n "$TAR_OUT" ]; then
    ls -lh "$TAR_OUT"
fi
if [ -n "$APPIMAGE_OUT" ]; then
    ls -lh "$APPIMAGE_OUT"
fi
