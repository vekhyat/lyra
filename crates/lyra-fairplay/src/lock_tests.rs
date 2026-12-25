//! [`FfiLock`] on its own, and [`FairPlay`] over a mock native API: a re-authentication
//! never overlaps another native call, and its 2FA wait blocks no other caller.

use crate::signin::{Login, Secret};
use crate::tests::{TempDir, serial};
use crate::{Ask, FairPlay, FfiLock, Paths, SIGNING_IN, ffi};
use lyra_stream::SampleDecryptor;
use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_ulong, c_void};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

/// Long enough that a call that waited for the sign-in would show; the sign-in itself waits
/// for this long at most, so a regression fails instead of hanging.
const PATIENCE: Duration = Duration::from_secs(10);
/// A call that does not wait for the sign-in returns well within this.
const PROMPT: Duration = Duration::from_secs(2);

/// Every test here gets this long; a deadlock fails the test instead of hanging the run.
const DEADLINE: Duration = Duration::from_secs(60);

/// Runs `body` on its own thread and fails if it takes longer than [`DEADLINE`]. Holds the
/// `serial` lock outside the body, so a body stuck in a deadlock does not keep it.
fn with_deadline(body: impl FnOnce() + Send + 'static) {
    let _serial = serial();
    let (done, finished) = mpsc::channel();
    let worker = thread::spawn(move || {
        body();
        let _ = done.send(());
    });
    match finished.recv_timeout(DEADLINE) {
        Ok(()) => worker.join().unwrap(),
        // The body panicked: report its panic.
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            std::panic::resume_unwind(worker.join().unwrap_err())
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            release_hold();
            panic!("deadlocked: still running after {DEADLINE:?}")
        }
    }
}

