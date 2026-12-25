//! The Linux system calls Bionic makes, answered by Windows.

use crate::event::{self, Epoll, EpollEvent, Event, PollFd, Timer};
use crate::fs::{
    self, Directory, EAGAIN, EBADF, EINVAL, EIO, ENOENT, ENOSYS, ENOTDIR, ENOTTY, EPERM, ESPIPE,
    ETIMEDOUT, OpenFile, Opened, Stat,
};
use crate::net::{self, Socket};
use crate::{mem, thread};
use std::arch::naked_asm;
use std::ffi::{c_char, c_void};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime};
use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows_sys::Win32::System::SystemInformation::{GetSystemInfo, GlobalMemoryStatusEx};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, GetProcessTimes, GetThreadTimes, WaitOnAddress,
    WakeByAddressAll, WakeByAddressSingle,
};

/// The user and group Android code runs as: an app's.
pub(crate) const USER: u32 = 10_000;

/// Bytes for the thunks [`redirect_syscalls`] writes.
pub(crate) const THUNKS: usize = 4096;
/// `mov eax, imm32; jmp [rip + disp32]`
const THUNK: usize = 11;

/// Turns each `mov eax, NUMBER; syscall` of Bionic into a call of a thunk at `thunks`, which
/// loads the number and jumps to [`entry`].
///
/// # Safety
/// `thunks` has [`THUNKS`] writable bytes, within 2 GiB of `code`.
pub(crate) unsafe fn redirect_syscalls(code: &mut [u8], thunks: *mut u8) {
    let base = code.as_ptr() as usize;
    // The thunks end in a jump through the last word of their page.
    let target = thunks as usize + THUNKS - 8;
    // SAFETY: the thunks' page.
    unsafe { (target as *mut usize).write(entry as *const () as usize) };
    let mut used = 0;
    let mut i = 0;
    while i + 7 <= code.len() {
        let at = &mut code[i..i + 7];
        // mov eax, imm32 (below 65536); syscall
        if at[0] != 0xb8 || at[3..] != [0, 0, 0x0f, 0x05] {
            i += 1;
            continue;
        }
        assert!(
            (used + 1) * THUNK <= THUNKS - 8,
            "more system calls than thunks"
        );
        let thunk = thunks as usize + used * THUNK;
        used += 1;
        let mut jump = [0xb8, at[1], at[2], 0, 0, 0xff, 0x25, 0, 0, 0, 0];
        let to = (target - (thunk + jump.len())) as u32;
        jump[7..].copy_from_slice(&to.to_le_bytes());
        // SAFETY: within the page, as asserted.
        unsafe { (thunk as *mut [u8; THUNK]).write_unaligned(jump) };
        // call thunk; nop
        let from = base + i + 5;
        at[0] = 0xe8;
        at[1..5].copy_from_slice(&((thunk.wrapping_sub(from)) as u32).to_le_bytes());
        at[5..].copy_from_slice(&[0x66, 0x90]);
        i += 7;
    }
    log::debug!("{used} system calls redirected");
}

/// A system call: the number in `eax`, arguments in `rdi rsi rdx r10 r8 r9`, which it preserves.
#[unsafe(naked)]
unsafe extern "sysv64" fn entry() {
    naked_asm!(
        "push rdi",
        "push rsi",
        "push rdx",
        "push r10",
        "push r8",
        "push r9",
        "push rbp",
        "mov rbp, rsp",
        "mov edi, eax",
        "lea rsi, [rbp + 8]",
        "and rsp, -16",
        "call {call}",
        "mov rsp, rbp",
        "pop rbp",
        "pop r9",
        "pop r8",
        "pop r10",
        "pop rdx",
        "pop rsi",
        "pop rdi",
        "ret",
        call = sym from_entry,
    )
}

