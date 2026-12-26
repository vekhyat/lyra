//! Account sign-in, FairPlay/lossless status, session restoration, and expiry.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use lyra_core::{Credentials, DrmAuthStep, LosslessStatus, PlayerState};
use rune::TextEdit;
use rune::edit::SecretInput;

use super::{Load, Lyra};

/// How long Settings shows a restore before it shows what the player reports.
const DRM_RESTORE_LIMIT: f64 = 90.0;
/// Lossless status poll while a restore runs, and after `DRM_RESTORE_LIMIT`.
const DRM_RESTORE_POLL: f64 = 1.0;
const DRM_RESTORE_POLL_SLOW: f64 = 5.0;
/// A track this close to its end is not reopened in lossless; the next one will be.
const UPGRADE_MIN_LEFT_MS: f64 = 5_000.0;

const SESSION_EXPIRED: &str = "Your Apple Music session expired — sign in again";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum DrmUi {
    #[default]
    Idle,
    Busy,
    NeedsCode,
    Done,
    Failed(String),
}

/// Shown on the verification-code step. Kept here so the form and the tests agree.
const CODE_WRONG: &str = "That code didn't work";
const CODE_EXPIRED: &str = "The code expired";
const CODE_SHORT: &str = "The verification code has six digits.";

fn code_digits(text: &str) -> String {
    text.chars().filter(|c| c.is_ascii_digit()).collect()
}

/// An error that belongs on the code step, or `None` when the user has to sign in again.
fn code_step_failure(msg: &str) -> Option<&'static str> {
    let m = msg.to_ascii_lowercase();
    // Password forgotten, account locked, terms gate, or no connection to Apple: user must
    // sign in again.
    if [
        "sign in again",
        "blocked sign-ins",
        "locked",
        "terms",
        "paused for",
        "could not connect to apple",
        "the connection to apple",
    ]
    .iter()
    .any(|s| m.contains(s))
    {
        return None;
    }
    if [
        "expired",
        "timed out",
        "no authentication challenge",
        "deadline",
    ]
    .iter()
    .any(|s| m.contains(s))
    {
        return Some(CODE_EXPIRED);
    }
    if m.contains("already running") {
        return Some(
            "Still finishing the last attempt. Cancel, or wait a moment and send a new code.",
        );
    }
    Some(CODE_WRONG)
}

fn looks_like_apple_401(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("http 401")
        && !lower.contains("not authenticated — provide token")
        && !lower.contains("x-api-token")
}

/// The library session. There is one sign-in: the Apple ID sign-in (progress in [`DrmUi`])
/// opens the FairPlay session every stream needs, and its token is also the library session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum AccountUi {
    #[default]
    SignedOut,
    /// The Apple ID sign-in finished; its token is becoming the library session.
    Linking,
    SignedIn {
        storefront: String,
    },
    /// The Apple ID sign-in worked (music plays) but the library could not use it.
    LinkFailed {
        message: String,
    },
}

pub struct SettingsState {
    pub apple_id: TextEdit,
    pub password: SecretInput,
    pub code: TextEdit,
    /// Inline error on the verification-code step. Does not leave that step.
    pub code_error: Option<String>,
    /// The code form should stay up, including while a submit or resend is in flight (`Busy`).
    pub code_step: bool,
    /// The in-flight code action is "send a new code", not "verify".
    pub code_resend: bool,
    /// Set when the user submitted a code, so a fresh challenge means Apple rejected it.
    code_submitted: bool,
    /// Bumped when a sign-in action starts or is cancelled, so a late reply is ignored.
    drm_epoch: u64,
    // Ignore stale restores and links after sign-out or expiry.
    account_epoch: u64,
    /// Shared atomic mirror of `account_epoch` checked before persisting credentials off-thread.
    account_epoch_guard: Arc<AtomicU64>,
    pub runtime_missing: bool,
    /// First-run auto-install has been evaluated once off the UI thread.
    runtime_checked: bool,
    pub installing: bool,
    /// Progress of the FairPlay library download while `installing`.
    pub install: Option<crate::setup::Shared>,
    /// The first-run setup screen was closed with "Not now" (Settings still offers it).
    pub setup_dismissed: bool,
    pub drm: DrmUi,
    pub lossless: Load<LosslessStatus>,
    pub account: AccountUi,
    /// Shown with the signed-out account controls. Not part of the sign-in form.
    pub session_notice: Option<String>,
    pub creds: Credentials,
    /// Stored credentials have been read (so a link cannot overwrite them).
    pub restored: bool,
    /// The DRM session was already offered to the library once this launch.
    pub auto_link_tried: bool,
    /// `clock` when the player first reported a saved session restoring.
    pub restore_since: Option<f64>,
    /// `clock` of the next lossless status poll while a restore runs.
    next_lossless_poll: f64,
    /// At most one status request per authentication attempt.
    pub(super) lossless_request: Option<u64>,
    /// The last lossless status said active. A change to true reopens AAC playback.
    lossless_seen: bool,
}

impl Default for SettingsState {
    fn default() -> Self {
        SettingsState {
            apple_id: TextEdit::new(""),
            password: SecretInput::empty().single_line(),
            code: TextEdit::new(""),
            code_error: None,
            code_step: false,
            code_resend: false,
            code_submitted: false,
            drm_epoch: 0,
            account_epoch: 0,
            account_epoch_guard: Arc::new(AtomicU64::new(0)),
            runtime_missing: false,
            runtime_checked: false,
            installing: false,
            install: None,
            setup_dismissed: false,
            drm: DrmUi::Idle,
            lossless: Load::Idle,
            account: AccountUi::SignedOut,
            session_notice: None,
            creds: Credentials::default(),
            restored: false,
            auto_link_tried: false,
            restore_since: None,
            next_lossless_poll: 0.0,
            lossless_request: None,
            lossless_seen: false,
        }
    }
}

impl SettingsState {
    /// What to tell the user once Apple no longer accepts the saved session.
    pub fn expired_notice(&self) -> Option<&str> {
        self.lossless
            .ready()
            .filter(|l| l.session_expired)
            .map(|l| l.detail.as_str())
    }
}

impl Lyra {
    pub(super) fn note_session_error(&mut self, err: &lyra_core::Error) {
        let expired = match err {
            lyra_core::Error::SessionExpired => true,
            lyra_core::Error::Engine(msg) | lyra_core::Error::Network(msg) => {
                looks_like_apple_401(msg)
            }
            _ => false,
        };
        if expired {
            self.expire_session();
        }
    }

    pub(super) fn note_session_text(&mut self, msg: &str) {
        if msg.contains("session expired") || looks_like_apple_401(msg) {
            self.expire_session();
        }
    }

    fn clear_library_session(&mut self, notice: Option<&str>) {
        self.settings.account_epoch = self.settings.account_epoch.wrapping_add(1);
        self.settings
            .account_epoch_guard
            .store(self.settings.account_epoch, Ordering::Release);
        self.settings.creds = Credentials::default();
        self.configure_history();
        self.settings.account = AccountUi::SignedOut;
        self.settings.session_notice = notice.map(str::to_string);
        self.settings.auto_link_tried = true;
        self.settings.password = SecretInput::empty().single_line();
    }