fn wait_until(what: &str, cond: impl Fn() -> bool) {
    let begun = Instant::now();
    while !cond() {
        assert!(begun.elapsed() < PATIENCE, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn ordinary_calls_take_turns_and_a_sign_in_refuses_them() {
    with_deadline(|| {
        let lock = FfiLock::new();
        let first = lock.enter().expect("free");
        thread::scope(|s| {
            let second = s.spawn(|| lock.enter().is_some());
            thread::sleep(Duration::from_millis(50));
            assert!(!second.is_finished());
            drop(first);
            assert!(second.join().unwrap());

            let in_flight = lock.enter().expect("free");
            let sign_in = s.spawn(|| drop(lock.enter_sign_in()));
            wait_until("the sign-in to wait", || lock.lock().signing_in);
            assert!(lock.enter().is_none() && !sign_in.is_finished());
            drop(in_flight);
            sign_in.join().unwrap();
        });
        assert!(lock.enter().is_some());

        let owner = lock.enter_sign_in();
        let begun = Instant::now();
        assert!(lock.enter().is_none() && begun.elapsed() < PROMPT);
        thread::scope(|s| {
            let next = s.spawn(|| drop(lock.enter_sign_in()));
            thread::sleep(Duration::from_millis(50));
            assert!(!next.is_finished());
            drop(owner);
            next.join().unwrap();
        });
        let st = lock.lock();
        assert!(!st.busy && !st.signing_in);
    });
}

// ── A mock native API ─────────────────────────────────────────────────

/// Ordinary calls (key open, decrypt, playlist) that reached the library.
static CALLS: AtomicUsize = AtomicUsize::new(0);
/// Ordinary calls inside the library right now.
static INSIDE: AtomicUsize = AtomicUsize::new(0);
/// hybris_fairplay_init is running.
static IN_SIGN_IN: AtomicBool = AtomicBool::new(false);
/// Two calls were inside the library at once.
static OVERLAP: AtomicBool = AtomicBool::new(false);
/// While true, a mock decrypt waits inside the library.
static HOLD: Mutex<bool> = Mutex::new(false);
static HOLD_CHANGED: Condvar = Condvar::new();
/// While true, the mock gives no key context, like FPS answering `Invalid CKC`.
static FAIL_KEYS: AtomicBool = AtomicBool::new(false);
/// While true, the mock decrypt fails with -1 (confirmed FairPlay decrypt rejection).
static FAIL_DECRYPT: AtomicBool = AtomicBool::new(false);
/// The code the auth callback gave the sign-in.
static CODE: Mutex<String> = Mutex::new(String::new());
static KEY: u8 = 0;

fn release_hold() {
    *crate::lock(&HOLD) = false;
    HOLD_CHANGED.notify_all();
}

/// Lets a held mock decrypt return when a test unwinds, so a failure cannot hang the run.
struct ReleaseHold;

impl Drop for ReleaseHold {
    fn drop(&mut self) {
        release_hold();
    }
}

fn reset() {
    CALLS.store(0, SeqCst);
    INSIDE.store(0, SeqCst);
    IN_SIGN_IN.store(false, SeqCst);
    OVERLAP.store(false, SeqCst);
    FAIL_KEYS.store(false, SeqCst);
    FAIL_DECRYPT.store(false, SeqCst);
    release_hold();
    crate::lock(&CODE).clear();
}

fn ordinary<T>(f: impl FnOnce() -> T) -> T {
    let others = INSIDE.fetch_add(1, SeqCst);
    if others > 0 || IN_SIGN_IN.load(SeqCst) {
        OVERLAP.store(true, SeqCst);
    }
    CALLS.fetch_add(1, SeqCst);
    let r = f();
    INSIDE.fetch_sub(1, SeqCst);
    r
}

extern "C" fn drm_init(_: *const ffi::DrmConfig) -> c_int {
    unreachable!("FairPlay is already running")
}

extern "C" fn drm_shutdown() {
    unreachable!("FairPlay is already running")
}

extern "C" fn backend_init(_: *const c_char, _: *const c_char, _: *const c_char) -> c_int {
    unreachable!("FairPlay is already running")
}

/// A re-authentication that asks for a 2FA code, as `credentialHandler` does.
extern "C" fn fairplay_init(
    _base: *const c_char,
    _device: *const c_char,
    _lib64: *const c_char,
    user: *const c_char,
    pass: *const c_char,
    auth: Option<ffi::AuthCallback>,
    auth_ud: *mut c_void,
) -> c_int {
    assert!(
        !user.is_null() && !pass.is_null(),
        "a sign-in has credentials"
    );
    if INSIDE.load(SeqCst) > 0 || IN_SIGN_IN.swap(true, SeqCst) {
        OVERLAP.store(true, SeqCst);
    }
    let mut code = [0 as c_char; 16];
    let auth = auth.expect("an auth callback");
    // SAFETY: a NUL-terminated kind and a writable 16-byte buffer, as the native library passes.
    unsafe { auth(c"2fa".as_ptr(), code.as_mut_ptr(), 16, auth_ud) };
    // SAFETY: the callback always leaves the buffer NUL-terminated.
    *CODE.lock().unwrap() = unsafe { CStr::from_ptr(code.as_ptr()) }
        .to_string_lossy()
        .into_owned();
    if INSIDE.load(SeqCst) > 0 {
        OVERLAP.store(true, SeqCst);
    }
    IN_SIGN_IN.store(false, SeqCst);
    0
}

extern "C" fn last_error() -> *const c_char {
    c"".as_ptr()
}

extern "C" fn open_kd_ctx(_: *const c_char, _: *const c_char, epoch: *mut c_uint) -> *mut c_void {
    ordinary(|| {
        if FAIL_KEYS.load(SeqCst) {
            return std::ptr::null_mut();
        }
        // SAFETY: open_key passes a valid out pointer.
        unsafe { *epoch = 1 };
        (&raw const KEY).cast_mut().cast()
    })
}

extern "C" fn save_key(_: *const c_char, _: *const c_char) -> u64 {
    ordinary(|| if FAIL_KEYS.load(SeqCst) { 0 } else { 1_000 })
}

extern "C" fn decrypt(_: *mut c_void, _: c_uint, _: *mut u8, _: u32) -> c_int {
    ordinary(|| {
        let held = HOLD.lock().unwrap();
        drop(HOLD_CHANGED.wait_while(held, |h| *h).unwrap());
        if FAIL_DECRYPT.load(SeqCst) {
            return -1;
        }
        0
    })
}

extern "C" fn get_m3u8(id: c_ulong) -> *mut c_char {
    ordinary(|| {
        CString::new(format!("https://example.invalid/{id}.m3u8"))
            .unwrap()
            .into_raw()
    })
}

extern "C" fn free_string(s: *mut c_char) {
    // SAFETY: `s` came from CString::into_raw in get_m3u8.
    drop(unsafe { CString::from_raw(s) });
}

fn mock_fairplay(t: &TempDir) -> Arc<FairPlay> {
    mock_fairplay_with_options(t, false, false)
}

fn mock_fairplay_with_options(
    t: &TempDir,
    offline_mode: bool,
    preserved_key_store: bool,
) -> Arc<FairPlay> {
    let api: &'static ffi::Api = Box::leak(Box::new(ffi::Api {
        drm_init,
        drm_shutdown,
        hybris_backend_init: backend_init,
        hybris_fairplay_init: fairplay_init,
        hybris_last_error: last_error,
        hybris_open_kd_ctx_from_uri: open_kd_ctx,
        hybris_backend_decrypt: decrypt,
        hybris_save_key: save_key,
        hybris_get_m3u8: Some(get_m3u8 as unsafe extern "C" fn(c_ulong) -> *mut c_char),
        hybris_free_string: Some(free_string as unsafe extern "C" fn(*mut c_char)),
    }));
    FairPlay::new_session_with_options(
        api,
        t.0.clone(),
        std::fs::File::create(t.0.join("session.lock")).unwrap(),
        offline_mode,
        preserved_key_store,
    )
}

