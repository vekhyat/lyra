//! Loads Apple's Android libraries from a folder and runs a little of each layer:
//! `cargo run -p lyra-bionic --example load -- <lib64 folder>`.

#[cfg(all(windows, target_arch = "x86_64"))]
fn main() {
    windows::main();
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
fn main() {
    eprintln!("Windows on x86-64 only");
}

#[cfg(all(windows, target_arch = "x86_64"))]
mod windows {
    use std::ffi::{CStr, c_void};
    use std::path::PathBuf;

    struct Print;
    impl log::Log for Print {
        fn enabled(&self, _: &log::Metadata<'_>) -> bool {
            true
        }
        fn log(&self, r: &log::Record<'_>) {
            eprintln!("{} {}", r.level(), r.args());
        }
        fn flush(&self) {}
    }

    fn find(libs: &'static [lyra_bionic::Library], name: &CStr) -> *mut c_void {
        libs.iter()
            .find_map(|l| l.symbol(name))
            .unwrap_or_else(|| panic!("no {name:?}"))
    }

    pub fn main() {
        static PRINT: Print = Print;
        let _ = log::set_logger(&PRINT);
        let trace = std::env::var_os("LYRA_BIONIC_TRACE").is_some();
        log::set_max_level(if trace {
            log::LevelFilter::Trace
        } else {
            log::LevelFilter::Debug
        });
        let dir = PathBuf::from(std::env::args_os().nth(1).expect("the lib64 folder"));
        let roots = [
            "libstoreservicescore.so",
            "libandroidappmusic.so",
            "libCoreFP.so",
        ];
        let started = std::time::Instant::now();
        // SAFETY: Apple's libraries, checked by hash when they were fetched.
        let libs = unsafe { lyra_bionic::load(&dir, &roots, &[]) }.expect("load");
        println!("loaded {} libraries in {:?}", libs.len(), started.elapsed());

        let snprintf = find(libs, c"snprintf");
        let foothill = find(libs, c"_ZN21SVFootHillSessionCtrl8instanceEv");
        let new = find(libs, c"_Znwm");
        lyra_bionic::guarded(|| {
            let mut buf = [0u8; 64];
            // SAFETY: snprintf with one double and one int: al says one vector register is used.
            unsafe {
                let f: extern "sysv64" fn(*mut u8, usize, *const i8, i32) -> i32 =
                    std::mem::transmute(snprintf);
                f(buf.as_mut_ptr(), 64, c"bionic says %d".as_ptr(), 42);
            }
            println!("{:?}", CStr::from_bytes_until_nul(&buf).unwrap());
            // SAFETY: no arguments, returns the singleton.
            let session = unsafe {
                std::mem::transmute::<*mut c_void, extern "sysv64" fn() -> usize>(foothill)()
            };
            println!("SVFootHillSessionCtrl::instance() = {session:#x}");
        })
        .expect("no abort");
        // SAFETY: operator new of more than there is throws a C++ exception nobody catches, which
        // must end in `Aborted`.
        let thrown = lyra_bionic::guarded(|| unsafe {
            std::mem::transmute::<*mut c_void, extern "sysv64" fn(usize) -> usize>(new)(usize::MAX)
        });
        println!("an uncaught C++ exception: {thrown:?}");
    }
}