/// `args` as [`entry`] pushed them: the last one first.
unsafe extern "sysv64" fn from_entry(number: u32, args: *const [u64; 6]) -> i64 {
    // SAFETY: six words on the caller's stack.
    let [f, e, d, c, b, a] = unsafe { *args };
    // SAFETY: a system call with the arguments Bionic gave it.
    unsafe { call(number, [a, b, c, d, e, f]) }
}

/// Bionic's `syscall`, whose arguments start one register later.
pub(crate) unsafe extern "sysv64" fn syscall(
    number: u32,
    a: u64,
    b: u64,
    c: u64,
    d: u64,
    e: u64,
    f: u64,
) -> i64 {
    // SAFETY: the caller's system call.
    let r = unsafe { call(number, [a, b, c, d, e, f]) };
    if (-4095..0).contains(&r) {
        set_errno(-r as i32);
        return -1;
    }
    r
}

pub(crate) fn set_errno(value: i32) {
    if let Some(f) = crate::elf::find(c"__errno") {
        // SAFETY: Bionic's own function, which returns the thread's errno.
        unsafe {
            *std::mem::transmute::<*mut c_void, extern "sysv64" fn() -> *mut i32>(f)() = value
        };
    }
}

/// What a descriptor number stands for.
pub(crate) enum Descriptor {
    File(OpenFile),
    Directory(Directory),
    Socket(Socket),
    Event(Event),
    Timer(Timer),
    Epoll(Epoll),
    /// `/dev/null`, and the standard streams, which a window has none of.
    Null,
    Random,
}

#[derive(Clone)]
struct Slot {
    target: Arc<Descriptor>,
    nonblocking: Arc<AtomicBool>,
}

/// Open descriptors by number. 0 to 2 are the standard streams.
static SLOTS: LazyLock<Mutex<Vec<Option<Slot>>>> = LazyLock::new(|| {
    let null = || Some(Slot::new(Descriptor::Null, false));
    Mutex::new(vec![null(), null(), null()])
});

impl Slot {
    fn new(d: Descriptor, nonblocking: bool) -> Slot {
        Slot {
            target: Arc::new(d),
            nonblocking: Arc::new(AtomicBool::new(nonblocking)),
        }
    }
}

fn insert(slot: Slot) -> i64 {
    let mut slots = crate::lock(&SLOTS);
    let at = slots
        .iter()
        .position(Option::is_none)
        .unwrap_or(slots.len());
    if at == slots.len() {
        slots.push(None);
    }
    slots[at] = Some(slot);
    at as i64
}

const NONBLOCK: u64 = 0x800;

fn opened(d: Descriptor, flags: u64) -> i64 {
    insert(Slot::new(d, flags & NONBLOCK != 0))
}

fn slot(fd: u64) -> Result<Slot, i64> {
    let slots = crate::lock(&SLOTS);
    slots
        .get(fd as u32 as usize)
        .cloned()
        .flatten()
        .ok_or(-EBADF)
}

pub(crate) fn descriptor(fd: i32) -> Option<Arc<Descriptor>> {
    slot(fd as u32 as u64).ok().map(|s| s.target)
}

fn close(fd: u64) -> i64 {
    let (closed, open) = {
        let mut slots = crate::lock(&SLOTS);
        let Some(closed) = slots.get_mut(fd as u32 as usize).and_then(Option::take) else {
            return -EBADF;
        };
        (closed, slots.clone())
    };
    for s in open.iter().flatten() {
        if let Descriptor::Epoll(e) = &*s.target {
            e.forget(fd as i32, &closed.target);
        }
    }
    drop(closed);
    0
}

/// Nanoseconds since the computer started.
pub(crate) fn now() -> i64 {
    static FREQUENCY: LazyLock<i64> = LazyLock::new(|| {
        let mut f = 0;
        // SAFETY: an out slot.
        unsafe { QueryPerformanceFrequency(&mut f) };
        f.max(1)
    });
    let mut t = 0;
    // SAFETY: an out slot.
    unsafe { QueryPerformanceCounter(&mut t) };
    (i128::from(t) * 1_000_000_000 / i128::from(*FREQUENCY)) as i64
}

