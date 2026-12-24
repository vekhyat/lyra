//! Last.fm scrobbling state, browser auth flow, now-playing updates, and offline queue flushing.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use lyra_core::{PlayerState, Track};
use lyra_scrobble::{ScrobbleConfig, ScrobbleError, Scrobbler};
use rune::{SecretInput, TextEdit, Tx};

use super::Lyra;
use crate::scrobble_store::{self, LastFmCredentials};

/// Current Last.fm connection step shown in Settings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LastFmStatus {
    #[default]
    Disconnected,
    AwaitingAuth {
        token: String,
        url: String,
    },
    Connected {
        username: Option<String>,
    },
}

/// Lyra's own Last.fm API account, which release builds get from the environment. Without it
/// (a build from source) people enter their own.
fn lyra_api_account() -> Option<ScrobbleConfig> {
    let set = |v: Option<&str>| v.filter(|v| !v.is_empty()).map(str::to_owned);
    Some(ScrobbleConfig {
        api_key: set(option_env!("LYRA_LASTFM_API_KEY"))?,
        api_secret: set(option_env!("LYRA_LASTFM_API_SECRET"))?,
    })
}

/// Encapsulated Last.fm scrobbling state held by [`Lyra`].
pub struct LastFmState {
    pub scrobbler: Option<Scrobbler>,
    pub status: LastFmStatus,
    /// The API account to connect with. None asks for one in Settings.
    pub api_account: Option<ScrobbleConfig>,
    pub api_key_input: TextEdit,
    pub api_secret_input: SecretInput,
    pub busy: bool,
    pub flushing: bool,
    pub error: Option<String>,
    pub queued_count: usize,
    pub session_invalid: bool,
    pub enabled: bool,
    /// Bumped on auth transitions so stale worker callbacks and disk writes are ignored.
    auth_seq: u64,
    /// Shared atomic mirror of `auth_seq` checked right before persisting credentials off-thread.
    auth_epoch: Arc<AtomicU64>,
    /// Count of currently running flush workers so sign-out cannot prematurely clear `flushing`.
    active_flushes: usize,
    /// Queues one follow-up flush if new scrobbles arrive while a flush is already running.
    flush_again: bool,
    /// Handle created during `begin_auth` before `finish_auth` succeeds.
    pending_scrobbler: Option<Scrobbler>,
    /// Previous `Connected` username when re-authorizing an expired session, so Cancel restores it.
    reauth_return: Option<Option<String>>,
}

impl LastFmState {
    pub fn new(enabled: bool) -> Self {
        Self {
            scrobbler: None,
            status: LastFmStatus::Disconnected,
            api_account: lyra_api_account(),
            api_key_input: TextEdit::new(""),
            api_secret_input: SecretInput::empty().single_line(),
            busy: false,
            flushing: false,
            error: None,
            queued_count: 0,
            session_invalid: false,
            enabled,
            auth_seq: 0,
            auth_epoch: Arc::new(AtomicU64::new(0)),
            active_flushes: 0,
            flush_again: false,
            pending_scrobbler: None,
            reauth_return: None,
        }
    }

    fn bump_auth_seq(&mut self) -> u64 {
        self.auth_seq = self.auth_seq.wrapping_add(1);
        self.auth_epoch.store(self.auth_seq, Ordering::Release);
        self.auth_seq
    }

    /// True when Last.fm scrobbling is signed in and enabled by the user.
    pub fn is_active(&self) -> bool {
        self.enabled && self.scrobbler.as_ref().is_some_and(Scrobbler::is_signed_in)
    }

    /// Refreshes UI counters from the underlying [`Scrobbler`].
    pub fn refresh_from_scrobbler(&mut self) {
        if let Some(scrobbler) = &self.scrobbler {
            self.queued_count = scrobbler.queued_count();
            self.session_invalid = scrobbler.session_invalid();
        } else {
            self.queued_count = 0;
            self.session_invalid = false;
        }
    }
}

