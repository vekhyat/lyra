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

## Building from source

Run this on an `aarch64` Linux host with git, gcc, g++ and binutils. It clones the commit above,
applies the patch and replaces the two libraries in this directory. On an `x86_64` host the same
script builds the ones in `android/`, without the patch.

```bash
android/build-libhybris.sh
```
