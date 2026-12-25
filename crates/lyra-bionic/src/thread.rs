//! Threads as Bionic knows them, and the way out of an `abort`.
//!
//! Bionic keeps a table of words per thread and finds it through `fs:0`; the second word points
//! at the thread's own record. Compilers read the stack guard from `fs:0x28`. Windows keeps 64
//! words per thread at a fixed place in its own thread block, at `gs:0x1480`, handed out by
//! `TlsAlloc`. One of them stands in for `fs:0` and one for `fs:0x28`.

use std::arch::naked_asm;
use std::cell::Cell;
use std::ffi::{c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::Threading::{
    CREATE_SUSPENDED, CreateThread, GetCurrentProcessId, GetCurrentThreadStackLimits, INFINITE,
    ResumeThread, TlsAlloc, TlsGetValue, TlsSetValue, WaitForSingleObject,
};

/// Where Windows keeps `TlsAlloc`'s first 64 words, from `gs`.
const TLS_SLOTS: u32 = 0x1480;
/// Bionic's words per thread.
const SLOTS: usize = 0x94;
/// The first word that is a `pthread_key_t`; Bionic uses those before it.
const FIRST_KEY: usize = 7;
/// The word that points at the thread's record.
const SLOT_THREAD: usize = 1;
/// Least stack an Android thread gets, committed up front: Android code does not touch new
/// stack pages in the order Windows needs to grow a stack.
const STACK: usize = 1 << 20;

const JOINABLE: u8 = 0;
const DETACHED: u8 = 1;
const EXITED: u8 = 2;

struct Words {
    /// Stands in for `fs:0`.
    table: u32,
    /// Stands in for `fs:0x28`.
    canary: u32,
    canary_value: usize,
}

static WORDS: OnceLock<Words> = OnceLock::new();

/// What Bionic reads of its `pthread_internal_t`, then what this module keeps.
#[repr(C)]
struct Record {
    _links: [usize; 2],
    /// Bionic's locks keep the owner in 16 bits, so these are handed out here.
    tid: i32,
    pid: i32,
    _bionic: [usize; 64],
    handle: HANDLE,
    state: AtomicU8,
    start: usize,
    arg: usize,
    result: usize,
    /// The stack pointer [`enter`] saved for `pthread_exit`.
    exit: usize,
}

/// A thread's words and its record.
#[repr(C)]
struct Block {
    slots: [usize; SLOTS],
    record: Record,
}

/// Bionic's thread numbers in use.
static TIDS: std::sync::Mutex<Vec<bool>> = std::sync::Mutex::new(Vec::new());

fn new_tid() -> i32 {
    let mut used = crate::lock(&TIDS);
    let free = used.iter().position(|u| !u).unwrap_or(used.len());
    if free == used.len() {
        used.push(true);
    }
    used[free] = true;
    free as i32 + 1
}

/// Takes the two thread-local words. Call before any Android code is patched or run.
pub(crate) fn init() -> Result<(), String> {
    if WORDS.get().is_some() {
        return Ok(());
    }
    // SAFETY: no preconditions.
    let (table, canary) = unsafe { (TlsAlloc(), TlsAlloc()) };
    if table >= 64 || canary >= 64 {
        return Err("Windows has no thread-local words left for the Android libraries".into());
    }
    let mut value = [0; 8];
    crate::fs::random(&mut value);
    // The first byte stays zero, as on Android, so that a string can't run over it.
    value[0] = 0;
    let _ = WORDS.set(Words {
        table,
        canary,
        canary_value: usize::from_le_bytes(value),
    });
    Ok(())
}

/// Points reads of `fs:0` and `fs:0x28` at the words that stand in for them. The instruction,
/// `mov reg, fs:[disp32]`, is as long as `mov reg, gs:[disp32]`.
pub(crate) fn redirect_thread_reads(code: &mut [u8]) {
    let words = WORDS.get().expect("init runs first");
    for i in 0..code.len().saturating_sub(8) {
        let at = &mut code[i..i + 9];
        // fs prefix, a 64-bit mov from memory, any register, a plain 32-bit address below 256.
        let is_read = at[0] == 0x64
            && matches!(at[1], 0x48 | 0x4c)
            && at[2] == 0x8b
            && at[3] & 0xc7 == 0x04
            && at[4] == 0x25
            && at[6..9] == [0, 0, 0];
        let word = match at[5] {
            0 if is_read => words.table,
            0x28 if is_read => words.canary,
            _ => continue,
        };
        at[0] = 0x65;
        at[5..9].copy_from_slice(&(TLS_SLOTS + word * 8).to_le_bytes());
    }
}

fn current() -> *mut Block {
    let Some(words) = WORDS.get() else {
        return ptr::null_mut();
    };
    // SAFETY: a word this module allocated.
    unsafe { TlsGetValue(words.table) }.cast()
}

fn new_block() -> *mut Block {
    // SAFETY: a Block of zeroes is valid.
    let mut block: Box<Block> = unsafe { Box::new_zeroed().assume_init() };
    block.record.tid = new_tid();
    // SAFETY: no preconditions.
    block.record.pid = unsafe { GetCurrentProcessId() } as i32;
    let block = Box::into_raw(block);
    // SAFETY: just allocated.
    unsafe {
        (*block).slots[0] = block as usize;
        (*block).slots[SLOT_THREAD] = &raw mut (*block).record as usize;
    }
    block
}

unsafe fn free_block(block: *mut Block) {
    // SAFETY: a finished thread's block, freed once.
    let block = unsafe { Box::from_raw(block) };
    crate::lock(&TIDS)[block.record.tid as usize - 1] = false;
    if !block.record.handle.is_null() {
        // SAFETY: the thread's handle, closed once.
        unsafe { CloseHandle(block.record.handle) };
    }
}

fn set_current(block: *mut Block) {
    let words = WORDS.get().expect("init runs first");
    // SAFETY: words this module allocated.
    unsafe {
        TlsSetValue(words.table, block.cast());
        TlsSetValue(words.canary, words.canary_value as *const c_void);
    }
}

/// The destructor of each `pthread_key_t` handed out, or 0. Bionic keeps such a list too, but does
/// not export the function that goes through it when a thread ends.
static KEYS: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());

