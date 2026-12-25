//! Maps ELF libraries, links them to each other and runs their constructors.

use crate::{hooks, sys, thread};
use std::collections::HashMap;
use std::ffi::{CStr, CString, c_void};
use std::path::Path;
use std::ptr;
use std::sync::OnceLock;
use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_READWRITE, VirtualAlloc, VirtualProtect,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

const PAGE: usize = 4096;
const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PF_X: u32 = 1;
const STT_GNU_IFUNC: u8 = 10;
const STB_WEAK: u8 = 2;

/// `Elf64_Phdr`.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Phdr {
    kind: u32,
    flags: u32,
    offset: u64,
    vaddr: u64,
    _paddr: u64,
    filesz: u64,
    memsz: u64,
    _align: u64,
}

/// `Elf64_Sym`.
#[repr(C)]
#[derive(Clone, Copy)]
struct Sym {
    name: u32,
    info: u8,
    _other: u8,
    shndx: u16,
    value: u64,
    size: u64,
}

/// `Elf64_Rela`.
#[repr(C)]
struct Rela {
    offset: u64,
    info: u64,
    addend: i64,
}

/// The dynamic section, with addresses made absolute.
#[derive(Default)]
struct Dynamic {
    needed: Vec<usize>,
    strtab: usize,
    symtab: usize,
    hash: usize,
    gnu_hash: usize,
    rela: (usize, usize),
    jmprel: (usize, usize),
    init_array: (usize, usize),
    symbolic: bool,
}

/// One library in memory. Never unloaded.
pub struct Library {
    pub(crate) name: String,
    /// Its path as Android code sees it.
    pub(crate) path: CString,
    pub(crate) base: usize,
    pub(crate) size: usize,
    pub(crate) phdrs: &'static [Phdr],
    dynamic: Dynamic,
    needed: Vec<String>,
    /// The symbols it defines.
    symbols: HashMap<&'static CStr, usize>,
}

/// Libraries Apple's name but import nothing from, apart from the `dl*` functions, which
/// [`hooks`] has.
const ABSENT: [&str; 3] = ["libdl.so", "libandroid.so", "libOpenSLES.so"];

/// Every loaded library, in the order symbols are searched.
static LOADED: OnceLock<Vec<Library>> = OnceLock::new();

pub(crate) fn loaded() -> &'static [Library] {
    LOADED.get().map_or(&[], Vec::as_slice)
}

