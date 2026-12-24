//! Settings card for Last.fm scrobbling: API credential entry, browser authorization,
//! connected status, enable/disable switch, offline queue sync, and re-authorization.

use rune::{El, col, el, row, secret_input, text_input};

use super::settings::{
    card_head_badge, field, maybe_press, settings_card, status_line, status_row, toggle_row,
};
use crate::app::{LastFmStatus, Lyra};
use crate::icons;
use crate::theme::{self, Theme};
use crate::ui::kit::{self, ChildOpt, accent_btn, secondary_btn};

pub const LASTFM_API_ACCOUNT_URL: &str = "https://www.last.fm/api/account/create";

pub(super) fn card(s: &Lyra, w: f32, t: Theme) -> El {
    let base = settings_card("lastfm", t).child(card_head_badge(
        "Last.fm Scrobbling",
        Some(kit::beta_badge("lastfm-beta", t)),
        "Scrobble songs you play in Lyra to your Last.fm profile. Plays queue offline when you lose connection.",
        t,
    ));
    match &s.lastfm.status {
        LastFmStatus::Disconnected => base.child(disconnected_body(s, w, t)),
        LastFmStatus::AwaitingAuth { .. } => base.child(awaiting_auth_body(s, t)),
        LastFmStatus::Connected { username } => connected_body(base, s, username.as_deref(), t),
    }
}

fn disconnected_body(s: &Lyra, w: f32, t: Theme) -> El {
    let busy = s.lastfm.busy;
    let connect = accent_btn(
        "lastfm-connect",
        Some(&icons::LOCK),
        if busy {
            "Connecting…"
        } else {
            "Connect Last.fm"
        },
        t,
    );
    let foot = row()
        .gap(12.0)
        .center_y()
        .w_full()
        .child(match &s.lastfm.error {
            Some(err) => kit::label_wrap(err, theme::SMALL, t.red)
                .key("lastfm-error")
                .role("status")
                .grow(1.0)
                .shrink(),
            None => el().grow(1.0),
        })
        .child(maybe_press(connect, busy, Lyra::lastfm_begin_auth));
    let body = col().key("lastfm-disconnected").gap(12.0).w_full();
    if s.lastfm.api_account.is_some() {
        return body.child(foot);
    }
    let intro = row()
        .w_full()
        .flex_wrap()
        .gap(10.0)
        .center_y()
        .child(
            kit::label_wrap(
                "Enter your Last.fm API key and shared secret. Last.fm only lets Pro subscribers create new keys, but a key you already have works without Pro.",
                theme::SMALL,
                t.text2,
            )
            .grow(1.0)
            .shrink(),
        )
        .child(
            secondary_btn("lastfm-create-key", None, "Get API key", t).on_press(
                |_: &mut Lyra, tx: &mut rune::Tx| {
                    let _ = crate::share::safe_open_url(tx, LASTFM_API_ACCOUNT_URL);
                },
            ),
        );
    let inputs = (if w < 500.0 { col() } else { row() })
        .gap(12.0)
        .w_full()
        .child(field(
            "lastfm-f-key",
            "API Key",
            text_input(&s.lastfm.api_key_input, theme::BODY)
                .key("lastfm-api-key-input")
                .single_line()
                .placeholder("Last.fm API key", t.text3)
                .color(t.text)
                .on_edit(|s: &mut Lyra| &mut s.lastfm.api_key_input),
            t,
        ))
        .child(field(
            "lastfm-f-secret",
            "API Secret",
            secret_input(&s.lastfm.api_secret_input, theme::BODY)
                .key("lastfm-api-secret-input")
                .placeholder("Shared secret", t.text3)
                .color(t.text)
                .on_secret_edit(|s: &mut Lyra| &mut s.lastfm.api_secret_input)
                .on_submit(|s: &mut Lyra, _tx: &mut rune::Tx| s.lastfm_begin_auth()),
            t,
        ));
    body.child(intro).child(inputs).child(foot)
}