/// `pthread_key_create`. A key is the number of one of the thread's words, which is where Bionic's
/// `pthread_getspecific` looks for its value.
pub(crate) unsafe extern "sysv64" fn key_create(out: *mut c_int, destructor: usize) -> c_int {
    let mut keys = crate::lock(&KEYS);
    let key = FIRST_KEY + keys.len();
    if key >= SLOTS {
        return EAGAIN;
    }
    keys.push(destructor);
    // SAFETY: the caller's out slot.
    unsafe { *out = key as c_int };
    0
}

/// `pthread_key_delete`. The number isn't handed out again, since threads may still hold a value.
pub(crate) extern "sysv64" fn key_delete(key: c_int) -> c_int {
    let index = (key as usize).wrapping_sub(FIRST_KEY);
    match crate::lock(&KEYS).get_mut(index) {
        Some(destructor) => {
            *destructor = 0;
            0
        }
        None => EINVAL,
    }
}

/// `pthread_setspecific`. Bionic's refuses keys that are not in its own list.
pub(crate) extern "sysv64" fn key_set(key: c_int, value: usize) -> c_int {
    let index = (key as usize).wrapping_sub(FIRST_KEY);
    if index >= crate::lock(&KEYS).len() {
        return EINVAL;
    }
    // SAFETY: a word of the running thread's own block.
    unsafe { (*current()).slots[key as usize] = value };
    0
}

/// Runs the destructors of this thread's `pthread_key_t` values, again while they set new ones,
/// but at most four times, as Bionic does.
fn clean_keys() {
    let block = current();
    for _ in 0..4 {
        let mut ran = false;
        for key in FIRST_KEY..SLOTS {
            // SAFETY: a word of the running thread's own block.
            let value = unsafe { (*block).slots[key] };
            // Looked up one at a time: a destructor may delete the next key.
            let destructor = crate::lock(&KEYS).get(key - FIRST_KEY).copied();
            let destructor = destructor.unwrap_or(0);
            if value == 0 || destructor == 0 {
                continue;
            }
            // SAFETY: as above, and the function given for this key, with a value set for it.
            unsafe {
                (*block).slots[key] = 0;
                std::mem::transmute::<usize, extern "sysv64" fn(usize)>(destructor)(value)
            };
            ran = true;
        }
        if !ran {
            return;
        }
    }
}

/// Undoes [`attach`] when the thread ends.
struct Attached(*mut Block);

impl Drop for Attached {
    fn drop(&mut self) {
        clean_keys();
        set_current(ptr::null_mut());
        // SAFETY: made by `attach` for this thread alone.
        unsafe { free_block(self.0) };
    }
}

/// Makes a thread that Windows or Rust started one that Android code can run on.
fn attach() {
    thread_local!(static HERE: Cell<Option<Attached>> = const { Cell::new(None) });
    if !current().is_null() {
        return;
    }
    let block = new_block();
    set_current(block);
    HERE.with(|h| h.set(Some(Attached(block))));
    commit_stack();
}

