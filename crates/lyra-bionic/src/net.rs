//! Linux sockets over Windows sockets: addresses, options and error numbers differ.

use crate::event::{ERR, HUP, IN, OUT};
use crate::fs::{EAGAIN, EINVAL, EIO};
use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr;
use std::sync::Once;
use windows_sys::Win32::Networking::WinSock as ws;

const AF_INET: u16 = 2;
/// Linux's number; Windows has [`ws::AF_INET6`].
const AF_INET6: u16 = 10;
const EINPROGRESS: i64 = 115;
const ENOTCONN: i64 = 107;
const ENOPROTOOPT: i64 = 92;
const EAFNOSUPPORT: i64 = 97;

/// The Linux error number for a Windows Sockets one.
fn errno(code: i32) -> i64 {
    match code {
        10004 => 4,
        10013 => 13,
        10014 => 14,
        10022 => EINVAL,
        10024 => 24,
        10035 => EAGAIN,
        10036 => EINPROGRESS,
        10037 => 114,
        10038..=10044 => i64::from(code) - 9950,
        10045 => 95,
        10046 => 96,
        10047 => EAFNOSUPPORT,
        10048 => 98,
        10049 => 99,
        10050 => 100,
        10051 => 101,
        10052 => 102,
        10053 => 103,
        10054 => 104,
        10055 => 105,
        10056 => 106,
        10057 => ENOTCONN,
        10058 => 108,
        10060 => 110,
        10061 => 111,
        10064 => 112,
        10065 => 113,
        _ => EIO,
    }
}

fn last_error() -> i64 {
    // SAFETY: no preconditions.
    errno(unsafe { ws::WSAGetLastError() })
}

/// 0 or more as it is, a failure as minus the error number.
fn result(r: i32) -> i64 {
    if r < 0 { -last_error() } else { r.into() }
}

pub(crate) fn start() {
    static STARTED: Once = Once::new();
    STARTED.call_once(|| {
        // SAFETY: an out slot; plain data.
        unsafe {
            let mut data = std::mem::zeroed();
            ws::WSAStartup(0x202, &mut data);
        }
    });
}

pub(crate) struct Socket {
    socket: ws::SOCKET,
}

impl Drop for Socket {
    fn drop(&mut self) {
        // SAFETY: this socket, closed once.
        unsafe { ws::closesocket(self.socket) };
    }
}

/// Room for any address, as Windows lays it out.
type Address = [u8; 128];

/// A Linux address as Windows takes it: only the number of the IPv6 family differs.
unsafe fn to_windows(at: *const c_void, len: usize) -> Result<(Address, i32), i64> {
    let mut a = [0; 128];
    if at.is_null() || !(2..=128).contains(&len) {
        return Err(-EINVAL);
    }
    // SAFETY: the caller's address of `len` bytes.
    unsafe { ptr::copy_nonoverlapping(at.cast(), a.as_mut_ptr(), len) };
    match u16::from_le_bytes([a[0], a[1]]) {
        AF_INET6 => a[..2].copy_from_slice(&ws::AF_INET6.to_le_bytes()),
        AF_INET | 0 => {}
        _ => return Err(-EAFNOSUPPORT),
    }
    Ok((a, len as i32))
}

/// Writes a Windows address to the caller's buffer the way Linux does.
unsafe fn from_windows(mut a: Address, len: i32, out: *mut c_void, out_len: *mut u32) {
    if out.is_null() || out_len.is_null() {
        return;
    }
    if u16::from_le_bytes([a[0], a[1]]) == ws::AF_INET6 {
        a[..2].copy_from_slice(&AF_INET6.to_le_bytes());
    }
    // SAFETY: the caller's buffer of `*out_len` bytes.
    unsafe {
        let n = (len.max(0) as usize).min(*out_len as usize);
        ptr::copy_nonoverlapping(a.as_ptr(), out.cast(), n);
        *out_len = len as u32;
    }
}

const SOCK_NONBLOCK: u64 = 0x800;
const MSG_DONTWAIT: u64 = 0x40;
/// `MSG_OOB`, `MSG_PEEK` and `MSG_DONTROUTE` mean the same on both.
const MSG_COMMON: u64 = 7;