fn awaiting_auth_body(s: &Lyra, t: Theme) -> El {
    let busy = s.lastfm.busy;
    let finish = accent_btn(
        "lastfm-finish",
        Some(&icons::CHECK),
        if busy {
            "Completing…"
        } else {
            "Complete Sign-In"
        },
        t,
    );
    let open = secondary_btn("lastfm-open-auth", None, "Open Authorization Page", t)
        .on_press(|s: &mut Lyra, tx: &mut rune::Tx| s.lastfm_open_auth_url(tx));
    let cancel =
        secondary_btn("lastfm-cancel", None, "Cancel", t).on_press(Lyra::lastfm_cancel_auth);
    col()
        .key("lastfm-awaiting")
        .gap(12.0)
        .w_full()
        .child(status_line(
            t.amber,
            "Authorize Lyra in your browser, then click Complete Sign-In.",
            t,
        ))
        .child(kit::label_wrap(
            "If the Last.fm authorization page didn't open automatically, use Open Authorization Page below.",
            theme::SMALL,
            t.text3,
        ))
        .child_opt(s.lastfm.error.as_deref().map(|err| {
            kit::label_wrap(err, theme::SMALL, t.red)
                .key("lastfm-error")
                .role("status")
        }))
        .child(
            row()
                .w_full()
                .flex_wrap()
                .gap(10.0)
                .center_y()
                .child(cancel)
                .child(el().grow(1.0))
                .child(open)
                .child(maybe_press(finish, busy, Lyra::lastfm_finish_auth)),
        )
}

fn connected_body(card: El, s: &Lyra, username: Option<&str>, t: Theme) -> El {
    let account_label = match username.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => format!("Connected as {name}"),
        None => "Connected to Last.fm".to_string(),
    };
    let (dot, msg) = if s.lastfm.session_invalid {
        (t.amber, format!("{account_label} · session expired"))
    } else if !s.lastfm.enabled {
        (t.text3, format!("{account_label} · paused"))
    } else {
        (t.green, account_label)
    };
    let disconnect =
        secondary_btn("lastfm-disconnect", None, "Disconnect", t).on_press(Lyra::lastfm_sign_out);
    let mut card = card.child(status_row(dot, msg, Some(disconnect), t).key("lastfm-connected"));

    if s.lastfm.session_invalid {
        let busy = s.lastfm.busy;
        let reauth = accent_btn(
            "lastfm-reauth",
            None,
            if busy { "Opening…" } else { "Re-authorize" },
            t,
        );
        card = card.child(kit::divider_subtle(t)).child(
            status_row(
                t.amber,
                "Your Last.fm session was rejected. Re-authorize to resume submitting scrobbles.",
                Some(maybe_press(reauth, busy, Lyra::lastfm_reauthorize)),
                t,
            )
            .key("lastfm-session-invalid"),
        );
    }

    if let Some(err) = s.lastfm.error.as_deref() {
        card = card.child(
            kit::label_wrap(err, theme::SMALL, t.red)
                .key("lastfm-error")
                .role("status"),
        );
    }

    card = card.child(kit::divider_subtle(t)).child(toggle_row(
        "lastfm-enabled-switch",
        "Enable scrobbling",
        "Send now-playing updates and scrobble tracks after you listen to half a song or 4 minutes.",
        s.lastfm.enabled,
        t,
        Lyra::lastfm_toggle_enabled,
    ));

    if s.lastfm.queued_count > 0 || s.lastfm.flushing {
        let queue_msg = if s.lastfm.queued_count == 1 {
            "1 scrobble queued offline".to_string()
        } else if s.lastfm.queued_count > 1 {
            format!("{} scrobbles queued offline", s.lastfm.queued_count)
        } else {
            "Syncing offline queue…".to_string()
        };
        let sync_btn = secondary_btn(
            "lastfm-sync-now",
            None,
            if s.lastfm.flushing {
                "Syncing…"
            } else {
                "Sync now"
            },
            t,
        );
        let disabled = s.lastfm.flushing || s.lastfm.session_invalid;
        card = card.child(kit::divider_subtle(t)).child(
            row()
                .key("lastfm-queue-row")
                .role("status")
                .w_full()
                .flex_wrap()
                .gap(10.0)
                .center_y()
                .child(
                    kit::label(queue_msg, theme::SMALL, t.text2)
                        .grow(1.0)
                        .shrink()
                        .wrap(),
                )
                .child(maybe_press(sync_btn, disabled, Lyra::lastfm_flush_now)),
        );
    }

    card
}

#[cfg(test)]
mod tests {
    use rune::{Env, Runtime};

    use crate::app::{LastFmStatus, Lyra, Page, Saved};
    use crate::backend::Backend;

    fn settings_runtime(app: Lyra, size: (f32, f32)) -> Runtime<Lyra> {
        let mut rt = Runtime::new(app, crate::ui::view, size, Env::default());
        rt.frame(0.0);
        rt.frame(0.5);
        rt
    }

