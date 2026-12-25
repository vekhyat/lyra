//! `eventfd`, `timerfd` and `epoll`, which Apple's dispatch queues wait on.

use crate::fs::{EAGAIN, EBADF, EINVAL, ENOENT};
use crate::sys::{self, Descriptor, now};
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use windows_sys::Win32::System::Threading::{WaitOnAddress, WakeByAddressAll};

/// Changes whenever something below may have become ready; waiters sleep on it.
static CHANGES: AtomicU32 = AtomicU32::new(0);

fn changed() {
    CHANGES.fetch_add(1, Ordering::SeqCst);
    // SAFETY: a static.
    unsafe { WakeByAddressAll(CHANGES.as_ptr().cast()) };
}

/// Runs `ready` until it gives an answer or `timeout` (nanoseconds, `None` for ever) runs out.
/// `ready` also returns when a timer next fires, and is asked again then.
pub(crate) fn wait<R>(
    timeout: Option<i64>,
    mut ready: impl FnMut() -> (Option<R>, Option<i64>),
) -> Option<R> {
    let end = timeout.map(|t| now().saturating_add(t));
    loop {
        let seen = CHANGES.load(Ordering::SeqCst);
        let (answer, next) = ready();
        if answer.is_some() {
            return answer;
        }
        let left = end.map(|e| e - now());
        if left.is_some_and(|l| l <= 0) {
            return None;
        }
        let until = [left, next.map(|n| n - now())].into_iter().flatten().min();
        let ms = until.map_or(u32::MAX, sys::milliseconds);
        // SAFETY: a static and a word on the stack.
        unsafe { WaitOnAddress(CHANGES.as_ptr().cast(), (&raw const seen).cast(), 4, ms) };
    }
}

/// `eventfd`: a counter that is readable while it is not zero.
pub(crate) struct Event {
    /// The counter, and how often it was written.
    state: Mutex<(u64, u64)>,
    semaphore: bool,
}

impl Event {
    pub(crate) fn new(initial: u64, semaphore: bool) -> Event {
        Event {
            state: Mutex::new((initial, 0)),
            semaphore,
        }
    }

    pub(crate) fn add(&self, n: u64) {
        let mut state = crate::lock(&self.state);
        state.0 = state.0.saturating_add(n);
        state.1 += 1;
        drop(state);
        changed();
    }

    fn take(&self) -> Option<u64> {
        let mut state = crate::lock(&self.state);
        let n = if self.semaphore {
            state.0.min(1)
        } else {
            state.0
        };
        state.0 -= n;
        (n != 0).then_some(n)
    }
}

/// `timerfd`: readable once its time has come.
pub(crate) struct Timer {
    /// Wall-clock time rather than time since the computer started.
    wall: bool,
    state: Mutex<TimerState>,
}

#[derive(Default)]
struct TimerState {
    /// When it fires next, in nanoseconds of [`now`].
    at: Option<i64>,
    interval: i64,
    /// How often it was set.
    set: u64,
}

impl Timer {
    pub(crate) fn new(clock: u64) -> Timer {
        Timer {
            wall: clock == 0,
            state: Mutex::default(),
        }
    }

    /// `timerfd_settime`: interval and first time, each in seconds and nanoseconds.
    pub(crate) fn set(&self, absolute: bool, spec: [i64; 4]) {
        let time = |s: i64, ns: i64| s.saturating_mul(1_000_000_000).saturating_add(ns);
        let (interval, first) = (time(spec[0], spec[1]), time(spec[2], spec[3]));
        let at = (first != 0).then(|| match (absolute, self.wall) {
            (false, _) => now().saturating_add(first),
            (true, false) => first,
            (true, true) => now().saturating_add(first.saturating_sub(sys::wall_clock())),
        });
        let mut state = crate::lock(&self.state);
        (state.at, state.interval) = (at, interval);
        state.set += 1;
        drop(state);
        changed();
    }

    fn take(&self) -> Option<u64> {
        let mut state = crate::lock(&self.state);
        let (at, now) = (state.at?, now());
        if at > now {
            return None;
        }
        if state.interval <= 0 {
            state.at = None;
            return Some(1);
        }
        let missed = (now - at) / state.interval + 1;
        state.at = Some(at + missed * state.interval);
        Some(missed as u64)
    }
}

