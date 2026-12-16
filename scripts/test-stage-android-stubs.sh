#!/usr/bin/env bash
# Stage a fake DRM library, linker and Android stubs through install and
# packaging, then run the lossless helper with no compiler and no downloads.
# Does not fetch proprietary libraries, touch user config, or launch the desktop app.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

STUBS=(libandroid.so libOpenSLES.so libdl.so)
LOCK="$REPO/android/fairplay-libs.lock"

fail() {
    echo "test-stage-android-stubs: $*" >&2
    exit 1
}

payload="$WORK/payload"
mkdir -p "$payload/android-stubs" "$payload/hybris-linker"
for bin in lyra libhybris-core.so NOTICE.libhybris; do
    printf 'fake-payload %s\n' "$bin" > "$payload/$bin"
    chmod 755 "$payload/$bin"
done
printf 'fake hybris linker\n' > "$payload/hybris-linker/q.so"
for stub in "${STUBS[@]}"; do
    printf 'lyra-stub-fixture %s\n' "$stub" > "$payload/android-stubs/$stub"
done

assert_stubs() {
    local dir="$1"
    local stub mode
    for stub in "${STUBS[@]}"; do
        [ -f "$dir/$stub" ] || fail "missing $dir/$stub"
        cmp -s "$payload/android-stubs/$stub" "$dir/$stub" || fail "stub mismatch: $dir/$stub"
        mode="$(stat -c %a "$dir/$stub")"
        [ "$mode" = "644" ] || fail "expected mode 644 on $dir/$stub, got $mode"
    done
}

assert_drm_payload() {
    local dir="$1" path
    for path in libhybris-core.so hybris-linker/q.so; do
        cmp -s "$payload/$path" "$dir/$path" || fail "missing or mismatched $dir/$path"
    done
    assert_stubs "$dir/android-stubs"
}

assert_no_proprietary() {
    local root="$1"
    local name found
    [ ! -e "$root/rootfs" ] || fail "proprietary rootfs staged in $root"
    while IFS= read -r name; do
        [ -n "$name" ] || continue
        found="$(find "$root" -name "$name" -print -quit 2>/dev/null || true)"
        [ -z "$found" ] || fail "proprietary library name staged: $found"
    done < <(awk '/^[0-9a-f]{64}[[:space:]]+/ { print $2 }' "$LOCK")
}

SAFE="$WORK/path"
mkdir -p "$SAFE"
for cmd in dirname sha256sum cut grep sed mkdir chmod cp rm mv awk; do
    ln -sfn "$(command -v "$cmd")" "$SAFE/$cmd"
done
cat > "$SAFE/curl" << 'EOF'
#!/bin/sh
echo "curl invoked unexpectedly: $*" >&2
exit 99
EOF
cp "$SAFE/curl" "$SAFE/wget"
cat > "$SAFE/cc" << 'EOF'
#!/bin/sh
echo "compiler invoked unexpectedly: $0 $*" >&2
exit 97
EOF
cp "$SAFE/cc" "$SAFE/gcc"
cp "$SAFE/cc" "$SAFE/clang"
chmod 755 "$SAFE/curl" "$SAFE/wget" "$SAFE/cc" "$SAFE/gcc" "$SAFE/clang"

run_helper() {
    local helper="$1"
    local label="$2"
    local dest="$WORK/dest-$label"
    local home="$WORK/home-$label"
    local xdg="$WORK/xdg-$label"
    local lockf="$WORK/lock-$label"
    local hash

    [ -x "$helper" ] || fail "$label helper missing: $helper"
    [ "$(basename "$helper")" = "fetch-fairplay-libs.sh" ] || fail "$label helper path changed: $helper"
    mkdir -p "$dest" "$home" "$xdg"
    printf 'already-present\n' > "$dest/placeholder.so"
    hash="$(sha256sum "$dest/placeholder.so" | awk '{print $1}')"
    {
        echo "source https://127.0.0.1/not-used"
        printf '%s  placeholder.so\n' "$hash"
    } > "$lockf"

    # No --stubs: the installed layout must find ./android-stubs itself.
    HOME="$home" XDG_CONFIG_HOME="$xdg" PATH="$SAFE" \
        "$helper" --dest "$dest" --lock "$lockf" --quiet \
        || fail "$label helper failed without a compiler"
    assert_stubs "$dest"
    [ ! -e "$home/.config" ] || fail "$label helper wrote \$HOME/.config"
    [ ! -e "$xdg/lyra" ] || fail "$label helper wrote XDG config"
    "$helper" --help | grep -q -- '--dest' || fail "CLI lost --dest"
    "$helper" --help | grep -q -- '--stubs' || fail "CLI lost --stubs"
    "$helper" --help | grep -q 'android-stubs' || fail "CLI lost android-stubs default"
}

