//! Files for Android code: Linux paths, flags, error numbers and `stat` over Windows files.

use std::ffi::{CStr, CString, OsString, c_char};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};
use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, GetFileInformationByHandle,
};

pub(crate) const EPERM: i64 = 1;
pub(crate) const ENOENT: i64 = 2;
pub(crate) const EIO: i64 = 5;
pub(crate) const EBADF: i64 = 9;
pub(crate) const EAGAIN: i64 = 11;
pub(crate) const ENOMEM: i64 = 12;
const EACCES: i64 = 13;
const EEXIST: i64 = 17;
pub(crate) const ENOTDIR: i64 = 20;
pub(crate) const EINVAL: i64 = 22;
pub(crate) const ENOTTY: i64 = 25;
const ENOSPC: i64 = 28;
pub(crate) const ESPIPE: i64 = 29;
const EPIPE: i64 = 32;
pub(crate) const ENOSYS: i64 = 38;
const ENOTEMPTY: i64 = 39;
pub(crate) const ETIMEDOUT: i64 = 110;

/// The Linux error number for a Windows one.
fn errno(code: u32) -> i64 {
    match code {
        2 | 3 | 123 | 161 => ENOENT,
        5 | 32 | 33 => EACCES,
        6 => EBADF,
        8 | 14 | 1455 => ENOMEM,
        80 | 183 => EEXIST,
        87 => EINVAL,
        109 | 232 => EPIPE,
        112 => ENOSPC,
        145 => ENOTEMPTY,
        267 => ENOTDIR,
        _ => EIO,
    }
}

pub(crate) fn last_error() -> i64 {
    // SAFETY: no preconditions.
    errno(unsafe { GetLastError() })
}

/// A system call's result: the value, or minus the Linux error number.
pub(crate) fn result(r: io::Result<i64>) -> i64 {
    r.unwrap_or_else(|e| -e.raw_os_error().map_or(EIO, |c| errno(c as u32)))
}

/// Fills `buf` with random bytes from Windows.
pub fn random(buf: &mut [u8]) {
    // SAFETY: a buffer of the length given.
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    assert!(status == 0, "Windows gave no random numbers");
}

/// Characters Windows does not allow in names move to a private range, as Cygwin does.
const RESERVED: &[u8] = b"<>:\"|?*";

/// `path` as Android code sees it: `C:\Users` is `/C:/Users`.
pub fn unix_path(path: &Path) -> CString {
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .map(|c| {
            if (0xf001..0xf080).contains(&c) {
                c - 0xf000
            } else {
                c
            }
        })
        .collect();
    let text = String::from_utf16_lossy(&wide).replace('\\', "/");
    let text = text.strip_prefix("//?/").unwrap_or(&text);
    let lead = if text.as_bytes().get(1) == Some(&b':') {
        "/"
    } else {
        ""
    };
    CString::new(format!("{lead}{text}")).unwrap_or_default()
}

/// The Windows path for one Android code gave. `None` for Linux system paths, which don't exist.
fn windows_path(path: &str) -> Option<PathBuf> {
    let rooted = path.trim_start_matches('/');
    let (drive, rest) = if rooted.len() < path.len() {
        if rooted.as_bytes().get(1) != Some(&b':') {
            return None;
        }
        rooted.split_at(2)
    } else {
        ("", path)
    };
    let mut wide: Vec<u16> = drive.encode_utf16().collect();
    wide.extend(rest.encode_utf16().map(|c| match u8::try_from(c) {
        Ok(b'/') => u16::from(b'\\'),
        Ok(b) if RESERVED.contains(&b) => 0xf000 + c,
        _ => c,
    }));
    Some(OsString::from_wide(&wide).into())
}

/// # Safety
/// `path` is NUL-terminated.
pub(crate) unsafe fn path(path: *const c_char) -> Result<PathBuf, i64> {
    // SAFETY: per the caller.
    let text = unsafe { CStr::from_ptr(path) }.to_string_lossy();
    windows_path(&text).ok_or(-ENOENT)
}

/// An open file with a position of its own: Windows moves a handle's position on every access.
pub(crate) struct OpenFile {
    pub(crate) file: File,
    append: bool,
    position: Mutex<u64>,
}

pub(crate) struct Directory {
    path: PathBuf,
    /// Names and kinds not read yet, once reading began.
    left: Mutex<Option<Vec<(CString, bool)>>>,
}

pub(crate) enum Opened {
    File(OpenFile),
    Directory(Directory),
}

const O_WRONLY: u64 = 1;
const O_RDWR: u64 = 2;
const O_CREAT: u64 = 0x40;
const O_EXCL: u64 = 0x80;
const O_TRUNC: u64 = 0x200;
const O_APPEND: u64 = 0x400;

pub(crate) fn open(path: &Path, flags: u64) -> Result<Opened, i64> {
    if path.is_dir() {
        return Ok(Opened::Directory(Directory {
            path: path.to_owned(),
            left: Mutex::new(None),
        }));
    }
    let write = flags & (O_WRONLY | O_RDWR) != 0;
    let create = flags & O_CREAT != 0;
    let file = OpenOptions::new()
        .read(flags & O_WRONLY == 0)
        // Creating or emptying a file needs write access on Windows, whatever Linux was asked.
        .write(write || create)
        .create(create)
        .create_new(create && flags & O_EXCL != 0)
        .truncate(write && flags & O_TRUNC != 0)
        .open(path)
        .map_err(|e| result(Err(e)))?;
    Ok(Opened::File(OpenFile {
        file,
        append: flags & O_APPEND != 0,
        position: Mutex::new(0),
    }))
}