/// Nanoseconds since 1970.
pub(crate) fn wall_clock() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i64)
}

/// Whole milliseconds that cover `ns`, short of Windows' value for "for ever".
pub(crate) fn milliseconds(ns: i64) -> u32 {
    (ns.max(0).saturating_add(999_999) / 1_000_000).min(i64::from(u32::MAX - 1)) as u32
}

/// CPU time this process or thread used, in nanoseconds.
fn cpu_time(thread: bool) -> i64 {
    let mut t = [FILETIME::default(); 4];
    let [a, b, kernel, user] = &mut t;
    // SAFETY: four out slots.
    unsafe {
        if thread {
            GetThreadTimes(GetCurrentThread(), a, b, kernel, user);
        } else {
            GetProcessTimes(GetCurrentProcess(), a, b, kernel, user);
        }
    }
    let ns = |t: &FILETIME| (i64::from(t.dwHighDateTime) << 32 | i64::from(t.dwLowDateTime)) * 100;
    ns(&t[2]) + ns(&t[3])
}

fn clock(id: u64) -> i64 {
    match id {
        0 | 5 => wall_clock(),
        2 => cpu_time(false),
        3 => cpu_time(true),
        _ => now(),
    }
}

pub(crate) fn processors() -> i64 {
    // SAFETY: plain data and an out slot.
    unsafe {
        let mut info = std::mem::zeroed();
        GetSystemInfo(&mut info);
        i64::from(info.dwNumberOfProcessors.max(1))
    }
}

/// Installed and free memory, in bytes.
pub(crate) fn memory() -> (u64, u64) {
    // SAFETY: plain data whose length field says its size.
    unsafe {
        let mut m: windows_sys::Win32::System::SystemInformation::MEMORYSTATUSEX =
            std::mem::zeroed();
        m.dwLength = size_of_val(&m) as u32;
        GlobalMemoryStatusEx(&mut m);
        (m.ullTotalPhys, m.ullAvailPhys)
    }
}

unsafe fn time_at(at: u64) -> Option<i64> {
    // SAFETY: NULL or a timespec.
    unsafe { (at as *const [i64; 2]).as_ref() }
        .map(|t| t[0].saturating_mul(1_000_000_000).saturating_add(t[1]))
}

unsafe fn put_time(at: u64, ns: i64) {
    if at != 0 {
        // SAFETY: a timespec to fill.
        unsafe { *(at as *mut [i64; 2]) = [ns / 1_000_000_000, ns % 1_000_000_000] };
    }
}

unsafe fn futex(at: u64, op: u64, value: u32, timeout: u64) -> i64 {
    // SAFETY: a word that lives while threads wait on it, and NULL or a timespec.
    unsafe {
        let word = &*(at as *const AtomicU32);
        match op & 0x7f {
            // FUTEX_WAIT takes a duration, FUTEX_WAIT_BITSET a point in time.
            command @ (0 | 9) => {
                if word.load(Ordering::SeqCst) != value {
                    return -EAGAIN;
                }
                let left = time_at(timeout).map(|t| match command {
                    0 => t,
                    _ if op & 0x100 != 0 => t - wall_clock(),
                    _ => t - now(),
                });
                if left.is_some_and(|l| l <= 0) {
                    return -ETIMEDOUT;
                }
                let ms = left.map_or(u32::MAX, milliseconds);
                let expected = &raw const value;
                if WaitOnAddress(word.as_ptr().cast(), expected.cast(), 4, ms) == 0 {
                    return -ETIMEDOUT;
                }
                0
            }
            // A waiter woken alone by FUTEX_WAKE_BITSET might be one its mask leaves out.
            command @ (1 | 10) => {
                if value == 1 && command == 1 {
                    WakeByAddressSingle(word.as_ptr().cast());
                } else {
                    WakeByAddressAll(word.as_ptr().cast());
                }
                // Windows doesn't say how many woke; Bionic doesn't ask.
                1
            }
            // Requeueing saves wake-ups. Waking everyone is right too.
            3 | 4 => {
                WakeByAddressAll(word.as_ptr().cast());
                1
            }
            _ => -ENOSYS,
        }
    }
}

