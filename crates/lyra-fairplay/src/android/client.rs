//! The Apple Music session inside Apple's libraries: the request context, sign-in, the
//! playback lease, account tokens, key contexts and device playlists.

use super::abi::{
    Callable, CallableVTable, SharedPtr, StdFunction, StdString, StdVector, calloc, emplace,
    read_string,
};
use super::apple::Apple;
use super::{guarded, recovery};
use crate::session::{OFFLINE_KEYS, keep_offline_key};
use crate::signin::{NOT_CONNECTED, SETUP_PREFIX};
use crate::{PREFETCH_KEY, lock};
use lyra_stream::hls::FILE_KEY;
use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::fs;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

type P = *mut c_void;

/// `AuthenticateResponse::responseType()` of a completed sign-in.
const SIGNED_IN: c_int = 6;
/// `StoreErrorCondition::errorCode()` when Apple's list of server addresses has no sign-in
/// address, usually because it did not load (8), and when the sign-in request got no answer
/// (9). Neither says why, so a refused certificate looks the same as no network.
const NO_CONNECTION: [c_int; 2] = [8, 9];
/// `CredentialsResponse::ResponseType`: the dialog's first (Cancel) and second (OK) buttons.
const CANCEL: c_int = 0;
const SUBMIT: c_int = 2;
/// `NfcRKVnxuKZy04KWbdFu71Ou` selector for one CBCS sample.
const SAMPLE_SELECTOR: u32 = 5;
/// The 9-field device string used when none was saved.
const DEFAULT_DEVICE: &str = "Music/4.9/Android/10/Samsung S9/7663313/en-US/en-US/dc28071e981c439e";
const KEY_FORMAT: &CStr = c"com.apple.streamingkeydelivery";
const KEY_VERSION: &CStr = c"1";
/// How old a key may be to be kept for offline playback without asking for a new one.
const RECENT_KEY: Duration = Duration::from_secs(60 * 60);
/// The shortest time between two requests for an offline slot. Short enough for the last try of
/// [`crate::FairPlay::save_key`] to ask again: right after a sign-in the first can be too early.
const SLOT_RETRY: Duration = Duration::from_secs(3);
/// Minimum interval between automatic session resets triggered by online decrypt failures.
const DECRYPT_RESET_COOLDOWN: Duration = Duration::from_secs(10);
const KEY_SERVER: &CStr = c"https://play.itunes.apple.com/WebObjects/MZPlay.woa/music/fps";
const BUNDLE_VERSION: &CStr = c"Music/4.9 Android/10 model/Samsung S9 build/7663313 (dt:66)";

/// The answerer of Apple's verification-code requests, given by the host.
pub type AuthCallback = unsafe extern "C" fn(*const c_char, *mut c_char, c_int, *mut c_void);

/// Apple's library functions, for the handlers it calls back into.
static APPLE: OnceLock<&'static Apple> = OnceLock::new();
/// The presentation interface the handlers answer through.
static PRESENTATION: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static SIGN_IN: Mutex<SignIn> = Mutex::new(SignIn {
    account: None,
    cancelled: false,
    asked: false,
    dialog: String::new(),
});
static AUTH: Mutex<Option<(AuthCallback, usize)>> = Mutex::new(None);
/// Why the last sign-in or start failed, in words fit for the sign-in form.
static LAST_ERROR: Mutex<Option<CString>> = Mutex::new(None);

struct SignIn {
    /// The Apple ID and password while a sign-in runs. Dropped (zeroed) when it ends.
    account: Option<Account>,
    /// No verification code was given.
    cancelled: bool,
    /// Apple asked for an account while no sign-in was running.
    asked: bool,
    /// "Title: message" of the last dialog Apple raised during the sign-in.
    dialog: String,
}

/// The storefront ID and music token of the signed-in account.
pub(crate) type Tokens = (String, String);

/// What came of renewing a saved session's tokens.
pub(crate) enum Renewal {
    Renewed(Tokens),
    /// No new tokens, for a reason that says nothing about the session.
    Kept,
    /// Apple no longer accepts the session.
    Expired,
}

struct Account {
    user: Vec<u8>,
    password: Vec<u8>,
}

impl Drop for Account {
    fn drop(&mut self) {
        crate::signin::zero(&mut self.user);
        crate::signin::zero(&mut self.password);
    }
}

pub fn set_auth_callback(cb: Option<AuthCallback>, user_data: *mut c_void) {
    *lock(&AUTH) = cb.map(|cb| (cb, user_data as usize));
}

pub(super) fn set_last_error(why: impl Into<String>) {
    let why = why.into().replace('\0', " ");
    *lock(&LAST_ERROR) = CString::new(why).ok();
}

/// Valid until the next sign-in, which the host never runs concurrently with this read.
pub fn last_error() -> *const c_char {
    lock(&LAST_ERROR)
        .as_ref()
        .map_or(c"".as_ptr(), |s| s.as_ptr())
}

/// What a start or sign-in needs.
pub struct Config<'a> {
    pub base_dir: &'a Path,
    pub device_info: &'a str,
    /// When true, avoid network lease/token calls at startup and open keys kept for
    /// downloads without blocking on lease recovery.
    pub offline_only: bool,
}

/// The running session. One per process, never torn down.
pub struct Client {
    apple: &'static Apple,
    req_ctx: SharedPtr,
    guid: SharedPtr,
    /// `SVPlaybackLeaseManager`, 16 bytes.
    lease: P,
    /// `SVFootHillSessionCtrl::instance()`.
    foothill: P,
    base_dir: PathBuf,
    /// The subscription allows downloads: playlists come from a purchase request.
    download_method: AtomicBool,
    /// Offline Mode: skip network lease refreshes and open keys kept for downloads.
    offline_mode: AtomicBool,
    /// Whether `SVPlaybackLeaseManager::requestLease` has been run online at least once.
    lease_requested: AtomicBool,
    /// The shared prefetch key context (adam "0").
    prefetch: Mutex<Option<usize>>,
    /// The persistent keys Apple made lately, by [`saved_key_name`], and when.
    made_keys: Mutex<HashMap<String, (SystemTime, String)>>,
    /// When [`Self::offline_slot`] last asked Apple.
    slot_asked: Mutex<Option<Instant>>,
    /// When [`Self::decrypt`] last reset the session after an online decrypt failure.
    decrypt_reset_at: Mutex<Option<Instant>>,
    /// Serializes calls into Apple's FairPlay code: key opens, decrypts, playlist requests
    /// and the lease refresh, which frees every key context.
    calls: Mutex<()>,
    /// Bumped by every lease refresh; contexts opened before it are freed.
    epoch: AtomicU32,
    /// Serializes token fetches and writes: a sign-in and the background refresh.
    tokens: Mutex<()>,
    /// Started on saved tokens; [`Client::renew_tokens`] renews them.
    tokens_saved: AtomicBool,
}

// SAFETY: the raw pointers are Apple's objects, used only under `calls` or before the client
// is shared.
unsafe impl Send for Client {}
// SAFETY: as above.
unsafe impl Sync for Client {}

/// Runs one call into Apple's code under the abort guard.
fn call<R>(what: &str, f: impl FnOnce() -> R) -> Result<R, String> {
    guarded(f).map_err(|_| {
        log::warn!("Apple's libraries aborted in {what}");
        format!("Apple's libraries failed in {what}")
    })
}

fn cstring(s: &str, what: &str) -> Result<CString, String> {
    CString::new(s).map_err(|_| format!("{what} contains a NUL byte"))
}

fn s(c: &CStr) -> StdString<'_> {
    StdString::borrowed(c)
}

fn save_err<T>(r: Result<T, String>) -> Result<T, String> {
    r.inspect_err(|e| set_last_error(e.clone()))
}

impl Client {
    /// Builds the request context and lease, signs in when `account` is given, and fetches
    /// the account's tokens. Blocks for Apple's network round trips.
    pub fn start(
        apple: &'static Apple,
        cfg: &Config<'_>,
        account: Option<(&CStr, &CStr)>,
    ) -> Result<Client, String> {
        let _ = APPLE.set(apple);
        set_last_error("");
        let fields = device_fields(cfg.device_info)?;
        let (android_id, empty) = (s(&fields[8]), s(c""));

        call("FootHill setup", || {
            // SAFETY: a valid string for the call.
            unsafe { (apple.foothill_config)(android_id.as_raw()) }
        })?;
        let mut guid = SharedPtr::NULL;
        let (api_level, flag, out) = (29u32, 1u8, leaked_slot());
        call("device setup", || {
            // SAFETY: out slots and argument pointers live through the calls.
            unsafe {
                apple.call_device_guid_instance(&mut guid);
                apple.call_device_guid_configure(
                    out,
                    guid.obj,
                    android_id.as_raw(),
                    empty.as_raw(),
                    &api_level,
                    &flag,
                );
            }
        })?;

        let req_ctx = save_err(request_context(apple, cfg.base_dir, &fields))?;
        let presentation = presentation(apple, &req_ctx)?;
        PRESENTATION.store(presentation.obj, Ordering::Release);

        let offline_only = cfg.offline_only && account.is_none();
        let mut client = Client {
            apple,
            req_ctx,
            guid,
            lease: ptr::null_mut(),
            foothill: ptr::null_mut(),
            base_dir: cfg.base_dir.to_path_buf(),
            download_method: AtomicBool::new(false),
            offline_mode: AtomicBool::new(offline_only),
            lease_requested: AtomicBool::new(!offline_only),
            prefetch: Mutex::new(None),
            made_keys: Mutex::default(),
            slot_asked: Mutex::default(),
            decrypt_reset_at: Mutex::default(),
            calls: Mutex::new(()),
            epoch: AtomicU32::new(0),
            tokens: Mutex::new(()),
            tokens_saved: AtomicBool::new(false),
        };

        let signing_in = account.is_some();
        if let Some((user, password)) = account {
            client.run_login(user, password)?;
        }

        client.lease = client.start_lease(offline_only)?;
        client.foothill = call("FairPlay session", || {
            // SAFETY: no arguments.
            unsafe { (apple.foothill_instance)() }
        })?;
        recovery::start()?;
        let download = client.subscription_downloads();
        client.download_method.store(download, Ordering::Relaxed);
        log::debug!("FairPlay subscription allows downloads: {download}");

        // A saved session already has its tokens on disk. Start on them and renew them in
        // the background (renew_tokens): three round trips to Apple less before playback,
        // and a slow token service no longer holds up the start.
        if !signing_in && client.has_saved_tokens() {
            client.tokens_saved.store(true, Ordering::Relaxed);
            log::info!(
                "FairPlay: starting on the saved tokens{}",
                if offline_only { " (offline mode)" } else { "" }
            );
            return Ok(client);
        }
        if offline_only {
            set_last_error("No saved Apple Music session is available for offline playback.");
            return Err(last_error_string());
        }
        let tokens = match client.fetch_tokens(true) {
            Ok(t) => t,
            Err(_) if !signing_in => {
                // The saved session gave no tokens. Let Apple renew the known account on its
                // own; anything that needs the user is cancelled, as no account is set.
                log::warn!("the saved session gave no tokens; trying a silent sign-in");
                if !client.login() {
                    set_last_error("Your Apple session has expired. Sign in again.");
                    return Err(last_error_string());
                }
                save_err(client.fetch_tokens(true))?
            }
            Err(e) => return save_err(Err(e)),
        };
        save_err(Self::save_tokens(cfg.base_dir, &tokens))?;
        Ok(client)
    }