    /// Drops the developer token and media-user token once and shows the signed-out
    /// account state. The player's DRM session is left alone.
    fn expire_session(&mut self) {
        if self.session_expired {
            return;
        }
        let signed_in = self.settings.creds.signed_in()
            || matches!(self.settings.account, AccountUi::SignedIn { .. });
        if !signed_in {
            return;
        }
        self.session_expired = true;
        self.clear_library_session(Some(SESSION_EXPIRED));
        self.settings.code = TextEdit::new("");
        let mock = self.be.mock;
        // Clear stored credentials off the UI thread. Do not reload here: the caller
        // is about to store this failure, and a reload in the same turn would be overwritten.
        // The DRM session is not signed out.
        self.spawn(
            "drop expired session",
            move |be| {
                if !mock {
                    crate::account::forget();
                }
                let _ = be.apply_credentials(&Credentials::default());
            },
            |_, _| false,
        );
    }

    pub fn refresh_lossless(&mut self) {
        let epoch = self.settings.drm_epoch;
        if self.settings.lossless_request == Some(epoch) {
            return;
        }
        self.settings.lossless_request = Some(epoch);
        if self.settings.lossless.is_idle() {
            self.settings.lossless = Load::Loading;
        }
        self.spawn(
            "lossless status",
            |be| {
                let status = be.playback.lossless_status();
                let missing = !be.mock
                    && status.as_ref().is_ok_and(|l| l.available && !l.active)
                    && !crate::setup::installed();
                (status, missing)
            },
            move |s, (r, missing)| {
                if epoch != s.settings.drm_epoch {
                    return false;
                }
                s.settings.lossless_request = None;
                // A download running or failed means the libraries are still missing.
                s.settings.runtime_missing = missing || s.settings.install.is_some();
                let known = s.settings.expired_notice().is_some();
                s.settings.lossless = Load::from(r);
                if !known && let Some(notice) = s.settings.expired_notice() {
                    s.show_error_toast(notice.to_owned());
                }
                if !s.settings.runtime_checked {
                    s.settings.runtime_checked = true;
                    if missing && !s.sync && !s.be.mock {
                        s.install_runtime();
                    }
                }
                s.after_lossless_status();
                true
            },
        );
    }

    fn after_lossless_status(&mut self) {
        // A failed poll says nothing about the session: keep the last known answer.
        if !matches!(self.settings.lossless, Load::Failed(_)) {
            let restoring = matches!(&self.settings.lossless,
                Load::Ready(l) if l.available && !l.active && l.restoring);
            if restoring {
                self.settings.restore_since.get_or_insert(self.clock);
            } else {
                self.settings.restore_since = None;
            }
            let active = self.lossless_active();
            let became_active = active && !self.settings.lossless_seen;
            self.settings.lossless_seen = active;
            if became_active {
                self.on_lossless_ready();
            }
        }
        self.maybe_auto_link();
    }

    /// The player is restoring a saved Apple ID session. Settings shows that instead of
    /// a sign-in form, for up to [`DRM_RESTORE_LIMIT`] seconds.
    pub fn drm_restoring(&self) -> bool {
        self.settings
            .restore_since
            .is_some_and(|since| self.clock - since < DRM_RESTORE_LIMIT)
    }

    /// Polls lossless status while a restore runs, so playback can switch to lossless
    /// when FairPlay is ready. Returns when to look again.
    pub(super) fn poll_drm_restore(&mut self) -> Option<Duration> {
        self.settings.restore_since?;
        let every = if self.drm_restoring() {
            DRM_RESTORE_POLL
        } else {
            DRM_RESTORE_POLL_SLOW
        };
        if self.clock >= self.settings.next_lossless_poll
            && !matches!(self.settings.lossless, Load::Loading)
        {
            self.settings.next_lossless_poll = self.clock + every;
            self.refresh_lossless();
        }
        Some(Duration::from_secs_f64(
            (self.settings.next_lossless_poll - self.clock).max(0.05),
        ))
    }

    /// FairPlay just became ready: queue enhanced streams for upcoming tracks and reopen the
    /// current one if it started as AAC while the session was restoring.
    fn on_lossless_ready(&mut self) {
        if !self.playback_pref().wants_enhanced() {
            return;
        }
        self.prefetch();
        self.maybe_upgrade_to_lossless();
    }

    /// Reopens the playing track in lossless/Atmos at the same spot, once per track. Only a
    /// track that is playing as AAC with an enhanced preference and FairPlay active.
    pub(super) fn maybe_upgrade_to_lossless(&mut self) {
        if !self.playback_pref().wants_enhanced()
            || !self.lossless_active()
            || self.status.state != PlayerState::Playing
        {
            return;
        }
        let Some(track) = self.now.as_ref() else {
            return;
        };
        if lyra_core::is_library_song_id(&track.id)
            || !self.lossless_upgrade_pending
            || self
                .quality
                .as_ref()
                .is_none_or(|q| !q.codec.eq_ignore_ascii_case("aac"))
            || self.queue.current().is_none_or(|t| t.id != track.id)
        {
            return;
        }
        let pos = self.progress.position_ms(self.clock);
        let dur = self.progress.duration_ms();
        if dur > 0.0 && dur - pos < UPGRADE_MIN_LEFT_MS {
            return;
        }
        log::info!("FairPlay ready; reopening the current track in lossless");
        self.lossless_upgrade_pending = false;
        self.open_current_at(pos.max(0.0) as u64);
    }

    /// Cancels any running first-run download and hides the setup screen; Settings still offers it.
    pub fn dismiss_setup(&mut self) {
        if let Some(progress) = &self.settings.install {
            progress
                .cancelled
                .store(true, std::sync::atomic::Ordering::Release);
        }
        self.settings.setup_dismissed = true;
    }

    pub fn install_runtime(&mut self) {
        if self.sync
            || self.be.mock
            || self.settings.installing
            || !self.settings.runtime_missing
            || self.handle.is_none()
        {
            return;
        }
        self.settings.installing = true;
        self.settings.drm = DrmUi::Idle;
        let progress = crate::setup::Shared::default();
        self.settings.install = Some(progress.clone());
        let cancelled_check = progress.clone();
        self.spawn(
            "install lossless runtime",
            move |_| crate::setup::install(&progress),
            move |s, result| {
                s.settings.installing = false;
                match result {
                    Ok(()) => {
                        s.settings.install = None;
                        s.settings.runtime_missing = false;
                        s.refresh_lossless();
                    }
                    Err(_)
                        if cancelled_check
                            .cancelled
                            .load(std::sync::atomic::Ordering::Acquire) =>
                    {
                        s.settings.install = None;
                        s.settings.drm = DrmUi::Idle;
                    }
                    Err(msg) => s.settings.drm = DrmUi::Failed(msg),
                }
                true
            },
        );
    }

    /// The player's DRM layer exists, so the native Apple ID sign-in can work.
    pub fn lossless_available(&self) -> bool {
        matches!(&self.settings.lossless, Load::Ready(l) if l.available)
    }

    pub fn lossless_active(&self) -> bool {
        matches!(&self.settings.lossless, Load::Ready(l) if l.active)
    }

