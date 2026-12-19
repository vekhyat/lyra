# Linux `aarch64` libhybris binaries

`libhybris-core.so` and `hybris-linker/q.so` are built from upstream
[libhybris/libhybris](https://github.com/libhybris/libhybris) at commit
`7079712a42ea2754adf747e70c6cc75764c8596e` (Apache-2.0, see `../NOTICE`), with
`libhybris-16k-pages.patch` applied.

## Why `libhybris-16k-pages.patch` is needed

Many Linux `aarch64` hosts (such as Apple Silicon Linux) run with a **16 KiB**
kernel page size (`PAGESIZE = 16384`), while Android 10 `arm64-v8a` shared
libraries ship with **4 KiB** (`0x1000`) ELF segment alignment and 4 KiB-aligned
`PT_GNU_RELRO` boundaries.

The patch makes three minimal changes in `hybris/common/q/`:

1. **Dynamic host page size**: resolves `PAGE_SIZE` at runtime via
   `getauxval(AT_PAGESZ)` and bumps static allocator/write-protected alignments
   to 64 KiB so the same binary works on 4 KiB, 16 KiB, and 64 KiB kernels.
2. **4 KiB-on-16 KiB ELF segment loader (`linker_phdr.cpp`)**: when a `PT_LOAD`
   segment's `p_vaddr` and `p_offset` differ modulo host page size or share a
   host page with another segment, maps the library range anonymously, copies
   each segment with `pread64`, applies the per-page union of protections, and
   clears the instruction cache. Aligned libraries continue using zero-copy
   file-backed `mmap64`.
3. **Safe `PT_GNU_RELRO` protection**: on `PAGE_SIZE > 4096` hosts, restricts
   `mprotect(..., PROT_READ)` to strictly interior host pages so adjacent
   writable `.data` sharing a 16 KiB page with `RELRO` is never made read-only.

## Reproducing from source on an `aarch64` Linux host

```bash
git clone https://github.com/libhybris/libhybris.git
cd libhybris
git checkout 7079712a42ea2754adf747e70c6cc75764c8596e
git apply /path/to/lyra/android/aarch64/libhybris-16k-pages.patch

# Minimal Android config/native_handle headers
mkdir -p inc/cutils
cat > inc/config.h <<'EOF'
#define WANT_ARCH_ARM64 1
#define WANT_LINKER_Q 1
#define HAS_ANDROID_10_0_0 1
EOF
cat > inc/android-config.h <<'EOF'
#define ANDROID_VERSION_MAJOR 10
#define ANDROID_VERSION_MINOR 0
#define ANDROID_VERSION_PATCH 0
EOF
cat > inc/cutils/native_handle.h <<'EOF'
typedef struct native_handle { int version; int numFds; int numInts; int data[0]; } native_handle_t;
EOF

H=$PWD/hybris
INC=$PWD/inc
mkdir -p out/hybris-linker obj-core obj-q

# 1. Build libhybris-core.so
CORE_FLAGS=(-I"$H/include" -I"$H/common" -I"$INC" -DWANT_LINKER_Q -DWANT_ARCH_ARM64 -DNO_RUNTIME_PROPERTY_CACHE -DLINKER_PLUGIN_DIR='"/usr/lib/libhybris/linker"' -D_GNU_SOURCE)
for f in hooks.c hooks_shm.c strlcpy.c strlcat.c logging.c native_handle.c sysconf.c legacy_properties/properties.c legacy_properties/cache.c; do
    gcc -fPIC -O2 "${CORE_FLAGS[@]}" -c "$H/common/$f" -o "obj-core/$(basename "$f" .c).o"
done
g++ -fPIC -O2 -std=gnu++11 "${CORE_FLAGS[@]}" -c "$H/common/dso_handle_counters.cpp" -o obj-core/dso_handle_counters.o
g++ -shared -fPIC -Wl,-soname,libhybris-core.so obj-core/*.o -ldl -lrt -lpthread -lstdc++ -lm -o out/libhybris-core.so

# 2. Build hybris-linker/q.so
Q_FLAGS=(-I"$H/include" -I"$H/common" -I"$INC" -I"$H/common/q" -I"$H/common/q/bionic/libc" -I"$H/common/q/bionic/libc/include" -DDEFAULT_HYBRIS_LD_LIBRARY_PATH='"/system/lib64"' -D_USING_LIBCXX -DTRACE_DEBUG=0 -D_GNU_SOURCE -fno-stack-protector)
for f in hybris_compat.cpp bionic/libc/bionic/bionic_call_ifunc_resolver.cpp dlfcn.cpp linker_allocator.cpp linker_block_allocator.cpp linker.cpp linker_cfi.cpp linker_config.cpp linker_dlwarning.cpp linker_gdb_support.cpp linker_globals.cpp linker_logger.cpp linker_main.cpp linker_mapped_file_fragment.cpp linker_memory.cpp linker_namespaces.cpp linker_phdr.cpp linker_sdk_versions.cpp linker_soinfo.cpp linker_tls.cpp linker_utils.cpp rt.cpp bionic/libc/bionic/bionic_elf_tls.cpp bionic/libc/bionic/bionic_allocator.cpp; do
    g++ -fPIC -O2 -std=gnu++11 "${Q_FLAGS[@]}" -c "$H/common/q/$f" -o "obj-q/$(basename "$f" .cpp).o"
done
for f in strlcpy.c strlcat.c; do
    gcc -fPIC -O2 -std=gnu99 "${Q_FLAGS[@]}" -c "$H/common/$f" -o "obj-q/$(basename "$f" .c).o"
done
gcc -fPIC -O2 "${Q_FLAGS[@]}" -c "$H/common/q/tlsdesc_resolver.S" -o obj-q/tlsdesc_resolver.o
g++ -shared -fPIC -Wl,-soname,q.so obj-q/*.o -lpthread -lsupc++ -lstdc++ -lm -o out/hybris-linker/q.so

strip --strip-debug out/libhybris-core.so out/hybris-linker/q.so
```