    fn run_login(&self, user: &CStr, password: &CStr) -> Result<(), String> {
        begin_sign_in(user, password);
        let ok = self.login();
        end_sign_in();
        if ok { Ok(()) } else { Err(last_error_string()) }
    }

    /// Signs the running session in again (another account, or one that expired) and
    /// refreshes the saved tokens.
    ///
    /// Holds `calls` throughout, so the recovery worker cannot refresh the lease mid sign-in.
    /// Afterwards every key context of the previous account is dropped and the lease and
    /// subscription are taken for the new one.
    pub fn sign_in(&self, user: &CStr, password: &CStr) -> Result<(), String> {
        let _calls = lock(&self.calls);
        let _tokens = lock(&self.tokens);
        self.tokens_saved.store(false, Ordering::Relaxed);
        self.run_login(user, password)?;
        lock(&self.made_keys).clear();
        let tokens = save_err(self.fetch_tokens(false))?;
        save_err(Self::save_tokens(&self.base_dir, &tokens))?;
        self.download_method
            .store(self.subscription_downloads(), Ordering::Relaxed);
        recovery::reset();
        if !self.reset_session() {
            log::warn!("FairPlay: the new account's lease or prefetch key is not ready yet");
            recovery::lease_ended_again();
        }
        Ok(())
    }

    /// Runs Apple's AuthenticateFlow. True when the account signed in. Fills LAST_ERROR.
    fn login(&self) -> bool {
        let a = self.apple;
        set_last_error("");
        {
            let mut st = lock(&SIGN_IN);
            st.cancelled = false;
            st.dialog.clear();
        }
        let mut flow = SharedPtr::NULL;
        let response = call("sign-in", || {
            // SAFETY: the request context lives for the process; `flow` is an out slot.
            unsafe {
                a.call_auth_flow_make_shared(&mut flow, &self.req_ctx);
                (a.auth_flow_run)(flow.obj);
                deref_obj((a.auth_flow_response)(flow.obj))
            }
        });
        let response = match response {
            Ok(Some(obj)) => obj,
            Ok(None) => {
                set_last_error("Apple did not answer the sign-in request");
                return false;
            }
            Err(e) => {
                set_last_error(e);
                return false;
            }
        };
        let kind = call("sign-in response", || {
            // SAFETY: a live AuthenticateResponse.
            unsafe { (a.auth_response_type)(response) }
        })
        .unwrap_or(-1);
        if kind == SIGNED_IN {
            // Only a completed sign-in replaces the old tokens: a wrong password must not
            // sign the existing session out.
            let _ = fs::remove_file(self.base_dir.join("STOREFRONT_ID"));
            let _ = fs::remove_file(self.base_dir.join("MUSIC_TOKEN"));
            return true;
        }
        let mut why = call("sign-in message", || {
            // SAFETY: a live AuthenticateResponse; the message is a string it owns.
            unsafe { read_string((a.auth_response_message)(response)) }
        })
        .unwrap_or_default();
        if !why.is_empty() {
            log::warn!("Apple's sign-in message: {why}");
        }
        let (dialog, cancelled) = {
            let st = lock(&SIGN_IN);
            (st.dialog.clone(), st.cancelled)
        };
        if !dialog.is_empty() {
            why = dialog;
        }
        let error = call("sign-in error", || {
            // SAFETY: a live AuthenticateResponse; error() returns a reference to its member.
            unsafe { deref_obj((a.auth_response_error)(response)) }
        })
        .ok()
        .flatten();
        match error {
            Some(err) => {
                let (code, what) = self.error_details(err);
                log::warn!("Apple's sign-in failed: code {code}, {what}");
                if why.is_empty() && what.is_empty() && NO_CONNECTION.contains(&code) {
                    why = format!("{SETUP_PREFIX}{NOT_CONNECTED}");
                }
            }
            None => log::warn!("Apple's sign-in failed: response type {kind}"),
        }
        set_last_error(if cancelled {
            crate::SIGN_IN_CANCELLED.to_owned()
        } else if why.is_empty() {
            "Apple rejected the sign-in".to_owned()
        } else {
            why
        });
        false
    }

    fn error_details(&self, err: P) -> (c_int, String) {
        let a = self.apple;
        call("error details", || {
            // SAFETY: a live StoreErrorCondition; errorCode() returns a reference into it and
            // what() a NUL-terminated string or NULL.
            unsafe {
                let code = (a.error_code)(err);
                let code = if code.is_null() { -1 } else { (*code).value };
                let what = (a.error_what)(err);
                let what = if what.is_null() {
                    "no message".to_owned()
                } else {
                    CStr::from_ptr(what).to_string_lossy().into_owned()
                };
                (code, what)
            }
        })
        .unwrap_or((-1, "unknown".to_owned()))
    }

    /// The playback lease: built, set to renew itself (unless starting offline), and requested.
    fn start_lease(&self, offline_only: bool) -> Result<P, String> {
        let a = self.apple;
        static LEASE_ENDED: CallableVTable = CallableVTable::new(on_lease_ended as *const c_void);
        static PLAYBACK_FAILED: CallableVTable =
            CallableVTable::new(on_playback_failed as *const c_void);
        let ended = StdFunction::leaked(&LEASE_ENDED);
        let failed = StdFunction::leaked(&PLAYBACK_FAILED);
        let lease = Box::into_raw(Box::new([0u64; 2])).cast::<c_void>();
        let yes: u8 = 1;
        let auto: u8 = u8::from(!offline_only);
        call("playback lease", || {
            // SAFETY: a 16-byte lease object that lives for the process; the functions are
            // copied by the constructor and stay alive anyway.
            unsafe {
                (a.lease_new)(lease, ended, failed);
                (a.lease_refresh_automatically)(lease, &auto);
                if !offline_only {
                    (a.lease_request)(lease, &yes);
                }
            }
        })?;
        Ok(lease)
    }

    pub fn is_offline(&self) -> bool {
        self.offline_mode.load(Ordering::Acquire)
    }

    /// Toggles offline mode on the live client. Lock-free: leaving offline mode after an
    /// offline start marks the lease for renewal on the next online FFI request.
    pub fn set_offline_mode(&self, offline: bool) {
        let was = self.offline_mode.swap(offline, Ordering::AcqRel);
        if was && !offline && !self.lease_requested.swap(true, Ordering::AcqRel) {
            recovery::lease_ended_again();
        }
    }

    /// Drops Apple's in-memory FootHill key contexts and advances the epoch so stale
    /// keys are re-authorized cleanly online.
    pub fn reset_key_contexts(&self) {
        let _calls = lock(&self.calls);
        self.epoch.fetch_add(1, Ordering::SeqCst);
        *lock(&self.prefetch) = None;
        let _ = call("reset key contexts", || {
            // SAFETY: `self.foothill` lives for the process.
            unsafe { (self.apple.foothill_reset)(self.foothill) };
        });
    }

    /// Whether FairPlay's subscription status lets this account play downloaded content.
    fn subscription_downloads(&self) -> bool {
        let a = self.apple;
        call("subscription status", || {
            let mut fairplay = SharedPtr::NULL;
            // SAFETY: the request context lives for the process; `fairplay` is an out slot.
            unsafe { a.call_request_context_fairplay(&mut fairplay, self.req_ctx.obj) };
            if fairplay.is_null() {
                return false;
            }
            // SAFETY: a live FairPlay object.
            let status = unsafe { (a.fairplay_subscription_status)(fairplay.obj) };
            downloads_allowed(&status)
        })
        .unwrap_or(false)
    }

    /// Whether this device holds one of the account's offline slots, asking Apple for one if
    /// not. Without it, the library only makes keys that work online, and opens no `.m4p` file
    /// offline.
    ///
    /// The library asks by itself after each lease answer. On a new device the first time is too
    /// early, right after the sign-in, and the next is when the lease is renewed 15 minutes later.
    fn offline_slot(&self) -> bool {
        if self.subscription_downloads() {
            return true;
        }
        if lock(&self.slot_asked).is_some_and(|at| at.elapsed() < SLOT_RETRY) {
            return false;
        }
        self.subscription_request(true);
        // Counted from the end: a slow request must not be followed by the next at once.
        *lock(&self.slot_asked) = Some(Instant::now());
        let given = self.subscription_downloads();
        if given {
            log::info!("Apple gave this device an offline slot");
        } else {
            log::warn!("Apple gave this device no offline slot; downloads need a connection");
        }
        given
    }