impl Socket {
    fn adopt(socket: ws::SOCKET) -> Socket {
        Socket { socket }
    }

    pub(crate) fn new(family: u64, kind: u64, protocol: u64) -> Result<Socket, i64> {
        start();
        let family = match family as u16 {
            AF_INET => ws::AF_INET,
            AF_INET6 => ws::AF_INET6,
            _ => return Err(-EAFNOSUPPORT),
        };
        // SAFETY: plain values.
        let s = unsafe { ws::socket(family.into(), (kind & 0xf) as i32, protocol as i32) };
        if s == ws::INVALID_SOCKET {
            return Err(-last_error());
        }
        let socket = Socket::adopt(s);
        if kind & 0xf == ws::SOCK_STREAM as u64 {
            socket.notice_dead_connections();
        }
        if kind & SOCK_NONBLOCK != 0 {
            socket.set_nonblocking(true);
        }
        Ok(socket)
    }

    /// Ends a connection whose other end stopped answering, within seconds. Apple's libraries
    /// keep connections open between requests and would wait on a dead one for up to 20 seconds
    /// (see `UNACKNOWLEDGED` in lyra-fairplay, which does this on Linux).
    fn notice_dead_connections(&self) {
        let tcp = ws::IPPROTO_TCP;
        for (level, option, value) in [
            (ws::SOL_SOCKET, ws::SO_KEEPALIVE, 1),
            (tcp, ws::TCP_KEEPIDLE, 2),
            (tcp, ws::TCP_KEEPINTVL, 1),
            (tcp, ws::TCP_KEEPCNT, 3),
            (tcp, ws::TCP_MAXRT, 4),
        ] {
            let _ = self.set(level, option, &i32::to_le_bytes(value));
        }
    }

    pub(crate) fn set_nonblocking(&self, on: bool) {
        let mut value = u32::from(on);
        // SAFETY: an open socket and a word on the stack.
        unsafe { ws::ioctlsocket(self.socket, ws::FIONBIO, &mut value) };
    }

    pub(crate) fn available(&self) -> Result<u32, i64> {
        let mut n = 0;
        // SAFETY: an open socket and an out slot.
        match unsafe { ws::ioctlsocket(self.socket, ws::FIONREAD, &mut n) } {
            0 => Ok(n),
            _ => Err(-last_error()),
        }
    }

    /// The `events` (`poll`'s numbers) that are ready within `ms` milliseconds, below zero for
    /// no limit.
    pub(crate) fn poll(&self, events: u32, ms: i32) -> u32 {
        let mut want = 0;
        if events & IN != 0 {
            want |= ws::POLLRDNORM;
        }
        if events & OUT != 0 {
            want |= ws::POLLWRNORM;
        }
        let mut fd = ws::WSAPOLLFD {
            fd: self.socket,
            events: want,
            revents: 0,
        };
        // SAFETY: one entry.
        if unsafe { ws::WSAPoll(&mut fd, 1, ms) } < 0 {
            return ERR;
        }
        let has = |bit: i16, linux: u32| if fd.revents & bit != 0 { linux } else { 0 };
        // A connection the other end closed reads as readable too, as on Linux.
        has(ws::POLLRDNORM, IN)
            | has(ws::POLLWRNORM, OUT)
            | has(ws::POLLERR, ERR)
            | has(ws::POLLHUP, HUP | events & IN)
    }

    pub(crate) unsafe fn connect(&self, at: *const c_void, len: usize) -> i64 {
        // SAFETY: the caller's address.
        let (address, len) = match unsafe { to_windows(at, len) } {
            Ok(a) => a,
            Err(e) => return e,
        };
        // SAFETY: an open socket and a whole address.
        match result(unsafe { ws::connect(self.socket, address.as_ptr().cast(), len) }) {
            // Windows says "would block" where Linux says "in progress".
            e if e == -EAGAIN => -EINPROGRESS,
            r => r,
        }
    }