    /// The Apple ID sign-in can run: the FairPlay libraries are installed and the player has
    /// a DRM layer. Without them nothing can play, so there is nothing to sign in to.
    pub fn native_sign_in_available(&self) -> bool {
        !self.settings.runtime_missing && !self.settings.installing && self.lossless_available()
    }

    fn spawn_drm_action(
        &mut self,
        name: &'static str,
        code_step: bool,
        submitted: bool,
        resend: bool,
        work: impl FnOnce(&crate::backend::Backend) -> lyra_core::Result<DrmAuthStep> + Send + 'static,
    ) {
        self.settings.code_error = None;
        self.settings.code_step = code_step;
        self.settings.code_submitted = submitted;
        self.settings.code_resend = resend;
        let epoch = self.bump_drm();
        self.settings.drm = DrmUi::Busy;
        if code_step {
            self.settings.code.clear();
        }
        self.spawn(name, work, move |s, r| {
            s.on_drm_step(epoch, r);
            true
        });
    }

    /// Native sign-in: Apple ID + password to the player's DRM login. On success (after the
    /// 2FA code when asked) the account's token also becomes the library session. The
    /// password leaves UI state as soon as the request is made and is never logged.
    pub fn sign_in(&mut self) {
        if !self.native_sign_in_available() || self.settings.drm == DrmUi::Busy {
            return;
        }
        let id = self.settings.apple_id.text.trim().to_string();
        if id.is_empty() || self.settings.password.is_empty() {
            self.settings.drm = DrmUi::Failed("Enter your Apple ID and password.".into());
            return;
        }
        let pw = self.settings.password.expose_secret(|p| p.to_string());
        self.settings.password = SecretInput::empty().single_line();
        if !matches!(self.settings.account, AccountUi::SignedIn { .. }) {
            self.settings.account = AccountUi::SignedOut;
        }
        self.spawn_drm_action("apple id sign-in", false, false, false, move |be| {
            let step = be.playback.drm_sign_in(&id, &pw);
            let mut pw_bytes = pw.into_bytes();
            pw_bytes.fill(0);
            std::hint::black_box(&pw_bytes);
            step
        });
    }

    /// The verification-code form is up, including while a code is being checked.
    pub fn on_code_step(&self) -> bool {
        self.settings.code_step || self.settings.drm == DrmUi::NeedsCode
    }

    fn bump_drm(&mut self) -> u64 {
        self.settings.drm_epoch = self.settings.drm_epoch.wrapping_add(1);
        self.settings.drm_epoch
    }

    fn leave_code_step(&mut self) {
        self.settings.code_step = false;
        self.settings.code_error = None;
        self.settings.code_submitted = false;
        self.settings.code_resend = false;
        self.settings.code.clear();
    }

    /// Called as the code field changes. Six digits (typed or pasted, spaces and dashes
    /// ignored) submit immediately. A shorter code stays on this step.
    pub fn on_code_edited(&mut self) {
        if !self.on_code_step() || self.settings.drm == DrmUi::Busy {
            return;
        }
        if code_digits(&self.settings.code.text).len() == 6 {
            self.drm_submit_code();
        } else if self.settings.code_error.is_some() {
            self.settings.code_error = None;
        }
    }

    pub fn drm_submit_code(&mut self) {
        if !self.on_code_step() || self.settings.drm == DrmUi::Busy {
            return;
        }
        let code = code_digits(&self.settings.code.text);
        if code.len() != 6 {
            // The player is still waiting. Leaving NeedsCode would drop back to the
            // password form, which has already been cleared.
            self.settings.code_step = true;
            self.settings.drm = DrmUi::NeedsCode;
            self.settings.code_error = Some(CODE_SHORT.into());
            return;
        }
        self.spawn_drm_action("drm code", true, true, false, move |be| {
            be.playback.drm_submit_code(&code)
        });
    }

    /// Ask Apple for another code. The password stays in the player; this does not send it.
    pub fn drm_resend_code(&mut self) {
        if !self.on_code_step() || self.settings.drm == DrmUi::Busy {
            return;
        }
        self.spawn_drm_action("drm resend", true, false, true, |be| {
            be.playback.drm_resend_code()
        });
    }

    /// Leave the code step and abort the player's wait. The stored password is forgotten.
    pub fn drm_cancel_code(&mut self) {
        if !self.on_code_step() {
            return;
        }
        let epoch = self.bump_drm();
        self.leave_code_step();
        self.settings.drm = DrmUi::Idle;
        self.spawn(
            "drm cancel",
            |be| be.playback.drm_cancel_sign_in(),
            move |s, r| {
                if s.settings.drm_epoch != epoch {
                    return true;
                }
                if let Err(e) = r {
                    s.settings.drm = DrmUi::Failed(format!("Couldn't cancel sign-in: {e}"));
                }
                true
            },
        );
    }

    fn enter_code_step(&mut self, error: Option<&str>) -> DrmUi {
        self.settings.code_submitted = false;
        self.settings.code_step = true;
        self.settings.code.clear();
        if let Some(msg) = error {
            self.settings.code_error = Some(msg.into());
        }
        DrmUi::NeedsCode
    }

    fn on_drm_step(&mut self, epoch: u64, r: lyra_core::Result<DrmAuthStep>) {
        if self.settings.drm_epoch != epoch {
            return;
        }
        self.settings.code_resend = false;
        self.settings.drm = match r {
            Ok(DrmAuthStep::Done) => {
                self.settings.password = SecretInput::empty().single_line();
                self.leave_code_step();
                self.refresh_lossless();
                // The sign-in took the keys of downloads with it.
                self.refresh_downloads();
                // A web session already serving the library stays; otherwise this sign-in
                // becomes it.
                if !self.settings.creds.signed_in() {
                    self.link_drm_account();
                }
                DrmUi::Done
            }
            Ok(DrmAuthStep::NeedsCode) => {
                // A new challenge after we submitted a code means Apple rejected it and asked again.
                // The first prompt, and a resend, just show the field.
                let err =
                    (self.settings.code_step && self.settings.code_submitted).then_some(CODE_WRONG);
                self.enter_code_step(err)
            }
            Ok(DrmAuthStep::CodeRetry { expired }) => {
                self.enter_code_step(Some(if expired { CODE_EXPIRED } else { CODE_WRONG }))
            }
            Ok(DrmAuthStep::Failed(msg)) => self.fail_drm(msg),
            Err(e) => self.fail_drm(e.to_string()),
        };
    }

    /// A failure during the code step stays there, unless the player has forgotten the
    /// password or Apple has blocked the account. Otherwise it is the password form.
    fn fail_drm(&mut self, msg: String) -> DrmUi {
        if self.on_code_step()
            && let Some(inline) = code_step_failure(&msg)
        {
            return self.enter_code_step(Some(inline));
        }
        self.leave_code_step();
        DrmUi::Failed(msg)
    }

