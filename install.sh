#!/usr/bin/env bash
# install.sh - one-line installer and uninstaller for Lirel on Linux (x86_64).
#
# Install latest release into ~/.local (adds Lirel to your application menu):
#   curl -fsSL https://raw.githubusercontent.com/vekhyat/lirel/main/install.sh | bash
#
# Options:
#   --prefix DIR     Install prefix (default: ~/.local)
#   --version TAG    Install a specific release tag (e.g. v0.1.0)
#   --uninstall      Uninstall Lirel (keeps ~/.config/lyra untouched)
#   -h, --help       Show this help

set -euo pipefail

REPO="vekhyat/lirel"
PREFIX="${HOME}/.local"
VERSION=""
UNINSTALL=0

die() {
    echo "error: $*" >&2
    exit 1
}

usage() {
    cat <<'EOF'
install.sh - one-line installer and uninstaller for Lirel on Linux (x86_64).

Install latest release into ~/.local (adds Lirel to your application menu):
  curl -fsSL https://raw.githubusercontent.com/vekhyat/lirel/main/install.sh | bash

Options:
  --prefix DIR     Install prefix (default: ~/.local)
  --version TAG    Install a specific release tag (e.g. v0.1.0)
  --uninstall      Uninstall Lirel (keeps ~/.config/lyra untouched)
  -h, --help       Show this help
EOF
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
            [ -n "$2" ] || die "--version cannot be empty"
            VERSION="$2"
            shift 2
            ;;
        --version=*)
            VERSION="${1#--version=}"
            [ -n "$VERSION" ] || die "--version cannot be empty"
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

# Lirel's launchers are links into the lib/lyra beside them. Anything else under these names
# belongs to someone else, or to a Lirel in another prefix.
is_lyra_launcher() {
    [ -L "$1" ] && [[ "$(readlink -- "$1")" == ../lib/lyra/* ]]
}

if [ "$UNINSTALL" -eq 1 ]; then
    echo "Uninstalling Lirel from $PREFIX ..."
    rm -rf -- "$PREFIX/lib/lyra"
    for name in lirel lirel-desktop lyra lyra-cli lyra-desktop; do
        if is_lyra_launcher "$PREFIX/bin/$name"; then
            rm -f -- "$PREFIX/bin/$name"
        fi
    done
    # Older installs used <prefix>/share even when XDG_DATA_HOME was set.
    for data in "$DATA_DIR" "$PREFIX/share"; do
        rm -f -- "$data/applications/lyra.desktop"
        rm -f -- "$data/icons/hicolor/scalable/apps/lyra.svg"
        for sz in 64 128 256 512; do
            rm -f -- "$data/icons/hicolor/${sz}x${sz}/apps/lyra.png"
        done
        if command -v update-desktop-database >/dev/null 2>&1 && [ -d "$data/applications" ]; then
            update-desktop-database "$data/applications" 2>/dev/null || true
        fi
        if command -v gtk-update-icon-cache >/dev/null 2>&1 && [ -d "$data/icons/hicolor" ]; then
            gtk-update-icon-cache -f -t "$data/icons/hicolor" 2>/dev/null || true
        fi
    done
    echo "Lirel has been uninstalled from $PREFIX."
    echo "Your settings and session data in ~/.config/lyra were left untouched."
    left="$(du -shc "${XDG_DATA_HOME:-$HOME/.local/share}/lyra" "${XDG_CACHE_HOME:-$HOME/.cache}/lyra" 2>/dev/null | sed '$d' || true)"
    if [ -n "$left" ]; then
        echo "Downloads and cached music are still here. Delete these folders if you don't need them:"
        echo "$left"
    fi
    exit 0
fi

# Verify platform and basic tools
OS="$(uname -s)"
ARCH="$(uname -m)"
[ "$OS" = "Linux" ] || die "Lirel only supports Linux (detected: $OS)."
case "$ARCH" in
    x86_64) ;;
    aarch64|arm64)
        die "Prebuilt Linux ARM64 (aarch64) releases are not published yet. Experimental ARM64 support is currently build-from-source only. See https://github.com/${REPO}/blob/main/android/aarch64/README.md"
        ;;
    *) die "Lirel prebuilt packages currently support x86_64 Linux only (detected: $ARCH)." ;;
esac

for cmd in curl tar sha256sum awk mktemp; do
    command -v "$cmd" >/dev/null 2>&1 || die "'$cmd' is required to install Lirel. Please install it and try again."
done

# Resolve release tag
if [ -z "$VERSION" ]; then
    echo "Checking latest Lirel release..."
    VERSION="$(
        curl --proto '=https' --tlsv1.2 -fsSL \
            -H "Accept: application/vnd.github+json" \
            -- "https://api.github.com/repos/${REPO}/releases/latest" \
        | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' \
        | head -n 1
    )"
    [ -n "$VERSION" ] || die "could not find a published release on https://github.com/${REPO}/releases"
fi

# Strictly validate VERSION to prevent URL, path, or grep/shell injection.
if [[ ! "$VERSION" =~ ^v?[0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z._-]+)?$ ]] || [[ "$VERSION" == *..* ]]; then
    die "invalid release version: ${VERSION}"
fi

case "$VERSION" in
    v*) VER_NUM="${VERSION#v}" ;;
    *)  VER_NUM="$VERSION"; VERSION="v${VERSION}" ;;
esac

BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"

WORK="$(mktemp -d)"
chmod 700 "$WORK"
trap 'rm -rf -- "${WORK:-}"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

echo "Downloading Lirel ${VERSION}..."
curl --proto '=https' --tlsv1.2 -fsSL \
    -o "$WORK/SHA256SUMS" -- "${BASE_URL}/SHA256SUMS"

# Only try the pre-rename filename if the Lirel entry is absent.
for TARBALL in "Lirel-${VER_NUM}-${ARCH}.tar.gz" "Lyra-${VER_NUM}-${ARCH}.tar.gz"; do
    EXPECTED_HASH="$(
        awk -v target="$TARBALL" '
            {
                name = (NF == 1 ? $1 : $2)
                sub(/^\*/, "", name)
                if (name != target) next
                if (found++ || NF != 2 || length($1) != 64 || $1 !~ /^[0-9a-fA-F]+$/) exit 1
                print tolower($1)
            }
        ' "$WORK/SHA256SUMS"
    )" || die "invalid or duplicate SHA-256 for ${TARBALL}"
    [ -z "$EXPECTED_HASH" ] || break
