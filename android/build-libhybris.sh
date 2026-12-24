#!/usr/bin/env bash
# Builds libhybris-core.so and hybris-linker/q.so from a pinned libhybris commit into the
# directory Lyra ships them from: android/ on x86_64, android/aarch64/ on aarch64.
# Run it on a machine of that architecture, with git, gcc, g++ and binutils.
#
# Usage: android/build-libhybris.sh [OUT_DIR]
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
commit=7079712a42ea2754adf747e70c6cc75764c8596e

arch="$(uname -m)"
case "$arch" in
    # Some distributions' compilers default to newer processors. Lyra runs on any x86-64.
    x86_64) want=WANT_ARCH_X86_64 out="$here" target=(-march=x86-64 -mtune=generic) tls="" patch="" ;;
    aarch64) want=WANT_ARCH_ARM64 out="$here/aarch64" target=() tls=q/tlsdesc_resolver.S patch="$here/aarch64/libhybris-16k-pages.patch" ;;
    *) echo "error: no libhybris build for $arch" >&2; exit 1 ;;
esac
out="${1:-$out}"
mkdir -p "$out/hybris-linker"
out="$(cd "$out" && pwd)"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
git clone -q --filter=blob:none https://github.com/libhybris/libhybris.git "$work/src"
cd "$work/src"
git checkout -q "$commit"
[ -z "$patch" ] || git apply "$patch"

# The Android headers libhybris expects, reduced to what these two libraries use.
mkdir -p "$work/inc/cutils"
printf '#define %s 1\n' "$want" WANT_LINKER_Q HAS_ANDROID_10_0_0 > "$work/inc/config.h"
printf '#define ANDROID_VERSION_%s\n' 'MAJOR 10' 'MINOR 0' 'PATCH 0' > "$work/inc/android-config.h"
echo 'typedef struct native_handle { int version; int numFds; int numInts; int data[0]; } native_handle_t;' \
    > "$work/inc/cutils/native_handle.h"

common="$PWD/hybris/common"
flags=("${target[@]}" -fPIC -O2 "-ffile-prefix-map=$work/src=libhybris" -D_GNU_SOURCE
    "-I$PWD/hybris/include" "-I$common" "-I$work/inc")

# compile OBJ_DIR FLAGS... -- SOURCES...: one object per source.
compile() {
    local dir="$work/$1" args=() f
    shift
    while [ "$1" != -- ]; do args+=("$1"); shift; done
    shift
    mkdir -p "$dir"
    for f in "$@"; do
        case "$f" in
            *.cpp) g++ -std=gnu++11 "${flags[@]}" "${args[@]}" -c "$common/$f" -o "$dir/$(basename "$f").o" ;;
            *) gcc "${flags[@]}" "${args[@]}" -c "$common/$f" -o "$dir/$(basename "$f").o" ;;
        esac
    done
}

compile core -DWANT_LINKER_Q "-D$want" -DNO_RUNTIME_PROPERTY_CACHE \
    '-DLINKER_PLUGIN_DIR="/usr/lib/libhybris/linker"' -- \
    hooks.c hooks_shm.c strlcpy.c strlcat.c logging.c native_handle.c sysconf.c \
    legacy_properties/properties.c legacy_properties/cache.c dso_handle_counters.cpp
g++ -shared -Wl,-soname,libhybris-core.so "$work"/core/*.o -ldl -lrt -lpthread -lm \
    -o "$work/libhybris-core.so"

compile q "-I$common/q" "-I$common/q/bionic/libc" "-I$common/q/bionic/libc/include" \
    '-DDEFAULT_HYBRIS_LD_LIBRARY_PATH="/system/lib64"' -D_USING_LIBCXX -DTRACE_DEBUG=0 \
    -fno-stack-protector -- \
    q/{hybris_compat,dlfcn,linker_allocator,linker_block_allocator,linker,linker_cfi}.cpp \
    q/linker_{config,dlwarning,gdb_support,globals,logger,main,mapped_file_fragment}.cpp \
    q/linker_{memory,namespaces,phdr,sdk_versions,soinfo,tls,utils}.cpp q/rt.cpp \
    q/bionic/libc/bionic/{bionic_call_ifunc_resolver,bionic_elf_tls,bionic_allocator}.cpp \
    strlcpy.c strlcat.c $tls
g++ -shared -Wl,-soname,q.so "$work"/q/*.o -lpthread -lsupc++ -lm -o "$work/q.so"

strip --strip-debug "$work/libhybris-core.so" "$work/q.so"
"$here/../scripts/check-cpu.sh" "$work"
install -m 755 "$work/libhybris-core.so" "$out/libhybris-core.so"
install -m 644 "$work/q.so" "$out/hybris-linker/q.so"
echo "Built libhybris $commit for $arch in $out"