/// Functions that replace the libraries' imports of the same name: name and address of an
/// `extern "sysv64"` function.
pub type Hooks<'a> = &'a [(&'a CStr, *const c_void)];

/// Loads `roots` and everything they need from `dir`, for the life of the process. Call once.
///
/// # Safety
/// The files are x86-64 Android libraries whose code may run in this process, and each hook has
/// the signature of the function it replaces. `getaddrinfo` and `freeaddrinfo` must be among them.
pub unsafe fn load(
    dir: &Path,
    roots: &[&str],
    extra: Hooks<'_>,
) -> Result<&'static [Library], String> {
    if LOADED.get().is_some() {
        return Err("the Android libraries are already loaded".into());
    }
    thread::init()?;
    let mut libs: Vec<Library> = Vec::new();
    let mut queue: Vec<String> = roots.iter().map(|r| (*r).to_owned()).collect();
    let mut next = 0;
    while next < queue.len() {
        let name = queue[next].clone();
        next += 1;
        if libs.iter().any(|l| l.name == name) || ABSENT.contains(&name.as_str()) {
            continue;
        }
        let path = dir.join(&name);
        let file = std::fs::read(&path).map_err(|e| format!("cannot read {name}: {e}"))?;
        // SAFETY: per the caller.
        let lib = unsafe { map(&name, &path, &file) }.map_err(|e| format!("{name}: {e}"))?;
        queue.extend(lib.needed.iter().cloned());
        libs.push(lib);
    }

    let mut replaced = hooks::table();
    replaced.extend(extra.iter().map(|&(n, f)| (n.to_owned(), f as usize)));
    let mut missing = Vec::new();
    for lib in &libs {
        // SAFETY: a mapped, still writable image.
        unsafe { relocate(lib, &libs, &replaced, &mut missing) }?;
    }
    if !missing.is_empty() {
        missing.sort();
        missing.dedup();
        return Err(format!("unresolved symbols: {}", missing.join(", ")));
    }
    for lib in &libs {
        // SAFETY: linked, and not running yet.
        unsafe { protect(lib) }?;
    }
    let libs = LOADED.get_or_init(|| libs);

    let mut order = Vec::new();
    for name in roots {
        dependencies_first(libs, name, &mut order);
    }
    thread::guarded(|| {
        for lib in order {
            // SAFETY: the library and everything it needs is linked.
            unsafe { construct(lib) };
        }
    })
    .map_err(|_| "a library constructor aborted".to_owned())?;
    Ok(libs)
}

impl Library {
    /// The address of the symbol `name` this library defines.
    pub fn symbol(&self, name: &CStr) -> Option<*mut c_void> {
        self.symbols.get(name).map(|&a| a as *mut c_void)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The symbol at or before `addr`, for `dladdr` and crash reports.
    pub(crate) fn symbol_before(&self, addr: usize) -> Option<(&'static CStr, usize)> {
        self.symbols
            .iter()
            .filter(|&(_, &a)| a <= addr)
            .max_by_key(|&(_, &a)| a)
            .map(|(&n, &a)| (n, a))
    }
}

/// The library whose image holds `addr`.
pub(crate) fn containing(addr: usize) -> Option<&'static Library> {
    loaded()
        .iter()
        .find(|l| (l.base..l.base + l.size).contains(&addr))
}

/// The first definition of `name`, in search order.
pub(crate) fn find(name: &CStr) -> Option<*mut c_void> {
    loaded().iter().find_map(|l| l.symbol(name))
}

unsafe fn read<T: Copy>(file: &[u8], at: usize) -> Result<T, String> {
    if at
        .checked_add(size_of::<T>())
        .is_none_or(|e| e > file.len())
    {
        return Err("the file is cut short".into());
    }
    // SAFETY: in bounds.
    Ok(unsafe { file.as_ptr().add(at).cast::<T>().read_unaligned() })
}

unsafe fn map(name: &str, path: &Path, file: &[u8]) -> Result<Library, String> {
    if file.get(..5) != Some(b"\x7fELF\x02") || file.get(18..20) != Some(&[62, 0]) {
        return Err("not an x86-64 ELF library".into());
    }
    // SAFETY: `read` checks bounds; every field is plain data.
    let (phoff, phnum) = unsafe { (read::<u64>(file, 32)? as usize, read::<u16>(file, 56)?) };
    let mut headers = Vec::new();
    for i in 0..usize::from(phnum) {
        // SAFETY: as above.
        headers.push(unsafe { read::<Phdr>(file, phoff + i * size_of::<Phdr>()) }?);
    }
    let end = headers
        .iter()
        .filter(|p| p.kind == PT_LOAD)
        .map(|p| (p.vaddr + p.memsz) as usize)
        .max()
        .ok_or("no loadable segment")?;
    let image = end.next_multiple_of(PAGE);
    // The jumps that Bionic's system calls are redirected to sit behind the image, in reach of a
    // 32-bit call.
    let size = image + if name == "libc.so" { sys::THUNKS } else { 0 };
    // SAFETY: a fresh allocation.
    let base = unsafe { VirtualAlloc(ptr::null(), size, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) }
        as usize;
    if base == 0 {
        return Err("out of memory".into());
    }
    for p in headers.iter().filter(|p| p.kind == PT_LOAD) {
        let data = file
            .get(p.offset as usize..(p.offset + p.filesz) as usize)
            .ok_or("the file is cut short")?;
        let to = (base + p.vaddr as usize) as *mut u8;
        // SAFETY: inside the allocation, which covers every segment.
        unsafe { ptr::copy_nonoverlapping(data.as_ptr(), to, data.len()) };
        if p.flags & PF_X != 0 {
            // SAFETY: the segment just copied, not yet executable.
            let code = unsafe { std::slice::from_raw_parts_mut(to, data.len()) };
            thread::redirect_thread_reads(code);
            if name == "libc.so" {
                // SAFETY: the thunks' own pages, sized for them above.
                unsafe { sys::redirect_syscalls(code, (base + image) as *mut u8) };
            }
        }
    }
    let at = headers
        .iter()
        .find(|p| p.kind == PT_DYNAMIC)
        .ok_or("no dynamic section")?;
    // SAFETY: the mapped dynamic section, ended by a zero tag.
    let dynamic = unsafe { dynamic(base, (base + at.vaddr as usize) as *const [u64; 2]) };
    // SAFETY: offsets into the mapped string table.
    let text = |at: usize| unsafe { CStr::from_ptr((dynamic.strtab + at) as *const _) };
    let needed = dynamic
        .needed
        .iter()
        .map(|&n| text(n).to_string_lossy().into_owned())
        .collect();
    let mut symbols = HashMap::new();
    // SAFETY: the mapped symbol table and its hash table.
    let count = unsafe { symbol_count(&dynamic) };
    for i in 0..count {
        // SAFETY: within the table.
        let sym = unsafe { *(dynamic.symtab as *const Sym).add(i) };
        if sym.shndx != 0 {
            symbols.insert(text(sym.name as usize), base + sym.value as usize);
        }
    }
    let phdrs = headers.leak();
    Ok(Library {
        name: name.to_owned(),
        path: crate::unix_path(path),
        base,
        size,
        phdrs,
        dynamic,
        needed,
        symbols,
    })
}

unsafe fn dynamic(base: usize, mut at: *const [u64; 2]) -> Dynamic {
    let mut d = Dynamic::default();
    loop {
        // SAFETY: the section ends with a zero tag.
        let [tag, value] = unsafe { *at };
        let (value, addr) = (value as usize, base + value as usize);
        match tag {
            0 => return d,
            1 => d.needed.push(value),
            2 => d.jmprel.1 = value,
            4 => d.hash = addr,
            5 => d.strtab = addr,
            6 => d.symtab = addr,
            7 => d.rela.0 = addr,
            8 => d.rela.1 = value,
            16 => d.symbolic = true,
            23 => d.jmprel.0 = addr,
            25 => d.init_array.0 = addr,
            27 => d.init_array.1 = value,
            30 => d.symbolic |= value & 2 != 0,
            0x6fff_fef5 => d.gnu_hash = addr,
            _ => {}
        }
        // SAFETY: not the last entry.
        at = unsafe { at.add(1) };
    }
}

/// How many entries the symbol table has; only its hash tables say.
unsafe fn symbol_count(d: &Dynamic) -> usize {
    // SAFETY: well-formed tables of a mapped library.
    unsafe {
        if d.hash != 0 {
            return *(d.hash as *const u32).add(1) as usize;
        }
        if d.gnu_hash == 0 {
            return 0;
        }
        let head = d.gnu_hash as *const u32;
        let (buckets, first, bloom) = (*head as usize, *head.add(1), *head.add(2) as usize);
        let bucket = head.add(4 + bloom * 2);
        let chain = bucket.add(buckets);
        let mut last = (0..buckets).map(|i| *bucket.add(i)).max().unwrap_or(0);
        if last < first {
            return first as usize;
        }
        while *chain.add((last - first) as usize) & 1 == 0 {
            last += 1;
        }
        last as usize + 1
    }
}

unsafe fn relocate(
    lib: &Library,
    libs: &[Library],
    hooks: &HashMap<CString, usize>,
    missing: &mut Vec<String>,
) -> Result<(), String> {
    let d = &lib.dynamic;
    for (table, bytes) in [d.rela, d.jmprel] {
        for i in 0..bytes / size_of::<Rela>() {
            // SAFETY: the mapped relocation table.
            let r = unsafe { &*(table as *const Rela).add(i) };
            let place = (lib.base + r.offset as usize) as *mut usize;
            let (kind, index) = (r.info as u32, (r.info >> 32) as usize);
            let value = match kind {
                // R_X86_64_RELATIVE
                8 => lib.base.wrapping_add_signed(r.addend as isize),
                // R_X86_64_64, GLOB_DAT, JUMP_SLOT
                1 | 6 | 7 => {
                    // SAFETY: an index into the mapped symbol table.
                    let sym = unsafe { &*(d.symtab as *const Sym).add(index) };
                    // SAFETY: an offset into the mapped string table.
                    let name =
                        unsafe { CStr::from_ptr((d.strtab + sym.name as usize) as *const _) };
                    let own = (sym.shndx != 0).then(|| lib.base + sym.value as usize);
                    let local = d.symbolic || sym.info >> 4 == 0;
                    let found = hooks
                        .get(name)
                        .copied()
                        .or_else(|| own.filter(|_| local))
                        .or_else(|| libs.iter().find_map(|l| l.symbols.get(name).copied()));
                    match found {
                        Some(_) if sym.info & 15 == STT_GNU_IFUNC => {
                            return Err(format!("{}: an indirect function", lib.name));
                        }
                        Some(a) if kind == 1 => a.wrapping_add_signed(r.addend as isize),
                        Some(a) => a,
                        None => {
                            if sym.info >> 4 != STB_WEAK {
                                missing.push(name.to_string_lossy().into_owned());
                            }
                            0
                        }
                    }
                }
                _ => return Err(format!("{}: relocation type {kind}", lib.name)),
            };
            // SAFETY: a relocated word inside the image, which is still writable.
            unsafe { place.write_unaligned(value) };
        }
    }
    Ok(())
}

/// Makes the code executable and read-only.
unsafe fn protect(lib: &Library) -> Result<(), String> {
    let code = lib
        .phdrs
        .iter()
        .filter(|p| p.kind == PT_LOAD && p.flags & PF_X != 0)
        .map(|p| {
            let start = p.vaddr as usize & !(PAGE - 1);
            (start, (p.vaddr + p.memsz) as usize - start)
        });
    let thunks = (lib.name == "libc.so").then(|| (lib.size - sys::THUNKS, sys::THUNKS));
    for (start, len) in code.chain(thunks) {
        let (at, mut old) = ((lib.base + start) as *const c_void, 0);
        // SAFETY: pages of this library's image.
        let done = unsafe {
            VirtualProtect(at, len, PAGE_EXECUTE_READ, &mut old) != 0
                && FlushInstructionCache(GetCurrentProcess(), at, len) != 0
        };
        if !done {
            let e = std::io::Error::last_os_error();
            return Err(format!(
                "{}: cannot make the code executable: {e}",
                lib.name
            ));
        }
    }
    Ok(())
}

fn dependencies_first<'a>(libs: &'a [Library], name: &str, order: &mut Vec<&'a Library>) {
    fn visit<'a>(
        libs: &'a [Library],
        name: &str,
        seen: &mut Vec<String>,
        order: &mut Vec<&'a Library>,
    ) {
        if seen.iter().any(|s| s == name) {
            return;
        }
        seen.push(name.to_owned());
        if let Some(lib) = libs.iter().find(|l| l.name == name) {
            for n in &lib.needed {
                visit(libs, n, seen, order);
            }
            order.push(lib);
        }
    }
    let mut seen = order.iter().map(|l| l.name.clone()).collect();
    visit(libs, name, &mut seen, order);
}

unsafe fn construct(lib: &Library) {
    let (at, bytes) = lib.dynamic.init_array;
    let all = 0..bytes / size_of::<usize>();
    // Bionic's first constructor reads what the Linux kernel hands a new process, and its last
    // sets up the allocator that `mem` replaces. Those between create thread-local keys.
    let run = if lib.name == "libc.so" { 1..6 } else { all };
    for i in run {
        // SAFETY: the relocated constructor table.
        let f = unsafe { *(at as *const usize).add(i) };
        if f != 0 && f != usize::MAX {
            log::trace!("{}: constructor {i}", lib.name);
            // SAFETY: a constructor takes argc, argv and envp and returns nothing.
            unsafe {
                let f: extern "sysv64" fn(i32, *const usize, *const usize) = std::mem::transmute(f);
                let none = [0usize; 1];
                f(0, none.as_ptr(), none.as_ptr());
            }
        }
    }
}