done
[ -n "$EXPECTED_HASH" ] || die "SHA256SUMS does not list a tarball for ${VERSION} (${ARCH})"

curl --proto '=https' --tlsv1.2 -fSL --progress-bar \
    -o "$WORK/$TARBALL" -- "${BASE_URL}/${TARBALL}"

echo "Verifying download integrity (SHA-256)..."
(cd "$WORK" && printf '%s  %s\n' "$EXPECTED_HASH" "$TARBALL" | sha256sum -c --strict - >/dev/null) \
    || die "checksum verification failed for ${TARBALL}"

echo "Verifying archive entries..."
if tar -tzf "$WORK/$TARBALL" | grep -Eq '(^/|(^|/)\.\.(/|$))'; then
    die "archive contains unsafe paths"
fi
if tar -tvzf "$WORK/$TARBALL" | grep -Eq '^[^-d]'; then
    die "archive contains unsupported entry types (links or device nodes)"
fi

echo "Extracting and installing..."
UNPACK="$WORK/unpack"
mkdir -p "$UNPACK"
tar -xzf "$WORK/$TARBALL" -C "$UNPACK" --no-same-owner
[[ -f "$UNPACK/lyra/install.sh" && ! -L "$UNPACK/lyra/install.sh" && -x "$UNPACK/lyra/install.sh" ]] \
    || die "unexpected archive layout (missing executable lyra/install.sh)"
bash -- "$UNPACK/lyra/install.sh" --prefix "$PREFIX"

echo ""
# Versions before 0.8 have only the old command.
command=lirel
[ -x "$PREFIX/bin/lirel" ] || command=lyra
echo "Done! Open Lirel from your application menu (or run '$command' in a terminal)."
echo "On first launch, Lirel will automatically download the required playback libraries."