impl Lyra {
    /// Restores saved Last.fm credentials off the UI thread at launch.
    pub(super) fn boot_scrobble(&mut self) {
        if self.sync || self.be.mock {
            return;
        }
        let seq = self.lastfm.auth_seq;
        self.spawn(
            "lastfm restore",
            |_| scrobble_store::load(),
            move |s, stored| {
                if s.lastfm.auth_seq != seq {
                    return false;
                }
                let Some(creds) = stored.filter(LastFmCredentials::is_complete) else {
                    return false;
                };
                let scrobbler = Scrobbler::new(creds.config(), Some(creds.session_key));
                s.lastfm.scrobbler = Some(scrobbler);
                s.lastfm.status = LastFmStatus::Connected {
                    username: creds.username,
                };
                s.lastfm.refresh_from_scrobbler();
                if s.lastfm.is_active() {
                    if s.lastfm.queued_count > 0 {
                        s.lastfm_flush(false);
                    }
                    if s.status.state == PlayerState::Playing
                        && let Some(track) = s.now.clone()
                    {
                        s.lastfm_now_playing(&track);
                    }
                }
                true
            },
        );
    }

    /// Step 1 of Last.fm auth: validates API key & secret, requests a token on a background
    /// thread, opens the HTTPS authorization URL in the user's browser, and enters step 2.
    pub fn lastfm_begin_auth(&mut self) {
        if self.lastfm.busy {
            return;
        }
        if self.offline_mode {
            self.lastfm.error = Some("Turn off Offline Mode to connect to Last.fm.".into());
            return;
        }
        let cfg = match self.lastfm.api_account.clone() {
            Some(cfg) => cfg,
            None => ScrobbleConfig {
                api_key: self.lastfm.api_key_input.text.trim().to_string(),
                api_secret: self
                    .lastfm
                    .api_secret_input
                    .expose_secret(|secret| secret.trim().to_string()),
            },
        };
        if cfg.api_key.is_empty() || cfg.api_secret.is_empty() {
            self.lastfm.error = Some("Enter your Last.fm API key and API secret.".into());
            return;
        }
        let scrobbler = Scrobbler::new(cfg, None);
        self.start_lastfm_auth(scrobbler, None);
    }

    /// Re-authorizes an existing Last.fm connection whose session key was rejected (error 9).
    pub fn lastfm_reauthorize(&mut self) {
        if self.lastfm.busy {
            return;
        }
        if self.offline_mode {
            self.lastfm.error = Some("Turn off Offline Mode to connect to Last.fm.".into());
            return;
        }
        let Some(scrobbler) = self.lastfm.scrobbler.clone() else {
            self.lastfm.status = LastFmStatus::Disconnected;
            self.lastfm.session_invalid = false;
            return;
        };
        let prev_user = match &self.lastfm.status {
            LastFmStatus::Connected { username } => Some(username.clone()),
            _ => None,
        };
        self.start_lastfm_auth(scrobbler, prev_user);
    }

    fn start_lastfm_auth(&mut self, scrobbler: Scrobbler, reauth_return: Option<Option<String>>) {
        let seq = self.lastfm.bump_auth_seq();
        self.lastfm.error = None;
        self.lastfm.pending_scrobbler = Some(scrobbler.clone());
        self.lastfm.reauth_return = reauth_return;
        let Some(handle) = self.handle.clone() else {
            return;
        };
        self.lastfm.busy = true;
        if let Err(err) = rune::task::spawn("lastfm auth", move || {
            let res = scrobbler.begin_auth();
            handle.update_if(move |s, tx| s.apply_begin_auth(seq, res, Some(tx)));
        }) {
            log::warn!("couldn't start Last.fm auth task: {err}");
            self.lastfm.busy = false;
            self.lastfm.error = Some("Couldn't start Last.fm sign-in.".into());
        }
    }

    fn apply_begin_auth(
        &mut self,
        seq: u64,
        res: Result<(String, String), ScrobbleError>,
        tx: Option<&mut Tx>,
    ) -> bool {
        if seq != self.lastfm.auth_seq {
            return false;
        }
        self.lastfm.busy = false;
        match res {
            Ok((url, token)) => {
                if crate::share::validate_external_url(&url).is_err() {
                    self.lastfm.error =
                        Some("Last.fm returned an unexpected authorization URL.".into());
                    return true;
                }
                if let Some(tx) = tx {
                    let _ = crate::share::safe_open_url(tx, &url);
                }
                self.lastfm.status = LastFmStatus::AwaitingAuth { token, url };
                self.lastfm.error = None;
            }
            Err(err) => {
                self.lastfm.error = Some(friendly_error(&err));
            }
        }
        true
    }