    /// Turns the signed-in DRM account into the library session (see
    /// [`crate::account::link_drm_account`]) and stores it like a web sign-in.
    pub fn link_drm_account(&mut self) {
        if self.offline_mode {
            return;
        }
        self.settings.auto_link_tried = true;
        self.settings.account = AccountUi::Linking;
        let epoch = self.settings.account_epoch;
        let epoch_guard = Arc::clone(&self.settings.account_epoch_guard);
        self.spawn(
            "link apple account",
            move |be| {
                let linked = crate::account::link_drm_account(be);
                // Check epoch BEFORE persisting credentials so sign-out cannot be undone
                // by an in-flight link completion.
                if let Ok(creds) = &linked
                    && !be.mock
                    && epoch_guard.load(Ordering::Acquire) == epoch
                {
                    crate::account::store(creds);
                }
                linked
            },
            move |s, r| {
                if epoch != s.settings.account_epoch {
                    return false;
                }
                s.on_link_result(r);
                true
            },
        );
    }

    pub fn on_link_result(&mut self, r: Result<Credentials, crate::account::LinkError>) {
        use crate::account::LinkError;
        match r {
            Ok(creds) => {
                self.session_expired = false;
                self.settings.session_notice = None;
                self.settings.account = AccountUi::SignedIn {
                    storefront: creds.storefront.clone(),
                };
                self.settings.creds = creds;
                self.configure_history();
                self.reload_for_account();
            }
            Err(LinkError::Rejected) => {
                self.settings.account = AccountUi::LinkFailed {
                    message: "Apple Music didn't accept this Apple ID for your library. Music still plays. Try again, or sign out and sign in again.".into(),
                };
            }
            Err(LinkError::Failed(msg)) => {
                self.settings.account = AccountUi::LinkFailed {
                    message: format!("Music plays, but your library couldn't load: {msg}"),
                };
            }
        }
    }

    /// A DRM session that survived from an earlier launch (or an older Lyra) also signs the
    /// library in, once, when no library session is stored.
    pub(super) fn maybe_auto_link(&mut self) {
        if self.be.mock
            || self.offline_mode
            || !self.settings.restored
            || self.settings.auto_link_tried
            || self.settings.creds.signed_in()
            || self.settings.account != AccountUi::SignedOut
            || self.settings.drm == DrmUi::Busy
            || !self.lossless_active()
        {
            return;
        }
        self.link_drm_account();
    }

    /// Signs out of the Apple ID: the library session (OS store and fallback file) and the
    /// player's FairPlay session.
    pub fn sign_out(&mut self) {
        // A sign-out must not be undone by the next lossless status.
        self.clear_library_session(None);
        self.stop_playback();
        self.queue.clear();
        self.now = None;
        self.quality = None;
        self.progress = Default::default();
        self.sync_mpris();
        self.settings.restore_since = None;
        self.settings.lossless_seen = false;
        self.lossless_upgrade_pending = false;
        self.leave_code_step();
        let _ = self.bump_drm();
        // Do not skip FairPlay sign-out when lossless status is Idle, Loading, or Failed;
        // only skip when we positively know the build has no DRM backend.
        let drm = self.be.mock
            || self.settings.drm == DrmUi::Done
            || !matches!(&self.settings.lossless, Load::Ready(l) if !l.available);
        self.settings.drm = DrmUi::Idle;
        self.spawn(
            "apple sign-out",
            move |be| {
                if !be.mock {
                    crate::account::forget();
                }
                let drm_out = if drm {
                    be.playback.drm_sign_out()
                } else {
                    Ok(())
                };
                let token = be.developer_token().unwrap_or_default();
                let _ = be.apply_credentials(&Credentials {
                    developer_token: token,
                    ..Default::default()
                });
                drm_out
            },
            |s, drm_out| {
                s.settings.drm = match drm_out {
                    Ok(()) => DrmUi::Idle,
                    Err(e) => DrmUi::Failed(format!("Couldn't sign out of your Apple ID: {e}")),
                };
                s.refresh_lossless();
                s.reload_for_account();
                true
            },
        );
    }

    pub(super) fn restore_account(&mut self) {
        let epoch = self.settings.account_epoch;
        let offline = self.offline_mode;
        self.spawn(
            "restore account",
            move |be| {
                let stored = if be.mock {
                    None
                } else {
                    crate::account::load()
                };
                let creds = match stored {
                    Some(c) => c,
                    None if offline => Credentials::default(),
                    None => Credentials {
                        developer_token: be.developer_token().unwrap_or_default(),
                        ..Default::default()
                    },
                };
                let _ = be.apply_credentials(&creds);
                creds
            },
            move |s, creds| {
                if epoch != s.settings.account_epoch {
                    return false;
                }
                let signed_in = creds.signed_in();
                if signed_in {
                    s.settings.account = AccountUi::SignedIn {
                        storefront: creds.storefront.clone(),
                    };
                }
                s.settings.creds = creds;
                s.configure_history();
                s.settings.restored = true;
                if s.offline_mode {
                    return true;
                }
                // Signed out still needs the developer token applied before charts load.
                if s.be.mock {
                    s.reload_for_account();
                } else {
                    s.refresh_startup_catalog();
                }
                s.maybe_auto_link();
                true
            },
        );
    }

