//! Settings page: Apple Music account, audio quality, playback, appearance, and desktop integration.

use lyra_core::QualityPref;
use rune::{Color, El, col, el, row, secret_input, text, text_input};

use super::pages::page_header;
use crate::app::{AccountUi, Appearance, DrmUi, Load, Lyra, UpdateUi};
use crate::icons;
use crate::theme::{self, Theme};
use crate::ui::kit::{self, accent_btn, rise, secondary_btn};

// ── Settings ─────────────────────────────────────────────────────────────────

/// `own_frame`: Rune drew its own frame for this window (`ui::view`).
pub(super) fn page(s: &Lyra, w: f32, own_frame: bool, t: Theme) -> El {
    col()
        .key("settings")
        .w_full()
        .max_w(740.0)
        .gap(16.0)
        .child(page_header("Settings", None, t))
        .child(rise(account_card(s, w, t), 0))
        .child(rise(quality_card(s, t), 1))
        .child(rise(super::sound::playback_card(s, t), 2))
        .child(rise(appearance_card(s, t), 3))
        .child(rise(desktop_card(s, own_frame, t), 4))
        .child(rise(update_card(s, t), 5))
}

/// Software Update: the running version, the latest release, and installing it in place.
fn update_card(s: &Lyra, t: Theme) -> El {
    let version = crate::update::CURRENT;
    let mut c = kit::surface_card("update", t).child(card_head(
        "Software update",
        &format!("You're running Lyra {version}."),
        t,
    ));
    let line = |dot: Color, msg: String| {
        row()
            .gap(12.0)
            .center_y()
            .grow(1.0)
            .shrink()
            .min_w(0.0)
            .child(status_dot(dot))
            .child(
                text(msg)
                    .font(theme::BODY)
                    .color(t.text2)
                    .grow(1.0)
                    .shrink()
                    .wrap(),
            )
    };
    let check = || {
        secondary_btn("update-check", None, "Check now", t)
            .on_press(|s: &mut Lyra| s.check_for_updates())
    };
    let notes = |page: String| {
        secondary_btn("update-notes", None, "What's new", t).on_press(
            move |_: &mut Lyra, tx: &mut rune::Tx| {
                let _ = tx.open_url(&page);
            },
        )
    };
    let status = row()
        .key("update-status")
        .role("status")
        .w_full()
        .min_h(36.0)
        .flex_wrap()
        .gap(10.0)
        .center_y();
    let status = match &s.update.ui {
        UpdateUi::Idle => status
            .child(line(t.text3, "Check whether a newer Lyra is out.".into()))
            .child(check()),
        UpdateUi::Checking => status.child(line(t.amber, "Checking for updates…".into())),
        UpdateUi::UpToDate => status
            .child(line(t.green, "Lyra is up to date.".into()))
            .child(check()),
        UpdateUi::Available(r) => {
            let row = status
                .child(line(t.accent, format!("Lyra {} is available.", r.version)))
                .child(notes(r.page.clone()));
            if s.update.install.can_update() {
                row.child(
                    accent_btn("update-install", None, "Update", t)
                        .on_press(|s: &mut Lyra| s.install_update()),
                )
            } else {
                let page = r.page.clone();
                row.child(accent_btn("update-download", None, "Download", t).on_press(
                    move |_: &mut Lyra, tx: &mut rune::Tx| {
                        let _ = tx.open_url(&page);
                    },
                ))
            }
        }
        UpdateUi::Installing(r, progress) => {
            let msg = match progress.fraction() {
                Some(f) if f >= 1.0 => format!("Installing Lyra {}…", r.version),
                Some(f) => format!("Downloading Lyra {}… {:.0}%", r.version, f * 100.0),
                None => format!("Downloading Lyra {}…", r.version),
            };
            status.child(line(t.amber, msg))
        }
        UpdateUi::Ready(r) => status
            .child(line(
                t.green,
                format!(
                    "Lyra {} is installed. Restart to start using it.",
                    r.version
                ),
            ))
            .child(
                accent_btn("update-restart", None, "Restart Lyra", t)
                    .on_press(|s: &mut Lyra, tx: &mut rune::Tx| s.restart_for_update(tx)),
            ),
        UpdateUi::Failed(msg) => status.child(line(t.red, msg.clone())).child(
            secondary_btn("update-retry", None, "Try again", t)
                .on_press(|s: &mut Lyra| s.check_for_updates()),
        ),
    };
    c = c.child(status);
    if matches!(s.update.ui, UpdateUi::Available(_)) && !s.update.install.can_update() {
        c = c.child(
            text("This copy of Lyra can't replace itself (it was built from source, installed by a package manager, or lives in a folder Lyra can't write to). Download the new release, or update it the way you installed it.")
                .font(theme::SMALL)
                .color(t.text3)
                .w_full()
                .wrap(),
        );
    }
    c.child(el().w_full().h(t.hair).fill(t.sep_subtle))
        .child(toggle_row(
            "update-auto-switch",
            "Check for updates automatically",
            "Lyra asks GitHub for the latest release when it opens and twice a day. Nothing about you or your library is sent.",
            s.auto_update_check,
            t,
            |s| s.toggle_auto_update_check(),
        ))
}