    /// Re-opens the pending Last.fm browser authorization URL if it is HTTPS.
    pub fn lastfm_open_auth_url(&self, tx: &mut Tx) {
        if let LastFmStatus::AwaitingAuth { url, .. } = &self.lastfm.status {
            let _ = crate::share::safe_open_url(tx, url);
        }
    }

    /// Step 2 of Last.fm auth: exchanges the approved token for a session key on a worker thread,
    /// persists credentials via [`scrobble_store`], and flushes any queued offline scrobbles.
    pub fn lastfm_finish_auth(&mut self) {
        if self.lastfm.busy {
            return;
        }
        if self.offline_mode {
            self.lastfm.error = Some("Turn off Offline Mode to connect to Last.fm.".into());
            return;
        }
        let LastFmStatus::AwaitingAuth { token, .. } = &self.lastfm.status else {
            return;
        };
        let token = token.clone();
        let Some(scrobbler) = self
            .lastfm
            .pending_scrobbler
            .clone()
            .or_else(|| self.lastfm.scrobbler.clone())
        else {
            self.lastfm.status = LastFmStatus::Disconnected;
            return;
        };
        let seq = self.lastfm.bump_auth_seq();
        let epoch_guard = Arc::clone(&self.lastfm.auth_epoch);
        self.lastfm.error = None;
        let persist = !self.be.mock;
        let Some(handle) = self.handle.clone() else {
            return;
        };
        self.lastfm.busy = true;
        if let Err(err) = rune::task::spawn("lastfm finish auth", move || {
            let outcome = scrobbler.finish_auth(&token).map(|session| {
                let cfg = scrobbler.config();
                let creds = LastFmCredentials {
                    api_key: cfg.api_key.clone(),
                    api_secret: cfg.api_secret.clone(),
                    session_key: session.key,
                    username: session.username.clone(),
                };
                // Check epoch BEFORE persisting credentials so cancel / sign-out cannot
                // be undone by an in-flight completion!
                let save_err = if persist && epoch_guard.load(Ordering::Acquire) == seq {
                    scrobble_store::save(&creds).err()
                } else {
                    None
                };
                (scrobbler, session.username, save_err)
            });
            handle.update_if(move |s, _| s.apply_finish_auth(seq, outcome));
        }) {
            log::warn!("couldn't start Last.fm session task: {err}");
            self.lastfm.busy = false;
            self.lastfm.error = Some("Couldn't complete Last.fm sign-in.".into());
        }
    }

    fn apply_finish_auth(
        &mut self,
        seq: u64,
        res: Result<(Scrobbler, Option<String>, Option<String>), ScrobbleError>,
    ) -> bool {
        if seq != self.lastfm.auth_seq {
            return false;
        }
        self.lastfm.busy = false;
        match res {
            Ok((scrobbler, username, save_err)) => {
                let fallback_user = self.lastfm.reauth_return.take().flatten();
                self.lastfm.pending_scrobbler = None;
                self.lastfm.scrobbler = Some(scrobbler);
                self.lastfm.status = LastFmStatus::Connected {
                    username: username.or(fallback_user),
                };
                self.lastfm.api_key_input = TextEdit::new("");
                self.lastfm.api_secret_input = SecretInput::empty().single_line();
                self.lastfm.error = None;
                self.lastfm.refresh_from_scrobbler();
                if let Some(err) = save_err {
                    log::warn!("lastfm credential save failed: {err}");
                    self.show_error_toast("Connected to Last.fm, but couldn't save credentials.");
                } else {
                    self.show_toast("Connected to Last.fm");
                }
                if self.lastfm.is_active() {
                    if self.lastfm.queued_count > 0 {
                        self.lastfm_flush(true);
                    }
                    if self.status.state == PlayerState::Playing
                        && let Some(track) = self.now.clone()
                    {
                        self.lastfm_now_playing(&track);
                    }
                }
            }
            Err(err) => {
                self.lastfm.error = Some(friendly_error(&err));
            }
        }
        true
    }

