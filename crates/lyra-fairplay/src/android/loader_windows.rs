//! Loads Apple's Android libraries into this process with lyra-bionic.

use super::dns;
use std::ffi::{CStr, c_void};
use std::path::Path;

/// Apple's libraries, loaded.
pub struct Android(&'static [lyra_bionic::Library]);

impl Android {
    /// Loads Apple's libraries from `lib64`, for the life of the process. Call once. The Android
    /// linker is part of Lyra here, so the first two paths name nothing.
    pub fn load(_core: &Path, _linker_dir: &Path, lib64: &Path) -> Result<Android, String> {
        let roots = [
            "libstoreservicescore.so",
            "libandroidappmusic.so",
            "libCoreFP.so",
        ];
        let hooks = [
            // Reachable addresses first: see dns.rs.
            (c"getaddrinfo", dns::getaddrinfo as *const c_void),
            (c"freeaddrinfo", dns::freeaddrinfo as *const c_void),
        ];
        // SAFETY: Apple's libraries, checked by hash when they were downloaded, and replacements
        // with the signatures of Bionic's functions.
        unsafe { lyra_bionic::load(lib64, &roots, &hooks) }.map(Android)
    }

    /// The address of `name` in Apple's libraries, or an error naming it.
    pub fn symbol(&self, name: &CStr) -> Result<*mut c_void, String> {
        let found = self.0.iter().find_map(|lib| lib.symbol(name));
        found.ok_or_else(|| {
            format!(
                "Apple's libraries have no {}; reinstall the FairPlay libraries",
                name.to_string_lossy()
            )
        })
    }
}