/// Touches the next [`STACK`] bytes of this thread's stack in order, so that they exist.
fn commit_stack() {
    let (mut low, mut high) = (0, 0);
    // SAFETY: two out slots.
    unsafe { GetCurrentThreadStackLimits(&mut low, &mut high) };
    let here = &raw const low as usize;
    // The last pages are the guard that reports an overflow.
    let end = here.saturating_sub(STACK).max(low + 0x10000);
    let mut at = here & !4095;
    while at > end {
        // SAFETY: inside this thread's stack; reading its guard page makes Windows extend it.
        unsafe { (at as *const u8).read_volatile() };
        at -= 4096;
    }
}

/// Calls `body(ctx)` after saving the stack pointer in `*slot`. Returns 0 when it returned and 1
/// when [`leave`] ended it.
#[unsafe(naked)]
unsafe extern "sysv64" fn enter(
    body: extern "sysv64" fn(*mut c_void),
    ctx: *mut c_void,
    slot: *mut usize,
) -> c_int {
    naked_asm!(
        "push rbx",
        "push rbp",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "sub rsp, 8",
        "mov [rdx], rsp",
        "mov rax, rdi",
        "mov rdi, rsi",
        "call rax",
        "xor eax, eax",
        "add rsp, 8",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbp",
        "pop rbx",
        "ret",
    )
}

/// Returns 1 from the [`enter`] that saved `rsp`, dropping every frame above it.
#[unsafe(naked)]
unsafe extern "sysv64" fn leave(rsp: usize) -> ! {
    naked_asm!(
        "mov rsp, rdi",
        "mov eax, 1",
        "add rsp, 8",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbp",
        "pop rbx",
        "ret",
    )
}

thread_local! {
    /// The stack pointer of the innermost [`guarded`] call, or 0.
    static INNERMOST: Cell<usize> = const { Cell::new(0) };
}

/// Android code aborted inside a guarded call.
#[derive(Debug)]
pub struct Aborted;

/// Runs `f`, which may call Android code. [`Aborted`] when that code called `abort`: an uncaught
/// C++ exception ends that way. `f` must hold nothing that needs dropping across its calls,
/// since an abort skips the rest of it without unwinding.
pub fn guarded<R, F: FnOnce() -> R>(f: F) -> Result<R, Aborted> {
    type State<F, R> = (Option<F>, Option<std::thread::Result<R>>, usize);

    extern "sysv64" fn body<R, F: FnOnce() -> R>(ctx: *mut c_void) {
        // SAFETY: the State below, borrowed for this call alone.
        let state = unsafe { &mut *ctx.cast::<State<F, R>>() };
        INNERMOST.set(state.2);
        if let Some(f) = state.0.take() {
            state.1 = Some(catch_unwind(AssertUnwindSafe(f)));
        }
    }

    attach();
    let mut state: State<F, R> = (Some(f), None, 0);
    let ctx = &raw mut state;
    let outer = INNERMOST.get();
    // SAFETY: `body` matches the state's types, and the state outlives the call.
    let aborted = unsafe { enter(body::<R, F>, ctx.cast(), &raw mut (*ctx).2) } != 0;
    INNERMOST.set(outer);
    match state.1 {
        Some(Ok(r)) if !aborted => Ok(r),
        Some(Err(panic)) => resume_unwind(panic),
        _ => Err(Aborted),
    }
}

/// `abort`: back to the innermost guard on this thread, or the end of the process.
pub(crate) extern "sysv64" fn abort() -> ! {
    let guard = INNERMOST.replace(0);
    if guard != 0 {
        // SAFETY: saved by an `enter` that is still running on this thread.
        unsafe { leave(guard) };
    }
    log::error!("Android code aborted outside any call that can recover");
    std::process::abort()
}

extern "sysv64" fn thread_body(ctx: *mut c_void) {
    // SAFETY: the running thread's own block.
    unsafe {
        let block = ctx.cast::<Block>();
        let start: extern "sysv64" fn(usize) -> usize = std::mem::transmute((*block).record.start);
        (*block).record.result = start((*block).record.arg);
    }
}

unsafe extern "system" fn thread_main(ctx: *mut c_void) -> u32 {
    let block = ctx.cast::<Block>();
    set_current(block);
    // SAFETY: the block lives until this thread is done with it.
    unsafe {
        enter(thread_body, ctx, &raw mut (*block).record.exit);
        clean_keys();
        set_current(ptr::null_mut());
        if (*block).record.state.swap(EXITED, Ordering::AcqRel) == DETACHED {
            free_block(block);
        }
    }
    0
}