unsafe fn bytes<'a>(at: u64, len: u64) -> &'a [u8] {
    if len == 0 {
        return &[];
    }
    // SAFETY: the caller's buffer.
    unsafe { std::slice::from_raw_parts(at as *const u8, len as usize) }
}

unsafe fn bytes_mut<'a>(at: u64, len: u64) -> &'a mut [u8] {
    if len == 0 {
        return &mut [];
    }
    // SAFETY: the caller's buffer.
    unsafe { std::slice::from_raw_parts_mut(at as *mut u8, len as usize) }
}

unsafe fn read(fd: u64, buf: &mut [u8]) -> Result<i64, i64> {
    let s = slot(fd)?;
    Ok(match &*s.target {
        Descriptor::File(f) => f.read(buf),
        // SAFETY: no address wanted.
        Descriptor::Socket(s) => unsafe {
            s.receive(buf, 0, std::ptr::null_mut(), std::ptr::null_mut())
        },
        d @ (Descriptor::Event(_) | Descriptor::Timer(_)) => {
            event::read(d, buf, !s.nonblocking.load(Ordering::Relaxed))
        }
        Descriptor::Random => {
            fs::random(buf);
            buf.len() as i64
        }
        Descriptor::Null => 0,
        Descriptor::Directory(_) => -21,
        Descriptor::Epoll(_) => -EINVAL,
    })
}

unsafe fn write(fd: u64, buf: &[u8]) -> Result<i64, i64> {
    Ok(match &*slot(fd)?.target {
        Descriptor::File(f) => f.write(buf),
        // SAFETY: no address given.
        Descriptor::Socket(s) => unsafe { s.send(buf, 0, std::ptr::null(), 0) },
        Descriptor::Event(e) => {
            let Some(n) = buf.first_chunk::<8>() else {
                return Err(-EINVAL);
            };
            e.add(u64::from_le_bytes(*n));
            8
        }
        Descriptor::Null | Descriptor::Random => {
            if fd == 2 {
                log::debug!("stderr: {}", String::from_utf8_lossy(buf).trim_end());
            }
            buf.len() as i64
        }
        _ => -EINVAL,
    })
}

/// Runs `f` over each buffer of an `iovec` list until one is not filled or drained whole.
unsafe fn vectored(
    at: u64,
    count: u64,
    mut f: impl FnMut(u64, u64) -> Result<i64, i64>,
) -> Result<i64, i64> {
    if count == 0 {
        return Ok(0);
    }
    // SAFETY: `count` entries of address and length.
    let list = unsafe { std::slice::from_raw_parts(at as *const [u64; 2], count as usize) };
    let mut total = 0;
    for &[at, len] in list.iter().filter(|v| v[1] != 0) {
        let n = f(at, len).unwrap_or_else(|e| e);
        if n < 0 {
            return Ok(if total > 0 { total } else { n });
        }
        total += n;
        if (n as u64) < len {
            break;
        }
    }
    Ok(total)
}

unsafe fn open(path: u64, flags: u64) -> Result<i64, i64> {
    // SAFETY: a NUL-terminated path.
    let text = unsafe { std::ffi::CStr::from_ptr(path as *const c_char) };
    match text.to_bytes() {
        b"/dev/null" => return Ok(opened(Descriptor::Null, flags)),
        b"/dev/urandom" | b"/dev/random" => return Ok(opened(Descriptor::Random, flags)),
        _ => {}
    }
    // SAFETY: as above.
    let path = unsafe { fs::path(text.as_ptr()) }?;
    const DIRECTORY: u64 = 0x10000;
    match fs::open(&path, flags)? {
        Opened::Directory(d) => Ok(opened(Descriptor::Directory(d), flags)),
        Opened::File(_) if flags & DIRECTORY != 0 => Err(-ENOTDIR),
        Opened::File(f) => Ok(opened(Descriptor::File(f), flags)),
    }
}

