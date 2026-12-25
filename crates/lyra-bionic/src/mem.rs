//! `malloc` for Android code, and its memory mappings.

use crate::fs::{EINVAL, ENOMEM, last_error};
use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::File;
use std::os::windows::io::AsRawHandle;
use std::ptr;
use std::sync::Mutex;
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_COPY, FILE_MAP_READ, FILE_MAP_WRITE, GetProcessHeap, HeapAlloc,
    HeapFree, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE,
    PAGE_WRITECOPY, UnmapViewOfFile, VirtualAlloc, VirtualFree, VirtualProtect,
};

/// Sits right before every block handed out.
#[repr(C)]
struct Header {
    /// What `HeapAlloc` returned.
    start: *mut c_void,
    size: usize,
}

const HEADER: usize = size_of::<Header>();

/// `size` bytes at a multiple of `align`, a power of two. NULL when memory runs out.
pub(crate) extern "sysv64" fn memalign(align: usize, size: usize) -> *mut c_void {
    let align = align.next_power_of_two().max(16);
    let Some(room) = size.checked_add(HEADER + align) else {
        return ptr::null_mut();
    };
    // SAFETY: the header and the block both fit into `room`.
    unsafe {
        let start = HeapAlloc(GetProcessHeap(), 0, room);
        if start.is_null() {
            return start;
        }
        let at = (start as usize + HEADER).next_multiple_of(align) as *mut Header;
        at.sub(1).write(Header { start, size });
        at.cast()
    }
}

/// `malloc` as Android code sees it: memory from it may go to [`free`] there and here.
///
/// # Safety
/// None is needed; unsafe like the C function it is.
pub unsafe extern "sysv64" fn malloc(size: usize) -> *mut c_void {
    memalign(16, size)
}

/// `calloc` as Android code sees it.
///
/// # Safety
/// None is needed; unsafe like the C function it is.
pub unsafe extern "sysv64" fn calloc(count: usize, size: usize) -> *mut c_void {
    let Some(size) = count.checked_mul(size) else {
        return ptr::null_mut();
    };
    let at = memalign(16, size);
    if !at.is_null() {
        // SAFETY: a block of `size` bytes.
        unsafe { ptr::write_bytes(at.cast::<u8>(), 0, size) };
    }
    at
}

/// `free` as Android code sees it.
///
/// # Safety
/// `at` is NULL or a live block from this module.
pub unsafe extern "sysv64" fn free(at: *mut c_void) {
    if !at.is_null() {
        // SAFETY: per the caller, a header sits before the block.
        unsafe { HeapFree(GetProcessHeap(), 0, (*at.cast::<Header>().sub(1)).start) };
    }
}

pub(crate) unsafe extern "sysv64" fn usable_size(at: *const c_void) -> usize {
    if at.is_null() {
        return 0;
    }
    // SAFETY: a live block from this module.
    unsafe { (*at.cast::<Header>().sub(1)).size }
}

pub(crate) unsafe extern "sysv64" fn realloc(at: *mut c_void, size: usize) -> *mut c_void {
    // SAFETY: NULL or a live block from this module.
    unsafe {
        let old = usable_size(at);
        if !at.is_null() && size != 0 && size <= old && size >= old / 2 {
            (*at.cast::<Header>().sub(1)).size = size;
            return at;
        }
        if !at.is_null() && size == 0 {
            free(at);
            return ptr::null_mut();
        }
        let new = malloc(size);
        if !new.is_null() && !at.is_null() {
            ptr::copy_nonoverlapping(at.cast::<u8>(), new.cast(), old.min(size));
            free(at);
        }
        new
    }
}

pub(crate) unsafe extern "sysv64" fn posix_memalign(
    out: *mut *mut c_void,
    align: usize,
    size: usize,
) -> i32 {
    let at = memalign(align, size);
    if at.is_null() {
        return ENOMEM as i32;
    }
    // SAFETY: the caller's out pointer.
    unsafe { *out = at };
    0
}

enum Mapping {
    Memory,
    /// The address Windows mapped, at or before the one handed out.
    View(usize),
}

/// What [`map`] handed out, by address.
static MAPPINGS: Mutex<Option<HashMap<usize, Mapping>>> = Mutex::new(None);

const PROT_WRITE: u64 = 2;
const PROT_EXEC: u64 = 4;
const MAP_SHARED: u64 = 1;
const MAP_FIXED: u64 = 0x10;

fn protection(prot: u64) -> u32 {
    match (prot & PROT_WRITE != 0, prot & PROT_EXEC != 0) {
        _ if prot == 0 => PAGE_NOACCESS,
        (true, true) => PAGE_EXECUTE_READWRITE,
        (true, false) => PAGE_READWRITE,
        (false, true) => PAGE_EXECUTE_READ,
        (false, false) => PAGE_READONLY,
    }
}

/// `mmap`, of `file` or of fresh memory.
pub(crate) fn map(len: usize, prot: u64, flags: u64, file: Option<&File>, offset: u64) -> i64 {
    if flags & MAP_FIXED != 0 || len == 0 {
        return -EINVAL;
    }
    let (at, mapping) = match file {
        None => {
            // SAFETY: a fresh allocation.
            let at = unsafe {
                VirtualAlloc(ptr::null(), len, MEM_RESERVE | MEM_COMMIT, protection(prot))
            } as usize;
            (at, Mapping::Memory)
        }
        Some(file) => {
            let write = prot & PROT_WRITE != 0;
            let (page, access) = match (write, flags & MAP_SHARED != 0) {
                (true, true) => (PAGE_READWRITE, FILE_MAP_READ | FILE_MAP_WRITE),
                (true, false) => (PAGE_WRITECOPY, FILE_MAP_COPY),
                (false, _) => (PAGE_READONLY, FILE_MAP_READ),
            };
            // Windows maps files at multiples of 64 KiB only.
            let start = offset & !0xffff;
            let skip = (offset - start) as usize;
            // SAFETY: an open file; the view keeps the mapping object alive.
            let view = unsafe {
                let object =
                    CreateFileMappingW(file.as_raw_handle(), ptr::null(), page, 0, 0, ptr::null());
                if object.is_null() {
                    return -last_error();
                }
                let (high, low) = ((start >> 32) as u32, start as u32);
                let view = MapViewOfFile(object, access, high, low, len + skip);
                let failed = last_error();
                CloseHandle(object);
                if view.Value.is_null() {
                    return -failed;
                }
                view.Value as usize
            };
            (view + skip, Mapping::View(view))
        }
    };
    if at == 0 {
        return -ENOMEM;
    }
    crate::lock(&MAPPINGS)
        .get_or_insert_default()
        .insert(at, mapping);
    at as i64
}

pub(crate) fn unmap(at: usize) -> i64 {
    let mapping = crate::lock(&MAPPINGS).get_or_insert_default().remove(&at);
    // SAFETY: a mapping `map` made, released once.
    unsafe {
        match mapping {
            Some(Mapping::Memory) => {
                VirtualFree(at as *mut c_void, 0, MEM_RELEASE);
            }
            Some(Mapping::View(view)) => {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: view as *mut c_void,
                });
            }
            None => return -EINVAL,
        }
    }
    0
}

pub(crate) fn protect(at: usize, len: usize, prot: u64) -> i64 {
    let mut old = 0;
    // SAFETY: the caller's own pages.
    if unsafe { VirtualProtect(at as *const c_void, len, protection(prot), &mut old) } == 0 {
        return -last_error();
    }
    0
}