fn paths(t: &TempDir) -> Paths {
    Paths {
        library: t.0.join("libhybris-core.so"),
        linker_dir: t.0.join("hybris-linker"),
        lib64_dir: t.0.join("lib64"),
        base_dir: t.0.clone(),
    }
}

fn login() -> Login {
    Login {
        email: Secret::new("me@example.com"),
        password: Secret::new("s3cret-pw"),
    }
}

/// An answerer that reports the code request, then waits (like the user) for `code`.
fn user(asked: mpsc::Sender<()>, code: mpsc::Receiver<String>) -> Ask {
    let code = Mutex::new(code);
    Arc::new(move |kind: &str| {
        assert_eq!(kind, "2fa");
        asked.send(()).unwrap();
        code.lock()
            .unwrap()
            .recv_timeout(PATIENCE)
            .unwrap_or_default()
    })
}

fn signing_in_error() -> String {
    lyra_stream::Error::Decrypt(SIGNING_IN.into()).to_string()
}

#[test]
fn the_code_wait_blocks_no_other_call_and_nothing_overlaps_the_sign_in() {
    with_deadline(|| {
        reset();
        let t = TempDir::new("lock-code-wait");
        let fp = mock_fairplay(&t);
        let mut playing = fp.decryptor();
        playing.open_key("0", crate::PREFETCH_KEY_STR).unwrap();
        playing.decrypt(&mut [0; 32]).unwrap();
        assert_eq!(
            fp.hls_url("42").as_deref(),
            Some("https://example.invalid/42.m3u8")
        );
        let before = CALLS.load(SeqCst);

        let (asked, asked_rx) = mpsc::channel();
        let (code_tx, code) = mpsc::channel();
        let (fp2, p, ask) = (fp.clone(), paths(&t), user(asked, code));
        let kept = t.0.join(crate::session::OFFLINE_KEYS);
        std::fs::create_dir_all(&kept).unwrap();
        let sign_in = thread::spawn(move || fp2.sign_in(&p, "device", &login(), ask));
        asked_rx
            .recv_timeout(PATIENCE)
            .expect("Apple asks for a code");

        let begun = Instant::now();
        assert_eq!(
            playing.decrypt(&mut [0; 32]).unwrap_err().to_string(),
            signing_in_error()
        );
        assert_eq!(fp.hls_url("42"), None);
        let mut next = fp.decryptor();
        assert_eq!(
            next.open_key("7", "skd://itunes.apple.com/7")
                .unwrap_err()
                .to_string(),
            signing_in_error()
        );
        // Cached keys open without the library; decrypting with them is still refused.
        next.open_key("0", crate::PREFETCH_KEY_STR).unwrap();
        assert!(next.decrypt(&mut [0; 32]).is_err());
        assert!(begun.elapsed() < PROMPT && CALLS.load(SeqCst) == before);

        code_tx.send("123456".into()).unwrap();
        sign_in.join().unwrap().unwrap();
        assert_eq!(*CODE.lock().unwrap(), "123456");
        assert!(crate::ASK.lock().unwrap().is_none());
        assert!(!kept.exists(), "the keys may be another account's");

        playing.decrypt(&mut [0; 32]).unwrap();
        next.open_key("7", "skd://itunes.apple.com/7").unwrap();
        assert!(fp.hls_url("42").is_some() && !OVERLAP.load(SeqCst));
    });
}

