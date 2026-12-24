#!/usr/bin/env bash
# Fails when an x86-64 library under DIR was compiled for newer processors only (AVX, BMI2):
# loading it on an older one ends Lyra with "Illegal instruction". For the C and C++ files Lyra
# ships, which never choose instructions at run time. The Rust binaries do, so they would fail.
#
# Usage: scripts/check-cpu.sh DIR
set -euo pipefail

dir="${1:?usage: check-cpu.sh DIR}"
command -v objdump >/dev/null || { echo "check-cpu: objdump (binutils) is required" >&2; exit 2; }

checked=0
bad=0
while IFS= read -r -d '' f; do
    objdump -f "$f" 2>/dev/null | grep -q 'elf64-x86-64' || continue
    checked=$((checked + 1))
    n="$(objdump -d --no-show-raw-insn "$f" |
        grep -cE '%[yz]mm|\s(v[a-z0-9]+ .*%xmm|(sar|shl|shr|ror)x|andn|bextr|bls(i|r|msk)|mulx|pdep|pext)' || true)"
    if [ "$n" -gt 0 ]; then
        echo "FAIL ${f#"$dir"/}: $n instructions need a newer processor (build it with -march=x86-64)"
        bad=$((bad + 1))
    fi
done < <(find "$dir" -type f -name '*.so' -print0)

echo "check-cpu: $checked x86-64 libraries, $bad need a newer processor"
[ "$checked" -gt 0 ] && [ "$bad" -eq 0 ]