    pub(crate) unsafe fn bind(&self, at: *const c_void, len: usize) -> i64 {
        // SAFETY: the caller's address.
        match unsafe { to_windows(at, len) } {
            // SAFETY: an open socket and a whole address.
            Ok((a, n)) => result(unsafe { ws::bind(self.socket, a.as_ptr().cast(), n) }),
            Err(e) => e,
        }
    }

    pub(crate) fn listen(&self, backlog: i32) -> i64 {
        // SAFETY: an open socket.
        result(unsafe { ws::listen(self.socket, backlog) })
    }

    pub(crate) unsafe fn accept(
        &self,
        out: *mut c_void,
        out_len: *mut u32,
        flags: u64,
    ) -> Result<Socket, i64> {
        let (mut a, mut len) = ([0; 128], 128);
        // SAFETY: an open socket and room for any address.
        let s = unsafe { ws::accept(self.socket, a.as_mut_ptr().cast(), &mut len) };
        if s == ws::INVALID_SOCKET {
            return Err(-last_error());
        }
        // SAFETY: the caller's buffer.
        unsafe { from_windows(a, len, out, out_len) };
        let socket = Socket::adopt(s);
        socket.set_nonblocking(flags & SOCK_NONBLOCK != 0);
        Ok(socket)
    }

    pub(crate) unsafe fn name(&self, peer: bool, out: *mut c_void, out_len: *mut u32) -> i64 {
        let (mut a, mut len): (Address, i32) = ([0; 128], 128);
        let at = a.as_mut_ptr().cast();
        // SAFETY: an open socket and room for any address.
        let r = result(unsafe {
            if peer {
                ws::getpeername(self.socket, at, &mut len)
            } else {
                ws::getsockname(self.socket, at, &mut len)
            }
        });
        if r == 0 {
            // SAFETY: the caller's buffer.
            unsafe { from_windows(a, len, out, out_len) };
        }
        r
    }

    pub(crate) unsafe fn send(
        &self,
        data: &[u8],
        flags: u64,
        to: *const c_void,
        to_len: usize,
    ) -> i64 {
        if flags & MSG_DONTWAIT != 0 && self.poll(OUT, 0) == 0 {
            return -EAGAIN;
        }
        let (at, len) = (data.as_ptr(), data.len().min(i32::MAX as usize) as i32);
        let flags = (flags & MSG_COMMON) as i32;
        // SAFETY: an open socket, the caller's data and address.
        unsafe {
            if to.is_null() {
                return result(ws::send(self.socket, at, len, flags));
            }
            match to_windows(to, to_len) {
                Ok((a, n)) => result(ws::sendto(
                    self.socket,
                    at,
                    len,
                    flags,
                    a.as_ptr().cast(),
                    n,
                )),
                Err(e) => e,
            }
        }
    }

    pub(crate) unsafe fn receive(
        &self,
        buf: &mut [u8],
        flags: u64,
        from: *mut c_void,
        from_len: *mut u32,
    ) -> i64 {
        if flags & MSG_DONTWAIT != 0 && self.poll(IN, 0) == 0 {
            return -EAGAIN;
        }
        let (at, len) = (buf.as_mut_ptr(), buf.len().min(i32::MAX as usize) as i32);
        let flags = (flags & MSG_COMMON) as i32;
        let (mut a, mut n): (Address, i32) = ([0; 128], 128);
        // SAFETY: an open socket and the caller's buffers.
        unsafe {
            if from.is_null() {
                return result(ws::recv(self.socket, at, len, flags));
            }
            let to = a.as_mut_ptr().cast();
            let r = result(ws::recvfrom(self.socket, at, len, flags, to, &mut n));
            if r >= 0 {
                from_windows(a, n, from, from_len);
            }
            r
        }
    }

    pub(crate) fn shutdown(&self, how: i32) -> i64 {
        // SAFETY: an open socket.
        result(unsafe { ws::shutdown(self.socket, how) })
    }