    /// Aborts a pending browser authorization flow and returns to the previous state.
    pub fn lastfm_cancel_auth(&mut self) {
        self.lastfm.bump_auth_seq();
        self.lastfm.busy = false;
        self.lastfm.error = None;
        self.lastfm.pending_scrobbler = None;
        if let Some(username) = self.lastfm.reauth_return.take()
            && self
                .lastfm
                .scrobbler
                .as_ref()
                .is_some_and(Scrobbler::is_signed_in)
        {
            self.lastfm.status = LastFmStatus::Connected { username };
        } else {
            self.lastfm.status = LastFmStatus::Disconnected;
        }
    }

    /// Disconnects Last.fm, clearing the active session and removing saved credentials.
    pub fn lastfm_sign_out(&mut self) {
        self.lastfm.bump_auth_seq();
        if let Some(scrobbler) = self.lastfm.scrobbler.take() {
            scrobbler.sign_out();
        }
        self.lastfm.pending_scrobbler = None;
        self.lastfm.reauth_return = None;
        self.lastfm.status = LastFmStatus::Disconnected;
        self.lastfm.busy = false;
        // Never prematurely clear `flushing` while an active flush worker is still running;
        // the worker completion callback clears it once the queue file is no longer in use.
        self.lastfm.flushing = self.lastfm.active_flushes > 0;
        self.lastfm.flush_again = false;
        self.lastfm.error = None;
        self.lastfm.queued_count = 0;
        self.lastfm.session_invalid = false;
        self.lastfm.api_key_input = TextEdit::new("");
        self.lastfm.api_secret_input = SecretInput::empty().single_line();
        if !self.sync && !self.be.mock {
            self.spawn("lastfm sign-out", |_| scrobble_store::clear(), |_, _| false);
        }
    }

    /// Enables or pauses scrobbling while keeping the Last.fm account connected.
    pub fn lastfm_toggle_enabled(&mut self) {
        self.lastfm.enabled = !self.lastfm.enabled;
        self.save_soon();
        if self.lastfm.is_active() {
            self.lastfm.refresh_from_scrobbler();
            if self.lastfm.queued_count > 0 {
                self.lastfm_flush(false);
            }
            if self.status.state == PlayerState::Playing
                && let Some(track) = self.now.clone()
            {
                self.lastfm_now_playing(&track);
            }
        }
    }

    /// Explicitly flushes queued offline scrobbles now (bypassing retry backoff).
    pub fn lastfm_flush_now(&mut self) {
        self.lastfm_flush(true);
    }

    /// Submits queued scrobbles on a background worker, coalescing overlapping requests so
    /// duplicate concurrent flush workers are never spawned.
    pub(super) fn lastfm_flush(&mut self, immediate: bool) {
        if self.offline_mode || !self.lastfm.is_active() || self.lastfm.session_invalid {
            return;
        }
        if self.sync {
            self.lastfm.refresh_from_scrobbler();
            return;
        }
        if self.lastfm.flushing || self.lastfm.active_flushes > 0 {
            self.lastfm.flush_again = true;
            return;
        }
        let Some(scrobbler) = self.lastfm.scrobbler.clone() else {
            return;
        };
        let Some(handle) = self.handle.clone() else {
            return;
        };
        let seq = self.lastfm.auth_seq;
        self.lastfm.active_flushes += 1;
        self.lastfm.flushing = true;
        self.lastfm.flush_again = false;
        if let Err(err) = rune::task::spawn("lastfm flush", move || {
            if immediate {
                scrobbler.flush_now();
            } else {
                scrobbler.flush();
            }
            handle.update_if(move |s, _| {
                s.lastfm.active_flushes = s.lastfm.active_flushes.saturating_sub(1);
                s.lastfm.flushing = s.lastfm.active_flushes > 0;
                if s.lastfm.auth_seq != seq {
                    if !s.lastfm.flushing
                        && s.lastfm.flush_again
                        && !s.offline_mode
                        && s.lastfm.is_active()
                        && !s.lastfm.session_invalid
                    {
                        s.lastfm_flush(false);
                    }
                    return false;
                }
                s.lastfm.refresh_from_scrobbler();
                if !s.lastfm.flushing
                    && s.lastfm.flush_again
                    && !s.offline_mode
                    && s.lastfm.queued_count > 0
                    && !s.lastfm.session_invalid
                    && s.lastfm.is_active()
                {
                    s.lastfm_flush(false);
                } else if !s.lastfm.flushing {
                    s.lastfm.flush_again = false;
                }
                true
            });
        }) {
            log::warn!("couldn't start Last.fm flush task: {err}");
            self.lastfm.active_flushes = self.lastfm.active_flushes.saturating_sub(1);
            self.lastfm.flushing = self.lastfm.active_flushes > 0;
        }
    }