#[test]
fn a_sign_in_waits_for_the_call_in_flight() {
    with_deadline(|| {
        reset();
        let t = TempDir::new("lock-in-flight");
        let fp = mock_fairplay(&t);
        let mut playing = fp.decryptor();
        playing.open_key("1", "skd://itunes.apple.com/1").unwrap();

        *HOLD.lock().unwrap() = true;
        thread::scope(|s| {
            let _release = ReleaseHold;
            let in_flight = s.spawn(|| {
                let mut d = fp.decryptor();
                d.open_key("1", "skd://itunes.apple.com/1").unwrap();
                d.decrypt(&mut [0; 32])
            });
            wait_until("the decrypt to enter the library", || {
                INSIDE.load(SeqCst) == 1
            });

            let (asked, asked_rx) = mpsc::channel();
            let (code_tx, code) = mpsc::channel();
            let (fp2, p, ask) = (fp.clone(), paths(&t), user(asked, code));
            let sign_in = s.spawn(move || fp2.sign_in(&p, "device", &login(), ask));
            wait_until("the sign-in to wait", || fp.ffi.lock().signing_in);
            thread::sleep(Duration::from_millis(50));
            assert!(!IN_SIGN_IN.load(SeqCst) && playing.decrypt(&mut [0; 32]).is_err());

            release_hold();
            in_flight.join().unwrap().unwrap();
            asked_rx.recv_timeout(PATIENCE).expect("the sign-in runs");
            code_tx.send(String::new()).unwrap();
            sign_in.join().unwrap().unwrap();
        });
        assert_eq!(*CODE.lock().unwrap(), "");
        playing.decrypt(&mut [0; 32]).unwrap();
        assert!(!OVERLAP.load(SeqCst));
    });
}

#[test]
fn a_cancel_ends_key_retries_at_once() {
    with_deadline(|| {
        reset();
        let t = TempDir::new("lock-cancel");
        let fp = mock_fairplay(&t);
        FAIL_KEYS.store(true, SeqCst);
        let mut stopped = fp.decryptor();
        let cancel = stopped.canceller();
        let begun = Instant::now();
        let opening = thread::spawn(move || stopped.open_key("9", "skd://itunes.apple.com/9"));
        wait_until("the first attempt", || CALLS.load(SeqCst) == 1);
        cancel.cancel();
        assert_eq!(
            opening.join().unwrap().unwrap_err().to_string(),
            lyra_stream::Error::Decrypt("the track was stopped".into()).to_string()
        );
        assert!(begun.elapsed() < PROMPT && CALLS.load(SeqCst) == 1);

        FAIL_KEYS.store(false, SeqCst);
        fp.decryptor()
            .open_key("9", "skd://itunes.apple.com/9")
            .unwrap();
    });
}

#[test]
fn queued_key_opens_skip_stopped_tracks_and_reuse_the_winner() {
    with_deadline(|| {
        reset();
        let t = TempDir::new("queued-keys");
        let fp = mock_fairplay(&t);
        let busy = fp.ffi.enter().unwrap();
        thread::scope(|scope| {
            let mut skipped = fp.decryptor();
            let cancel = skipped.canceller();
            let old = scope.spawn(move || skipped.open_key("1", "skd://itunes.apple.com/1"));
            let current = || fp.decryptor().open_key("2", "skd://itunes.apple.com/2");
            let warm = scope.spawn(current);
            let play = scope.spawn(current);
            wait_until("all three requests to queue", || fp.ffi.lock().waiters == 3);
            cancel.cancel();
            drop(busy);
            warm.join().unwrap().unwrap();
            play.join().unwrap().unwrap();
            assert!(old.join().unwrap().is_err());
            assert_eq!(CALLS.load(SeqCst), 1);
        });
    });
}