    fn set(&self, level: i32, option: i32, value: &[u8]) -> i64 {
        // SAFETY: an open socket and a value of the length given.
        result(unsafe {
            ws::setsockopt(
                self.socket,
                level,
                option,
                value.as_ptr(),
                value.len() as i32,
            )
        })
    }

    pub(crate) fn set_option(&self, level: u64, option: u64, value: &[u8]) -> i64 {
        let Some((level, option)) = windows_option(level, option) else {
            return -ENOPROTOOPT;
        };
        if is_timeout(level, option) {
            // Linux takes seconds and microseconds, Windows milliseconds.
            let word = |i: usize| {
                value
                    .get(i * 8..i * 8 + 8)
                    .map(|b| i64::from_le_bytes(b.try_into().expect("8 bytes")))
            };
            let (Some(s), Some(us)) = (word(0), word(1)) else {
                return -EINVAL;
            };
            let ms = (s * 1000 + (us + 999) / 1000).clamp(0, i64::from(i32::MAX));
            return self.set(level, option, &(ms as u32).to_le_bytes());
        }
        self.set(level, option, value)
    }

    pub(crate) unsafe fn option(
        &self,
        level: u64,
        option: u64,
        out: *mut c_void,
        out_len: *mut u32,
    ) -> i64 {
        let Some((level, option)) = windows_option(level, option) else {
            return -ENOPROTOOPT;
        };
        let (mut value, mut len) = ([0u8; 128], 128);
        // SAFETY: an open socket and out slots.
        let r = result(unsafe {
            ws::getsockopt(self.socket, level, option, value.as_mut_ptr(), &mut len)
        });
        if r < 0 {
            return r;
        }
        if (level, option) == (ws::SOL_SOCKET, ws::SO_ERROR) {
            let code = i32::from_le_bytes([value[0], value[1], value[2], value[3]]);
            let linux = if code == 0 { 0 } else { errno(code) as i32 };
            value[..4].copy_from_slice(&linux.to_le_bytes());
        }
        // SAFETY: the caller's buffer of `*out_len` bytes.
        unsafe {
            // Windows answers yes-or-no options with one byte in places; callers want an int.
            let n = (len.max(4) as usize).min(*out_len as usize);
            ptr::copy_nonoverlapping(value.as_ptr(), out.cast(), n);
            *out_len = n as u32;
        }
        0
    }
}

fn is_timeout(level: i32, option: i32) -> bool {
    level == ws::SOL_SOCKET && matches!(option, ws::SO_RCVTIMEO | ws::SO_SNDTIMEO)
}

/// Linux's level and option numbers as Windows has them.
fn windows_option(level: u64, option: u64) -> Option<(i32, i32)> {
    let socket = |o| Some((ws::SOL_SOCKET, o));
    match (level, option) {
        (1, 2) => socket(ws::SO_REUSEADDR),
        (1, 3) => socket(ws::SO_TYPE),
        (1, 4) => socket(ws::SO_ERROR),
        (1, 7) => socket(ws::SO_SNDBUF),
        (1, 8) => socket(ws::SO_RCVBUF),
        (1, 9) => socket(ws::SO_KEEPALIVE),
        (1, 20) => socket(ws::SO_RCVTIMEO),
        (1, 21) => socket(ws::SO_SNDTIMEO),
        (6, 1) => Some((ws::IPPROTO_TCP, ws::TCP_NODELAY)),
        (6, 4) => Some((ws::IPPROTO_TCP, ws::TCP_KEEPIDLE)),
        (6, 5) => Some((ws::IPPROTO_TCP, ws::TCP_KEEPINTVL)),
        (6, 6) => Some((ws::IPPROTO_TCP, ws::TCP_KEEPCNT)),
        (41, 26) => Some((ws::IPPROTO_IPV6, ws::IPV6_V6ONLY)),
        _ => None,
    }
}