    /// Sends an ephemeral Now Playing update when Last.fm scrobbling is signed in and enabled.
    pub(super) fn lastfm_now_playing(&self, track: &Track) {
        if self.sync || self.offline_mode || !self.lastfm.is_active() {
            return;
        }
        if let Some(scrobbler) = &self.lastfm.scrobbler {
            scrobbler.now_playing(track);
        }
    }
}

fn friendly_error(err: &ScrobbleError) -> String {
    match err {
        ScrobbleError::InvalidSession => {
            "Your Last.fm session expired. Please authorize again.".into()
        }
        ScrobbleError::RateLimited => {
            "Last.fm rate limit reached. Try again in a moment.".into()
        }
        ScrobbleError::Network(_) => {
            "Couldn't reach Last.fm. Check your internet connection and try again.".into()
        }
        ScrobbleError::Api { code: 14, .. } => {
            "Authorization hasn't been approved yet. Allow Lyra in your browser first, then click Complete Sign-In.".into()
        }
        ScrobbleError::Api { code: 10, .. } => "Invalid Last.fm API key.".into(),
        ScrobbleError::Api { code: 13, .. } => {
            "Invalid Last.fm API secret. Check your shared secret and try again.".into()
        }
        ScrobbleError::Api { code: 4, .. } => {
            "Last.fm authentication failed. Check your API key and secret.".into()
        }
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use lyra_core::play::{PlayEvent, PlaySink, PlayTracker};
    use lyra_core::{PlayerState, PlayerStatus, Track};

    use super::*;
    use crate::app::Saved;
    use crate::backend::Backend;

    fn test_app() -> Lyra {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app
    }

    fn test_scrobbler(dir: &tempfile::TempDir, session: Option<&str>) -> Scrobbler {
        Scrobbler::with_queue_path(
            ScrobbleConfig {
                api_key: "test-key".into(),
                api_secret: "test-secret".into(),
            },
            session.map(str::to_string),
            dir.path().join("scrobble-queue.json"),
        )
    }

    fn sample_track(id: &str, duration_ms: u64) -> Track {
        Track {
            id: id.into(),
            title: format!("Song {id}"),
            artist: "Artist".into(),
            album: "Album".into(),
            duration_ms,
            track_number: Some(1),
            ..Track::default()
        }
    }

    fn playing_at(pos_ms: u64, dur_ms: u64) -> PlayerStatus {
        PlayerStatus {
            state: PlayerState::Playing,
            position: Duration::from_millis(pos_ms),
            duration: Duration::from_millis(dur_ms),
            ..PlayerStatus::default()
        }
    }

    #[derive(Default)]
    struct RecordingSink {
        events: Vec<PlayEvent>,
    }

    impl PlaySink for RecordingSink {
        fn on_play_events(
            &mut self,
            _track: &Track,
            _status: &PlayerStatus,
            _at_ms: u64,
            events: &[PlayEvent],
        ) {
            self.events.extend_from_slice(events);
        }
    }

    #[test]
    fn play_tracker_scrobbles_when_listening_history_is_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app();
        app.listening_history = false;
        app.lastfm.enabled = true;
        app.lastfm.scrobbler = Some(test_scrobbler(&dir, Some("session-key")));
        app.lastfm.status = LastFmStatus::Connected {
            username: Some("rj".into()),
        };

        let track = sample_track("s1", 180_000);
        app.now = Some(track.clone());

        let base = Instant::now();
        let unix_base = 1_700_000_000_000_u64;
        assert!(!app.wants_history_sink());
        app.tick_play_sinks_at(&playing_at(0, 180_000), base, unix_base);
        app.tick_play_sinks_at(
            &playing_at(89_000, 180_000),
            base + Duration::from_secs(89),
            unix_base + 89_000,
        );
        assert_eq!(app.lastfm.queued_count, 0);

        let changed = app.tick_play_sinks_at(
            &playing_at(90_000, 180_000),
            base + Duration::from_secs(90),
            unix_base + 90_000,
        );
        assert!(changed);
        assert_eq!(app.lastfm.queued_count, 1);
        assert_eq!(app.lastfm.scrobbler.as_ref().unwrap().queued_count(), 1);
    }

    #[test]
    fn play_tracker_skips_apple_history_when_disabled_and_respects_scrobble_toggle() {
        let dir = tempfile::tempdir().unwrap();
        let track = sample_track("s2", 180_000);
        let base = Instant::now();
        let unix_base = 1_700_000_000_000_u64;

        // listening_history == false, scrobble == true:
        // Scrobbler gets ScrobbleDue, Apple history sink receives nothing.
        let mut tracker = PlayTracker::default();
        let mut apple_sink = RecordingSink::default();
        let mut scrobbler = test_scrobbler(&dir, Some("session-key"));
        for sec in [0_u64, 30, 90] {
            let status = playing_at(sec * 1_000, 180_000);
            crate::app::playback::dispatch_play_sinks(
                &mut tracker,
                &track,
                &status,
                Some((base + Duration::from_secs(sec), unix_base + sec * 1_000)),
                None,
                Some(&mut scrobbler),
            );
        }
        assert!(
            apple_sink.events.is_empty(),
            "Apple history sink must not receive events when listening_history is false"
        );
        assert_eq!(scrobbler.queued_count(), 1);

        // listening_history == true, scrobble == false:
        // Apple history receives Start + HistoryDue, Scrobbler queues nothing new.
        let mut tracker = PlayTracker::default();
        for sec in [0_u64, 30, 90] {
            let status = playing_at(sec * 1_000, 180_000);
            crate::app::playback::dispatch_play_sinks(
                &mut tracker,
                &track,
                &status,
                Some((
                    base + Duration::from_secs(sec),
                    unix_base + 500_000 + sec * 1_000,
                )),
                Some(&mut apple_sink),
                None,
            );
        }
        assert!(
            apple_sink
                .events
                .iter()
                .any(|e| matches!(e, PlayEvent::HistoryDue))
        );
        assert_eq!(
            scrobbler.queued_count(),
            1,
            "disabled scrobbler must not queue additional plays"
        );

        // Both enabled: shared PlayTracker drives both sinks in a single pass.
        let mut tracker = PlayTracker::default();
        let mut apple_both = RecordingSink::default();
        for sec in [0_u64, 30, 90] {
            let status = playing_at(sec * 1_000, 180_000);
            crate::app::playback::dispatch_play_sinks(
                &mut tracker,
                &track,
                &status,
                Some((
                    base + Duration::from_secs(sec),
                    unix_base + 900_000 + sec * 1_000,
                )),
                Some(&mut apple_both),
                Some(&mut scrobbler),
            );
        }
        assert!(
            apple_both
                .events
                .iter()
                .any(|e| matches!(e, PlayEvent::HistoryDue))
        );
        assert_eq!(scrobbler.queued_count(), 2);
    }

    #[test]
    fn disabled_lastfm_does_not_queue_scrobbles_on_app() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app();
        app.listening_history = false;
        app.lastfm.enabled = false;
        app.lastfm.scrobbler = Some(test_scrobbler(&dir, Some("session-key")));
        app.lastfm.status = LastFmStatus::Connected {
            username: Some("rj".into()),
        };
        app.now = Some(sample_track("s3", 180_000));

        let base = Instant::now();
        let unix_base = 1_700_000_000_000_u64;
        app.tick_play_sinks_at(&playing_at(0, 180_000), base, unix_base);
        app.tick_play_sinks_at(
            &playing_at(90_000, 180_000),
            base + Duration::from_secs(90),
            unix_base + 90_000,
        );
        assert_eq!(app.lastfm.queued_count, 0);
        assert_eq!(app.lastfm.scrobbler.as_ref().unwrap().queued_count(), 0);
    }

    #[test]
    fn auth_state_machine_validates_inputs_urls_and_transitions() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app();

        // Empty inputs produce an error instead of starting auth.
        app.lastfm_begin_auth();
        assert!(app.lastfm.error.is_some());
        assert_eq!(app.lastfm.status, LastFmStatus::Disconnected);

        // Non-HTTPS auth URLs are rejected.
        app.lastfm.api_key_input = TextEdit::new("my-key");
        app.lastfm.api_secret_input = SecretInput::new("my-secret").single_line();
        app.lastfm.auth_seq = 1;
        app.apply_begin_auth(
            1,
            Ok(("http://insecure.example/auth".into(), "tok".into())),
            None,
        );
        assert_eq!(app.lastfm.status, LastFmStatus::Disconnected);
        assert!(app.lastfm.error.is_some());

        // Valid HTTPS URL advances to AwaitingAuth.
        app.apply_begin_auth(
            1,
            Ok((
                "https://www.last.fm/api/auth/?api_key=my-key&token=tok".into(),
                "tok".into(),
            )),
            None,
        );
        assert!(matches!(
            app.lastfm.status,
            LastFmStatus::AwaitingAuth { ref token, .. } if token == "tok"
        ));
        assert!(app.lastfm.error.is_none());

        // Finish auth transitions to Connected and clears sensitive input fields.
        let scrobbler = test_scrobbler(&dir, Some("session-123"));
        app.apply_finish_auth(1, Ok((scrobbler, Some("rj".into()), None)));
        assert_eq!(
            app.lastfm.status,
            LastFmStatus::Connected {
                username: Some("rj".into())
            }
        );
        assert!(app.lastfm.api_key_input.text.is_empty());
        assert!(app.lastfm.api_secret_input.is_empty());
        assert!(app.lastfm.is_active());

        // Re-auth cancel returns to Connected with the existing username.
        app.lastfm_reauthorize();
        let seq = app.lastfm.auth_seq;
        app.apply_begin_auth(
            seq,
            Ok((
                "https://www.last.fm/api/auth/?token=reauth".into(),
                "reauth".into(),
            )),
            None,
        );
        assert!(matches!(
            app.lastfm.status,
            LastFmStatus::AwaitingAuth { .. }
        ));
        app.lastfm_cancel_auth();
        assert_eq!(
            app.lastfm.status,
            LastFmStatus::Connected {
                username: Some("rj".into())
            }
        );

        // Toggle enabled and sign out.
        app.lastfm_toggle_enabled();
        assert!(!app.lastfm.enabled);
        assert!(!app.lastfm.is_active());

        app.lastfm_sign_out();
        assert_eq!(app.lastfm.status, LastFmStatus::Disconnected);
        assert!(app.lastfm.scrobbler.is_none());
        assert_eq!(app.lastfm.queued_count, 0);
        assert!(!app.lastfm.session_invalid);
    }

    #[test]
    fn sign_out_preserves_flushing_while_worker_active_and_cancel_bumps_auth_epoch() {
        let mut app = test_app();
        app.lastfm.active_flushes = 1;
        app.lastfm.flushing = true;
        let epoch_before = app.lastfm.auth_epoch.load(Ordering::Acquire);

        app.lastfm_sign_out();
        assert!(
            app.lastfm.flushing,
            "sign-out must not prematurely clear flushing while a worker is still active"
        );
        assert_ne!(
            app.lastfm.auth_epoch.load(Ordering::Acquire),
            epoch_before,
            "sign-out must bump shared auth_epoch before stale worker writes"
        );

        let epoch_before_cancel = app.lastfm.auth_epoch.load(Ordering::Acquire);
        app.lastfm_cancel_auth();
        assert_ne!(
            app.lastfm.auth_epoch.load(Ordering::Acquire),
            epoch_before_cancel,
            "cancel_auth must bump shared auth_epoch so stale completion never persists creds"
        );
    }
}