    pub(super) fn reload_for_account(&mut self) {
        self.cancel_all_queued_art();
        self.reset_recommendations();
        self.refill_recommendations();
        self.startup.clear();
        self.catalog_gen = self.catalog_gen.wrapping_add(1);
        self.pending_play = None;
        self.after_load.clear();
        self.session_playlists.clear();
        self.duplicates = None;
        self.last_hidden_duplicates = None;
        self.last_hidden_undo = None;
        self.hidden_duplicates.forget_stashed();
        self.home = Load::Idle;
        self.browse = Load::Idle;
        self.genres = Load::Idle;
        self.radio = Load::Idle;
        self.genre_pages.clear();
        self.lib_playlists = Load::Idle;
        self.lib_albums = Load::Idle;
        self.lib_songs = Load::Idle;
        self.lib_artists = Load::Idle;
        self.lib_view_cache.get_mut().clear();
        self.playlist_order_cache.get_mut().clear();
        self.smart_playlist_cache.get_mut().clear();
        self.lib_artist_detail.clear();
        self.lib_artist_search_ids.clear();
        self.library_artist_id = None;
        self.made_for_you = Load::Idle;
        self.heavy_rotation.clear();
        self.recent = Load::Idle;
        self.albums.clear();
        self.playlists.clear();
        self.artists.clear();
        self.track_ids.clear();
        self.lrus.clear();
        self.lyrics.clear();
        self.lyric_order.clear();
        // Restoring the account can finish after playback starts. Fetch the
        // current lyrics again with the new credentials and catalog generation.
        if (self.be.mock || self.settings.creds.signed_in())
            && let Some(id) = self.now.as_ref().map(|track| track.id.clone())
        {
            self.lyric_line = None;
            self.lyric_fill_ms = None;
            self.lyric_scroll_pending = true;
            self.load_lyrics(&id);
        }
        self.favorites.clear();
        self.library_added.clear();
        self.popular_track_ids.clear();
        self.popular_track_keys.clear();
        self.popular_artists_fetched.clear();
        self.library_epoch = self.library_epoch.wrapping_add(1);
        self.suggestions = lyra_core::SearchSuggestions::default();
        self.suggestion_cursor = None;
        self.results = Load::Idle;
        self.results_for.clear();
        self.search_cache.clear();
        self.suggest_cache.clear();
        self.suggest.cancel();
        self.searcher.cancel();
        self.load_home();
        self.load_library_playlists();
        let page = self.page.clone();
        self.ensure_page(&page);
        if !self.query.text.trim().is_empty() {
            if self.search_focused {
                self.on_query_changed();
            } else {
                self.search_now(true);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use lyra_core::{
        Credentials, DrmAuthStep, LosslessStatus, PlaybackPref, PlayerState, PlayerStatus,
        QualityPref, StreamQuality, Track,
    };
    use rune::TextEdit;
    use rune::edit::SecretInput;

    use super::*;
    use crate::app::{Lyra, Saved};
    use crate::backend::Backend;
    use crate::queue::Start;

    #[test]
    fn demo_session_is_local_to_the_window() {
        let mut demo = Lyra::new(Backend::mock(), Saved::default());
        demo.sync = true;
        demo.boot();
        assert!(!demo.settings.creds.signed_in());
        demo.settings.apple_id = TextEdit::new("me@example.com");
        demo.settings.password = SecretInput::new(String::from("demo")).single_line();
        demo.sign_in();
        assert!(demo.on_code_step());
        demo.settings.code = TextEdit::new("123456");
        demo.drm_submit_code();
        assert_eq!(demo.settings.creds.media_user_token, "mock");
        assert!(matches!(demo.settings.account, AccountUi::SignedIn { .. }));

        let mut other = Lyra::new(Backend::mock(), Saved::default());
        other.sync = true;
        other.boot();
        assert!(!other.settings.creds.signed_in());
        demo.sign_out();
        assert!(!demo.settings.creds.signed_in());
        assert!(matches!(demo.settings.account, AccountUi::SignedOut));
    }

    /// Mock playback whose DRM answers are scripted and whose calls are counted.
    #[derive(Default)]
    struct FakeDrm {
        inner: lyra_core::mock::MockPlayback,
        needs_code: bool,
        lossless: Option<LosslessStatus>,
        sign_ins: Mutex<Vec<(String, String)>>,
        sign_outs: AtomicUsize,
        /// What `drm_submit_code` returns. `None` finishes the sign-in.
        code_result: Mutex<Option<DrmAuthStep>>,
        submits: Mutex<Vec<String>>,
        resends: AtomicUsize,
        cancels: AtomicUsize,
        /// Replaces `lossless` when set, so a test can change it between polls.
        status_now: Mutex<Option<LosslessStatus>>,
        /// `play` answers AAC whatever was asked, like the engine before FairPlay is ready.
        play_aac: AtomicBool,
        plays: Mutex<Vec<(String, PlaybackPref, u64)>>,
    }

    impl lyra_core::Playback for FakeDrm {
        fn play(&self, t: &Track, q: PlaybackPref, at: u64) -> lyra_core::Result<StreamQuality> {
            self.plays.lock().unwrap().push((t.id.clone(), q, at));
            let got = self.inner.play(t, q, at)?;
            if self.play_aac.load(Ordering::SeqCst) {
                return Ok(StreamQuality {
                    codec: "aac".into(),
                    bitrate_kbps: Some(256),
                    ..Default::default()
                });
            }
            Ok(got)
        }
        fn pause(&self) -> lyra_core::Result<()> {
            self.inner.pause()
        }
        fn resume(&self) -> lyra_core::Result<()> {
            self.inner.resume()
        }
        fn stop(&self) -> lyra_core::Result<()> {
            self.inner.stop()
        }
        fn seek(&self, ms: u64) -> lyra_core::Result<()> {
            self.inner.seek(ms)
        }
        fn set_volume(&self, v: u8) -> lyra_core::Result<()> {
            self.inner.set_volume(v)
        }
        fn status(&self) -> lyra_core::Result<PlayerStatus> {
            self.inner.status()
        }
        fn prefetch(&self, up: &[Track], q: PlaybackPref) -> lyra_core::Result<()> {
            self.inner.prefetch(up, q)
        }
        fn lossless_status(&self) -> lyra_core::Result<LosslessStatus> {
            if let Some(now) = self.status_now.lock().unwrap().clone() {
                return Ok(now);
            }
            Ok(self.lossless.clone().unwrap_or(LosslessStatus {
                available: true,
                active: false,
                restoring: false,
                session_expired: false,
                detail: "fake".into(),
            }))
        }
        fn drm_sign_in(&self, id: &str, pw: &str) -> lyra_core::Result<DrmAuthStep> {
            self.sign_ins.lock().unwrap().push((id.into(), pw.into()));
            Ok(if self.needs_code {
                DrmAuthStep::NeedsCode
            } else {
                DrmAuthStep::Done
            })
        }
        fn drm_submit_code(&self, code: &str) -> lyra_core::Result<DrmAuthStep> {
            self.submits.lock().unwrap().push(code.to_string());
            Ok(self
                .code_result
                .lock()
                .unwrap()
                .clone()
                .unwrap_or(DrmAuthStep::Done))
        }
        fn drm_resend_code(&self) -> lyra_core::Result<DrmAuthStep> {
            self.resends.fetch_add(1, Ordering::SeqCst);
            Ok(DrmAuthStep::NeedsCode)
        }
        fn drm_cancel_sign_in(&self) -> lyra_core::Result<()> {
            self.cancels.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn drm_sign_out(&self) -> lyra_core::Result<()> {
            self.sign_outs.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn drm_account(&self) -> lyra_core::Result<lyra_core::DrmAccount> {
            Ok(lyra_core::DrmAccount {
                media_user_token: "drm-mut".into(),
                storefront_id: "143441".into(),
            })
        }
        fn set_credentials(&self, _: &Credentials) -> lyra_core::Result<()> {
            Ok(())
        }
    }

    fn with_drm(fake: FakeDrm) -> (Lyra, Arc<FakeDrm>) {
        let fake = Arc::new(fake);
        let mut app = Lyra::new(Backend::with_playback(fake.clone()), Saved::default());
        app.sync = true;
        app.boot();
        (app, fake)
    }

    fn type_credentials(app: &mut Lyra) {
        app.settings.apple_id = TextEdit::new("me@example.com");
        app.settings.password = SecretInput::new(String::from("hunter2")).single_line();
    }

    #[test]
    fn one_apple_id_sign_in_also_signs_the_library_in() {
        let (mut app, fake) = with_drm(FakeDrm::default());
        assert!(app.native_sign_in_available());
        type_credentials(&mut app);
        app.sign_in();
        assert_eq!(
            fake.sign_ins.lock().unwrap().as_slice(),
            &[("me@example.com".to_string(), "hunter2".to_string())]
        );
        assert!(app.settings.password.is_empty(), "password left UI state");
        assert_eq!(app.settings.drm, DrmUi::Done);
        assert_eq!(app.settings.creds.media_user_token, "drm-mut");
        assert_eq!(app.settings.creds.developer_token, "mock");
        assert_eq!(
            app.settings.account,
            AccountUi::SignedIn {
                storefront: "us".into()
            }
        );
    }

    fn code_step_app() -> (Lyra, Arc<FakeDrm>) {
        let (mut app, fake) = with_drm(FakeDrm {
            needs_code: true,
            ..Default::default()
        });
        type_credentials(&mut app);
        app.sign_in();
        assert!(app.on_code_step(), "expected the verification-code step");
        assert!(app.settings.password.is_empty(), "password left UI state");
        (app, fake)
    }

    #[test]
    fn two_factor_code_finishes_the_one_sign_in() {
        let (mut app, _) = code_step_app();
        assert_eq!(app.settings.drm, DrmUi::NeedsCode);
        assert!(!app.settings.creds.signed_in());
        app.settings.code = TextEdit::new("123 456");
        app.drm_submit_code();
        assert_eq!(app.settings.drm, DrmUi::Done);
        assert_eq!(app.settings.creds.media_user_token, "drm-mut");
        assert!(matches!(app.settings.account, AccountUi::SignedIn { .. }));
    }

    #[test]
    fn a_short_code_stays_on_the_code_step() {
        let (mut app, fake) = code_step_app();
        app.settings.code = TextEdit::new("12345");
        app.drm_submit_code();
        assert!(app.on_code_step());
        assert_eq!(app.settings.drm, DrmUi::NeedsCode);
        assert_eq!(app.settings.code_error.as_deref(), Some(CODE_SHORT));
        assert!(
            fake.submits.lock().unwrap().is_empty(),
            "engine still waiting"
        );
        assert!(app.settings.password.is_empty());
    }

    #[test]
    fn a_rejected_code_stays_and_a_new_one_needs_no_password() {
        let (mut app, fake) = code_step_app();
        *fake.code_result.lock().unwrap() = Some(DrmAuthStep::CodeRetry { expired: false });
        app.settings.code = TextEdit::new("000000");
        app.drm_submit_code();
        assert!(app.on_code_step());
        assert_eq!(app.settings.drm, DrmUi::NeedsCode);
        assert_eq!(app.settings.code_error.as_deref(), Some(CODE_WRONG));
        assert!(app.settings.password.is_empty());
        assert_eq!(fake.sign_ins.lock().unwrap().len(), 1);

        app.drm_resend_code();
        assert_eq!(fake.resends.load(Ordering::SeqCst), 1);
        assert_eq!(
            fake.sign_ins.lock().unwrap().len(),
            1,
            "resend must not ask for the password again"
        );
        assert!(app.on_code_step());
        assert_eq!(app.settings.code_error, None);
        assert_eq!(app.settings.drm, DrmUi::NeedsCode);
    }

    #[test]
    fn a_lost_connection_is_not_shown_as_a_wrong_code() {
        for why in [
            "Lyra could not connect to Apple securely. Check your connection.",
            "could not save the certificates that protect the connection to Apple: disk full",
        ] {
            let (mut app, fake) = code_step_app();
            *fake.code_result.lock().unwrap() = Some(DrmAuthStep::Failed(why.into()));
            app.settings.code = TextEdit::new("123456");
            app.drm_submit_code();
            assert!(!app.on_code_step());
            assert_eq!(app.settings.drm, DrmUi::Failed(why.into()));
        }
    }

    #[test]
    fn an_expired_code_stays_on_the_step() {
        let (mut app, fake) = code_step_app();
        *fake.code_result.lock().unwrap() = Some(DrmAuthStep::CodeRetry { expired: true });
        app.settings.code = TextEdit::new("123456");
        app.drm_submit_code();
        assert!(app.on_code_step());
        assert_eq!(app.settings.code_error.as_deref(), Some(CODE_EXPIRED));
        assert!(app.settings.password.is_empty());

        // The engine gave up on the challenge (the five-minute wait). Same step, same resend.
        *fake.code_result.lock().unwrap() = Some(DrmAuthStep::Failed(
            "no authentication challenge pending".into(),
        ));
        app.settings.code = TextEdit::new("123456");
        app.drm_submit_code();
        assert!(app.on_code_step());
        assert_eq!(app.settings.code_error.as_deref(), Some(CODE_EXPIRED));
    }

    #[test]
    fn cancel_leaves_the_code_step_and_aborts_the_engine() {
        let (mut app, fake) = code_step_app();
        app.drm_cancel_code();
        assert!(!app.on_code_step());
        assert_eq!(app.settings.drm, DrmUi::Idle);
        assert_eq!(app.settings.code_error, None);
        assert_eq!(fake.cancels.load(Ordering::SeqCst), 1);
        assert!(app.settings.password.is_empty());
    }

    #[test]
    fn six_digits_typed_or_pasted_submit_themselves() {
        let (mut app, fake) = code_step_app();
        app.settings.code = TextEdit::new("12345");
        app.on_code_edited();
        assert!(fake.submits.lock().unwrap().is_empty());
        assert!(app.on_code_step());

        app.settings.code = TextEdit::new("123 456");
        app.on_code_edited();
        assert_eq!(fake.submits.lock().unwrap().as_slice(), ["123456"]);

        let (mut app, fake) = code_step_app();
        app.settings.code = TextEdit::new("123-456");
        app.on_code_edited();
        assert_eq!(fake.submits.lock().unwrap().as_slice(), ["123456"]);
    }

    #[test]
    fn a_fresh_challenge_after_a_code_says_it_did_not_work() {
        let (mut app, fake) = code_step_app();
        *fake.code_result.lock().unwrap() = Some(DrmAuthStep::NeedsCode);
        app.settings.code = TextEdit::new("000000");
        app.drm_submit_code();
        assert!(app.on_code_step());
        assert_eq!(app.settings.code_error.as_deref(), Some(CODE_WRONG));
        assert!(app.settings.password.is_empty());
    }

    #[test]
    fn a_forgotten_password_leaves_the_code_step() {
        let (mut app, _) = code_step_app();
        // The resend window elapsed: the engine no longer holds the password.
        app.on_drm_step(
            app.settings.drm_epoch,
            Ok(DrmAuthStep::Failed(
                "sign in again to request a new code".into(),
            )),
        );
        assert!(!app.on_code_step());
        assert!(matches!(app.settings.drm, DrmUi::Failed(_)));
    }

    #[test]
    fn refused_library_token_can_be_retried() {
        let (mut app, _) = with_drm(FakeDrm::default());
        app.on_link_result(Err(crate::account::LinkError::Rejected));
        assert!(matches!(
            &app.settings.account,
            AccountUi::LinkFailed { message } if message.contains("Try again")
        ));
        assert!(!app.settings.creds.signed_in());
        // Trying again links the same Apple ID sign-in.
        app.link_drm_account();
        assert!(matches!(app.settings.account, AccountUi::SignedIn { .. }));

        app.on_link_result(Err(crate::account::LinkError::Failed("offline".into())));
        assert!(matches!(
            &app.settings.account,
            AccountUi::LinkFailed { message } if message.contains("offline")
        ));
    }

    #[test]
    fn missing_runtime_blocks_the_sign_in() {
        let (mut app, fake) = with_drm(FakeDrm::default());
        app.settings.runtime_missing = true;
        assert!(!app.native_sign_in_available());
        type_credentials(&mut app);
        app.sign_in();
        assert!(fake.sign_ins.lock().unwrap().is_empty());
        assert_eq!(app.settings.drm, DrmUi::Idle);

        let (app, _) = with_drm(FakeDrm {
            lossless: Some(LosslessStatus {
                available: false,
                active: false,
                restoring: false,
                session_expired: false,
                detail: "no DRM build".into(),
            }),
            ..Default::default()
        });
        assert!(!app.native_sign_in_available());
    }

    #[test]
    fn sign_out_leaves_both_the_library_and_lossless() {
        let (mut app, fake) = with_drm(FakeDrm::default());
        type_credentials(&mut app);
        app.sign_in();
        assert!(app.settings.creds.signed_in());
        app.sign_out();
        assert_eq!(fake.sign_outs.load(Ordering::SeqCst), 1);
        assert!(!app.settings.creds.signed_in());
        assert_eq!(app.settings.account, AccountUi::SignedOut);
        assert_eq!(app.settings.drm, DrmUi::Idle);
    }

    #[test]
    fn session_expiry_signs_out_once_and_leaves_drm_alone() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.settings.account = AccountUi::SignedIn {
            storefront: "us".into(),
        };
        app.settings.creds = Credentials {
            developer_token: "dev".into(),
            media_user_token: "mut".into(),
            storefront: "us".into(),
        };
        app.settings.drm = DrmUi::Done;
        app.note_session_error(&lyra_core::Error::SessionExpired);
        assert!(matches!(app.settings.account, AccountUi::SignedOut));
        assert_eq!(
            app.settings.session_notice.as_deref(),
            Some(SESSION_EXPIRED)
        );
        assert!(!app.settings.creds.signed_in());
        assert_eq!(app.settings.drm, DrmUi::Done);
        app.note_session_error(&lyra_core::Error::SessionExpired);
        assert_eq!(
            app.settings.session_notice.as_deref(),
            Some(SESSION_EXPIRED)
        );
    }

    fn drm_state(active: bool, detail: &str) -> LosslessStatus {
        LosslessStatus {
            available: true,
            active,
            restoring: false,
            session_expired: false,
            detail: detail.into(),
        }
    }

    fn restoring_fake() -> FakeDrm {
        let fake = FakeDrm::default();
        *fake.status_now.lock().unwrap() = Some(LosslessStatus {
            restoring: true,
            ..drm_state(false, "Restoring")
        });
        fake.play_aac.store(true, Ordering::SeqCst);
        fake
    }

    fn set_drm(fake: &FakeDrm, status: LosslessStatus) {
        *fake.status_now.lock().unwrap() = Some(status);
    }

    fn long_track(id: &str) -> Track {
        Track {
            id: id.into(),
            title: id.into(),
            duration_ms: 240_000,
            ..Default::default()
        }
    }

    #[test]
    fn an_expired_session_is_announced_once_and_keeps_the_library() {
        let (mut app, fake) = with_drm(FakeDrm::default());
        app.settings.creds.developer_token = "dev".into();
        app.settings.creds.media_user_token = "mut".into();
        set_drm(&fake, drm_state(true, "FairPlay ready"));
        app.refresh_lossless();
        assert!(app.toast.is_none());

        set_drm(
            &fake,
            LosslessStatus {
                session_expired: true,
                ..drm_state(false, "Your Apple session has expired. Sign in again.")
            },
        );
        app.refresh_lossless();
        let toast = app.toast.take().expect("a notice to sign in again");
        assert!(toast.text.contains("expired"), "{}", toast.text);
        assert!(!app.lossless_active() && app.settings.creds.signed_in());
        app.refresh_lossless();
        assert!(app.toast.is_none());

        // Settings offers the sign-in, also over a library that could not be loaded.
        app.settings.account = AccountUi::LinkFailed {
            message: "Try again".into(),
        };
        app.go(crate::app::Page::Settings);
        let size = (1060.0, 3200.0);
        let mut rt = rune::Runtime::new(app, crate::ui::view, size, rune::Env::default());
        rt.frame(0.0);
        rt.frame(0.5);
        let shown = |key: &str| rt.elements().iter().any(|e| e.key.as_deref() == Some(key));
        assert!(shown("signin-form") && shown("acct-out") && !shown("acct-retry"));
    }

    #[test]
    fn fairplay_restore_does_not_reopen_an_aac_upload() {
        let (mut app, fake) = with_drm(restoring_fake());
        app.pref = QualityPref::HiResLossless;
        app.play_tracks(vec![long_track("i.Uploaded")], Start::Track(0));
        assert_eq!(app.quality.as_ref().unwrap().codec, "aac");
        assert!(app.lossless_upgrade_pending);

        set_drm(&fake, drm_state(true, "FairPlay ready"));
        app.clock = 40.0;
        app.poll_drm_restore();
        assert!(app.lossless_active());
        assert_eq!(fake.plays.lock().unwrap().len(), 1);
        assert_eq!(app.quality.as_ref().unwrap().codec, "aac");
    }

    #[test]
    fn saved_session_restore_is_not_signed_out_and_upgrades_to_lossless_once_ready() {
        let (mut app, fake) = with_drm(restoring_fake());
        assert!(
            app.drm_restoring(),
            "a restoring session must not read as signed out"
        );
        assert!(!app.lossless_active());

        app.pref = QualityPref::HiResLossless;
        app.play_tracks(vec![long_track("a"), long_track("b")], Start::Track(0));
        assert_eq!(app.quality.as_ref().unwrap().codec, "aac");
        assert_eq!(fake.plays.lock().unwrap().len(), 1);

        // Still restoring: polls do not replay anything.
        app.clock = 1.5;
        assert!(app.poll_drm_restore().is_some());
        assert_eq!(fake.plays.lock().unwrap().len(), 1);

        // FairPlay ready 40 s into the song: reopen it in lossless at the same spot.
        fake.play_aac.store(false, Ordering::SeqCst);
        set_drm(
            &fake,
            drm_state(true, "FairPlay ready (ALAC / Hi-Res Lossless)"),
        );
        app.clock = 40.0;
        app.poll_drm_restore();
        assert!(app.lossless_active());
        assert!(!app.drm_restoring());
        assert!(app.settings.restore_since.is_none());
        {
            let plays = fake.plays.lock().unwrap();
            assert_eq!(plays.len(), 2, "exactly one reopen");
            assert_eq!(plays[1].0, "a");
            assert_eq!(plays[1].1, PlaybackPref::from(QualityPref::HiResLossless));
            assert!(
                (38_000..=40_000).contains(&plays[1].2),
                "reopened at {} ms, not from the start",
                plays[1].2
            );
        }
        assert!(app.quality.as_ref().unwrap().is_lossless());

        // Later polls (nothing to poll for now) and status refreshes do not reopen it again.
        assert!(app.poll_drm_restore().is_none());
        app.refresh_lossless();
        assert_eq!(fake.plays.lock().unwrap().len(), 2);
    }

    #[test]
    fn lossless_reopen_is_tried_once_per_track_even_if_the_engine_stays_aac() {
        let (mut app, fake) = with_drm(restoring_fake());
        app.pref = QualityPref::Lossless;
        app.play_tracks(vec![long_track("a")], Start::Track(0));

        set_drm(&fake, drm_state(true, "FairPlay ready (ALAC Lossless)"));
        app.clock = 10.0;
        app.poll_drm_restore();
        assert_eq!(fake.plays.lock().unwrap().len(), 2, "one reopen");
        assert_eq!(app.quality.as_ref().unwrap().codec, "aac");

        // Status flaps (refresh in Settings, a lost poll): no replay loop.
        for (i, active) in [false, true, false, true].into_iter().enumerate() {
            set_drm(&fake, drm_state(active, "x"));
            app.clock = 11.0 + i as f64;
            app.refresh_lossless();
        }
        assert_eq!(fake.plays.lock().unwrap().len(), 2);
    }

    #[test]
    fn aac_preference_and_paused_or_ending_tracks_are_not_reopened() {
        for (pref, pause, clock, msg) in [
            (QualityPref::High, false, 5.0, "AAC was asked for"),
            (QualityPref::Lossless, true, 5.0, "a paused track stays put"),
            (
                QualityPref::Lossless,
                false,
                238.0,
                "the next track gets lossless",
            ),
        ] {
            let (mut app, fake) = with_drm(restoring_fake());
            app.pref = pref;
            app.play_tracks(vec![long_track("a")], Start::Track(0));
            if pause {
                app.toggle_play();
                assert_eq!(app.status.state, PlayerState::Paused);
            }
            set_drm(&fake, drm_state(true, "ready"));
            app.clock = clock;
            app.poll_drm_restore();
            assert_eq!(fake.plays.lock().unwrap().len(), 1, "{msg}");
        }
    }

    #[test]
    fn signed_out_engine_still_offers_sign_in_and_a_stuck_restore_times_out() {
        let (mut app, _) = with_drm(FakeDrm {
            lossless: Some(drm_state(false, "Not signed in to FairPlay DRM")),
            ..Default::default()
        });
        assert!(!app.drm_restoring());
        assert!(app.settings.restore_since.is_none());
        assert!(app.native_sign_in_available());
        assert!(
            app.poll_drm_restore().is_none(),
            "nothing to poll when signed out"
        );

        let (mut app, fake) = with_drm(restoring_fake());
        assert!(app.drm_restoring());
        app.clock = DRM_RESTORE_LIMIT + 1.0;
        assert!(
            !app.drm_restoring(),
            "Settings falls back to the real status"
        );
        // Keeps polling, slowly, so a late FairPlay still turns lossless on.
        assert!(app.poll_drm_restore().is_some());
        set_drm(&fake, drm_state(false, "Not signed in to FairPlay DRM"));
        app.clock += DRM_RESTORE_POLL_SLOW;
        app.poll_drm_restore();
        assert!(app.settings.restore_since.is_none());
    }

    #[test]
    fn aac_fallback_after_fairplay_ready_is_not_replayed() {
        let (mut app, fake) = with_drm(restoring_fake());
        app.pref = QualityPref::HiResLossless;
        set_drm(&fake, drm_state(true, "ready"));
        app.refresh_lossless();
        app.play_tracks(vec![long_track("aac-only")], Start::Track(0));
        assert_eq!(fake.plays.lock().unwrap().len(), 1);
    }

    #[test]
    fn account_reload_refetches_the_playing_tracks_lyrics() {
        let (mut app, _) = with_drm(restoring_fake());
        app.play_tracks(vec![long_track("a")], Start::Track(0));
        assert!(app.current_lyrics().is_some());
        app.reload_for_account();
        assert!(app.current_lyrics().is_some());
        assert!(app.lyric_scroll_pending);
    }

    #[test]
    fn sign_out_during_restore_clears_it() {
        let (mut app, fake) = with_drm(restoring_fake());
        assert!(app.drm_restoring());
        set_drm(&fake, drm_state(false, "Not signed in to FairPlay DRM"));
        app.sign_out();
        assert!(!app.drm_restoring());
        assert!(matches!(app.settings.account, AccountUi::SignedOut));
    }

    #[test]
    fn dismiss_setup_cancels_running_install_and_hides_first_run() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.settings.runtime_missing = true;
        app.settings.installing = true;
        let progress = crate::setup::Shared::default();
        app.settings.install = Some(progress.clone());

        assert!(!app.settings.setup_dismissed);
        app.dismiss_setup();
        assert!(app.settings.setup_dismissed);
        assert!(progress.cancelled.load(Ordering::Acquire));
    }

    #[test]
    fn fail_inflight_clears_stuck_runtime_install_state() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.settings.runtime_missing = true;
        app.settings.installing = true;
        app.fail_inflight("worker failed");
        assert!(!app.settings.installing);
        assert_eq!(app.settings.drm, DrmUi::Failed("worker failed".into()));
    }

    #[test]
    fn sign_out_does_not_skip_fairplay_when_lossless_is_loading_or_failed() {
        for state in [
            Load::Idle,
            Load::Loading,
            Load::Failed("probe timed out".into()),
        ] {
            let (mut app, fake) = with_drm(FakeDrm::default());
            app.be.mock = false;
            app.settings.lossless = state;
            app.settings.drm = DrmUi::Idle;
            app.sign_out();
            assert_eq!(
                fake.sign_outs.load(Ordering::SeqCst),
                1,
                "FairPlay sign-out must run even when lossless status is Idle/Loading/Failed"
            );
        }
    }

    #[test]
    fn account_reload_resets_radio_and_drops_stale_radio_load() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.defer_spawns = true;
        app.load_radio();
        assert_eq!(app.deferred_spawns.len(), 1);
        let stale_radio = app.deferred_spawns.remove(0);

        // Switch account: radio resets to Idle and catalog_gen advances.
        app.reload_for_account();
        assert!(app.radio.is_idle());

        // Delivering the stale radio callback from before account switch must be ignored.
        stale_radio(&mut app);
        assert!(
            app.radio.is_idle(),
            "stale radio response from previous catalog_gen must not populate new account"
        );
    }

    #[test]
    fn sign_out_invalidates_in_flight_link_epoch_guard() {
        let (mut app, _) = with_drm(FakeDrm::default());
        app.sync = false;
        app.defer_spawns = true;
        let epoch_before = app.settings.account_epoch_guard.load(Ordering::Acquire);
        app.link_drm_account();
        assert_eq!(app.deferred_spawns.len(), 1);
        let stale_link = app.deferred_spawns.remove(0);

        app.sign_out();
        assert_ne!(
            app.settings.account_epoch_guard.load(Ordering::Acquire),
            epoch_before,
            "sign_out must advance shared account_epoch_guard"
        );
        stale_link(&mut app);
        assert_eq!(app.settings.account, AccountUi::SignedOut);
        assert!(!app.settings.creds.signed_in());
    }

    #[test]
    fn signing_out_forgets_what_belongs_to_the_account() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.session_playlists = vec![lyra_core::Playlist {
            id: "p.mine".into(),
            ..Default::default()
        }];
        app.last_hidden_duplicates = Some(vec!["1".into()]);
        app.play_album("album-0", crate::queue::Start::Play);
        assert!(!app.queue.upcoming(1).is_empty());
        app.sign_out();
        assert!(app.now.is_none() && app.queue.upcoming(1).is_empty());
        assert!(app.last_hidden_duplicates.is_none());
        let shown = app.lib_playlists.ready().unwrap();
        assert!(shown.iter().all(|p| p.id != "p.mine"));
    }
}
