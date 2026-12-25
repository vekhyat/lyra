#!/usr/bin/env bash
# Builds Lyra for Windows and packs it into dist/ as a portable zip and an installer.
# Run it in Git Bash on Windows, with Rust's MSVC toolchain, 7-Zip and Inno Setup 6.
set -euo pipefail
cd "$(dirname "$0")/.."

version=$(sed -n '/^\[workspace\.package\]/,/^\[/s/^version *= *"\(.*\)"/\1/p' Cargo.toml)
name="Lyra-$version-x86_64-windows"
out="dist/$name"

# The C runtime goes into the executable: Windows does not come with it.
RUSTFLAGS="-C target-feature=+crt-static" cargo build --release --locked -p lyra-app -p lyra-cli \
    --target x86_64-pc-windows-msvc

rm -rf "$out" "$out.zip"
mkdir -p "$out"
cp target/x86_64-pc-windows-msvc/release/{lyra,lyra-cli}.exe packaging/windows/lyra.ico \
    LICENSE THIRD_PARTY_NOTICES.md "$out/"

(cd dist && 7z a -tzip -mx=9 "$name.zip" "$name" > /dev/null)
iscc=$(command -v iscc || echo "/c/Program Files (x86)/Inno Setup 6/ISCC.exe")
# MSYS would take the options for paths.
MSYS2_ARG_CONV_EXCL='*' "$iscc" /Qp "/DVersion=$version" "/DSource=$(cygpath -w "$PWD/$out")" \
    "/O$(cygpath -w "$PWD/dist")" "$(cygpath -w "$PWD/packaging/windows/lyra.iss")"
ls -l dist