/// Two connected sockets, for `socketpair` and `pipe`: Windows has neither for sockets, so they
/// meet on the loopback address.
pub(crate) fn pair() -> std::io::Result<(Socket, Socket)> {
    use std::net::{TcpListener, TcpStream};
    use std::os::windows::io::IntoRawSocket;
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let one = TcpStream::connect(listener.local_addr()?)?;
    let other = loop {
        // Another program may connect first.
        let (other, from) = listener.accept()?;
        if from == one.local_addr()? {
            break other;
        }
    };
    one.set_nodelay(true)?;
    other.set_nodelay(true)?;
    let adopt = |s: TcpStream| Socket::adopt(s.into_raw_socket() as ws::SOCKET);
    Ok((adopt(one), adopt(other)))
}

/// Bionic's `struct addrinfo`.
#[repr(C)]
pub(crate) struct AddrInfo {
    flags: c_int,
    family: c_int,
    socktype: c_int,
    protocol: c_int,
    addrlen: u32,
    canonname: *mut c_char,
    addr: *mut c_void,
    next: *mut AddrInfo,
}

/// `getaddrinfo` through Windows. The flags both know have the same values.
pub(crate) unsafe extern "sysv64" fn getaddrinfo(
    node: *const c_char,
    service: *const c_char,
    hints: *const AddrInfo,
    out: *mut *mut AddrInfo,
) -> c_int {
    const EAI_AGAIN: c_int = 2;
    const EAI_MEMORY: c_int = 6;
    const EAI_NONAME: c_int = 8;
    start();
    // SAFETY: the caller's strings and hints; each list node read is one Windows returned.
    unsafe {
        let mut want: ws::ADDRINFOA = std::mem::zeroed();
        if let Some(h) = hints.as_ref() {
            want.ai_flags = h.flags & 0xf;
            want.ai_family = match h.family as u16 {
                AF_INET6 => ws::AF_INET6.into(),
                f => f.into(),
            };
            want.ai_socktype = h.socktype;
            want.ai_protocol = h.protocol;
        }
        let mut list = ptr::null_mut();
        match ws::getaddrinfo(node.cast(), service.cast(), &want, &mut list) {
            0 => {}
            ws::WSATRY_AGAIN => return EAI_AGAIN,
            _ => return EAI_NONAME,
        }
        let mut last = out;
        *out = ptr::null_mut();
        let mut at = list;
        while let Some(ai) = at.as_ref() {
            at = ai.ai_next;
            let len = ai.ai_addrlen;
            let head = size_of::<AddrInfo>();
            let block = crate::calloc(1, head + 128).cast::<AddrInfo>();
            if block.is_null() {
                ws::freeaddrinfo(list);
                return EAI_MEMORY;
            }
            let addr = block.cast::<u8>().add(head);
            let mut bytes = [0; 128];
            ptr::copy_nonoverlapping(ai.ai_addr.cast::<u8>(), bytes.as_mut_ptr(), len.min(128));
            let mut room = 128;
            from_windows(bytes, len as i32, addr.cast(), &mut room);
            block.write(AddrInfo {
                flags: 0,
                family: if ai.ai_family == i32::from(ws::AF_INET6) {
                    AF_INET6.into()
                } else {
                    ai.ai_family
                },
                socktype: ai.ai_socktype,
                protocol: ai.ai_protocol,
                addrlen: len as u32,
                canonname: ptr::null_mut(),
                addr: addr.cast(),
                next: ptr::null_mut(),
            });
            *last = block;
            last = &raw mut (*block).next;
        }
        ws::freeaddrinfo(list);
        if (*out).is_null() {
            return EAI_NONAME;
        }
    }
    0
}

pub(crate) unsafe extern "sysv64" fn freeaddrinfo(mut at: *mut AddrInfo) {
    while !at.is_null() {
        // SAFETY: a node `getaddrinfo` made, freed once.
        unsafe {
            let next = (*at).next;
            crate::free(at.cast());
            at = next;
        }
    }
}

/// `gethostbyname` has no caller that matters: name lookups go through [`getaddrinfo`].
pub(crate) unsafe extern "sysv64" fn gethostbyname(name: *const c_char) -> *mut c_void {
    // SAFETY: a NUL-terminated name.
    log::debug!("gethostbyname({:?})", unsafe { CStr::from_ptr(name) });
    ptr::null_mut()
}