    /// Asks Apple for the account's subscription status, and for an offline slot if `slot`.
    fn subscription_request(&self, slot: bool) {
        let a = self.apple;
        // SAFETY: zeroed storage for a SubscriptionRequest, which needs well under 1 KiB.
        let request = unsafe { calloc(1, 1024) };
        if request.is_null() {
            return;
        }
        let _ = call("subscription request", || {
            // SAFETY: the request context lives for the process. The request imports Apple's
            // answer itself.
            unsafe {
                (a.subscription_request_new)(request, &self.req_ctx);
                if slot {
                    (a.subscription_request_offline_slot)(request, 1);
                }
                (a.subscription_request_run)(request);
            }
        });
    }

    /// Whether Apple wants the account to sign in. It asks in its answer to this request, and
    /// not without a connection.
    fn asked_to_sign_in(&self) -> bool {
        lock(&SIGN_IN).asked = false;
        self.subscription_request(false);
        lock(&SIGN_IN).asked
    }

    fn has_saved_tokens(&self) -> bool {
        ["MUSIC_TOKEN", "STOREFRONT_ID"]
            .iter()
            .all(|f| crate::session::read_trimmed(&self.base_dir.join(f)).is_some())
    }

    /// Fetches new tokens for a session that started on the saved ones, or learns that the
    /// session is gone.
    ///
    /// [`Self::login`] without an account cannot tell: Apple's flow asks for the password before
    /// it connects to anything, so it fails the same way for a good session.
    pub fn renew_tokens(&self) -> Renewal {
        let _tokens = lock(&self.tokens);
        if !self.tokens_saved.swap(false, Ordering::Relaxed) {
            return Renewal::Kept; // a sign-in renewed them meanwhile
        }
        // Offline Mode, turned on meanwhile, stops the requests that are left.
        let online = || !self.is_offline();
        let dev_token = self
            .dev_token()
            .or_else(|| online().then(|| self.dev_token()).flatten());
        let answer = dev_token
            .filter(|_| online())
            .ok_or_else(|| "no developer token, or Offline Mode".to_owned())
            .and_then(|dev| self.music_token(&dev));
        renewal(
            answer.map(|token| Some((self.storefront().unwrap_or_default(), token?))),
            || online() && self.asked_to_sign_in(),
        )
    }

    fn fetch_tokens(&self, may_use_saved: bool) -> Result<Tokens, String> {
        let storefront = self
            .storefront()
            .ok_or("Signed in, but Apple returned no storefront ID")?;
        // A transient edge timeout on the token service should not end a valid session.
        let dev_token = self.dev_token().or_else(|| self.dev_token());
        let music_token = dev_token
            .as_deref()
            .and_then(|dev| self.music_token(dev).ok().flatten())
            .or_else(|| {
                let saved = may_use_saved
                    .then(|| crate::session::read_trimmed(&self.base_dir.join("MUSIC_TOKEN")))
                    .flatten()?;
                let why = if dev_token.is_none() {
                    "no developer token; "
                } else {
                    ""
                };
                log::info!("{why}using the saved music token");
                Some(saved)
            })
            .ok_or_else(|| {
                if dev_token.is_none() {
                    "Signed in, but Apple returned no dev token"
                } else {
                    "Signed in, but Apple returned no music token"
                }
                .to_owned()
            })?;
        Ok((storefront, music_token))
    }

    /// Writes each token to a temporary file and renames it into place. An empty music
    /// token is an error: the account would look signed in with nothing to sign requests.
    pub fn save_tokens(base_dir: &Path, (storefront, music_token): &Tokens) -> Result<(), String> {
        if music_token.is_empty() {
            return Err("Apple returned no music token".into());
        }
        for (name, value) in [("STOREFRONT_ID", storefront), ("MUSIC_TOKEN", music_token)] {
            if value.is_empty() {
                continue;
            }
            if let Err(e) = crate::session::write_private(&base_dir.join(name), value.as_bytes()) {
                log::warn!("could not save {name}: {e}");
                return Err(format!("Could not save the Apple session ({e})"));
            }
        }
        Ok(())
    }

    fn storefront(&self) -> Option<String> {
        let a = self.apple;
        call("storefront", || {
            let mut out = StdString::new();
            let no_bag = SharedPtr::NULL;
            // SAFETY: the request context lives for the process; `out` is an out slot.
            unsafe { a.call_request_context_storefront(&mut out, self.req_ctx.obj, &no_bag) };
            out.to_string_lossy()
        })
        .ok()
    }

    fn device_guid(&self) -> Option<String> {
        let a = self.apple;
        call("device GUID", || {
            let mut data = SharedPtr::NULL;
            // SAFETY: the DeviceGUID singleton lives for the process; `data` is an out slot.
            unsafe { a.call_device_guid(&mut data, self.guid.obj) };
            // SAFETY: a live Data object or NULL.
            unsafe { data_bytes(a, data.obj) }
        })
        .ok()
        .map(|b| String::from_utf8_lossy(&b).into_owned())
    }

    fn dev_token(&self) -> Option<String> {
        let url = "https://sf-api-token-service.itunes.apple.com/apiToken";
        let params = [(c"clientId", c"musicAndroid"), (c"version", c"1")];
        let (status, body) = self
            .http(url, "GET", &[], &params, None)
            .inspect_err(|e| log::warn!("developer token: {e}"))
            .ok()?;
        let json: serde_json::Value = serde_json::from_slice(&body)
            .inspect_err(|e| log::warn!("developer token: HTTP {status}, not JSON: {e}"))
            .ok()?;
        Some(json.get("token")?.as_str()?.to_owned())
    }

    /// The account's music token, or `None` when Apple's answer has none. An error means there
    /// was no answer.
    fn music_token(&self, dev_token: &str) -> Result<Option<String>, String> {
        let guid = self
            .device_guid()
            .filter(|guid| !guid.is_empty())
            .ok_or("no device GUID")
            .inspect_err(|e| log::warn!("music token: {e}"))?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let body = serde_json::json!({
            "guid": guid,
            "assertion": dev_token,
            "tcc-acceptance-date": now.to_string(),
        })
        .to_string();
        let headers = [
            (c"Content-Type", c"application/json; charset=UTF-8"),
            (c"Expect", c""),
            (c"X-Apple-Requesting-Bundle-Id", c"com.apple.android.music"),
            (c"X-Apple-Requesting-Bundle-Version", BUNDLE_VERSION),
        ];
        let url = "https://play.itunes.apple.com/WebObjects/MZPlay.woa/wa/createMusicToken";
        let (status, response) = self
            .http(url, "POST", &headers, &[], Some(body))
            .inspect_err(|e| log::warn!("music token: {e}"))?;
        let json: Option<serde_json::Value> = serde_json::from_slice(&response).ok();
        let token = json
            .as_ref()
            .and_then(|json| json.get("music_token")?.as_str())
            .filter(|token| !token.is_empty());
        if token.is_none() {
            let len = response.len();
            log::warn!("createMusicToken failed: HTTP {status}, {len} bytes");
        }
        Ok(token.map(str::to_owned))
    }

    /// One request through Apple's URL stack, which signs it for the account. The HTTP status
    /// and the body.
    fn http(
        &self,
        url: &str,
        method: &str,
        headers: &[(&CStr, &CStr)],
        params: &[(&CStr, &CStr)],
        body: Option<String>,
    ) -> Result<(c_int, Vec<u8>), String> {
        let a = self.apple;
        let mut url = StdString::owned(url);
        let mut method = StdString::owned(method);
        // Apple keeps the pointer, not a copy, until the request has run: leaked.
        let body = body
            .map(|b| cstring(&b, "request body"))
            .transpose()?
            .map(|b| {
                let len = b.as_bytes().len() as u64;
                (b.into_raw(), len)
            });

        #[cfg(target_arch = "aarch64")]
        let http_msg_offset = 24;
        #[cfg(not(target_arch = "aarch64"))]
        let http_msg_offset = 32;
        // SAFETY: the HTTPMessage emplace vtable; libc++ puts the object 24 bytes in on aarch64
        // (verified from __on_zero_shared: `add x0, x0, #0x18`) and 32 bytes in on x86_64.
        let message = unsafe { emplace(a.http_message_block, 2048, http_msg_offset) };
        // SAFETY: zeroed storage for a URLRequest, which needs well under 2 KiB.
        let request = unsafe { calloc(1, 2048) };
        if request.is_null() {
            return Err("out of memory".into());
        }
        let error = call("HTTP request", || {
            // SAFETY: every string and object pointer lives through the calls.
            unsafe {
                (a.http_message_new)(
                    message.obj,
                    url.as_mut_ptr().cast(),
                    method.as_mut_ptr().cast(),
                );
                for &(k, v) in headers {
                    let (ks, vs) = (s(k), s(v));
                    (a.http_message_header)(message.obj, ks.as_raw(), vs.as_raw());
                }
                if let Some((ptr, len)) = body {
                    (a.http_message_body)(message.obj, ptr, len);
                }
                (a.url_request_new)(request, &message, &self.req_ctx);
                for &(k, v) in params {
                    let (ks, vs) = (s(k), s(v));
                    (a.url_request_parameter)(request, ks.as_raw(), vs.as_raw());
                }
                (a.url_request_run)(request);
                deref_obj((a.url_request_error)(request))
            }
        })?;
        if let Some(err) = error {
            let (code, what) = self.error_details(err);
            return Err(format!("code {code}, {what}"));
        }
        let answer = call("HTTP response", || {
            // SAFETY: a request that has run; each accessor returns a reference to a member.
            unsafe {
                let resp = deref_obj((a.url_request_response)(request))?;
                let msg = deref_obj((a.url_response_message)(resp))?;
                // The HTTPMessage keeps its body Data 48 bytes in and its status 128 bytes in.
                let data = *msg.cast::<u8>().add(48).cast::<P>();
                let status = *msg.cast::<u8>().add(128).cast::<c_int>();
                Some((status, data_bytes(a, data)))
            }
        })?;
        answer.ok_or_else(|| "no answer".to_owned())
    }