    #[test]
    fn lastfm_card_renders_all_states_and_handles_controls() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Settings);
        app.lastfm.api_account = None;

        // Tall viewport so the entire Settings page renders without scrolling in tests.
        let mut rt = settings_runtime(app, (1060.0, 3600.0));

        // 1. Disconnected state
        assert!(rt.find("lastfm").is_some());
        assert!(rt.find("lastfm-disconnected").is_some());
        assert!(rt.find("lastfm-create-key").is_some());
        assert!(rt.find("lastfm-api-key-input").is_some());
        assert!(rt.find("lastfm-api-secret-input").is_some());
        assert!(rt.find("lastfm-connect").is_some());
        assert!(rt.find("lastfm-error").is_none());

        // Clicking Connect with empty inputs shows the validation error banner.
        rt.click("lastfm-connect");
        rt.frame(0.3);
        assert!(rt.state.lastfm.error.is_some());
        assert!(rt.find("lastfm-error").is_some());

        // 2. Awaiting browser approval state
        rt.update(|s, _| {
            s.lastfm.error = None;
            s.lastfm.status = LastFmStatus::AwaitingAuth {
                token: "tok123".into(),
                url: "https://www.last.fm/api/auth/?api_key=abc&token=tok123".into(),
            };
        });
        rt.frame(0.3);
        assert!(rt.find("lastfm-awaiting").is_some());
        assert!(rt.find("lastfm-open-auth").is_some());
        assert!(rt.find("lastfm-finish").is_some());
        assert!(rt.find("lastfm-cancel").is_some());

        // Clicking Cancel returns to Disconnected.
        rt.click("lastfm-cancel");
        rt.frame(0.3);
        assert_eq!(rt.state.lastfm.status, LastFmStatus::Disconnected);
        assert!(rt.find("lastfm-disconnected").is_some());

        // 3. Connected state (with queued scrobbles and invalid session warning)
        rt.update(|s, _| {
            s.lastfm.status = LastFmStatus::Connected {
                username: Some("rj".into()),
            };
            s.lastfm.queued_count = 3;
            s.lastfm.session_invalid = true;
        });
        rt.frame(0.3);
        assert!(rt.find("lastfm-connected").is_some());
        assert!(rt.find("lastfm-enabled-switch").is_some());
        assert!(rt.find("lastfm-queue-row").is_some());
        assert!(rt.find("lastfm-sync-now").is_some());
        assert!(rt.find("lastfm-session-invalid").is_some());
        assert!(rt.find("lastfm-reauth").is_some());
        assert!(rt.find("lastfm-disconnect").is_some());

        // Toggling the scrobble switch updates state cleanly.
        assert!(rt.state.lastfm.enabled);
        rt.click("lastfm-enabled-switch");
        rt.frame(0.3);
        assert!(!rt.state.lastfm.enabled);

        // Clearing queued_count and session_invalid hides those conditional rows.
        rt.update(|s, _| {
            s.lastfm.queued_count = 0;
            s.lastfm.session_invalid = false;
        });
        rt.frame(0.3);
        assert!(rt.find("lastfm-queue-row").is_none());
        assert!(rt.find("lastfm-session-invalid").is_none());

        // Clicking Disconnect returns cleanly to Disconnected.
        rt.click("lastfm-disconnect");
        rt.frame(0.3);
        assert_eq!(rt.state.lastfm.status, LastFmStatus::Disconnected);
        assert!(rt.find("lastfm-disconnected").is_some());
    }

    #[test]
    fn lastfm_connects_without_a_key_when_lyra_has_its_own() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Settings);
        app.lastfm.api_account = Some(lyra_scrobble::ScrobbleConfig {
            api_key: "key".into(),
            api_secret: "secret".into(),
        });
        let mut rt = settings_runtime(app, (1060.0, 3600.0));
        assert!(rt.find("lastfm-connect").is_some());
        assert!(rt.find("lastfm-create-key").is_none());
        assert!(rt.find("lastfm-api-key-input").is_none());
        assert!(rt.find("lastfm-api-secret-input").is_none());

        rt.click("lastfm-connect");
        rt.frame(0.3);
        assert_eq!(rt.state.lastfm.error, None);
    }

    #[test]
    fn lastfm_card_lays_out_cleanly_at_narrow_width() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Settings);
        app.lastfm.api_account = None;
        let mut rt = settings_runtime(app, (560.0, 2800.0));
        assert!(rt.find("lastfm-disconnected").is_some());
        assert!(rt.find("lastfm-api-key-input").is_some());
        assert!(rt.find("lastfm-api-secret-input").is_some());

        rt.update(|s, _| {
            s.lastfm.status = LastFmStatus::Connected { username: None };
            s.lastfm.queued_count = 1;
        });
        rt.frame(0.3);
        assert!(rt.find("lastfm-connected").is_some());
        assert!(rt.find("lastfm-queue-row").is_some());
    }
}