#[test]
fn key_cache_lru_keeps_prefetch_pinned_and_warm_skips_cached_keys() {
    with_deadline(|| {
        reset();
        let t = TempDir::new("key-lru");
        let fp = mock_fairplay(&t);
        let mut d = fp.decryptor();
        d.open_key("0", "skd://itunes.apple.com/P000000000/s1/e1")
            .unwrap();
        // Fill past MAX_CACHED_KEYS (64): prefetch key stays pinned while oldest track evicts.
        for i in 1..=70 {
            d.open_key(&i.to_string(), &format!("skd://itunes.apple.com/{i}"))
                .unwrap();
        }
        let calls_before = CALLS.load(SeqCst);
        d.open_key("0", "skd://itunes.apple.com/P000000000/s1/e1")
            .unwrap();
        d.open_key("70", "skd://itunes.apple.com/70").unwrap();
        // Already-cached warm_key is a zero-FFI no-op.
        d.warm_key("70", "skd://itunes.apple.com/70");
        assert_eq!(CALLS.load(SeqCst), calls_before);
        // Oldest non-prefetch key ("1") was evicted and must call FFI again.
        d.open_key("1", "skd://itunes.apple.com/1").unwrap();
        assert_eq!(CALLS.load(SeqCst), calls_before + 1);
    });
}

#[test]
fn canceller_sleep_wakes_immediately_on_cancel() {
    let cancel = crate::Canceller::default();
    let c2 = cancel.clone();
    let worker = thread::spawn(move || c2.sleep(Duration::from_secs(5)));
    thread::sleep(Duration::from_millis(15));
    let t0 = Instant::now();
    cancel.cancel();
    assert!(!worker.join().unwrap());
    assert!(t0.elapsed() < Duration::from_millis(100));
}

#[test]
fn offline_mode_fails_fast_on_a_missing_key() {
    with_deadline(|| {
        reset();
        let t = TempDir::new("offline-fast-fail");
        let fp = mock_fairplay(&t);
        fp.set_offline_mode(true);
        assert!(fp.offline_mode());

        FAIL_KEYS.store(true, SeqCst);
        let begun = Instant::now();
        let err = fp
            .decryptor()
            .open_key("42", "skd://itunes.apple.com/42")
            .unwrap_err();
        assert!(err.to_string().contains("FairPlay"));
        // Single attempt only: no retry sleeps while offline.
        assert_eq!(CALLS.load(SeqCst), 1);
        assert!(begun.elapsed() < Duration::from_millis(250));

        FAIL_KEYS.store(false, SeqCst);
        fp.set_offline_mode(false);
        fp.decryptor()
            .open_key("42", "skd://itunes.apple.com/42")
            .unwrap();
        let calls_after_warm = CALLS.load(SeqCst);
        // Subsequent open hits the in-memory cache with zero FFI calls.
        fp.decryptor()
            .open_key("42", "skd://itunes.apple.com/42")
            .unwrap();
        assert_eq!(CALLS.load(SeqCst), calls_after_warm);

        // Clearing stale key store removes kvs.sqlitedb and evicts cached keys.
        let db = t.0.join("mpl_db");
        std::fs::create_dir_all(&db).unwrap();
        std::fs::write(db.join("kvs.sqlitedb"), b"stale").unwrap();
        fp.clear_stale_key_store().unwrap();
        assert!(!db.join("kvs.sqlitedb").exists());
        fp.decryptor()
            .open_key("42", "skd://itunes.apple.com/42")
            .unwrap();
        assert_eq!(CALLS.load(SeqCst), calls_after_warm + 1);
    });
}

