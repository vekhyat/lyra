//! What Unix does through an open folder, and Windows in ways of its own.

use std::{fs::File, io, path::Path, time::SystemTime};

/// Makes the names in `dir` survive a power cut.
#[cfg(unix)]
pub(crate) fn sync(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// NTFS keeps a journal of names, and Windows flushes no folders.
#[cfg(windows)]
pub(crate) fn sync(_dir: &Path) -> io::Result<()> {
    Ok(())
}

/// Dates `dir`: the cache evicts what was read longest ago.
pub(crate) fn set_modified(dir: &Path, at: SystemTime) -> io::Result<()> {
    #[cfg(unix)]
    let dir = File::open(dir)?;
    #[cfg(windows)]
    let dir = {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
        // Without it Windows opens files only.
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        File::options()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(dir)?
    };
    dir.set_modified(at)
}