impl OpenFile {
    pub(crate) fn read(&self, buf: &mut [u8]) -> i64 {
        let mut at = crate::lock(&self.position);
        let n = self.read_at(buf, *at);
        *at += n.max(0) as u64;
        n
    }

    pub(crate) fn read_at(&self, buf: &mut [u8], at: u64) -> i64 {
        result(self.file.seek_read(buf, at).map(|n| n as i64))
    }

    pub(crate) fn write(&self, buf: &[u8]) -> i64 {
        let mut at = crate::lock(&self.position);
        if self.append {
            match self.file.metadata() {
                Ok(m) => *at = m.len(),
                Err(e) => return result(Err(e)),
            }
        }
        let n = self.write_at(buf, *at);
        *at += n.max(0) as u64;
        n
    }

    pub(crate) fn write_at(&self, buf: &[u8], at: u64) -> i64 {
        result(self.file.seek_write(buf, at).map(|n| n as i64))
    }

    pub(crate) fn seek(&self, offset: i64, whence: u64) -> i64 {
        let mut at = crate::lock(&self.position);
        let from = match whence {
            0 => 0,
            1 => *at,
            2 => match self.file.metadata() {
                Ok(m) => m.len(),
                Err(e) => return result(Err(e)),
            },
            _ => return -EINVAL,
        };
        match from.checked_add_signed(offset) {
            Some(to) => {
                *at = to;
                to as i64
            }
            None => -EINVAL,
        }
    }
}

impl Directory {
    /// `getdents64`: as many entries as fit into `buf`.
    pub(crate) fn read(&self, buf: &mut [u8]) -> i64 {
        let mut left = crate::lock(&self.left);
        let left = left.get_or_insert_with(|| {
            let mut names = vec![(c"..".to_owned(), true), (c".".to_owned(), true)];
            for e in std::fs::read_dir(&self.path)
                .into_iter()
                .flatten()
                .flatten()
            {
                let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
                names.push((unix_path(Path::new(&e.file_name())), is_dir));
            }
            names
        });
        let mut used = 0;
        while let Some((name, is_dir)) = left.last() {
            // struct dirent64: inode, offset, record length, type, name.
            let bytes = name.as_bytes_with_nul();
            let len = (19 + bytes.len()).next_multiple_of(8);
            let Some(entry) = buf.get_mut(used..used + len) else {
                break;
            };
            entry.fill(0);
            entry[0] = 1;
            entry[16..18].copy_from_slice(&(len as u16).to_le_bytes());
            entry[18] = if *is_dir { 4 } else { 8 };
            entry[19..19 + bytes.len()].copy_from_slice(bytes);
            used += len;
            left.pop();
        }
        if used == 0 && !left.is_empty() {
            return -EINVAL;
        }
        used as i64
    }

    pub(crate) fn rewind(&self) {
        *crate::lock(&self.left) = None;
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

/// Linux's `struct stat` on x86-64.
#[repr(C)]
#[derive(Default)]
pub(crate) struct Stat {
    dev: u64,
    ino: u64,
    nlink: u64,
    mode: u32,
    uid: u32,
    gid: u32,
    _pad: u32,
    rdev: u64,
    size: i64,
    blksize: i64,
    blocks: i64,
    /// Access, change and status-change times, as seconds and nanoseconds.
    times: [i64; 6],
    _unused: [i64; 3],
}

impl Stat {
    /// A device: `/dev/null`, a pipe or a socket.
    pub(crate) fn device() -> Stat {
        Stat {
            mode: 0o020_666,
            nlink: 1,
            blksize: 4096,
            ..Stat::default()
        }
    }

    pub(crate) fn of(file: &File) -> io::Result<Stat> {
        // SAFETY: plain data.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: an open file and an out slot.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let meta = file.metadata()?;
        let time = |t: u64| {
            // Windows counts 100 ns steps from 1601.
            let t = t as i64 - 116_444_736_000_000_000;
            [t.div_euclid(10_000_000), t.rem_euclid(10_000_000) * 100]
        };
        let (read, written) = (time(meta.last_access_time()), time(meta.last_write_time()));
        Ok(Stat {
            dev: info.dwVolumeSerialNumber.into(),
            ino: u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow),
            nlink: info.nNumberOfLinks.into(),
            mode: if meta.is_dir() { 0o040_700 } else { 0o100_600 },
            // The app's own user, as `getuid` answers.
            uid: crate::sys::USER,
            gid: crate::sys::USER,
            size: meta.len() as i64,
            blksize: 4096,
            blocks: meta.len().div_ceil(512) as i64,
            times: [
                read[0], read[1], written[0], written[1], written[0], written[1],
            ],
            ..Stat::default()
        })
    }

    pub(crate) fn at(path: &Path) -> io::Result<Stat> {
        // Directories open with this flag only.
        let file = OpenOptions::new()
            .access_mode(0x80)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        Stat::of(&file)
    }
}

/// `utimensat`: `times` holds access and change time, `None` for now.
pub(crate) fn set_times(path: &Path, times: Option<[[i64; 2]; 2]>) -> io::Result<i64> {
    const NOW: i64 = 0x3fff_ffff;
    let file = OpenOptions::new()
        .access_mode(0x100)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let when = |t: [i64; 2]| match t {
        [_, NOW] => SystemTime::now(),
        [s, ns] => {
            SystemTime::UNIX_EPOCH + Duration::new(s.max(0) as u64, ns as u32 % 1_000_000_000)
        }
    };
    let written = times.map_or_else(SystemTime::now, |t| when(t[1]));
    file.set_modified(written)?;
    Ok(0)
}
