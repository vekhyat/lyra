#!/usr/bin/env bash
# install.sh — one-line installer and uninstaller for Lyra on Linux (x86_64 and aarch64).
#
# Install latest release into ~/.local (adds Lyra to your application menu):
#   curl -fsSL https://raw.githubusercontent.com/vekhyat/lyra/main/install.sh | bash
#
# Options:
#   --prefix DIR     Install prefix (default: ~/.local)
#   --version TAG    Install a specific release tag (e.g. v0.1.0)
#   --uninstall      Uninstall Lyra (keeps ~/.config/lyra untouched)
#   -h, --help       Show this help

set -euo pipefail

REPO="vekhyat/lyra"
PREFIX="${HOME}/.local"
VERSION=""
UNINSTALL=0

die() {
    echo "error: $*" >&2
    exit 1
}

usage() {
    sed -n '2,12p' "$0" | sed 's/^# \{0,1\}//'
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
        --version)
            [ $# -ge 2 ] || die "--version requires a tag argument (e.g. v0.1.0)"
            VERSION="$2"
            shift 2
            ;;
        --version=*)
            VERSION="${1#--version=}"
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
if [ "$PREFIX" != "/" ]; then
    PREFIX="${PREFIX%/}"
fi

# Respect the XDG data home for user installs. Other prefixes own their share tree.
DATA_DIR="$PREFIX/share"
if [[ "$PREFIX" == "$HOME/.local" && ${XDG_DATA_HOME:-} == /* ]]; then
    DATA_DIR="$XDG_DATA_HOME"
fi

if [ "$UNINSTALL" -eq 1 ]; then
    echo "Uninstalling Lyra from $PREFIX ..."
    rm -rf "$PREFIX/lib/lyra"
    rm -f "$PREFIX/bin/lyra"
    # Older installs used <prefix>/share even when XDG_DATA_HOME was set.
    for data in "$DATA_DIR" "$PREFIX/share"; do
        rm -f "$data/applications/lyra.desktop"
        rm -f "$data/icons/hicolor/scalable/apps/lyra.svg"
        for sz in 64 128 256 512; do
            rm -f "$data/icons/hicolor/${sz}x${sz}/apps/lyra.png"
        done
        if command -v update-desktop-database >/dev/null 2>&1 && [ -d "$data/applications" ]; then
            update-desktop-database "$data/applications" 2>/dev/null || true
        fi
        if command -v gtk-update-icon-cache >/dev/null 2>&1 && [ -d "$data/icons/hicolor" ]; then
            gtk-update-icon-cache -f -t "$data/icons/hicolor" 2>/dev/null || true
        fi
    done
    echo "Lyra has been uninstalled from $PREFIX."
    echo "Your settings and session data in ~/.config/lyra were left untouched."
    exit 0
fi

# Verify platform and basic tools
OS="$(uname -s)"
ARCH="$(uname -m)"
[ "$OS" = "Linux" ] || die "Lyra only supports Linux (detected: $OS)."
case "$ARCH" in
    x86_64|aarch64) ;;
    *) die "Lyra prebuilt packages currently support x86_64 and aarch64 (detected: $ARCH)." ;;
esac

for cmd in curl tar sha256sum; do
    command -v "$cmd" >/dev/null 2>&1 || die "'$cmd' is required to install Lyra. Please install it and try again."
done

# Resolve release tag
if [ -z "$VERSION" ]; then
    echo "Checking latest Lyra release..."
    VERSION="$(
        curl --proto '=https' --tlsv1.2 -fsSL \
            -H "Accept: application/vnd.github+json" \
            "https://api.github.com/repos/${REPO}/releases/latest" \
        | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' \
        | head -n 1
    )"
    [ -n "$VERSION" ] || die "could not find a published release on https://github.com/${REPO}/releases"
fi

case "$VERSION" in
    v*) VER_NUM="${VERSION#v}" ;;
    *)  VER_NUM="$VERSION"; VERSION="v${VERSION}" ;;
esac

TARBALL="Lyra-${VER_NUM}-${ARCH}.tar.gz"
BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

echo "Downloading Lyra ${VERSION}..."
curl --proto '=https' --tlsv1.2 -fSL --progress-bar \
    -o "$WORK/$TARBALL" "${BASE_URL}/${TARBALL}"
curl --proto '=https' --tlsv1.2 -fsSL \
    -o "$WORK/SHA256SUMS" "${BASE_URL}/SHA256SUMS"

echo "Verifying download integrity (SHA-256)..."
EXPECTED_LINE="$(grep -F "  ${TARBALL}" "$WORK/SHA256SUMS" | head -n 1 || true)"
[ -n "$EXPECTED_LINE" ] || die "SHA256SUMS does not list ${TARBALL}"
(cd "$WORK" && printf '%s\n' "$EXPECTED_LINE" | sha256sum -c - >/dev/null) \
    || die "checksum verification failed for ${TARBALL}"

echo "Extracting and installing..."
tar -xzf "$WORK/$TARBALL" -C "$WORK"
[ -x "$WORK/lyra/install.sh" ] || die "unexpected archive layout (missing lyra/install.sh)"
bash "$WORK/lyra/install.sh" --prefix "$PREFIX"

echo ""
echo "Done! Open Lyra from your application menu (or run 'lyra' in a terminal)."
echo "On first launch, Lyra will automatically download the required playback libraries."