fn control(fd: u64, command: u64, arg: u64) -> Result<i64, i64> {
    let s = slot(fd)?;
    Ok(match command {
        // F_DUPFD, F_DUPFD_CLOEXEC: always at least 3, which is all callers ask for.
        0 | 1030 => insert(s),
        // F_GETFD, F_SETFD
        1 | 2 => 0,
        // F_GETFL, F_SETFL
        3 => {
            2 | if s.nonblocking.load(Ordering::Relaxed) {
                NONBLOCK as i64
            } else {
                0
            }
        }
        4 => {
            set_nonblocking(&s, arg & NONBLOCK != 0);
            0
        }
        // Record locks guard against other processes. Lyra's own lock on its session folder
        // already keeps those out, and Linux never blocks a process on its own locks.
        5 => {
            const UNLOCKED: i16 = 2;
            // SAFETY: the caller's struct flock, which starts with the lock's type.
            unsafe { *(arg as *mut i16) = UNLOCKED };
            0
        }
        6 | 7 => 0,
        _ => -EINVAL,
    })
}

fn set_nonblocking(s: &Slot, on: bool) {
    s.nonblocking.store(on, Ordering::Relaxed);
    if let Descriptor::Socket(socket) = &*s.target {
        socket.set_nonblocking(on);
    }
}

unsafe fn ioctl(fd: u64, request: u64, arg: u64) -> Result<i64, i64> {
    let s = slot(fd)?;
    match (request, &*s.target) {
        // FIONBIO
        (0x5421, _) => {
            // SAFETY: the caller's int.
            set_nonblocking(&s, unsafe { *(arg as *const i32) } != 0);
            Ok(0)
        }
        // FIONREAD
        (0x541b, Descriptor::Socket(socket)) => {
            let n = socket.available()?;
            // SAFETY: the caller's int.
            unsafe { *(arg as *mut i32) = n as i32 };
            Ok(0)
        }
        _ => Err(-ENOTTY),
    }
}

fn stat(d: &Descriptor) -> Result<Stat, i64> {
    let failed = |e| fs::result(Err(e));
    match d {
        Descriptor::File(f) => Stat::of(&f.file).map_err(failed),
        Descriptor::Directory(d) => Stat::at(d.path()).map_err(failed),
        _ => Ok(Stat::device()),
    }
}

fn file<R>(fd: u64, f: impl FnOnce(&OpenFile) -> R) -> Result<R, i64> {
    match &*slot(fd)?.target {
        Descriptor::File(file) => Ok(f(file)),
        _ => Err(-EINVAL),
    }
}

fn socket<R>(fd: u64, f: impl FnOnce(&Socket) -> R) -> Result<R, i64> {
    const ENOTSOCK: i64 = 88;
    match &*slot(fd)?.target {
        Descriptor::Socket(s) => Ok(f(s)),
        _ => Err(-ENOTSOCK),
    }
}

fn pair(out: u64, flags: u64) -> Result<i64, i64> {
    let (a, b) = net::pair().map_err(|e| fs::result(Err(e)))?;
    for s in [&a, &b] {
        s.set_nonblocking(flags & NONBLOCK != 0);
    }
    let fds = [a, b].map(|s| opened(Descriptor::Socket(s), flags) as i32);
    // SAFETY: the caller's two ints.
    unsafe { *(out as *mut [i32; 2]) = fds };
    Ok(0)
}