pub(super) fn card_head(title: &str, body: &str, t: Theme) -> El {
    col()
        .gap(3.0)
        .w_full()
        .child(text(title).font(theme::H3).color(t.text))
        .child(text(body).font(theme::SMALL).color(t.text2).w_full().wrap())
}

fn appearance_card(s: &Lyra, t: Theme) -> El {
    let options = [
        (Appearance::System, "System"),
        (Appearance::Light, "Light"),
        (Appearance::Dark, "Dark"),
    ];
    let (seg_w, seg_h, pad) = (210.0, 28.0, 2.0);
    let each = (seg_w - pad * 2.0) / 3.0;
    let idx = options
        .iter()
        .position(|(a, _)| *a == s.appearance)
        .unwrap_or(2);
    let mut segs = row().key("appearance-segs");
    for (i, (a, label)) in options.into_iter().enumerate() {
        let on = i == idx;
        segs = segs.child(
            el().key(format!("theme-{label}"))
                .size(each, seg_h - pad * 2.0)
                .center()
                .radius(5.0)
                .hover(if on { Color::TRANSPARENT } else { t.hover })
                .role("segment")
                .label(label)
                .checked(on)
                .focusable(true)
                .on_press(move |s: &mut Lyra, tx: &mut rune::Tx| {
                    s.appearance = a;
                    tx.set_color_scheme(a.to_color_scheme());
                    tx.color_motion(theme::SNAP);
                    s.save_soon();
                })
                .child(
                    text(label)
                        .font(if on {
                            theme::SMALL_STRONG
                        } else {
                            theme::SMALL
                        })
                        .color(if on { t.text } else { t.text2 }),
                ),
        );
    }
    let segmented = el()
        .key("appearance-segmented")
        .role("segmented")
        .size(seg_w, seg_h)
        .padding(pad)
        .radius(7.0)
        .fill(t.surface_alt)
        .border(t.hair, t.sep)
        .motion(theme::SNAP)
        .child(
            el().key("seg-indicator")
                .size(each, seg_h - pad * 2.0)
                .absolute(pad + idx as f32 * each, pad)
                .radius(5.0)
                .fill(if t.dark {
                    Color::srgb(0x3A3A3D)
                } else {
                    Color::WHITE
                })
                .shadow(0.5, 2.0, t.shadow_soft)
                .motion(theme::SNAP)
                .a11y_hidden(),
        )
        .child(segs);

    kit::surface_card("appearance", t)
        .child(card_head(
            "Appearance",
            "Choose light, dark, or match the system appearance.",
            t,
        ))
        .child(
            row()
                .w_full()
                .min_h(36.0)
                .flex_wrap()
                .gap(10.0)
                .center_y()
                .child(text("Theme").font(theme::BODY).color(t.text).grow(1.0))
                .child(segmented),
        )
        .child(el().w_full().h(t.hair).fill(t.sep_subtle))
        .child(toggle_row(
            "rm-switch",
            "Reduce motion",
            "Use simple crossfades and hold background motion in Now Playing.",
            s.reduce_motion,
            t,
            |s| {
                s.reduce_motion = !s.reduce_motion;
                s.save_soon();
            },
        ))
        .child(el().w_full().h(t.hair).fill(t.sep_subtle))
        .child(toggle_row(
            "rt-switch",
            "Reduce transparency",
            "Draw the sidebar and player as solid panels instead of glass.",
            s.reduce_transparency,
            t,
            |s| {
                s.reduce_transparency = !s.reduce_transparency;
                s.save_soon();
            },
        ))
}