#[test]
fn failed_key_open_never_wipes_preserved_key_store_but_confirmed_decrypt_rejection_does() {
    with_deadline(|| {
        reset();
        let t = TempDir::new("preserve-evict-safety");
        let db = t.0.join("mpl_db");
        std::fs::create_dir_all(&db).unwrap();
        let kvs = db.join("kvs.sqlitedb");
        std::fs::write(&kvs, b"offline-leases").unwrap();

        let fp = mock_fairplay_with_options(&t, false, true);
        let evicted_cb = Arc::new(AtomicUsize::new(0));
        let seen_cb = evicted_cb.clone();
        fp.set_on_key_store_evicted(move || {
            seen_cb.fetch_add(1, SeqCst);
        });

        // 1. Generic failed key open (e.g. unavailable track or network drop) while online
        //    must NEVER wipe kvs.sqlitedb or fire the eviction callback!
        FAIL_KEYS.store(true, SeqCst);
        let mut d = fp.decryptor();
        let cancel = d.canceller();
        let open_thread = thread::spawn(move || d.open_key("404", "skd://itunes.apple.com/404"));
        // Let attempt 0 fail and attempt 1 run (>350 ms retry delay) to prove attempt 1 does NOT wipe!
        wait_until("second open attempt", || CALLS.load(SeqCst) >= 2);
        cancel.cancel();
        assert!(open_thread.join().unwrap().is_err());
        assert!(
            kvs.exists(),
            "generic failed key open must NEVER wipe kvs.sqlitedb"
        );
        assert_eq!(fp.key_store_evictions(), 0);
        assert_eq!(evicted_cb.load(SeqCst), 0);

        // 2. Confirmed FairPlay decrypt rejection while OFFLINE must NOT wipe kvs.sqlitedb.
        FAIL_KEYS.store(false, SeqCst);
        let mut dec = fp.decryptor();
        dec.open_key("42", "skd://itunes.apple.com/42").unwrap();
        fp.set_offline_mode(true);
        FAIL_DECRYPT.store(true, SeqCst);
        let err = dec.decrypt(&mut [0u8; 32]).unwrap_err();
        assert!(matches!(err, lyra_stream::Error::Decrypt(_)));
        assert!(
            kvs.exists(),
            "offline decrypt failure must preserve kvs.sqlitedb"
        );
        assert_eq!(fp.key_store_evictions(), 0);

        // 3. Confirmed FairPlay decrypt rejection while ONLINE with preserved key store
        //    evicts kvs.sqlitedb once, invokes callback to clear leases.json, and returns StaleKey!
        fp.set_offline_mode(false);
        let err = dec.decrypt(&mut [0u8; 32]).unwrap_err();
        assert!(
            matches!(err, lyra_stream::Error::StaleKey),
            "expected StaleKey after preserved store eviction, got {err:?}"
        );
        assert!(
            !kvs.exists(),
            "confirmed online decrypt rejection must evict kvs.sqlitedb"
        );
        assert_eq!(fp.key_store_evictions(), 1);
        assert_eq!(evicted_cb.load(SeqCst), 1);
    });
}

#[test]
fn a_key_is_kept_only_online_and_retried_when_apple_gives_none() {
    with_deadline(|| {
        reset();
        let t = TempDir::new("save-key");
        let fp = mock_fairplay(&t);
        let uri = "skd://itunes.apple.com/42";
        assert_eq!(fp.save_key("42", uri), Some(1_000));

        fp.set_offline_mode(true);
        assert_eq!(fp.save_key("42", uri), None);
        assert_eq!(CALLS.load(SeqCst), 1);

        fp.set_offline_mode(false);
        FAIL_KEYS.store(true, SeqCst);
        thread::scope(|s| {
            let saving = s.spawn(|| fp.save_key("42", uri));
            wait_until("a second try", || CALLS.load(SeqCst) >= 3);
            FAIL_KEYS.store(false, SeqCst);
            assert_eq!(saving.join().unwrap(), Some(1_000));
        });

        // Offline Mode comes on during the pause before the next try.
        FAIL_KEYS.store(true, SeqCst);
        let before = CALLS.load(SeqCst);
        thread::scope(|s| {
            let saving = s.spawn(|| fp.save_key("42", uri));
            wait_until("the first try", || CALLS.load(SeqCst) > before);
            fp.set_offline_mode(true);
            FAIL_KEYS.store(false, SeqCst);
            assert_eq!(saving.join().unwrap(), None);
        });
        assert_eq!(CALLS.load(SeqCst), before + 1);
    });
}
