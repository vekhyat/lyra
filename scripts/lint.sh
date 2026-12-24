#!/bin/sh
# The checks CI runs: C formatting, rustfmt, clippy, shell syntax and the linker binaries.
#   scripts/lint.sh         check only
#   scripts/lint.sh --fix   format the C and Rust sources first
set -u
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root" || exit 1
c_sources="crates/lyra-fairplay/src/android/guard.c android/stubs/stub.c"
fix=false
[ "${1:-}" = --fix ] && fix=true
status=0
check() { "$@" || status=1; }
section() { printf '\n== %s\n' "$1"; }

section "C formatting"
if command -v clang-format >/dev/null 2>&1; then
    # shellcheck disable=SC2086
    $fix && clang-format -i $c_sources
    # shellcheck disable=SC2086
    check clang-format --dry-run --Werror $c_sources
else
    echo "clang-format is not installed"
    status=1
fi

section "Rust"
$fix && cargo fmt --all
check cargo fmt --all --check
check cargo clippy --workspace --all-targets -- -D warnings

section "Shell syntax"
for f in install.sh scripts/*.sh android/*.sh; do
    case "$(head -n 1 "$f")" in
        *bash*) check bash -n "$f" ;;
        *) check sh -n "$f" ;;
    esac
done

section "Android linker runs on older processors"
check bash scripts/check-cpu.sh android

if [ "$status" = 0 ]; then echo; echo "All checks passed."; else echo; echo "Some checks failed."; fi
exit "$status"
