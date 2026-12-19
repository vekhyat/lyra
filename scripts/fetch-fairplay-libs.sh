#!/bin/sh
# Installs Apple's Android FairPlay libraries, which lossless (ALAC) playback needs and
# Lyra may not redistribute, plus the three Android stubs they link against.
#
# Usage: fetch-fairplay-libs.sh [--dest DIR] [--lock FILE] [--stubs DIR] [--quiet]
#
#   --dest   install directory
#            (default ${XDG_CONFIG_HOME:-~/.config}/lyra/fairplay/rootfs/system/lib64)
#   --lock   pinned sources and SHA-256 sums (default: android/fairplay-libs.lock in a
#            checkout, else fairplay-libs.lock beside this script)
#   --stubs  directory with libandroid.so, libOpenSLES.so and libdl.so
#            (default: android/stubs/out in a checkout, else android-stubs beside this script)
#
# Each library is downloaded from the first source whose copy matches its pinned sum.
# Libraries already in place and matching are left alone. Exits 0 when all are ready.
set -u

self_dir=$(cd "$(dirname "$0")" && pwd)
dest="${XDG_CONFIG_HOME:-$HOME/.config}/lyra/fairplay/rootfs/system/lib64"
lock=""
stubs=""
quiet=false
limit=67108864 # bytes per file; the largest library is about 14 MiB

usage() { sed -n '2,15p' "$0" | sed 's/^# \{0,1\}//'; }
while [ $# -gt 0 ]; do
    case "$1" in
        --dest) dest="$2"; shift 2 ;;
        --lock) lock="$2"; shift 2 ;;
        --stubs) stubs="$2"; shift 2 ;;
        --quiet) quiet=true; shift ;;
        -h | --help) usage; exit 0 ;;
        *) echo "fetch-fairplay-libs: unknown option $1" >&2; exit 2 ;;
    esac
done

note() { $quiet || echo "$*"; }
fail() { echo "fetch-fairplay-libs: $*" >&2; }

first_existing() { # first argument that exists, else the last one
    for p in "$@"; do last=$p; [ -e "$p" ] && { echo "$p"; return; }; done
    echo "$last"
}
arch=$(uname -m 2>/dev/null || echo x86_64)
if [ "$arch" = "aarch64" ]; then
    [ -n "$lock" ] || lock=$(first_existing "$self_dir/../android/fairplay-libs-aarch64.lock" "$self_dir/fairplay-libs.lock")
else
    [ -n "$lock" ] || lock=$(first_existing "$self_dir/../android/fairplay-libs.lock" "$self_dir/fairplay-libs.lock")
fi
[ -n "$stubs" ] || stubs=$(first_existing "$self_dir/../android/stubs/out" "$self_dir/android-stubs")
[ -r "$lock" ] || { fail "cannot read $lock"; exit 1; }

sum_of() { sha256sum "$1" 2>/dev/null | cut -d' ' -f1; }
command -v sha256sum >/dev/null 2>&1 || { fail "sha256sum is required"; exit 1; }

download() { # url file
    if command -v curl >/dev/null 2>&1; then
        curl --proto '=https' --tlsv1.2 -fsSL --retry 3 --connect-timeout 20 --max-time 600 \
            --max-filesize "$limit" -o "$2" "$1"
    elif command -v wget >/dev/null 2>&1; then
        wget -q --https-only --tries=3 --timeout=60 -O "$2" "$1" &&
            [ "$(cksum < "$2" | cut -d' ' -f2)" -le "$limit" ]
    else
        fail "curl or wget is required to download $(basename "$2")"
        return 1
    fi
}

mkdir -p "$dest" || { fail "cannot create $dest"; exit 1; }
sources=$(awk '$1 == "source" { print $2 }' "$lock")
libs=$(awk '$1 ~ /^[0-9a-f]{64}$/ && $2 ~ /\.so$/ { print $1 " " $2 }' "$lock")
[ -n "$sources" ] && [ -n "$libs" ] || { fail "$lock lists no sources or libraries"; exit 1; }

missing=""
count=0
fresh=0
while read -r want name; do
    count=$((count + 1))
    [ "$(sum_of "$dest/$name")" = "$want" ] && continue
    tmp="$dest/.$name.download"
    got=false
    for base in $sources; do
        rm -f "$tmp"
        if download "$base/$name" "$tmp" && [ "$(sum_of "$tmp")" = "$want" ]; then
            chmod 644 "$tmp" && mv -f "$tmp" "$dest/$name" && got=true && break
        fi
        fail "$name: $base gave no file matching its pinned sum"
    done
    rm -f "$tmp"
    if $got; then
        fresh=$((fresh + 1))
        note "  $name"
    else
        missing="$missing $name"
    fi
done <<EOF
$libs
EOF

compile_stub() { # name: last resort when no prebuilt stub is shipped
    src="$dest/.stub.c"
    map="$dest/.stub.map"
    echo "char lyra_android_stub;" > "$src"
    echo "LIBC { };" > "$map"
    extra=""
    [ "$1" = libdl.so ] && extra="-Wl,--version-script=$map"
    for c in cc gcc clang; do
        command -v "$c" >/dev/null 2>&1 || continue
        # shellcheck disable=SC2086
        "$c" -shared -fPIC -nostdlib -O2 -Wl,--hash-style=both -Wl,-soname,"$1" $extra \
            -o "$dest/$1" "$src" 2>/dev/null && break
    done
    rm -f "$src" "$map"
    [ -f "$dest/$1" ] && chmod 644 "$dest/$1"
}

for stub in libandroid.so libOpenSLES.so libdl.so; do
    if [ -f "$stubs/$stub" ]; then
        cp -f "$stubs/$stub" "$dest/$stub" && chmod 644 "$dest/$stub"
    elif [ ! -f "$dest/$stub" ] && ! compile_stub "$stub"; then
        fail "$stub is not in $stubs and no C compiler could build it"
        missing="$missing $stub"
    fi
done

if [ -n "$missing" ]; then
    fail "still missing:$missing. Lossless playback stays off; run this script again."
    exit 1
fi
note "FairPlay libraries ready in $dest ($fresh of $count downloaded)"