fn desktop_card(s: &Lyra, own_frame: bool, t: Theme) -> El {
    let card = kit::surface_card("desktop", t)
        .child(card_head(
            "Desktop & MiniPlayer",
            "Track notifications and compact floating playback.",
            t,
        ))
        .child(toggle_row(
            "notify-switch",
            "Track change notifications",
            "Show a desktop notification with artwork when a new song starts while Lyra is in the background.",
            s.notifications,
            t,
            |s| {
                s.notifications = !s.notifications;
                s.save_soon();
            },
        ))
        .child(el().w_full().h(t.hair).fill(t.sep_subtle))
        .child(toggle_row(
            "mini-ontop-switch",
            "Keep MiniPlayer on top",
            "Float the MiniPlayer above other windows where supported.",
            s.mini.on_top,
            t,
            |s| s.toggle_mini_on_top(),
        ));
    if !s.frame_choice(own_frame) {
        return card;
    }
    let on = s.wants_own_frame();
    let subtitle = if on == s.frame_launch.own_frame {
        "Put the window buttons in Lyra's top bar in place of your desktop's titlebar."
    } else {
        "Restart Lyra to apply this change."
    };
    card.child(el().w_full().h(t.hair).fill(t.sep_subtle))
        .child(toggle_row(
            "own-frame-switch",
            "Draw Lyra's own window frame",
            subtitle,
            on,
            t,
            |s| s.toggle_own_frame(),
        ))
}

fn toggle_row(
    key: &str,
    title: &str,
    subtitle: &str,
    on: bool,
    t: Theme,
    on_press: impl Fn(&mut Lyra) + Send + Sync + 'static,
) -> El {
    row()
        .w_full()
        .center_y()
        .gap(14.0)
        .child(
            col()
                .gap(2.0)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .child(text(title).font(theme::BODY).color(t.text))
                .child(
                    text(subtitle)
                        .font(theme::SMALL)
                        .color(t.text3)
                        .w_full()
                        .wrap(),
                ),
        )
        .child(switch(key, title, on, t).on_press(on_press))
}

fn quality_card(s: &Lyra, t: Theme) -> El {
    let opts = [
        (
            QualityPref::High,
            "High quality",
            "AAC 256 kbps",
            "Uses less bandwidth",
        ),
        (
            QualityPref::Lossless,
            "Lossless",
            "ALAC 24-bit/48 kHz",
            "CD quality and above",
        ),
        (
            QualityPref::HiResLossless,
            "Hi-Res Lossless",
            "ALAC 24-bit/192 kHz",
            "External DAC recommended for full rate",
        ),
    ];
    let mut c = kit::surface_card("quality", t).child(card_head(
        "Audio quality",
        "Streaming format for playback. Changing this restarts the current track at the same position.",
        t,
    ));
    let mut list = col()
        .gap(0.0)
        .w_full()
        .role("radiogroup")
        .label("Audio quality");
    for (idx, (q, title, spec, desc)) in opts.into_iter().enumerate() {
        let on = s.pref == q;
        let r = row()
            .key(format!("q-{q:?}"))
            .w_full()
            .min_h(46.0)
            .px(10.0)
            .py(8.0)
            .gap(12.0)
            .center_y()
            .radius(6.0)
            .hover(t.hover)
            .motion(theme::SNAP)
            .role("radio")
            .label(title)
            .checked(on)
            .focusable(true)
            .on_press(move |s: &mut Lyra| s.set_quality(q))
            .child(radio(on, t))
            .child(
                col()
                    .gap(1.0)
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0)
                    .child(
                        text(title)
                            .font(theme::BODY_STRONG)
                            .color(t.text)
                            .w_full()
                            .wrap(),
                    )
                    .child(text(desc).font(theme::SMALL).color(t.text3).w_full().wrap()),
            )
            .child(text(spec).font(theme::NUM).color(t.text2));
        list = list.child(r);
        if idx < 2 {
            list = list.child(
                el().w_full()
                    .px(10.0)
                    .child(el().w_full().h(t.hair).fill(t.sep_subtle)),
            );
        }
    }
    c = c.child(list);
    if let Some(q) = &s.quality {
        c = c.child(
            row()
                .gap(8.0)
                .center_y()
                .pt(2.0)
                .child(text("Now streaming:").font(theme::SMALL).color(t.text3))
                .child(kit::stream_readout("q-now", q, t.text2)),
        );
    }
    c
}

