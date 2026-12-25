//! The functions of Bionic and the Android linker that are replaced by name.

use crate::{elf, mem, net, sys, thread};
use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr;

/// Name and address of every replacement.
pub(crate) fn table() -> HashMap<CString, usize> {
    macro_rules! table {
        ($($name:literal => $f:expr,)*) => {
            HashMap::from([$(($name.to_owned(), $f as *const () as usize),)*])
        };
    }
    table! {
        c"malloc" => mem::malloc,
        c"calloc" => mem::calloc,
        c"realloc" => mem::realloc,
        c"free" => mem::free,
        c"memalign" => mem::memalign,
        c"posix_memalign" => mem::posix_memalign,
        c"malloc_usable_size" => mem::usable_size,

        c"pthread_create" => thread::create,
        c"pthread_join" => thread::join,
        c"pthread_detach" => thread::detach,
        c"pthread_exit" => thread::exit,
        c"pthread_key_create" => thread::key_create,
        c"pthread_key_delete" => thread::key_delete,
        c"pthread_setspecific" => thread::key_set,
        c"pthread_kill" => nothing,
        c"pthread_setname_np" => nothing,
        c"pthread_setschedparam" => nothing,
        c"pthread_atfork" => nothing,
        c"__register_atfork" => nothing,
        c"abort" => thread::abort,
        // The libraries are never unloaded, so what they want run at the end never runs.
        c"__cxa_atexit" => nothing,
        c"__cxa_finalize" => nothing,

        c"syscall" => sys::syscall,
        c"sysconf" => sysconf,
        c"getauxval" => nothing,
        c"__system_property_get" => property,
        c"__memchr_chk" => memchr_chk,

        c"gethostbyname" => net::gethostbyname,

        c"dlopen" => dlopen,
        c"dlsym" => dlsym,
        c"dlclose" => nothing,
        c"dlerror" => dlerror,
        c"dladdr" => dladdr,
        c"dl_iterate_phdr" => dl_iterate_phdr,

        c"__android_log_print" => log_print,
        c"__android_log_write" => log_write,
        c"__android_log_vprint" => log_print,
    }
}

/// Success for functions that have nothing to do here.
extern "sysv64" fn nothing() -> usize {
    0
}

/// No system property is set.
unsafe extern "sysv64" fn property(_name: *const c_char, value: *mut c_char) -> c_int {
    // SAFETY: the caller's buffer.
    unsafe { *value = 0 };
    0
}

/// Bionic counts processors and memory in `/sys` and `/proc`.
extern "sysv64" fn sysconf(name: c_int) -> i64 {
    match name {
        // _SC_CLK_TCK, _SC_OPEN_MAX
        0x06 => 100,
        0x0b => 1024,
        // _SC_PAGESIZE, _SC_PAGE_SIZE
        0x27 | 0x28 => 4096,
        // _SC_NPROCESSORS_CONF, _SC_NPROCESSORS_ONLN
        0x60 | 0x61 => sys::processors(),
        // _SC_PHYS_PAGES, _SC_AVPHYS_PAGES
        0x62 => (sys::memory().0 / 4096) as i64,
        0x63 => (sys::memory().1 / 4096) as i64,
        _ => {
            log::debug!("sysconf({name:#x}) has no answer here");
            -1
        }
    }
}

/// `memchr` that checks the buffer's size, as the compiler asks for. This Bionic lacks it.
unsafe extern "sysv64" fn memchr_chk(s: *const u8, c: c_int, n: usize, size: usize) -> *const u8 {
    if n > size {
        log::error!("__memchr_chk: read length {n} exceeds buffer size {size}");
        thread::abort();
    }
    if s.is_null() || n == 0 {
        return ptr::null();
    }
    // SAFETY: the caller's buffer of at least `n` bytes.
    let bytes = unsafe { std::slice::from_raw_parts(s, n) };
    let found = bytes.iter().position(|&b| b == c as u8);
    // SAFETY: inside the buffer.
    found.map_or(ptr::null(), |i| unsafe { s.add(i) })
}