unsafe fn call(number: u32, args: [u64; 6]) -> i64 {
    let run = std::panic::AssertUnwindSafe(|| {
        // SAFETY: per the caller.
        unsafe { answer(number, args) }.unwrap_or_else(|e| e)
    });
    let r = std::panic::catch_unwind(run).unwrap_or(-EIO);
    log::trace!("[{}] system call {number}{args:x?} = {r}", thread::tid());
    r
}

/// The answer to a system call, or minus an error number. Either side of the result may hold an
/// error.
#[allow(clippy::too_many_lines)]
unsafe fn answer(number: u32, [a, b, c, d, e, f]: [u64; 6]) -> Result<i64, i64> {
    let path = |at: u64| {
        // SAFETY: a NUL-terminated path.
        unsafe { fs::path(at as *const c_char) }
    };
    let done = |r: std::io::Result<()>| fs::result(r.map(|()| 0));
    // SAFETY: every pointer is the argument the Linux manual gives that place, from a caller
    // that keeps to it.
    Ok(unsafe {
        match number {
            // Files
            0 => read(a, bytes_mut(b, c))?,
            1 => write(a, bytes(b, c))?,
            3 => close(a),
            5 => {
                *(b as *mut Stat) = stat(&slot(a)?.target)?;
                0
            }
            8 => match &*slot(a)?.target {
                Descriptor::File(f) => f.seek(b as i64, c),
                Descriptor::Directory(d) => {
                    d.rewind();
                    0
                }
                _ => -ESPIPE,
            },
            17 => file(a, |f| f.read_at(bytes_mut(b, c), d))?,
            18 => file(a, |f| f.write_at(bytes(b, c), d))?,
            19 => vectored(b, c, |at, n| read(a, bytes_mut(at, n)))?,
            20 => vectored(b, c, |at, n| write(a, bytes(at, n)))?,
            32 => insert(slot(a)?),
            72 => control(a, b, c)?,
            // flock: see `control` for record locks.
            73 => 0,
            74 | 75 => file(a, |f| done(f.file.sync_all()))?,
            76 => done(
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(path(a)?)
                    .and_then(|f| f.set_len(b)),
            ),
            77 => file(a, |f| done(f.file.set_len(b)))?,
            79 => {
                let here = std::env::current_dir().map_err(|e| fs::result(Err(e)))?;
                let here = crate::unix_path(&here);
                let here = here.as_bytes_with_nul();
                if here.len() as u64 > b {
                    const ERANGE: i64 = 34;
                    return Err(-ERANGE);
                }
                bytes_mut(a, here.len() as u64).copy_from_slice(here);
                here.len() as i64
            }
            80 => done(std::env::set_current_dir(path(a)?)),
            // Files belong to the user, and Lyra makes its folders private itself.
            91 | 93 | 260 | 268 => 0,
            95 => 0o077,
            137 | 138 => {
                // struct statfs: type, block size, blocks, free, available, files, free files.
                let out = bytes_mut(b, 120);
                out.fill(0);
                let plenty = 1u64 << 24;
                for (i, v) in [0xef53, 4096, plenty, plenty, plenty, plenty, plenty]
                    .into_iter()
                    .enumerate()
                {
                    out[i * 8..i * 8 + 8].copy_from_slice(&u64::to_le_bytes(v));
                }
                0
            }
            217 => match &*slot(a)?.target {
                Descriptor::Directory(d) => d.read(bytes_mut(b, c & 0xffff_ffff)),
                _ => -ENOTDIR,
            },
            221 => 0,
            257 => open(b, c)?,
            258 => done(std::fs::create_dir(path(b)?)),
            262 => {
                let s = match bytes(b, 1)[0] {
                    0 if d & 0x1000 != 0 => stat(&slot(a)?.target)?,
                    _ => Stat::at(&path(b)?).map_err(|e| fs::result(Err(e)))?,
                };
                *(c as *mut Stat) = s;
                0
            }
            263 => done(if c & 0x200 != 0 {
                std::fs::remove_dir(path(b)?)
            } else {
                std::fs::remove_file(path(b)?)
            }),
            264 => done(std::fs::rename(path(b)?, path(d)?)),
            265 | 266 => -EPERM,
            // Links: Lyra's folders have none.
            267 => {
                if path(b)?.exists() {
                    -EINVAL
                } else {
                    -ENOENT
                }
            }
            269 => {
                if path(b)?.exists() {
                    0
                } else {
                    -ENOENT
                }
            }
            280 => fs::result(fs::set_times(
                &path(b)?,
                (c as *const [[i64; 2]; 2]).as_ref().copied(),
            )),
            285 => {
                const EOPNOTSUPP: i64 = 95;
                -EOPNOTSUPP
            }

            // Memory
            9 => {
                const ANONYMOUS: u64 = 0x20;
                let len = b as usize;
                if d & ANONYMOUS != 0 {
                    mem::map(len, c, d, None, 0)
                } else {
                    file(e, |file| mem::map(len, c, d, Some(&file.file), f))?
                }
            }
            10 => mem::protect(a as usize, b as usize, c),
            11 => mem::unmap(a as usize),
            25 => -fs::ENOMEM,
            // msync, madvise, mlock and munlock are advice here: Windows writes views back.
            26 | 28 | 149 | 150 => 0,

            // Time
            24 => {
                std::thread::yield_now();
                0
            }
            35 | 230 => {
                let (absolute, at) = if number == 35 {
                    (false, a)
                } else {
                    (b & 1 != 0, c)
                };
                let t = time_at(at).ok_or(-EINVAL)?;
                let left = if absolute { t - clock(a) } else { t };
                std::thread::sleep(Duration::from_nanos(left.max(0) as u64));
                0
            }
            96 => {
                let t = wall_clock();
                if a != 0 {
                    *(a as *mut [i64; 2]) = [t / 1_000_000_000, t % 1_000_000_000 / 1000];
                }
                0
            }
            100 => now() / 10_000_000,
            228 => {
                put_time(b, clock(a));
                0
            }
            229 => {
                put_time(b, 100);
                0
            }
            202 => futex(a, b, c as u32, d),

            // The process
            39 | 110 => std::process::id().into(),
            60 | 231 => std::process::exit(a as i32),
            63 => {
                let out = bytes_mut(a, 6 * 65);
                out.fill(0);
                for (i, s) in ["Linux", "localhost", "4.14.0", "#1", "x86_64"]
                    .iter()
                    .enumerate()
                {
                    out[i * 65..i * 65 + s.len()].copy_from_slice(s.as_bytes());
                }
                0
            }
            99 => {
                let (total, free) = memory();
                let out = bytes_mut(a, 112);
                out.fill(0);
                let mut put = |at: usize, v: u64| out[at..at + 8].copy_from_slice(&v.to_le_bytes());
                put(0, (now() / 1_000_000_000) as u64);
                put(32, total);
                put(40, free);
                out[104..108].copy_from_slice(&1u32.to_le_bytes());
                0
            }
            102 | 104 | 107 | 108 => USER.into(),
            // Signals don't exist here, so handlers and masks change nothing.
            13 | 14 | 131 | 157 => 0,
            186 => thread::tid().into(),
            318 => {
                fs::random(bytes_mut(a, b));
                b as i64
            }

            // Waiting
            7 | 271 => {
                let timeout = if number == 7 {
                    (c as i32 >= 0).then(|| i64::from(c as i32) * 1_000_000)
                } else {
                    time_at(c)
                };
                let fds = if b == 0 {
                    &mut []
                } else {
                    std::slice::from_raw_parts_mut(a as *mut PollFd, b as usize)
                };
                event::poll(fds, timeout)
            }
            270 => event::select(a as usize, [b, c, d].map(|s| s as *mut c_void), time_at(e)),
            291 => opened(Descriptor::Epoll(Epoll::default()), 0),
            233 => match &*slot(a)?.target {
                Descriptor::Epoll(p) => {
                    p.control(b, c as i32, (d as *const EpollEvent).as_ref().copied())
                }
                _ => -EINVAL,
            },
            232 | 281 => match &*slot(a)?.target {
                Descriptor::Epoll(p) => {
                    let out = std::slice::from_raw_parts_mut(b as *mut EpollEvent, c as usize);
                    p.wait(out, d as i32)
                }
                _ => -EINVAL,
            },
            283 => opened(Descriptor::Timer(Timer::new(a)), b),
            286 => match &*slot(a)?.target {
                Descriptor::Timer(t) => {
                    t.set(b & 1 != 0, *(c as *const [i64; 4]));
                    0
                }
                _ => -EINVAL,
            },
            // No signals, so this never becomes readable.
            289 => opened(Descriptor::Event(Event::new(0, false)), d),
            290 => opened(
                Descriptor::Event(Event::new(a & 0xffff_ffff, b & 1 != 0)),
                b,
            ),

            // Sockets
            41 => opened(Descriptor::Socket(Socket::new(a, b, c)?), b),
            42 => socket(a, |s| s.connect(b as _, c as u32 as usize))?,
            44 => socket(a, |s| s.send(bytes(b, c), d, e as _, f as u32 as usize))?,
            45 => socket(a, |s| s.receive(bytes_mut(b, c), d, e as _, f as _))?,
            48 => socket(a, |s| s.shutdown(b as i32))?,
            49 => socket(a, |s| s.bind(b as _, c as u32 as usize))?,
            50 => socket(a, |s| s.listen(b as i32))?,
            51 => socket(a, |s| s.name(false, b as _, c as _))?,
            52 => socket(a, |s| s.name(true, b as _, c as _))?,
            53 => pair(d, b)?,
            54 => socket(a, |s| s.set_option(b, c, bytes(d, e & 0xffff)))?,
            55 => socket(a, |s| s.option(b, c, d as _, e as _))?,
            288 => {
                let new = socket(a, |s| s.accept(b as _, c as _, d))??;
                opened(Descriptor::Socket(new), d)
            }
            293 => pair(a, b)?,
            16 => ioctl(a, b, c)?,

            _ => {
                log::debug!("Android code made system call {number}, which has no answer here");
                -ENOSYS
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vectored_call_stops_at_the_first_short_buffer() {
        let list = [[1u64, 100], [2, 0], [3, 10], [4, 10]];
        let run = |answers: &[i64]| {
            let (mut answers, mut asked) = (answers.iter(), Vec::new());
            // SAFETY: a list of 4 entries.
            let n = unsafe {
                vectored(list.as_ptr() as u64, 4, |at, _| {
                    asked.push(at);
                    Ok(*answers.next().unwrap())
                })
            };
            (n, asked)
        };
        assert_eq!(run(&[100, 10, 10]), (Ok(120), vec![1, 3, 4]));
        assert_eq!(run(&[100, 5]), (Ok(105), vec![1, 3]));
        assert_eq!(run(&[100, -EAGAIN]), (Ok(100), vec![1, 3]));
        assert_eq!(run(&[-EAGAIN]), (Ok(-EAGAIN), vec![1]));
    }

    #[test]
    fn closing_a_descriptor_leaves_a_new_one_of_its_number_watched() {
        let fd = opened(Descriptor::Null, 0);
        let (old, new) = (Arc::new(Descriptor::Null), descriptor(fd as i32).unwrap());
        let epoll = Epoll::default();
        // SAFETY: two numbers.
        let event = unsafe { std::mem::zeroed() };
        let watched = |epoll: &Epoll| epoll.control(3, fd as i32, Some(event)) == 0;
        assert_eq!(epoll.control(1, fd as i32, Some(event)), 0);
        epoll.forget(fd as i32, &old);
        assert!(watched(&epoll));
        epoll.forget(fd as i32, &new);
        assert!(!watched(&epoll));
        close(fd as u64);
    }
}