    /// Apple's persistent key for (adam, key URI), whose first member is the key as text. Call
    /// under `calls`. Remembers it for [`Self::save_key`].
    fn request_key(&self, adam: &CStr, uri: &CStr) -> Option<SharedPtr> {
        let a = self.apple;
        let (id, key_uri, format, version, server, protocol, cert) = (
            s(adam),
            s(uri),
            s(KEY_FORMAT),
            s(KEY_VERSION),
            s(KEY_SERVER),
            s(c"simplified"),
            s(super::FAIRPLAY_CERT),
        );
        call("key request", || {
            let mut key = SharedPtr::NULL;
            // SAFETY: the FootHill session lives for the process; strings live through the call.
            unsafe {
                a.call_foothill_persistent_key(
                    &mut key,
                    self.foothill,
                    id.as_raw(),
                    id.as_raw(),
                    key_uri.as_raw(),
                    format.as_raw(),
                    version.as_raw(),
                    server.as_raw(),
                    protocol.as_raw(),
                    cert.as_raw(),
                );
            }
            key
        })
        .ok()
        .filter(|key| !key.is_null())
        .inspect(|key| {
            // SAFETY: a live SVFootHillPKey, whose first member is a string.
            let (offline, text) = unsafe {
                (
                    (a.key_is_offline)(key.obj) != 0,
                    read_string(key.obj.cast()),
                )
            };
            let mut made = lock(&self.made_keys);
            made.retain(|_, (at, _)| is_recent(*at));
            if offline && !text.is_empty() {
                made.insert(saved_key_name(adam, uri), (SystemTime::now(), text));
            }
        })
    }

    /// The key context of a persistent key this session knows. Call under `calls`.
    fn decrypt_context(&self, key: P) -> Option<usize> {
        let a = self.apple;
        let ctx = call("key context", || {
            let mut context = SharedPtr::NULL;
            // SAFETY: a live key as text; the context is kept (never released), so it stays
            // valid until a lease refresh resets it.
            unsafe {
                a.call_foothill_decrypt_context(
                    &mut context,
                    self.foothill,
                    key,
                    ptr::null(),
                    ptr::null(),
                );
                if context.is_null() {
                    ptr::null_mut()
                } else {
                    *(a.context_kd)(context.obj)
                }
            }
        });
        ctx.ok().filter(|c| !c.is_null()).map(|c| c as usize)
    }

    /// The key context for (adam, key URI), from a key Apple gives now.
    /// adam "0" is the shared prefetch key and is cached. Call under `calls`.
    fn key_context(&self, adam: &CStr, uri: &CStr) -> Option<usize> {
        let prefetch = adam.to_bytes() == b"0";
        if prefetch && let Some(ctx) = *lock(&self.prefetch) {
            return Some(ctx);
        }
        let ctx = self.decrypt_context(self.request_key(adam, uri)?.obj)?;
        if prefetch {
            *lock(&self.prefetch) = Some(ctx);
        }
        Some(ctx)
    }

    /// Keeps the key for (adam, key URI) on disk, so that a download plays without a
    /// connection. When the kept key was made, in Unix seconds.
    pub fn save_key(&self, adam: &CStr, uri: &CStr) -> Option<u64> {
        if uri.to_bytes().starts_with(FILE_KEY.as_bytes()) {
            // An `.m4p` file's key URI is its license.
            return self.offline_slot().then(|| unix_secs(SystemTime::now()));
        }
        let name = saved_key_name(adam, uri);
        let path = self.base_dir.join(OFFLINE_KEYS).join(&name);
        // Every download needs the prefetch key: keeping it once does for an album.
        if let Ok(saved) = fs::metadata(&path).and_then(|meta| meta.modified())
            && is_recent(saved)
        {
            return Some(unix_secs(saved));
        }
        // The key the song was opened with will do. Asking again would hold up decryption.
        let recent = || lock(&self.made_keys).get(&name).cloned();
        let recent = || recent().filter(|(at, _)| is_recent(*at));
        let made = recent().or_else(|| {
            // Offline Mode may have come on while Apple answered.
            if !self.ready("offline key") || !self.offline_slot() || self.is_offline() {
                return None;
            }
            let _calls = lock(&self.calls);
            self.request_key(adam, uri)?;
            recent()
        });
        let Some((made_at, key)) = made else {
            log::warn!("Apple gave no key for offline playback");
            return None;
        };
        keep_offline_key(&self.base_dir, &name, key.as_bytes(), made_at)
            .inspect_err(|e| log::warn!("could not keep an offline key: {e}"))
            .ok()?;
        Some(unix_secs(made_at))
    }

    /// The key context for (adam, key URI) from the key [`Self::save_key`] kept. Call under
    /// `calls`.
    fn saved_context(&self, adam: &CStr, uri: &CStr) -> Option<usize> {
        let path = self
            .base_dir
            .join(OFFLINE_KEYS)
            .join(saved_key_name(adam, uri));
        let key = CString::new(fs::read(path).ok()?).ok()?;
        let (id, key, format, version, cert) = (
            s(adam),
            s(&key),
            s(KEY_FORMAT),
            s(KEY_VERSION),
            s(super::FAIRPLAY_CERT),
        );
        call("saved key", || {
            // SAFETY: strings live through the call; Apple copies the key.
            unsafe {
                (self.apple.foothill_restore_key)(
                    self.foothill,
                    id.as_raw(),
                    key.as_raw(),
                    format.as_raw(),
                    version.as_raw(),
                    cert.as_raw(),
                );
            }
        })
        .ok()?;
        self.decrypt_context(key.as_raw().cast_mut().cast())
    }

    /// A decryptor for an `.m4p` file from the license in its key URI, tagged with
    /// [`FILE_HANDLE`]. Call under `calls`.
    fn file_context(&self, license: &str) -> Option<usize> {
        let (sinf, sinf2) = license.split_once(':')?;
        let (sinf, sinf2) = (from_hex(sinf)?, from_hex(sinf2)?);
        call("file license", || {
            let mut decryptor = SharedPtr::NULL;
            // SAFETY: Apple copies both blobs. The decryptor is kept, like key contexts are.
            unsafe {
                self.apple
                    .call_file_decryptor_create(&mut decryptor, &sinf, &sinf2);
            }
            (!decryptor.is_null()).then_some(decryptor.obj as usize | FILE_HANDLE)
        })
        .ok()
        .flatten()
    }

    /// Opens a key context; the handle and the epoch it belongs to.
    pub fn open_key(&self, adam: &CStr, uri: &CStr) -> Option<(usize, u32)> {
        let offline = self.offline_mode.load(Ordering::Acquire);
        if !offline && !self.ready("key context") {
            return None;
        }
        let _calls = lock(&self.calls);
        let epoch = self.epoch.load(Ordering::SeqCst);
        let license = uri.to_str().ok().and_then(|uri| uri.strip_prefix(FILE_KEY));
        let ctx = match license {
            Some(license) => self.file_context(license),
            None if offline => self.saved_context(adam, uri),
            None => self.key_context(adam, uri),
        };
        if ctx.is_none() {
            if !offline {
                super::dns::invalidate_reachability();
            }
            log::warn!(
                "FairPlay gave no key context for adam {} ({})",
                adam.to_string_lossy(),
                license.map_or(uri.to_string_lossy(), |_| "its file's license".into())
            );
        }
        ctx.map(|c| (c, epoch))
    }

    /// Decrypts the whole 16-byte blocks of `data` in place. Err(true) when a lease refresh
    /// freed the context since `epoch`.
    pub fn decrypt(&self, handle: usize, epoch: u32, data: &mut [u8]) -> Result<(), bool> {
        let whole = data.len() & !0xf;
        if whole == 0 {
            return Ok(());
        }
        let _calls = lock(&self.calls);
        if epoch != self.epoch.load(Ordering::SeqCst) {
            return Err(true);
        }
        if handle & FILE_HANDLE != 0 {
            let (len, mut done) = (whole as c_uint, 0);
            // SAFETY: the handle is a decryptor of ours; `data` holds at least `whole` bytes.
            call("file decrypt", || unsafe {
                (self.apple.file_decrypt_sample)(
                    (handle & !FILE_HANDLE) as P,
                    data.as_mut_ptr(),
                    &len,
                    &mut done,
                );
            })
            .map_err(|_| false)?;
            return if done == len { Ok(()) } else { Err(false) };
        }
        // SAFETY: the handle points at the context's key-context slot, valid in this epoch.
        let ctx = unsafe { *(handle as *const P) };
        if ctx.is_null() {
            return Err(false);
        }
        // SAFETY: a live key context; `data` is an exclusive buffer of at least `whole` bytes.
        let mut decrypt = || unsafe {
            (self.apple.decrypt_sample)(
                ctx,
                SAMPLE_SELECTOR,
                data.as_mut_ptr(),
                data.as_mut_ptr(),
                whole,
            )
        };
        #[cfg(unix)]
        let rc = decrypt();
        // The guard also makes this thread one that Android code can run on.
        #[cfg(windows)]
        let rc = call("decrypt", &mut decrypt).map_err(|_| false)?;
        if let Err(stale) = check_decrypt_rc(rc, whole) {
            return Err(self.recover_after_decrypt_failure(stale));
        }
        Ok(())
    }