/// `pthread_attr_t`: flags (1: detached), stack address, stack size.
#[repr(C)]
pub(crate) struct Attributes {
    flags: u32,
    _stack: usize,
    stack_size: usize,
}

const EAGAIN: c_int = 11;
const EINVAL: c_int = 22;

pub(crate) unsafe extern "sysv64" fn create(
    out: *mut usize,
    attributes: *const Attributes,
    start: usize,
    arg: usize,
) -> c_int {
    // SAFETY: NULL or the caller's attributes.
    let (detached, stack) = unsafe { attributes.as_ref() }.map_or((false, STACK), |a| {
        (a.flags & 1 != 0, a.stack_size.max(STACK))
    });
    let block = new_block();
    // SAFETY: a fresh block; the thread starts only once its handle is stored.
    unsafe {
        let r = &mut (*block).record;
        (r.start, r.arg) = (start, arg);
        r.state = AtomicU8::new(if detached { DETACHED } else { JOINABLE });
        let ctx = block.cast();
        let flags = CREATE_SUSPENDED;
        r.handle = CreateThread(
            ptr::null(),
            stack,
            Some(thread_main),
            ctx,
            flags,
            ptr::null_mut(),
        );
        if r.handle.is_null() {
            free_block(block);
            return EAGAIN;
        }
        let handle = r.handle;
        if !out.is_null() {
            *out = &raw mut (*block).record as usize;
        }
        ResumeThread(handle);
    }
    0
}

/// The block a `pthread_t`, the address of its record, belongs to.
fn block_of(thread: usize) -> *mut Block {
    (thread - std::mem::offset_of!(Block, record)) as *mut Block
}

pub(crate) unsafe extern "sysv64" fn join(thread: usize, result: *mut usize) -> c_int {
    let block = block_of(thread);
    // SAFETY: a joinable thread, joined once.
    unsafe {
        WaitForSingleObject((*block).record.handle, INFINITE);
        if !result.is_null() {
            *result = (*block).record.result;
        }
        free_block(block);
    }
    0
}

pub(crate) unsafe extern "sysv64" fn detach(thread: usize) -> c_int {
    let block = block_of(thread);
    // SAFETY: a thread that is neither joined nor detached yet.
    unsafe {
        if (*block).record.state.swap(DETACHED, Ordering::AcqRel) == EXITED {
            free_block(block);
        }
    }
    0
}

pub(crate) unsafe extern "sysv64" fn exit(result: usize) -> ! {
    let block = current();
    // SAFETY: a thread `create` started, inside its `enter`.
    unsafe {
        (*block).record.result = result;
        leave((*block).record.exit)
    }
}

/// The running thread's number, as Bionic's `gettid` gives it.
pub(crate) fn tid() -> i32 {
    let block = current();
    if block.is_null() {
        return 0;
    }
    // SAFETY: the running thread's own block.
    unsafe { (*block).record.tid }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn a_threads_values_are_cleaned_up_when_it_ends() {
        static KEY: AtomicUsize = AtomicUsize::new(0);
        static CLEANED: AtomicUsize = AtomicUsize::new(0);
        extern "sysv64" fn clean(value: usize) {
            CLEANED.fetch_add(value, Ordering::SeqCst);
        }
        extern "sysv64" fn body(value: usize) -> usize {
            assert_eq!(key_set(KEY.load(Ordering::SeqCst) as c_int, value), 0);
            value + 1
        }

        init().unwrap();
        let mut key = 0;
        // SAFETY: an out slot, and a function that takes the key's value.
        let rc = unsafe { key_create(&mut key, clean as *const () as usize) };
        assert_eq!(rc, 0);
        KEY.store(key as usize, Ordering::SeqCst);

        // A thread Android code starts.
        let (mut thread, mut result) = (0, 0);
        // SAFETY: out slots, default attributes and a function of the right type.
        unsafe {
            let start = body as *const () as usize;
            assert_eq!(create(&mut thread, ptr::null(), start, 40), 0);
            assert_eq!(join(thread, &mut result), 0);
        }
        assert_eq!((result, CLEANED.load(Ordering::SeqCst)), (41, 40));

        // A thread of Rust's that runs Android code.
        std::thread::spawn(|| guarded(|| body(2)).unwrap())
            .join()
            .unwrap();
        assert_eq!(CLEANED.load(Ordering::SeqCst), 42);

        // A deleted key's function is never called.
        assert_eq!(key_delete(key), 0);
        std::thread::spawn(|| guarded(|| body(8)).unwrap())
            .join()
            .unwrap();
        assert_eq!(CLEANED.load(Ordering::SeqCst), 42);
        assert_eq!((key_delete(3), key_set(3, 1)), (EINVAL, EINVAL));
    }
}