/// `read` of an event or a timer: its count as 8 bytes.
pub(crate) fn read(d: &Descriptor, buf: &mut [u8], block: bool) -> i64 {
    let Some(buf) = buf.first_chunk_mut::<8>() else {
        return -EINVAL;
    };
    let take = || match d {
        Descriptor::Event(e) => (e.take(), None),
        Descriptor::Timer(t) => (t.take(), crate::lock(&t.state).at),
        _ => (None, None),
    };
    match wait((!block).then_some(0), take) {
        Some(n) => {
            *buf = n.to_le_bytes();
            8
        }
        None => -EAGAIN,
    }
}

/// Whether an event or timer is readable, a number that changes when it is signalled again, and
/// when it will be readable by itself.
pub(crate) fn readable(d: &Descriptor) -> (bool, u64, Option<i64>) {
    match d {
        Descriptor::Event(e) => {
            let state = crate::lock(&e.state);
            (state.0 != 0, state.1, None)
        }
        Descriptor::Timer(t) => {
            let state = crate::lock(&t.state);
            let due = state.at.is_some_and(|at| at <= now());
            let fired = if due { state.at.unwrap_or(0) as u64 } else { 0 };
            (due, state.set ^ fired, state.at.filter(|_| !due))
        }
        _ => (false, 0, None),
    }
}

pub(crate) const IN: u32 = 1;
pub(crate) const OUT: u32 = 4;
pub(crate) const ERR: u32 = 8;
pub(crate) const HUP: u32 = 0x10;
const ONE_SHOT: u32 = 1 << 30;
const EDGE: u32 = 1 << 31;

/// One descriptor an epoll set watches.
struct Watch {
    target: Arc<Descriptor>,
    events: u32,
    data: u64,
    /// Reported once and waiting to be armed again.
    off: bool,
    /// The signal last reported, for edge-triggered watches.
    reported: Option<u64>,
}

#[derive(Default)]
pub(crate) struct Epoll {
    watches: Mutex<BTreeMap<i32, Watch>>,
}

/// `struct epoll_event`, packed on x86-64.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub(crate) struct EpollEvent {
    events: u32,
    data: u64,
}

impl Epoll {
    pub(crate) fn control(&self, op: u64, fd: i32, event: Option<EpollEvent>) -> i64 {
        const EEXIST: i64 = 17;
        let mut watches = crate::lock(&self.watches);
        if op == 2 {
            return watches.remove(&fd).map_or(-ENOENT, |_| 0);
        }
        let (Some(event), Some(target)) = (event, sys::descriptor(fd)) else {
            return -EBADF;
        };
        match op {
            1 if watches.contains_key(&fd) => return -EEXIST,
            3 if !watches.contains_key(&fd) => return -ENOENT,
            1 | 3 => {}
            _ => return -EINVAL,
        }
        watches.insert(
            fd,
            Watch {
                target,
                events: event.events,
                data: event.data,
                off: false,
                reported: None,
            },
        );
        drop(watches);
        changed();
        0
    }

    /// Forgets a closed descriptor, unless its number already belongs to a new one.
    pub(crate) fn forget(&self, fd: i32, closed: &Arc<Descriptor>) {
        let mut watches = crate::lock(&self.watches);
        if watches
            .get(&fd)
            .is_some_and(|w| Arc::ptr_eq(&w.target, closed))
        {
            watches.remove(&fd);
        }
    }

    /// Fills `out` with what is ready. How many, and when a timer fires next.
    fn collect(&self, out: &mut [EpollEvent]) -> (usize, Option<i64>) {
        let (mut n, mut next) = (0, None::<i64>);
        let mut watches = crate::lock(&self.watches);
        for w in watches.values_mut().filter(|w| !w.off) {
            if n == out.len() {
                break;
            }
            let (events, signal, at) = match &*w.target {
                Descriptor::Socket(s) => (s.poll(w.events, 0), None, Some(now() + SOCKET_POLL)),
                d => {
                    let (ready, signal, at) = readable(d);
                    (if ready { IN & w.events } else { 0 }, Some(signal), at)
                }
            };
            next = [next, at].into_iter().flatten().min();
            if events == 0 || (w.events & EDGE != 0 && signal.is_some() && signal == w.reported) {
                continue;
            }
            w.reported = signal;
            w.off = w.events & ONE_SHOT != 0;
            out[n] = EpollEvent {
                events,
                data: w.data,
            };
            n += 1;
        }
        (n, next)
    }