    /// Refreshes the FairPlay lease and key contexts once after an online decrypt failure
    /// (for example `rc=-42656` when a lease or cached prefetch key context expires without
    /// an Apple callback). Call under `calls`.
    /// Returns `true` when the caller should evict cached handles as stale and retry.
    fn recover_after_decrypt_failure(&self, stale: bool) -> bool {
        if stale || self.is_offline() {
            return stale;
        }
        if recovery::refuses() {
            return true;
        }
        let mut last = lock(&self.decrypt_reset_at);
        if last.is_some_and(|at| at.elapsed() < DECRYPT_RESET_COOLDOWN) {
            return false;
        }
        *last = Some(Instant::now());
        drop(last);
        log::warn!("FairPlay online decrypt failed; refreshing lease and key contexts");
        self.reset_session()
    }

    /// The device-authenticated HLS master playlist URL for `adam`. For a song without one, the
    /// address of its `.m4p` file with the file's key as the fragment.
    pub fn playlist(&self, adam: u64) -> Option<String> {
        if adam == 0 || !self.ready("playlist") {
            return None;
        }
        let _calls = lock(&self.calls);
        if self.download_method.load(Ordering::Relaxed) {
            self.purchase_playlist(adam)
        } else {
            self.lease_playlist(adam)
        }
    }

    /// `url` if it is a playlist, else with the license of the file it names as its key.
    ///
    /// # Safety
    /// `sinfs` came from the asset at `url`.
    unsafe fn with_license(
        &self,
        url: String,
        sinfs: impl FnOnce() -> StdVector,
    ) -> Option<String> {
        if is_playlist(&url) {
            return Some(url);
        }
        let a = self.apple;
        let sinfs = sinfs();
        // SAFETY: a vector of shared pointers to FairPlaySinf, per the caller; each accessor
        // returns a reference to a member.
        let [sinf, sinf2] = unsafe {
            let sinf = sinfs
                .items::<SharedPtr>()
                .first()
                .filter(|s| !s.is_null())?;
            [a.sinf_data, a.sinf2_data].map(|get| data_bytes(a, (*get(sinf.obj)).obj))
        };
        (!sinf.is_empty()).then(|| format!("{url}#{FILE_KEY}{}:{}", to_hex(&sinf), to_hex(&sinf2)))
    }

    fn lease_playlist(&self, adam: u64) -> Option<String> {
        let a = self.apple;
        let hls = [s(c"HLS")];
        let flavors = StdVector::borrowed(&hls);
        let offline: u8 = 0;
        call("playlist request", || {
            let mut response = SharedPtr::NULL;
            // SAFETY: the lease lives for the process; arguments live through the calls.
            unsafe {
                a.call_lease_request_asset(&mut response, self.lease, &adam, &flavors, &offline);
                if response.is_null() || (a.asset_response_valid)(response.obj) == 0 {
                    return None;
                }
                let asset = deref_obj((a.asset_response_asset)(response.obj))?;
                let mut url = StdString::new();
                a.call_playback_asset_url(&mut url, asset);
                self.with_license(url.to_string_lossy(), || (a.playback_asset_sinfs)(asset))
            }
        })
        .ok()
        .flatten()
    }

    fn purchase_playlist(&self, adam: u64) -> Option<String> {
        let a = self.apple;
        let bag_key = s(c"subDownload");
        let params = CString::new(format!(
            "salableAdamId={adam}&price=0&pricingParameters=SUBS&productType=S"
        ))
        .ok()?;
        let params = s(&params);
        // SAFETY: zeroed storage for a PurchaseRequest, which needs well under 1 KiB.
        let request = unsafe { calloc(1, 1024) };
        if request.is_null() {
            return None;
        }
        call("purchase request", || {
            // SAFETY: arguments live through the calls; each accessor returns a reference to a
            // member, a vector by value, or a string into `url`.
            unsafe {
                (a.purchase_new)(request, &self.req_ctx);
                (a.purchase_dialog_actions)(request, 1);
                (a.purchase_bag_key)(request, bag_key.as_raw());
                (a.purchase_buy_parameters)(request, params.as_raw());
                (a.purchase_run)(request);
                let resp = deref_obj((a.purchase_response)(request))?;
                if deref_obj((a.purchase_response_error)(resp)).is_some() {
                    return None;
                }
                let items = (a.purchase_response_items)(resp);
                let item = items.items::<SharedPtr>().first()?;
                if item.obj.is_null() {
                    return None;
                }
                let assets = (a.purchase_item_assets)(item.obj);
                let mut assets: Vec<(P, String)> = assets
                    .items::<SharedPtr>()
                    .iter()
                    .filter(|asset| !asset.is_null())
                    .map(|asset| {
                        let mut url = StdString::new();
                        a.call_purchase_asset_url(&mut url, asset.obj);
                        (asset.obj, url.to_string_lossy())
                    })
                    .collect();
                // The playlist comes last. A song without one has a file per quality, of which
                // "plus" is the best.
                let best = assets.iter().position(|(_, url)| url.contains(".plus."));
                let (asset, url) = match best {
                    Some(best) if !is_playlist(&assets.last()?.1) => assets.swap_remove(best),
                    _ => assets.pop()?,
                };
                self.with_license(url, || (a.purchase_asset_sinfs)(asset))
            }
        })
        .ok()
        .flatten()
    }

    /// Requests a new lease and resets every key context, then reopens the prefetch key.
    /// True when the prefetch key opened again.
    pub fn refresh(&self) -> bool {
        let _calls = lock(&self.calls);
        self.reset_session()
    }

    /// `refresh` with `calls` held.
    fn reset_session(&self) -> bool {
        let a = self.apple;
        self.epoch.fetch_add(1, Ordering::SeqCst);
        let yes: u8 = 1;
        let reset = call("lease refresh", || {
            // SAFETY: the lease and FootHill session live for the process.
            unsafe {
                (a.lease_refresh_automatically)(self.lease, &yes);
                (a.lease_request)(self.lease, &yes);
                (a.foothill_reset)(self.foothill);
            }
        });
        self.lease_requested.store(true, Ordering::Relaxed);
        *lock(&self.prefetch) = None;
        if reset.is_err() {
            return false;
        }
        let ok = self.key_context(c"0", PREFETCH_KEY).is_some();
        log::info!(
            "FairPlay lease refreshed (prefetch key {})",
            if ok { "ready" } else { "failed" }
        );
        ok
    }

    /// False while lease recovery runs. After the lease ended, renews it first.
    fn ready(&self, what: &str) -> bool {
        if recovery::refuses() {
            log::warn!("FairPlay {what} refused: lease recovery in progress");
            return false;
        }
        if recovery::take_lease_lost() && !self.refresh() {
            log::warn!("FairPlay {what}: the lease could not be renewed");
            recovery::lease_ended_again();
            return false;
        }
        true
    }
}

/// What a token request comes to. `answer` is an error without an answer from Apple, which says
/// nothing about the session. An answer without a token says little: a signed-out request gets
/// the same empty HTTP 500 as an outage would give. Only then is Apple asked for more.
fn renewal(
    answer: Result<Option<Tokens>, String>,
    asked_to_sign_in: impl FnOnce() -> bool,
) -> Renewal {
    let why = match answer {
        Ok(Some(tokens)) => return Renewal::Renewed(tokens),
        Ok(None) if asked_to_sign_in() => {
            log::warn!("the saved session is gone: Apple asks to sign in again");
            return Renewal::Expired;
        }
        Ok(None) => "Apple gave no token, but does not ask to sign in".to_owned(),
        Err(why) => why,
    };
    log::warn!("FairPlay tokens not renewed ({why}); keeping the saved ones");
    Renewal::Kept
}

/// Marks a handle as an `.m4p` file's decryptor, not a key context. Both are aligned pointers.
const FILE_HANDLE: usize = 1;

fn is_recent(made_at: SystemTime) -> bool {
    made_at.elapsed().is_ok_and(|age| age < RECENT_KEY)
}

/// The file name of a kept key.
fn saved_key_name(adam: &CStr, uri: &CStr) -> String {
    [adam.to_bytes(), b"_", uri.to_bytes()]
        .concat()
        .iter()
        .map(|&b| match b {
            b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' => char::from(b),
            _ => '_',
        })
        .collect()
}