fn radio(on: bool, t: Theme) -> El {
    el().size(17.0, 17.0)
        .radius(8.5)
        .center()
        .border(
            if on { 5.0 } else { 1.5 },
            if on { t.accent } else { t.text3 },
        )
        .motion(theme::SNAP)
}

fn status_dot(c: Color) -> El {
    el().size(8.0, 8.0).radius(4.0).fill(c)
}

/// The one Apple ID sign-in. It opens the FairPlay session every stream needs (AAC and
/// lossless alike), and its token is also the library session. The FairPlay libraries
/// download first when they are missing, since nothing can play or sign in without them.
fn account_card(s: &Lyra, w: f32, t: Theme) -> El {
    let mut c = kit::surface_card("account", t).child(card_head(
        "Apple Music account",
        if s.be.mock {
            "Offline demo. Open Lyra without --mock to use your Apple Music account."
        } else {
            "Sign in with your Apple ID to play music, load your library and stream lossless. Your password goes only to Apple and is never saved."
        },
        t,
    ));
    let status = |dot: Color, msg: String, action: Option<El>| {
        let mut r = row()
            .w_full()
            .flex_wrap()
            .gap(12.0)
            .center_y()
            .role("status")
            .child(status_dot(dot))
            .child(
                text(msg)
                    .font(theme::BODY)
                    .color(t.text2)
                    .grow(1.0)
                    .shrink()
                    .wrap(),
            );
        if let Some(a) = action {
            r = r.child(a);
        }
        r
    };
    let sign_out =
        || secondary_btn("acct-out", None, "Sign out", t).on_press(|s: &mut Lyra| s.sign_out());
    let signed_in = match &s.settings.account {
        AccountUi::SignedIn { storefront } => Some(storefront.to_uppercase()),
        _ => None,
    };

    if !s.be.mock && s.settings.runtime_missing {
        return c.child(setup_block(s, t));
    }
    if s.on_code_step() {
        return c.child(sign_in_form(s, "Sign in", w, t));
    }
    if let Some(sf) = &signed_in {
        let (dot, msg) = if s.be.mock {
            (t.green, "Demo session active".to_string())
        } else if s.lossless_active() || s.settings.drm == DrmUi::Done {
            (t.green, format!("Signed in · storefront {sf}"))
        } else if s.drm_restoring() || matches!(s.settings.lossless, Load::Idle | Load::Loading) {
            (
                t.amber,
                format!("Signed in · storefront {sf} · connecting to Apple…"),
            )
        } else if !s.native_sign_in_available() {
            (
                t.text3,
                format!("Signed in · storefront {sf} · playback isn't available here"),
            )
        } else {
            // A library session without FairPlay (an older web sign-in, or a FairPlay session
            // Apple ended) cannot play. Ask for the Apple ID again; sign-out stays at hand.
            return c
                .child(status(
                    t.amber,
                    format!("Signed in · storefront {sf} · sign in with your Apple ID again to play music"),
                    Some(sign_out()),
                ))
                .child(sign_in_form(s, "Sign in", w, t));
        };
        return c.child(status(dot, msg, Some(sign_out())));
    }
    match &s.settings.account {
        AccountUi::Linking => {
            return c.child(status(
                t.amber,
                "Signed in. Loading your library…".into(),
                None,
            ));
        }
        AccountUi::LinkFailed { message } => {
            let retry = secondary_btn("acct-retry", None, "Try again", t)
                .on_press(|s: &mut Lyra| s.link_drm_account());
            return c.child(status(t.amber, message.clone(), None)).child(
                row()
                    .gap(10.0)
                    .w_full()
                    .child(el().grow(1.0))
                    .child(sign_out())
                    .child(retry),
            );
        }
        _ => {}
    }
    // Stored credentials or a saved Apple ID session are still being read. Not signed out
    // yet, so no sign-in form.
    if !s.be.mock && (!s.settings.restored || s.drm_restoring()) {
        return c.child(status(
            t.amber,
            "Restoring your Apple Music account…".into(),
            None,
        ));
    }
    if !s.native_sign_in_available() {
        let (dot, msg) = match &s.settings.lossless {
            Load::Ready(l) => (t.text3, format!("Sign-in isn't available · {}", l.detail)),
            Load::Failed(e) => (t.red, e.clone()),
            _ => (t.text3, "Checking Apple Music…".to_string()),
        };
        return c.child(status(dot, msg, None));
    }
    if let Some(notice) = &s.settings.session_notice {
        c = c.child(status(t.amber, notice.clone(), None));
    }
    c.child(sign_in_form(s, "Sign in", w, t))
}