    /// `epoll_wait`, with a timeout in milliseconds or below zero for none.
    pub(crate) fn wait(&self, out: &mut [EpollEvent], timeout: i32) -> i64 {
        let timeout = (timeout >= 0).then(|| i64::from(timeout) * 1_000_000);
        let ready = || {
            let (n, next) = self.collect(out);
            ((n > 0).then_some(n), next)
        };
        wait(timeout, ready).map_or(0, |n| n as i64)
    }
}

/// Windows can't wait for sockets and for events in one call, so mixed waits look at the sockets
/// this often, in nanoseconds.
const SOCKET_POLL: i64 = 5_000_000;

/// `struct pollfd`.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct PollFd {
    pub(crate) fd: i32,
    pub(crate) events: i16,
    pub(crate) revents: i16,
}

/// `poll`, with a timeout in nanoseconds. How many entries are ready.
pub(crate) fn poll(fds: &mut [PollFd], timeout: Option<i64>) -> i64 {
    const INVALID: i16 = 0x20;
    let targets: Vec<_> = fds.iter().map(|f| sys::descriptor(f.fd)).collect();
    if let [Some(one)] = &targets[..]
        && let Descriptor::Socket(s) = &**one
    {
        let ms = timeout.map_or(-1, |t| sys::milliseconds(t).min(i32::MAX as u32) as i32);
        fds[0].revents = s.poll(fds[0].events as u16 as u32, ms) as i16;
        return i64::from(fds[0].revents != 0);
    }
    let ready = || {
        let (mut n, mut next) = (0, None::<i64>);
        for (f, target) in fds.iter_mut().zip(&targets) {
            let (events, at) = match target.as_deref() {
                _ if f.fd < 0 => (0, None),
                None => (INVALID, None),
                Some(Descriptor::Socket(s)) => (
                    s.poll(f.events as u16 as u32, 0) as i16,
                    Some(now() + SOCKET_POLL),
                ),
                Some(d @ (Descriptor::Event(_) | Descriptor::Timer(_))) => {
                    let (ready, _, at) = readable(d);
                    (if ready { f.events & IN as i16 } else { 0 }, at)
                }
                Some(_) => (f.events & (IN | OUT) as i16, None),
            };
            f.revents = events;
            n += i64::from(events != 0);
            next = [next, at].into_iter().flatten().min();
        }
        ((n > 0).then_some(n), next)
    };
    wait(timeout, ready).unwrap_or(0)
}

/// `select`, over three bit sets (NULL for none).
///
/// # Safety
/// Each set is NULL or holds `count` bits, rounded up to whole words.
pub(crate) unsafe fn select(count: usize, sets: [*mut c_void; 3], timeout: Option<i64>) -> i64 {
    let bit = |set: *mut c_void, fd: usize| {
        // SAFETY: per the caller.
        !set.is_null() && unsafe { *set.cast::<u64>().add(fd / 64) } >> (fd % 64) & 1 != 0
    };
    let mut fds = Vec::new();
    for fd in 0..count {
        let events = (u32::from(bit(sets[0], fd)) * IN) | (u32::from(bit(sets[1], fd)) * OUT);
        if events != 0 || bit(sets[2], fd) {
            fds.push(PollFd {
                fd: fd as i32,
                events: events as i16,
                revents: 0,
            });
        }
    }
    if poll(&mut fds, timeout) < 0 {
        return -EBADF;
    }
    let mut n = 0;
    for (set, mask) in sets.into_iter().zip([IN | HUP | ERR, OUT | ERR, 0]) {
        if set.is_null() {
            continue;
        }
        let asked: Vec<bool> = fds.iter().map(|f| bit(set, f.fd as usize)).collect();
        // SAFETY: per the caller.
        unsafe { std::ptr::write_bytes(set.cast::<u64>(), 0, count.div_ceil(64)) };
        for (f, asked) in fds.iter().zip(asked) {
            if asked && f.revents as u32 & mask != 0 {
                let fd = f.fd as usize;
                // SAFETY: per the caller.
                unsafe { *set.cast::<u64>().add(fd / 64) |= 1 << (fd % 64) };
                n += 1;
            }
        }
    }
    n
}