fn unix_secs(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(hex: &str) -> Option<Vec<u8>> {
    let (pairs, rest) = hex.as_bytes().as_chunks::<2>();
    let digit = |b: u8| char::from(b).to_digit(16);
    rest.is_empty().then_some(())?;
    pairs
        .iter()
        .map(|&[high, low]| Some((digit(high)? << 4 | digit(low)?) as u8))
        .collect()
}

/// Whether Apple answered with a playlist. For a song without one it gives the address of an
/// `.m4p` file instead.
fn is_playlist(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or_default();
    path.ends_with(".m3u8")
}

fn check_decrypt_rc(rc: i64, whole: usize) -> Result<(), bool> {
    if rc != 0 {
        let code32 = rc as i32;
        if i64::from(code32) != rc {
            log::warn!("FairPlay decrypt_sample failed (rc={rc} / {code32}, {whole} bytes)");
        } else {
            log::warn!("FairPlay decrypt_sample failed (rc={rc}, {whole} bytes)");
        }
        return Err(false);
    }
    Ok(())
}

/// The 9 slash-separated device fields, as C strings.
fn device_fields(device_info: &str) -> Result<Vec<CString>, String> {
    let fields: Vec<&str> = device_info.split('/').collect();
    let fields = if fields.len() >= 9 && fields[..9].iter().all(|f| !f.is_empty()) {
        fields
    } else {
        DEFAULT_DEVICE.split('/').collect()
    };
    fields
        .into_iter()
        .take(9)
        .map(|f| cstring(f, "device info"))
        .collect()
}

/// A zeroed buffer for a by-value return nobody reads, leaked like the object it holds.
fn leaked_slot() -> P {
    Box::into_raw(Box::new([0u64; 32])).cast()
}

/// Dereferences a `shared_ptr` reference Apple returned, returning `None` for NULL or empty.
///
/// # Safety
/// `sp` is NULL or points at a live `SharedPtr`.
unsafe fn deref_obj(sp: *const SharedPtr) -> Option<P> {
    if sp.is_null() {
        return None;
    }
    // SAFETY: per the caller.
    let obj = unsafe { (*sp).obj };
    (!obj.is_null()).then_some(obj)
}

/// A `mediaplatform::Data`'s bytes. Empty for NULL.
///
/// # Safety
/// `data` is NULL or a live Data object.
unsafe fn data_bytes(a: &Apple, data: P) -> Vec<u8> {
    if data.is_null() {
        return Vec::new();
    }
    // SAFETY: per the caller.
    let (bytes, len) = unsafe { ((a.data_bytes)(data), (a.data_length)(data)) };
    if bytes.is_null() || len == 0 {
        return Vec::new();
    }
    // SAFETY: Data holds `len` bytes at `bytes`.
    unsafe { std::slice::from_raw_parts(bytes, len) }.to_vec()
}

/// FairPlay's subscription records are 16 bytes each; the second one's state at offset 8
/// is 2 (can play) or 3 (can stream and play) when downloads are allowed.
fn downloads_allowed(status: &StdVector) -> bool {
    let (begin, end) = (status.begin as usize, status.end as usize);
    if begin == 0 || end < begin || end - begin < 32 {
        return false;
    }
    // SAFETY: the vector holds at least 32 bytes.
    let state = unsafe {
        status
            .begin
            .cast::<u8>()
            .add(24)
            .cast::<i32>()
            .read_unaligned()
    };
    matches!(state, 2 | 3)
}

const CERTIFICATES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/Certificates.pem"));

/// Apple opens this file under ContentBundle::resourcesPath(). Replace it atomically on
/// every start, even when reusing a saved session or starting offline.
fn install_certificates(base_dir: &Path) -> Result<(), String> {
    crate::session::write_private(&base_dir.join("Certificates.pem"), CERTIFICATES).map_err(|e| {
        format!(
            "{SETUP_PREFIX}could not save the certificates that protect the connection to Apple: {e}"
        )
    })
}

fn request_context(a: &Apple, base_dir: &Path, fields: &[CString]) -> Result<SharedPtr, String> {
    #[cfg(unix)]
    let dir_cstr = |p: &Path| {
        CString::new(std::os::unix::ffi::OsStrExt::as_bytes(p.as_os_str()))
            .map_err(|_| "the session directory contains a NUL byte".to_owned())
    };
    #[cfg(windows)]
    let dir_cstr = |p: &Path| Ok::<_, String>(lyra_bionic::unix_path(p));
    let (mpl_db_c, base_c) = (dir_cstr(&base_dir.join("mpl_db"))?, dir_cstr(base_dir)?);
    let (mpl_db, base) = (s(&mpl_db_c), s(&base_c));
    install_certificates(base_dir)?;
    let f: Vec<StdString<'_>> = fields.iter().map(|f| s(f)).collect();
    // SAFETY: the RequestContextConfig emplace vtable; libc++ puts the object 32 bytes in.
    let config = unsafe { emplace(a.config_block, 480, 32) };
    // SAFETY: on both architectures the ContentBundle starts 24 bytes into a 144-byte
    // allocation. It holds three 32-byte FilePaths and a 24-byte vector of languages.
    let bundle = unsafe { emplace(a.content_bundle_block, 144, 24) };
    let mut ctx = SharedPtr::NULL;
    let out = leaked_slot();
    let setters = [
        a.config_client_identifier,
        a.config_version_identifier,
        a.config_platform_identifier,
        a.config_product_version,
        a.config_device_model,
        a.config_build_version,
        a.config_locale_identifier,
        a.config_language_identifier,
    ];
    call("request context", || {
        // SAFETY: a writable out slot and a database path valid for the call.
        unsafe { a.call_request_context_make_shared(&mut ctx, mpl_db.as_raw()) };
        if ctx.is_null() {
            return Err("Apple's libraries gave no request context".to_owned());
        }
        // SAFETY: FilePath is a vtable pointer and a vector. ContentBundle copies each
        // path (storage, cache, resources) and the language vector before we destroy it.
        // The context, config and bundle live for the process.
        unsafe {
            let mut path = [0usize; 4];
            let dir = path.as_mut_ptr().cast();
            (a.file_path_new)(dir, base.as_raw());
            (a.content_bundle_new)(bundle.obj, dir, dir, dir, &StdVector::EMPTY);
            (a.file_path_destroy)(dir);

            (a.config_new)(config.obj);
            (a.config_base_directory)(config.obj, mpl_db.as_raw());
            for (set, val) in setters.into_iter().zip(&f) {
                set(config.obj, val.as_raw());
            }
            // cPFlag makes URLRequest verify the server certificate and hostname.
            // init copies the bundle from the config and, on arm64, the flag too.
            (a.config_content_bundle)(config.obj, &bundle);
            #[cfg(target_arch = "aarch64")]
            (a.config_cp_flag)(config.obj, 1);
            (a.request_context_content_bundle)(ctx.obj, &bundle);
            (a.request_context_set_cp_flag)(ctx.obj, &1);
            a.call_request_context_init(out, ctx.obj, &config);
            if (a.request_context_cp_flag)(ctx.obj) == 0 {
                return Err(format!(
                    "{SETUP_PREFIX}could not turn on certificate checks for the connection to Apple"
                ));
            }
            (a.request_context_fairplay_directory)(ctx.obj, base.as_raw());
            (a.request_context_manager_configure)(&ctx);
        }
        Ok(ctx)
    })?
}

fn presentation(apple: &Apple, req_ctx: &SharedPtr) -> Result<SharedPtr, String> {
    let a = apple;
    let mut ui = SharedPtr::NULL;
    call("sign-in handlers", || {
        // SAFETY: `ui` is an out slot; the handlers are valid for the process.
        unsafe {
            a.call_presentation_make_shared(&mut ui);
            (a.presentation_dialog_handler)(ui.obj, on_dialog);
            (a.presentation_credentials_handler)(ui.obj, on_credentials);
            (a.request_context_presentation)(req_ctx.obj, &ui);
        }
    })?;
    Ok(ui)
}

fn begin_sign_in(user: &CStr, password: &CStr) {
    let mut s = lock(&SIGN_IN);
    s.account = Some(Account {
        user: user.to_bytes().to_vec(),
        password: password.to_bytes().to_vec(),
    });
}

/// A sign-in is over: forget the account so a later request cannot resubmit it.
fn end_sign_in() {
    lock(&SIGN_IN).account = None;
}

fn last_error_string() -> String {
    lock(&LAST_ERROR)
        .as_ref()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Asks the host for a verification code. "" when it gave none.
fn ask_code() -> Vec<u8> {
    let Some((cb, user_data)) = *lock(&AUTH) else {
        return Vec::new();
    };
    let mut buf = [0u8; 16];
    // SAFETY: a writable buffer of its size; the callback fills at most size - 1 bytes.
    unsafe {
        cb(
            c"2fa".as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len() as c_int,
            user_data as P,
        )
    };
    let code = buf
        .iter()
        .copied()
        .take_while(|&b| b != 0)
        .take(6)
        .collect();
    crate::signin::zero(&mut buf);
    code
}

android_fn! {
    /// Apple asks for the account (or a verification code). Answers with the sign-in in
    /// progress; without one, cancels, so an expired session never resubmits an old password.
    fn on_credentials(request: *mut SharedPtr, _handler: *mut SharedPtr) {
        let Some(&a) = APPLE.get() else { return };
        if request.is_null() {
            return;
        }
        // SAFETY: Apple passes a non-null SharedPtr to CredentialsRequest.
        let request = unsafe { (*request).obj };
        if request.is_null() {
            return;
        }
        let need_code = call("credentials request", || {
            // SAFETY: a live non-null CredentialsRequest.
            unsafe { (a.credentials_need_code)(request) != 0 }
        })
        .unwrap_or(false);
        log::info!("Apple asks for credentials (code: {need_code})");

        let account = lock(&SIGN_IN)
            .account
            .as_ref()
            .map(|acc| (acc.user.clone(), acc.password.clone()));
        let mut cancelled = account.is_none();
        if cancelled {
            log::warn!("no sign-in in progress; cancelling Apple's credentials request");
            lock(&SIGN_IN).asked = true;
        }
        let (mut user_bytes, mut password) = account.unwrap_or_default();
        if need_code && !cancelled {
            log::info!("FairPlay state: WAITING_2FA");
            let mut code = ask_code();
            if code.is_empty() {
                // Answering with the bare password only counts as another wrong attempt.
                cancelled = true;
                lock(&SIGN_IN).cancelled = true;
            } else {
                password.extend_from_slice(&code);
            }
            crate::signin::zero(&mut code);
        }
        if cancelled {
            crate::signin::zero(&mut user_bytes);
            user_bytes.clear();
            crate::signin::zero(&mut password);
            password.clear();
        }
        let mut user = match CString::new(user_bytes) {
            Ok(c) => c.into_bytes_with_nul(),
            Err(e) => {
                let mut bytes = e.into_vec();
                crate::signin::zero(&mut bytes);
                vec![0]
            }
        };
        let mut password = match CString::new(password) {
            Ok(c) => c.into_bytes_with_nul(),
            Err(e) => {
                let mut bytes = e.into_vec();
                crate::signin::zero(&mut bytes);
                vec![0]
            }
        };
        let reply = (|| {
            let ui = PRESENTATION.load(Ordering::Acquire);
            if ui.is_null() {
                return None;
            }
            let user_s = s(CStr::from_bytes_with_nul(&user).ok()?);
            let pass_s = s(CStr::from_bytes_with_nul(&password).ok()?);
            // SAFETY: the CredentialsResponse emplace vtable; libc++ puts it 24 bytes in. Apple
            // keeps the response after this returns, so it is never freed here.
            let response = unsafe { emplace(a.credentials_response_block, 80, 24) };
            call("credentials response", || {
                // SAFETY: live objects and strings for the calls.
                unsafe {
                    (a.credentials_response_new)(response.obj);
                    (a.credentials_response_user)(response.obj, user_s.as_raw());
                    (a.credentials_response_password)(response.obj, pass_s.as_raw());
                    (a.credentials_response_type)(
                        response.obj,
                        if cancelled { CANCEL } else { SUBMIT },
                    );
                    (a.presentation_credentials_response)(ui, &response);
                }
            })
            .ok()
        })();
        crate::signin::zero(&mut user);
        crate::signin::zero(&mut password);
        if reply.is_none() {
            log::warn!("could not answer Apple's credentials request");
        }
    }
}

android_fn! {
    /// Apple raises a dialog. "Sign In" picks "Use Existing Apple ID"; anything else takes its
    /// first button ("Not Now" for concurrent-stream dialogs), and is kept for the error text.
    fn on_dialog(id: i64, dialog: *mut SharedPtr, _handler: *mut SharedPtr) {
        let Some(&a) = APPLE.get() else { return };
        if dialog.is_null() {
            return;
        }
        // SAFETY: Apple passes a non-null SharedPtr to ProtocolDialog.
        let dialog = unsafe { (*dialog).obj };
        if dialog.is_null() {
            return;
        }
        let read = call("dialog", || {
            // SAFETY: a live ProtocolDialog; the strings and buttons are members it owns.
            unsafe {
                let title = read_string((a.dialog_title)(dialog));
                let message = read_string((a.dialog_message)(dialog));
                let buttons = (a.dialog_buttons)(dialog);
                let buttons: Vec<(SharedPtr, String)> = if buttons.is_null() {
                    Vec::new()
                } else {
                    (*buttons)
                        .items::<SharedPtr>()
                        .iter()
                        .filter(|b| !b.obj.is_null())
                        .map(|b| (*b, read_string((a.button_title)(b.obj))))
                        .collect()
                };
                (title, message, buttons)
            }
        });
        let Ok((title, message, buttons)) = read else {
            return;
        };
        log::debug!("Apple dialog: {title}: {message}");
        if !title.is_empty() && title != "Sign In" {
            lock(&SIGN_IN).dialog = if message.is_empty() {
                title.clone()
            } else {
                format!("{title}: {message}")
            };
        }
        let choice = if title == "Sign In" {
            buttons.iter().find(|(_, t)| t == "Use Existing Apple ID")
        } else {
            buttons.first()
        };
        if let Some((_, label)) = choice.filter(|_| title != "Sign In") {
            log::debug!("dismissing Apple's dialog with {label:?}");
        }
        let ui = PRESENTATION.load(Ordering::Acquire);
        if ui.is_null() {
            return;
        }
        // SAFETY: the ProtocolDialogResponse emplace vtable; libc++ puts it 24 bytes in. Apple
        // keeps it and answers on another thread, so it is never freed here.
        let response = unsafe { emplace(a.dialog_response_block, 72, 24) };
        let _ = call("dialog response", || {
            // SAFETY: live objects for the calls. Without a selected button Apple dereferences
            // NULL, so one is always chosen when the dialog has any.
            unsafe {
                (a.dialog_response_new)(response.obj);
                if let Some((button, _)) = choice {
                    (a.dialog_response_select)(response.obj, button);
                }
                (a.presentation_dialog_response)(ui, &id, &response);
            }
        });
    }
}

android_fn! {
    /// `std::function<void(const int&)>`: the lease ended. Must return at once.
    fn on_lease_ended(_this: *mut Callable, code: *const c_int) {
        // SAFETY: Apple passes the code by reference.
        let code = if code.is_null() { -1 } else { unsafe { *code } };
        recovery::lease_ended(code);
    }
}

android_fn! {
    /// `std::function<void(const shared_ptr<StoreErrorCondition>&)>`: playback failed. Must
    /// return at once.
    fn on_playback_failed(_this: *mut Callable, _error: *const SharedPtr) {
        recovery::playback_failed();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_replaces_the_certificate_file_without_writing_through_links() {
        let tmp = crate::tests::TempDir::new("tls-refresh");
        let pem = tmp.0.join("Certificates.pem");
        let old = tmp.0.join("old");
        fs::write(&old, b"stale").unwrap();
        fs::hard_link(&old, &pem).unwrap();

        install_certificates(&tmp.0).unwrap();
        assert_eq!(fs::read(old).unwrap(), b"stale");
        let roots = fs::read(pem).unwrap();
        assert_eq!(roots, CERTIFICATES);
        assert!(roots.starts_with(b"-----BEGIN CERTIFICATE-----\n"));
        assert!(roots.ends_with(b"-----END CERTIFICATE-----\n"));
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn no_request_context_when_the_certificates_cannot_be_installed() {
        let tmp = crate::tests::TempDir::new("tls-error");
        fs::create_dir(tmp.0.join("Certificates.pem")).unwrap();
        // Any call into Apple before the write succeeds would abort this test.
        let err = request_context(&Apple::fake(), &tmp.0, &[]).unwrap_err();
        assert_eq!(
            crate::signin::classify(&err).kind,
            crate::signin::FailureKind::Setup,
            "{err}"
        );
    }

    #[test]
    fn a_session_expires_only_when_apple_gives_no_token_and_asks_to_sign_in() {
        let tokens = || Ok(Some(("143441".into(), "token".into())));
        let unasked = || panic!("asked without need");
        assert!(matches!(renewal(tokens(), unasked), Renewal::Renewed(_)));
        let none = Err("code 6".into());
        assert!(matches!(renewal(none, unasked), Renewal::Kept));
        assert!(matches!(renewal(Ok(None), || true), Renewal::Expired));
        assert!(matches!(renewal(Ok(None), || false), Renewal::Kept));
    }

    #[test]
    fn licenses_survive_the_key_uri() {
        assert_eq!(to_hex(&[0, 0x1f, 0xff]), "001fff");
        assert_eq!(from_hex("001fff"), Some(vec![0, 0x1f, 0xff]));
        assert_eq!(from_hex(""), Some(Vec::new()));
        assert_eq!(from_hex("1"), None);
        assert_eq!(from_hex("zz"), None);
    }

    /// A FairPlay session on a stand-in for Apple's libraries that, like them, makes offline
    /// keys only while the device holds an offline slot. Its functions follow the x86-64 ABI.
    #[cfg(target_arch = "x86_64")]
    mod offline_slot {
        use super::*;
        use crate::tests::{TempDir, serial};
        use std::sync::atomic::{AtomicI32, AtomicUsize};

        /// The state of the account's second subscription record: 1 is online only, 3 is a slot.
        static STATE: AtomicI32 = AtomicI32::new(1);
        /// What a request for a slot makes of it.
        static ANSWER: AtomicI32 = AtomicI32::new(3);
        static SLOT_REQUESTS: AtomicUsize = AtomicUsize::new(0);
        const URI: &CStr = c"skd://itunes.apple.com/P42/s1/e1";

        unsafe extern "sysv64" fn fairplay(out: *mut SharedPtr, _: P) {
            let obj = ptr::dangling_mut::<u64>().cast();
            // SAFETY: the caller's out slot.
            unsafe { *out = SharedPtr { obj, ctrl: obj } };
        }

        unsafe extern "sysv64" fn status(_: P) -> StdVector {
            let records = [1, 1, 1, i64::from(STATE.load(Ordering::SeqCst))];
            StdVector::borrowed(Box::leak(Box::new(records)))
        }

        unsafe extern "sysv64" fn request_new(_: P, _: *const SharedPtr) {}
        unsafe extern "sysv64" fn request_offline_slot(_: P, on: c_int) {
            assert_eq!(on, 1);
        }
        unsafe extern "sysv64" fn request_run(_: P) {
            SLOT_REQUESTS.fetch_add(1, Ordering::SeqCst);
            STATE.store(ANSWER.load(Ordering::SeqCst), Ordering::SeqCst);
        }

        type Str = *const StdString<'static>;
        #[allow(clippy::too_many_arguments)]
        unsafe extern "sysv64" fn persistent_key(
            out: *mut SharedPtr,
            _: P,
            _: Str,
            _: Str,
            _: Str,
            _: Str,
            _: Str,
            _: Str,
            _: Str,
            _: Str,
        ) {
            let key = Box::into_raw(Box::new(StdString::owned("a key"))).cast();
            // SAFETY: the caller's out slot.
            unsafe {
                *out = SharedPtr {
                    obj: key,
                    ctrl: key,
                }
            };
        }

        unsafe extern "sysv64" fn key_is_offline(_: P) -> u8 {
            u8::from(STATE.load(Ordering::SeqCst) == 3)
        }

        fn signed_in(dir: &TempDir, answer: i32) -> Client {
            STATE.store(1, Ordering::SeqCst);
            ANSWER.store(answer, Ordering::SeqCst);
            SLOT_REQUESTS.store(0, Ordering::SeqCst);
            crate::session::write_session_ready(&dir.0).unwrap();
            #[cfg(windows)]
            lyra_bionic::init().unwrap();
            let mut apple = Apple::fake();
            apple.request_context_fairplay = fairplay;
            apple.fairplay_subscription_status = status;
            apple.subscription_request_new = request_new;
            apple.subscription_request_offline_slot = request_offline_slot;
            apple.subscription_request_run = request_run;
            apple.foothill_persistent_key = persistent_key;
            apple.key_is_offline = key_is_offline;
            Client {
                apple: Box::leak(Box::new(apple)),
                req_ctx: SharedPtr::NULL,
                guid: SharedPtr::NULL,
                lease: ptr::null_mut(),
                foothill: ptr::null_mut(),
                base_dir: dir.0.clone(),
                download_method: AtomicBool::new(false),
                offline_mode: AtomicBool::new(false),
                lease_requested: AtomicBool::new(true),
                prefetch: Mutex::default(),
                made_keys: Mutex::default(),
                slot_asked: Mutex::default(),
                decrypt_reset_at: Mutex::default(),
                calls: Mutex::default(),
                epoch: AtomicU32::new(0),
                tokens: Mutex::default(),
                tokens_saved: AtomicBool::new(false),
            }
        }

        #[test]
        fn the_first_download_after_a_sign_in_keeps_an_offline_key() {
            let _serial = serial();
            let dir = TempDir::new("offline-slot");
            let client = signed_in(&dir, 3);
            // The song was streamed first, with a key that only works online.
            assert!(client.request_key(c"42", URI).is_some());

            assert!(client.save_key(c"42", URI).is_some());
            assert!(client.save_key(c"43", URI).is_some());
            let kept = |adam| dir.0.join(OFFLINE_KEYS).join(saved_key_name(adam, URI));
            assert_eq!(fs::read(kept(c"42")).unwrap(), b"a key");
            assert_eq!(fs::read(kept(c"43")).unwrap(), b"a key");
            assert_eq!(SLOT_REQUESTS.load(Ordering::SeqCst), 1);

            client.set_offline_mode(true);
            assert_eq!(client.save_key(c"44", URI), None);
        }

        #[test]
        fn a_file_needs_a_slot_to_count_as_playable_offline() {
            let _serial = serial();
            let dir = TempDir::new("offline-slot-file");
            let license = CString::new(format!("{FILE_KEY}00:00")).unwrap();
            assert!(signed_in(&dir, 3).save_key(c"42", &license).is_some());

            // Every slot of the account is taken. Trying again does not ask Apple each time.
            let client = signed_in(&dir, 1);
            for _ in 0..4 {
                assert_eq!(client.save_key(c"42", &license), None);
                assert_eq!(client.save_key(c"42", URI), None);
            }
            assert_eq!(SLOT_REQUESTS.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn device_fields_fall_back_to_the_default() {
        let f =
            device_fields("Music/4.9/Android/10/Samsung S9/7663313/en-US/en-US/0123456789abcdef")
                .unwrap();
        assert_eq!(f.len(), 9);
        assert_eq!(f[8].to_bytes(), b"0123456789abcdef");
        assert_eq!(f[4].to_bytes(), b"Samsung S9");
        let f = device_fields("short/string").unwrap();
        assert_eq!(f[8].to_bytes(), b"dc28071e981c439e");
    }

    #[test]
    fn subscription_status_needs_two_records() {
        let mut records = [0u8; 32];
        let status = |r: &mut [u8]| StdVector {
            begin: r.as_mut_ptr().cast(),
            // SAFETY: one past the end of `r`.
            end: unsafe { r.as_mut_ptr().add(r.len()) }.cast(),
            cap: ptr::null_mut(),
        };
        assert!(!downloads_allowed(&status(&mut records)));
        for ok in [3, 2] {
            records[24] = ok;
            assert!(downloads_allowed(&status(&mut records)));
        }
        assert!(!downloads_allowed(&status(&mut records[..16])));
        assert!(!downloads_allowed(&StdVector::EMPTY));
    }

    #[test]
    fn only_playlists_count_as_a_stream() {
        assert!(is_playlist("https://a.example/P1_lossless.m3u8"));
        assert!(is_playlist("https://a.example/P1_lossless.m3u8?key=1"));
        assert!(!is_playlist(
            "https://a.example/mzaf_1.plus.aac.a.m4p?x=.m3u8"
        ));
        assert!(!is_playlist(""));
    }

    #[cfg(target_arch = "x86_64")]
    mod decrypt_recovery {
        use super::*;
        use crate::tests::{TempDir, serial};
        use std::sync::atomic::AtomicUsize;

        static LEASE_REQUESTS: AtomicUsize = AtomicUsize::new(0);
        static FOOTHILL_RESETS: AtomicUsize = AtomicUsize::new(0);
        static NEW_KEY_CTX: AtomicUsize = AtomicUsize::new(0);

        unsafe extern "sysv64" fn lease_auto(_: P, _: *const u8) {}
        unsafe extern "sysv64" fn lease_request(_: P, _: *const u8) {
            LEASE_REQUESTS.fetch_add(1, Ordering::SeqCst);
        }
        unsafe extern "sysv64" fn foothill_reset(_: P) {
            FOOTHILL_RESETS.fetch_add(1, Ordering::SeqCst);
        }
        type Str = *const StdString<'static>;
        #[allow(clippy::too_many_arguments)]
        unsafe extern "sysv64" fn foothill_persistent_key(
            out: *mut SharedPtr,
            _: P,
            _: Str,
            _: Str,
            _: Str,
            _: Str,
            _: Str,
            _: Str,
            _: Str,
            _: Str,
        ) {
            let key = Box::into_raw(Box::new(StdString::new())).cast();
            // SAFETY: the caller's out slot.
            unsafe {
                *out = SharedPtr {
                    obj: key,
                    ctrl: key,
                }
            };
        }
        unsafe extern "sysv64" fn key_is_offline(_: P) -> u8 {
            0
        }
        unsafe extern "sysv64" fn foothill_decrypt_context(
            out: *mut SharedPtr,
            _: P,
            _: P,
            _: *const c_int,
            _: *const u8,
        ) {
            let obj = ptr::dangling_mut::<u64>().cast();
            // SAFETY: the caller's out slot.
            unsafe { *out = SharedPtr { obj, ctrl: obj } };
        }
        unsafe extern "sysv64" fn context_kd(_: P) -> *const P {
            let inner: P = ptr::dangling_mut::<u64>().cast();
            let slot: *const P = Box::into_raw(Box::new(inner));
            NEW_KEY_CTX.store(inner as usize, Ordering::SeqCst);
            slot
        }
        unsafe extern "sysv64" fn decrypt_expired(
            _: P,
            _: u32,
            _: *mut u8,
            _: *mut u8,
            _: usize,
        ) -> i64 {
            // Unsign-extended 32-bit -42656 (0xFFFF5960), as returned by Apple's decrypt_sample.
            4_294_924_640
        }

        fn fake_client(dir: &TempDir) -> Client {
            LEASE_REQUESTS.store(0, Ordering::SeqCst);
            FOOTHILL_RESETS.store(0, Ordering::SeqCst);
            NEW_KEY_CTX.store(0, Ordering::SeqCst);
            #[cfg(windows)]
            lyra_bionic::init().unwrap();
            let mut apple = Apple::fake();
            apple.lease_refresh_automatically = lease_auto;
            apple.lease_request = lease_request;
            apple.foothill_reset = foothill_reset;
            apple.foothill_persistent_key = foothill_persistent_key;
            apple.key_is_offline = key_is_offline;
            apple.foothill_decrypt_context = foothill_decrypt_context;
            apple.context_kd = context_kd;
            apple.decrypt_sample = decrypt_expired;
            Client {
                apple: Box::leak(Box::new(apple)),
                req_ctx: SharedPtr::NULL,
                guid: SharedPtr::NULL,
                lease: ptr::null_mut(),
                foothill: ptr::null_mut(),
                base_dir: dir.0.clone(),
                download_method: AtomicBool::new(false),
                offline_mode: AtomicBool::new(false),
                lease_requested: AtomicBool::new(true),
                prefetch: Mutex::new(Some(0x1234)),
                made_keys: Mutex::default(),
                slot_asked: Mutex::default(),
                decrypt_reset_at: Mutex::default(),
                calls: Mutex::default(),
                epoch: AtomicU32::new(0),
                tokens: Mutex::default(),
                tokens_saved: AtomicBool::new(false),
            }
        }

        #[test]
        fn online_decrypt_failure_resets_session_once_and_returns_stale() {
            let _serial = serial();
            let dir = TempDir::new("decrypt-recovery-online");
            let client = fake_client(&dir);
            let mut live_ctx: P = ptr::dangling_mut::<u64>().cast();
            let handle = (&raw mut live_ctx) as usize;
            let mut buf = [0u8; 32];

            assert_eq!(client.decrypt(handle, 0, &mut buf), Err(true));
            assert_eq!(client.epoch.load(Ordering::SeqCst), 1);
            assert_eq!(LEASE_REQUESTS.load(Ordering::SeqCst), 1);
            assert_eq!(FOOTHILL_RESETS.load(Ordering::SeqCst), 1);
            assert_eq!(
                *lock(&client.prefetch),
                Some(NEW_KEY_CTX.load(Ordering::SeqCst))
            );

            // A second failure within the cooldown window must not hammer Apple with resets.
            assert_eq!(client.decrypt(handle, 1, &mut buf), Err(false));
            assert_eq!(client.epoch.load(Ordering::SeqCst), 1);
            assert_eq!(LEASE_REQUESTS.load(Ordering::SeqCst), 1);
        }

        #[test]
        fn offline_decrypt_failure_does_not_reset_session() {
            let _serial = serial();
            let dir = TempDir::new("decrypt-recovery-offline");
            let client = fake_client(&dir);
            client.set_offline_mode(true);
            let mut live_ctx: P = ptr::dangling_mut::<u64>().cast();
            let handle = (&raw mut live_ctx) as usize;
            let mut buf = [0u8; 32];

            assert_eq!(client.decrypt(handle, 0, &mut buf), Err(false));
            assert_eq!(client.epoch.load(Ordering::SeqCst), 0);
            assert_eq!(LEASE_REQUESTS.load(Ordering::SeqCst), 0);
            assert_eq!(FOOTHILL_RESETS.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn decrypt_sample_nonzero_return_code_fails_instead_of_succeeding() {
        assert_eq!(check_decrypt_rc(0, 64), Ok(()));
        assert_eq!(check_decrypt_rc(-42_803, 64), Err(false));
        assert_eq!(check_decrypt_rc(1, 16), Err(false));
    }
}