/// The FairPlay libraries download, shown in the account card until they are installed.
fn setup_block(s: &Lyra, t: Theme) -> El {
    let mut block = col().key("runtime-setup").gap(12.0).w_full().child(
        text("Lyra needs Apple’s FairPlay libraries before you can sign in. They download once, about 65 MB, and each file is verified.")
            .font(theme::BODY)
            .color(t.text2)
            .w_full()
            .wrap(),
    );
    if let DrmUi::Failed(msg) = &s.settings.drm {
        block = block.child(error_line(msg, t));
    }
    let action = if s.settings.installing {
        let percent = s
            .settings
            .install
            .as_deref()
            .and_then(|p| p.fraction())
            .map_or(0.0, |f| f * 100.0);
        text(format!("Downloading and verifying… {percent:.0}%"))
            .font(theme::BODY)
            .color(t.text2)
    } else {
        accent_btn("runtime-install", None, "Download libraries", t)
            .on_press(|s: &mut Lyra| s.install_runtime())
    };
    block.child(row().w_full().child(el().grow(1.0)).child(action))
}

fn error_line(msg: &str, t: Theme) -> El {
    text(msg).font(theme::SMALL).color(t.red).w_full().wrap()
}

/// The verification-code step. Errors stay here; Cancel and "Send a new code" are the ways out.
/// "Text me instead" is not offered: the player can only submit the six digits Apple already sent.
fn sign_in_code(s: &Lyra, w: f32, t: Theme) -> El {
    let busy = s.settings.drm == DrmUi::Busy;
    let sending = busy && s.settings.code_resend;
    let verify = accent_btn(
        "drm-verify",
        Some(&icons::CHECK),
        if busy && !sending {
            "Verifying…"
        } else {
            "Verify"
        },
        t,
    );
    let resend = secondary_btn(
        "drm-resend",
        None,
        if sending {
            "Sending…"
        } else {
            "Send a new code"
        },
        t,
    );
    let cancel = secondary_btn("drm-cancel", None, "Cancel", t);
    let mut form = col()
        .key("signin-code")
        .gap(12.0)
        .w_full()
        .child(
            text("Enter the 6-digit verification code sent to your trusted devices.")
                .font(theme::BODY)
                .color(t.text2)
                .w_full()
                .wrap(),
        )
        .child(
            // Narrow windows stack the field above the button.
            if w < 420.0 { col() } else { row() }
                .gap(10.0)
                .items_end()
                .w_full()
                .child(field(
                    "f-code",
                    "Verification code",
                    text_input(
                        &s.settings.code,
                        theme::H3.tracking(5.0).features("'tnum' 1"),
                    )
                    .key("code-input")
                    .single_line()
                    .placeholder("000000", t.text3)
                    .color(t.text)
                    .on_edit(|s: &mut Lyra| &mut s.settings.code)
                    .on_input_change(|s: &mut Lyra, _| s.on_code_edited())
                    .on_submit(|s: &mut Lyra, _tx: &mut rune::Tx| s.drm_submit_code()),
                    t,
                ))
                .child(if busy {
                    verify.opacity(0.6)
                } else {
                    verify.on_press(|s: &mut Lyra| s.drm_submit_code())
                }),
        )
        .child(
            text("The code appears on your trusted Apple devices after you tap Allow. If it doesn't, turn on Airplane Mode on your iPhone, then open Settings, tap your name, then Sign-In & Security, and tap Get Verification Code.")
                .font(theme::SMALL)
                .color(t.text3)
                .w_full()
                .wrap(),
        );
    if let Some(err) = &s.settings.code_error {
        form = form.child(error_line(err, t));
    }
    form.child(
        row()
            .gap(10.0)
            .center_y()
            .w_full()
            .child(cancel.on_press(|s: &mut Lyra| s.drm_cancel_code()))
            .child(el().grow(1.0))
            .child(if busy {
                resend.opacity(0.6)
            } else {
                resend.on_press(|s: &mut Lyra| s.drm_resend_code())
            }),
    )
}

