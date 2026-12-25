//! The first-launch screen: Apple's FairPlay libraries download once, with progress,
//! before anything can play.

use std::borrow::Cow;

use rune::{El, col, el, row};

use crate::app::{DrmUi, Lyra};
use crate::theme::{self, Theme};
use crate::ui::kit::{self, accent_btn, secondary_btn};

const BAR_W: f32 = 360.0;

/// Whether the setup screen covers the window.
pub fn shows(s: &Lyra) -> bool {
    s.settings.runtime_missing && !s.settings.setup_dismissed
}

pub fn view(s: &Lyra, t: Theme) -> El {
    let progress = s.settings.install.as_deref();
    let fraction = progress.and_then(|p| p.fraction()).unwrap_or(0.0);
    let failed = match &s.settings.drm {
        DrmUi::Failed(msg) if !s.settings.installing => Some(msg.as_str()),
        _ => None,
    };
    let status: Cow<'_, str> = if let Some(msg) = failed {
        Cow::Borrowed(msg)
    } else if let Some(p) = progress.filter(|_| s.settings.installing) {
        let total = p.total.load(std::sync::atomic::Ordering::Acquire);
        let done = p.done.load(std::sync::atomic::Ordering::Acquire);
        if done == 0 {
            Cow::Borrowed("Connecting…")
        } else if total == 0 {
            Cow::Owned(format!("{:.1} MB", done as f64 / 1_000_000.0))
        } else {
            Cow::Owned(format!(
                "{:.1} of {:.1} MB",
                done as f64 / 1_000_000.0,
                total as f64 / 1_000_000.0
            ))
        }
    } else {
        Cow::Borrowed("Verifying…")
    };
    let bar = el()
        .key("setup-bar")
        .w(BAR_W)
        .h(6.0)
        .radius(3.0)
        .fill(t.control)
        .role("progressbar")
        .label("Download progress")
        .range_value(f64::from(fraction) * 100.0, 0.0, 100.0)
        .child(
            el().w(BAR_W * fraction)
                .h_full()
                .radius(3.0)
                .fill(if failed.is_some() { t.text3 } else { t.accent }),
        );
    let actions = if failed.is_some() {
        row()
            .gap(10.0)
            .child(
                accent_btn("setup-retry", None, "Try again", t)
                    .on_press(|s: &mut Lyra| s.install_runtime()),
            )
            .child(
                secondary_btn("setup-later", None, "Not now", t)
                    .on_press(|s: &mut Lyra| s.dismiss_setup()),
            )
    } else if s.settings.installing {
        row().child(
            secondary_btn("setup-later", None, "Not now", t)
                .on_press(|s: &mut Lyra| s.dismiss_setup()),
        )
    } else {
        row()
    };
    kit::pin_fill(col().key("first-run"))
        .fill(t.bg)
        .items_center()
        .justify_center()
        .gap(14.0)
        .child(kit::label("Setting up Lyra", theme::PAGE_TITLE, t.text))
        .child(
            col()
                .items_center()
                .gap(2.0)
                .child(kit::label(
                    "Lyra needs Apple’s FairPlay libraries to play music.",
                    theme::BODY,
                    t.text2,
                ))
                .child(kit::label(
                    "They download once, about 65 MB, and each file is verified.",
                    theme::BODY,
                    t.text2,
                )),
        )
        .child(el().h(6.0))
        .child(bar)
        .child(
            kit::label(
                status.as_ref(),
                theme::NUM,
                if failed.is_some() { t.red } else { t.text2 },
            )
            .max_w(440.0)
            .wrap(),
        )
        .child(actions)
}