echo "==> install from source checkout with fake payload"
prefix_src="$WORK/prefix-src"
bash "$REPO/scripts/install-lyra.sh" --prefix "$prefix_src" --src "$payload"
[ -x "$prefix_src/lib/lyra/fetch-fairplay-libs.sh" ] || fail "installed helper path changed"
assert_drm_payload "$prefix_src/lib/lyra"
run_helper "$prefix_src/lib/lyra/fetch-fairplay-libs.sh" "install"

echo "==> package tarball and AppImage from fake payload"
out="$WORK/dist"
# Reuse already-verified AppImage tools when present. Copy only; do not write the user cache.
mkdir -p "$WORK/cache"
host_cache="${XDG_CACHE_HOME:-$HOME/.cache}/lyra-packaging"
if [ -d "$host_cache" ]; then
    cp -a "$host_cache/." "$WORK/cache/" 2>/dev/null || true
fi
bash "$REPO/scripts/package-lyra.sh" --tar --appimage \
    --src "$payload" --out "$out" --cache-dir "$WORK/cache"

tar_file="$(echo "$out"/*.tar.gz)"
appimage="$(echo "$out"/*.AppImage)"
[ -f "$tar_file" ] || fail "tarball was not produced"
[ -f "$appimage" ] || fail "AppImage was not produced"

echo "==> install from packaged tarball"
mkdir -p "$WORK/tar-root"
tar -xzf "$tar_file" -C "$WORK/tar-root"
test -x "$WORK/tar-root/lyra/fetch-fairplay-libs.sh" || fail "tarball omitted helper"
assert_no_proprietary "$WORK/tar-root/lyra"
assert_drm_payload "$WORK/tar-root/lyra"
prefix_tar="$WORK/prefix-tar"
bash "$WORK/tar-root/lyra/install.sh" --prefix "$prefix_tar"
assert_drm_payload "$prefix_tar/lib/lyra"
run_helper "$prefix_tar/lib/lyra/fetch-fairplay-libs.sh" "tarball"

echo "==> inspect AppImage without launching it"
extract="$WORK/appimage"
mkdir -p "$extract"
extracted=0
if command -v unsquashfs >/dev/null 2>&1; then
    offset="$(grep -aob 'hsqs' "$appimage" | head -n 1 | cut -d: -f1 || true)"
    if [ -n "$offset" ] && unsquashfs -o "$offset" -d "$extract/squashfs-root" "$appimage" >/dev/null; then
        extracted=1
    fi
fi
if [ "$extracted" -eq 0 ]; then
    # Runtime extract only; does not run AppRun or the desktop app.
    (cd "$extract" && "$appimage" --appimage-extract >/dev/null)
fi
app_lib="$extract/squashfs-root/usr/lib/lyra"
[ -x "$app_lib/fetch-fairplay-libs.sh" ] || fail "AppImage omitted helper"
assert_drm_payload "$app_lib"
assert_no_proprietary "$app_lib"
run_helper "$app_lib/fetch-fairplay-libs.sh" "appimage"

echo "==> uninstall removes stubs and does not touch user data"
fake_home="$WORK/fake-home"
mkdir -p "$fake_home/.config/lyra/fairplay/files"
printf 'do-not-touch\n' > "$fake_home/.config/lyra/fairplay/files/MUSIC_TOKEN"
HOME="$fake_home" bash "$REPO/scripts/install-lyra.sh" --prefix "$prefix_src" --uninstall
[ ! -e "$prefix_src/lib/lyra" ] || fail "uninstall left lib/lyra"
printf 'do-not-touch\n' > "$WORK/canary-expected"
cmp -s "$fake_home/.config/lyra/fairplay/files/MUSIC_TOKEN" "$WORK/canary-expected" \
    || fail "uninstall edited user data"

echo "ok: DRM library, linker and stubs staged through install, tarball, and AppImage; helper ran with no compiler"