/// The native Apple ID sign-in: Apple ID + password, then the 2FA code when Apple asks.
fn sign_in_form(s: &Lyra, cta: &str, w: f32, t: Theme) -> El {
    // Narrow windows stack the fields instead of crushing them side by side.
    let pair = |narrow: bool| if narrow { col() } else { row() };
    let state = &s.settings.drm;
    if s.on_code_step() {
        return sign_in_code(s, w, t);
    }
    let busy = *state == DrmUi::Busy;
    let mut form = col().key("signin-form").gap(12.0).w_full().child(
        pair(w < 500.0)
            .gap(12.0)
            .w_full()
            .child(field(
                "f-id",
                "Apple ID",
                text_input(&s.settings.apple_id, theme::BODY)
                    .key("appleid-input")
                    .single_line()
                    .placeholder("name@example.com", t.text3)
                    .color(t.text)
                    .on_edit(|s: &mut Lyra| &mut s.settings.apple_id),
                t,
            ))
            .child(field(
                "f-pw",
                "Password",
                secret_input(&s.settings.password, theme::BODY)
                    .key("password-input")
                    .placeholder("Password", t.text3)
                    .color(t.text)
                    .on_secret_edit(|s: &mut Lyra| &mut s.settings.password)
                    .on_submit(|s: &mut Lyra, _tx: &mut rune::Tx| s.sign_in()),
                t,
            )),
    );
    let mut foot = row().gap(12.0).center_y().w_full();
    foot = match state {
        DrmUi::Failed(e) => foot.child(error_line(e, t).grow(1.0).shrink()),
        _ => foot.child(el().grow(1.0)),
    };
    let btn = accent_btn(
        "drm-in",
        Some(&icons::LOCK),
        if busy { "Signing in…" } else { cta },
        t,
    );
    form = form.child(foot.child(if busy {
        btn.opacity(0.6)
    } else {
        btn.on_press(|s: &mut Lyra| s.sign_in())
    }));
    form
}

fn field(key: &str, label: &str, input: El, t: Theme) -> El {
    col()
        .key(key)
        .gap(5.0)
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .w_full()
        .child(text(label).font(theme::SMALL_STRONG).color(t.text2))
        .child(
            row()
                .h(36.0)
                .px(10.0)
                .center_y()
                .radius(7.0)
                .w_full()
                .min_w(0.0)
                .fill(t.surface_alt)
                .border(t.hair, t.sep)
                .child(input.label(label).grow(1.0).shrink()),
        )
}

pub fn switch(key: &str, label: &str, on: bool, t: Theme) -> El {
    let (w, h, k) = (38.0, 22.0, 18.0);
    let inset = (h - k) / 2.0;
    el().key(key)
        .size(w, h)
        .radius(h / 2.0)
        .fill(if on { t.accent } else { t.control })
        .motion(theme::SNAP)
        .role("switch")
        .label(label)
        .checked(on)
        .focusable(true)
        .child(
            el().key("knob")
                .absolute(if on { w - k - inset } else { inset }, inset)
                .size(k, k)
                .radius(k / 2.0)
                .fill(Color::WHITE)
                .shadow(1.0, 3.0, Color::BLACK.alpha(0.28))
                .motion(theme::SNAP),
        )
}