/// The handle for "every library", what `dlopen(NULL)` returns.
const EVERY: usize = 1;

unsafe extern "sysv64" fn dlopen(name: *const c_char, _flags: c_int) -> usize {
    if name.is_null() {
        return EVERY;
    }
    // SAFETY: a NUL-terminated name.
    let name = unsafe { CStr::from_ptr(name) }.to_string_lossy();
    let file = name.rsplit('/').next().unwrap_or(&name);
    let lib = elf::loaded().iter().find(|l| l.name == file);
    log::debug!(
        "dlopen({name}): {}",
        if lib.is_some() { "found" } else { "not found" }
    );
    lib.map_or(0, |l| ptr::from_ref(l) as usize)
}

unsafe extern "sysv64" fn dlsym(handle: usize, name: *const c_char) -> *mut c_void {
    // SAFETY: a NUL-terminated name.
    let name = unsafe { CStr::from_ptr(name) };
    if let Some(&f) = table().get(name) {
        return f as *mut c_void;
    }
    let lib = elf::loaded()
        .iter()
        .find(|&l| ptr::from_ref(l) as usize == handle);
    lib.and_then(|l| l.symbol(name))
        .or_else(|| elf::find(name))
        .unwrap_or(ptr::null_mut())
}

extern "sysv64" fn dlerror() -> *const c_char {
    c"not found".as_ptr()
}

/// `Dl_info`: the library's path and address, the symbol's name and address.
#[repr(C)]
struct DlInfo {
    path: *const c_char,
    base: usize,
    name: *const c_char,
    addr: usize,
}

unsafe extern "sysv64" fn dladdr(addr: usize, out: *mut DlInfo) -> c_int {
    let Some(lib) = elf::containing(addr) else {
        return 0;
    };
    let (name, at) = lib
        .symbol_before(addr)
        .map_or((ptr::null(), 0), |(n, a)| (n.as_ptr(), a));
    // SAFETY: the caller's out slot.
    unsafe {
        out.write(DlInfo {
            path: lib.path.as_ptr(),
            base: lib.base,
            name,
            addr: at,
        });
    }
    1
}

/// `struct dl_phdr_info`.
#[repr(C)]
struct PhdrInfo {
    base: usize,
    name: *const c_char,
    phdrs: *const elf::Phdr,
    count: u16,
}

/// Lists the libraries for the C++ runtime, which finds its unwind tables that way.
unsafe extern "sysv64" fn dl_iterate_phdr(
    each: extern "sysv64" fn(*const PhdrInfo, usize, *mut c_void) -> c_int,
    data: *mut c_void,
) -> c_int {
    for lib in elf::loaded() {
        let info = PhdrInfo {
            base: lib.base,
            name: lib.path.as_ptr(),
            phdrs: lib.phdrs.as_ptr(),
            count: lib.phdrs.len() as u16,
        };
        let r = each(&info, size_of::<PhdrInfo>(), data);
        if r != 0 {
            return r;
        }
    }
    0
}

/// Android's log. Only the format is kept: Rust can't read the arguments.
unsafe extern "sysv64" fn log_print(
    _level: c_int,
    tag: *const c_char,
    format: *const c_char,
) -> c_int {
    // SAFETY: as for `log_write`.
    unsafe { log_write(0, tag, format) }
}

unsafe extern "sysv64" fn log_write(
    _level: c_int,
    tag: *const c_char,
    text: *const c_char,
) -> c_int {
    let read = |s: *const c_char| {
        // SAFETY: NULL or a NUL-terminated string.
        (!s.is_null()).then(|| unsafe { CStr::from_ptr(s) }.to_string_lossy())
    };
    log::debug!(
        "{}: {}",
        read(tag).unwrap_or_default(),
        read(text).unwrap_or_default()
    );
    0
}
