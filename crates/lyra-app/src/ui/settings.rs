//! Settings page: Apple Music account, audio quality, playback, appearance, and desktop integration.

use lyra_core::{QualityPref, SpatialMode};
use rune::{Color, El, Shadow, col, el, row, secret_input, text, text_input};

use super::pages::page_header;
use crate::app::{AccountUi, Appearance, DrmUi, Load, Lyra, PlaybarStyle, SidebarLogo, UpdateUi};
use crate::icons;
use crate::theme::{self, Theme};
use crate::ui::font_menu::{self, FontMenu};
use crate::ui::kit::{self, ChildOpt, accent_btn, flex_col, rise, secondary_btn};

const CARD_PAD_X: f32 = 18.0;

pub(super) fn settings_card(key: &str, t: Theme) -> El {
    let border_c = if t.dark {
        t.sep
    } else {
        Color::BLACK.alpha(0.12)
    };
    let lift_c = if t.dark {
        Color::BLACK.alpha(0.18)
    } else {
        Color::BLACK.alpha(0.05)
    };
    col()
        .key(key)
        .w_full()
        .px(CARD_PAD_X)
        .py(16.0)
        .gap(14.0)
        .radius(12.0)
        .continuous_corners()
        .fill(t.surface)
        .border(1.0, border_c)
        .box_shadow(Shadow::core_animation(0.0, 1.0, 3.0, lift_c))
}

/// `own_frame`: Rune drew its own frame for this window (`ui::view`).
pub(super) fn page(s: &Lyra, w: f32, own_frame: bool, t: Theme) -> El {
    let inner_w = w.min(780.0);
    col()
        .key("settings-frame")
        .w_full()
        .items_center()
        .child(
            col()
                .key("settings")
                .w_full()
                .max_w(780.0)
                .gap(16.0)
                .pb(24.0)
                .child(page_header("Settings", None, t))
                .child(rise(account_card(s, inner_w, t), 0))
                .child(
                    settings_card("listening-history", t)
                        .child(toggle_row(
                            "listening-history-switch",
                            "Use listening history",
                            "Update Recently Played and recommendations in Apple Music with what you play in Lyra.",
                            s.listening_history,
                            t,
                            Lyra::toggle_listening_history,
                        ))
                        .child(kit::divider_subtle(t))
                        .child(toggle_row_badge(
                            "offline-mode-switch",
                            "Offline Mode",
                            Some(kit::beta_badge("offline-beta", t)),
                            "Play from downloads without network requests. Uploaded library tracks play indefinitely offline; Apple Music catalog downloads require periodic online FairPlay key refresh (every ~4 hours).",
                            s.offline_mode,
                            t,
                            Lyra::toggle_offline_mode,
                        )),
                )
                .child(rise(quality_card(s, t), 1))
                .child(rise(super::sound::playback_card(s, t), 2))
                .child(rise(appearance_card(s, t), 3))
                .child(rise(fonts_card(s, t), 4))
                .child(rise(desktop_card(s, own_frame, t), 5))
                .child(rise(search_card(s, t), 6))
                .child(rise(super::scrobble::card(s, inner_w, t), 7))
                .child(rise(update_card(s, t), 8)),
        )
}

fn card_sections(
    key: &str,
    title: &str,
    body: &str,
    items: impl IntoIterator<Item = El>,
    t: Theme,
) -> El {
    let mut card = settings_card(key, t).child(card_head(title, body, t));
    for (i, item) in items.into_iter().enumerate() {
        if i > 0 {
            card = card.child(kit::divider_subtle(t));
        }
        card = card.child(item);
    }
    card
}

fn setting_row(lbl: &str, control: El, t: Theme) -> El {
    row()
        .w_full()
        .min_h(36.0)
        .flex_wrap()
        .gap(10.0)
        .center_y()
        .child(kit::label(lbl, theme::BODY, t.text).grow(1.0))
        .child(control)
}

pub(super) fn status_line(dot: Color, msg: impl Into<String>, t: Theme) -> El {
    row()
        .gap(12.0)
        .center_y()
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .child(el().size(8.0, 8.0).radius(4.0).fill(dot))
        .child(
            kit::label(msg.into(), theme::BODY, t.text2)
                .grow(1.0)
                .shrink()
                .wrap(),
        )
}

pub(super) fn status_row(dot: Color, msg: impl Into<String>, action: Option<El>, t: Theme) -> El {
    row()
        .w_full()
        .flex_wrap()
        .gap(12.0)
        .center_y()
        .role("status")
        .child(status_line(dot, msg, t))
        .child_opt(action)
}

fn update_card(s: &Lyra, t: Theme) -> El {
    let version = crate::update::CURRENT;
    let check = || {
        secondary_btn("update-check", None, "Check now", t)
            .on_press(|s: &mut Lyra| s.check_for_updates())
    };
    let open_btn = |key: &str, lbl: &str, accent: bool, page: String| {
        let btn = if accent {
            accent_btn(key, None, lbl, t)
        } else {
            secondary_btn(key, None, lbl, t)
        };
        btn.on_press(move |_: &mut Lyra, tx: &mut rune::Tx| {
            let _ = crate::share::safe_open_url(tx, &page);
        })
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
            .child(status_line(
                t.text3,
                "Check whether a newer Lyra is out.",
                t,
            ))
            .child(check()),
        UpdateUi::Checking => status.child(status_line(t.amber, "Checking for updates…", t)),
        UpdateUi::UpToDate => status
            .child(status_line(t.green, "Lyra is up to date.", t))
            .child(check()),
        UpdateUi::Available(r) => {
            let row = status
                .child(status_line(
                    t.accent,
                    format!("Lyra {} is available.", r.version),
                    t,
                ))
                .child(open_btn(
                    "update-notes",
                    "What's new",
                    false,
                    r.page.clone(),
                ));
            if s.update.install.can_update() {
                row.child(
                    accent_btn("update-install", None, "Update", t)
                        .on_press(|s: &mut Lyra| s.install_update()),
                )
            } else {
                row.child(open_btn(
                    "update-download",
                    "Download",
                    true,
                    r.page.clone(),
                ))
            }
        }
        UpdateUi::Installing(r, progress) => {
            let msg = match progress.fraction() {
                Some(f) if f >= 1.0 => format!("Installing Lyra {}…", r.version),
                Some(f) => format!("Downloading Lyra {}… {:.0}%", r.version, f * 100.0),
                None => format!("Downloading Lyra {}…", r.version),
            };
            status.child(status_line(t.amber, msg, t))
        }
        UpdateUi::Ready(r) => status
            .child(status_line(
                t.green,
                format!(
                    "Lyra {} is installed. Restart to start using it.",
                    r.version
                ),
                t,
            ))
            .child(
                accent_btn("update-restart", None, "Restart Lyra", t)
                    .on_press(|s: &mut Lyra, tx: &mut rune::Tx| s.restart_for_update(tx)),
            ),
        UpdateUi::Failed(msg) => status.child(status_line(t.red, msg.as_str(), t)).child(
            secondary_btn("update-retry", None, "Try again", t)
                .on_press(|s: &mut Lyra| s.check_for_updates()),
        ),
    };
    let manual_note = (matches!(s.update.ui, UpdateUi::Available(_)) && !s.update.install.can_update()).then(|| {
        kit::label_wrap(
            "This copy of Lyra can't replace itself (it was built from source, installed by a package manager, or lives in a folder Lyra can't write to). Download the new release, or update it the way you installed it.",
            theme::SMALL,
            t.text3,
        )
    });
    settings_card("update", t)
        .child(card_head("Software update", &format!("You're running Lyra {version}."), t))
        .child(status)
        .child_opt(manual_note)
        .child(kit::divider_subtle(t))
        .child(toggle_row(
            "update-auto-switch",
            "Check for updates automatically",
            "Lyra asks GitHub for the latest release when it opens and twice a day. Nothing about you or your library is sent.",
            s.auto_update_check,
            t,
            Lyra::toggle_auto_update_check,
        ))
}

pub(super) fn card_head(title: &str, body: &str, t: Theme) -> El {
    card_head_badge(title, None, body, t)
}

pub(super) fn card_head_badge(title: &str, badge: Option<El>, body: &str, t: Theme) -> El {
    let title_row = match badge {
        Some(b) => row()
            .gap(8.0)
            .center_y()
            .child(kit::label(title, theme::H3, t.text))
            .child(b),
        None => kit::label(title, theme::H3, t.text),
    };
    col()
        .gap(4.0)
        .w_full()
        .child(title_row)
        .child(kit::label_wrap(body, theme::SMALL, t.text2))
}

fn segmented_choice<T: Copy + Eq + Send + Sync + 'static, const N: usize>(
    key: &str,
    value: T,
    options: [(T, &'static str); N],
    width: f32,
    t: Theme,
    select: fn(&mut Lyra, T, &mut rune::Tx),
) -> El {
    let (seg_h, pad) = (32.0, 2.0);
    let each = (width - pad * 2.0) / N as f32;
    let idx = options
        .iter()
        .position(|(a, _)| *a == value)
        .unwrap_or(N - 1);
    let mut segs = row().key(format!("{key}-segs"));
    for (i, (a, lbl)) in options.into_iter().enumerate() {
        let on = i == idx;
        segs = segs.child(
            el().key(format!("{key}-{lbl}"))
                .size(each, seg_h - pad * 2.0)
                .center()
                .radius(6.0)
                .hover(if on { Color::TRANSPARENT } else { t.hover })
                .role("segment")
                .label(lbl)
                .checked(on)
                .focusable(true)
                .on_press(move |s: &mut Lyra, tx: &mut rune::Tx| {
                    select(s, a, tx);
                    s.save_soon();
                })
                .child(kit::label(
                    lbl,
                    if on {
                        theme::SMALL_STRONG
                    } else {
                        theme::SMALL
                    },
                    if on { t.text } else { t.text2 },
                )),
        );
    }
    el().key(format!("{key}-segmented"))
        .role("segmented")
        .size(width, seg_h)
        .padding(pad)
        .radius(8.0)
        .fill(t.surface_alt)
        .border(1.0, t.sep)
        .motion(theme::SNAP)
        .child(
            el().key(format!("{key}-indicator"))
                .size(each, seg_h - pad * 2.0)
                .absolute(pad + idx as f32 * each, pad)
                .radius(6.0)
                .fill(t.seg_active)
                .shadow(0.5, 2.0, t.shadow_soft)
                .motion(theme::SNAP)
                .a11y_hidden(),
        )
        .child(segs)
}

fn segmented_two<T: Copy + Eq + Send + Sync + 'static>(
    key: &str,
    value: T,
    options: [(T, &'static str, &'static str); 2],
    width: f32,
    t: Theme,
    select: fn(&mut Lyra, T),
) -> El {
    let (seg_h, pad) = (32.0, 2.0);
    let each = (width - pad * 2.0) / 2.0;
    let idx = options
        .iter()
        .position(|(a, _, _)| *a == value)
        .unwrap_or(0);
    let mut segs = row().key(format!("{key}-segs"));
    for (i, (a, suffix, lbl)) in options.into_iter().enumerate() {
        let on = i == idx;
        segs = segs.child(
            el().key(format!("{key}-{suffix}"))
                .size(each, seg_h - pad * 2.0)
                .center()
                .radius(6.0)
                .hover(if on { Color::TRANSPARENT } else { t.hover })
                .role("segment")
                .label(lbl)
                .checked(on)
                .focusable(true)
                .on_press(move |s: &mut Lyra| select(s, a))
                .child(kit::label(
                    lbl,
                    if on {
                        theme::SMALL_STRONG
                    } else {
                        theme::SMALL
                    },
                    if on { t.text } else { t.text2 },
                )),
        );
    }
    el().key(format!("{key}-segmented"))
        .role("segmented")
        .size(width, seg_h)
        .padding(pad)
        .radius(8.0)
        .fill(t.surface_alt)
        .border(1.0, t.sep)
        .motion(theme::SNAP)
        .child(
            el().key(format!("{key}-indicator"))
                .size(each, seg_h - pad * 2.0)
                .absolute(pad + idx as f32 * each, pad)
                .radius(6.0)
                .fill(t.seg_active)
                .shadow(0.5, 2.0, t.shadow_soft)
                .motion(theme::SNAP)
                .a11y_hidden(),
        )
        .child(segs)
}

fn compact_secondary_btn(key: &str, title: &str, t: Theme) -> El {
    row()
        .key(key)
        .h(32.0)
        .px(12.0)
        .center_y()
        .justify_center()
        .radius(8.0)
        .fill(t.control)
        .border(1.0, t.sep)
        .role("button")
        .label(title)
        .focusable(true)
        .cursor(rune::Cursor::Pointer)
        .hover(t.hover)
        .press(t.press)
        .press_scale(0.97)
        .motion(theme::SNAP)
        .child(kit::label(title, theme::SMALL_STRONG, t.text))
}

fn palette_preview_dot(bg: Color, surface: Color, accent: Color, t: Theme) -> El {
    row()
        .size(20.0, 20.0)
        .radius(10.0)
        .clip_rounded(10.0)
        .border(1.0, t.sep)
        .a11y_hidden()
        .child(el().size(8.0, 20.0).fill(bg))
        .child(el().size(6.0, 20.0).fill(surface))
        .child(el().size(6.0, 20.0).fill(accent))
}

#[allow(clippy::too_many_arguments)]
fn palette_chip(
    key: String,
    name: &str,
    tone: Option<&str>,
    bg: Color,
    surface: Color,
    accent: Color,
    active: bool,
    t: Theme,
    on_press: impl Fn(&mut Lyra, &mut rune::Tx) + Send + Sync + 'static,
) -> El {
    row()
        .key(key)
        .h(34.0)
        .px(11.0)
        .gap(7.0)
        .center_y()
        .radius(17.0)
        .fill(if active {
            t.accent.alpha(0.16)
        } else if t.dark {
            t.surface_alt
        } else {
            t.bg
        })
        .border(
            if active { 1.5 } else { 1.0 },
            if active { t.accent_text } else { t.sep },
        )
        .hover(if active { Color::TRANSPARENT } else { t.hover })
        .press(t.press)
        .press_scale(0.98)
        .motion(theme::SNAP)
        .role("radio")
        .label(name)
        .checked(active)
        .focusable(true)
        .cursor(rune::Cursor::Pointer)
        .on_press(on_press)
        .child(palette_preview_dot(bg, surface, accent, t))
        .child(kit::label(
            name,
            if active {
                theme::SMALL_STRONG
            } else {
                theme::SMALL
            },
            if active { t.text } else { t.text2 },
        ))
        .child_opt(tone.map(|tag| {
            el().px(5.0)
                .py(1.0)
                .radius(4.0)
                .fill(t.hover)
                .child(kit::label(tag, theme::TINY, t.text3))
        }))
        .child_opt(active.then(|| kit::ic(&icons::CHECK, 11.5, t.accent_text)))
}

fn theme_palette_section(s: &Lyra, t: Theme) -> El {
    let default_active = s.active_custom_theme().is_none();
    let header = row()
        .w_full()
        .flex_wrap()
        .gap(10.0)
        .center_y()
        .child(
            flex_col()
                .gap(2.0)
                .child(kit::label("Color theme", theme::BODY, t.text))
                .child(kit::label_wrap(
                    format!(
                        "Choose Standard for System, Light, or Dark mode, or a curated or JSON palette ({}).",
                        settings_folder!("themes")
                    ),
                    theme::SMALL,
                    t.text3,
                )),
        )
        .child(
            row()
                .gap(6.0)
                .center_y()
                .child(
                    compact_secondary_btn("theme-new-template", "New Template", t)
                        .on_press(|s: &mut Lyra| s.create_sample_theme()),
                )
                .child(
                    compact_secondary_btn("theme-reload", "Reload", t)
                        .on_press(|s: &mut Lyra| s.reload_custom_themes()),
                ),
        );

    let mut chips = row()
        .key("theme-palette-grid")
        .w_full()
        .flex_wrap()
        .gap(8.0)
        .role("radiogroup")
        .label("Color theme")
        .child(palette_chip(
            "theme-palette-default".into(),
            "Standard",
            None,
            Color::srgb(0x1E1E1E),
            Color::srgb(0xF5F5F7),
            t.accent,
            default_active,
            t,
            |s, tx| s.select_custom_theme(None, tx),
        ));

    for palette in &s.available_themes {
        let on = s.custom_theme.as_deref() == Some(palette.id.as_str());
        let id = palette.id.clone();
        let accent_preview = Color::srgb(palette.default_accent.unwrap_or(palette.text));
        let tone = if palette.dark {
            (!palette.name.to_ascii_lowercase().contains("dark")).then_some("Dark")
        } else {
            (!palette.name.to_ascii_lowercase().contains("light")).then_some("Light")
        };
        chips = chips.child(palette_chip(
            format!("theme-palette-{}", palette.id),
            &palette.name,
            tone,
            Color::srgb(palette.bg),
            Color::srgb(palette.surface),
            accent_preview,
            on,
            t,
            move |s, tx| s.select_custom_theme(Some(id.clone()), tx),
        ));
    }

    col()
        .key("theme-palette-section")
        .w_full()
        .gap(10.0)
        .child(header)
        .child(chips)
}

fn accent_color_section(s: &Lyra, t: Theme) -> El {
    let mut colors = row().gap(6.0).flex_wrap().center_y();
    for (color, name) in theme::Accent::OPTIONS {
        let on = s.accent == color;
        let dot = el()
            .size(22.0, 22.0)
            .radius(11.0)
            .center()
            .fill(color.colors_on(t.dark, t.bg, t.surface).0)
            .child_opt(on.then(|| kit::ic(&icons::CHECK, 13.0, Color::WHITE)));
        colors = colors.child(
            el().key(format!("accent-{name}"))
                .size(32.0, 32.0)
                .center()
                .radius(16.0)
                .role("radio")
                .label(format!("{name} accent"))
                .checked(on)
                .focusable(true)
                .cursor(rune::Cursor::Pointer)
                .hover(t.hover)
                .border(
                    1.5,
                    if on {
                        t.accent_text
                    } else {
                        Color::TRANSPARENT
                    },
                )
                .child(dot)
                .on_press(move |s: &mut Lyra, tx: &mut rune::Tx| {
                    s.select_preset_accent(color, tx);
                }),
        );
    }

    let custom_active = matches!(s.accent, theme::Accent::Custom(_));
    let preview_rgb = theme::parse_accent_hex(&s.accent_hex_input.text).or(match s.accent {
        theme::Accent::Custom(rgb) => Some(rgb),
        _ => None,
    });
    let swatch_fill = preview_rgb
        .map(|rgb| {
            theme::Accent::custom(rgb)
                .colors_on(t.dark, t.bg, t.surface)
                .0
        })
        .unwrap_or(t.control);
    let mut swatch_dot = el()
        .size(22.0, 22.0)
        .radius(11.0)
        .center()
        .fill(swatch_fill)
        .child_opt(custom_active.then(|| kit::ic(&icons::CHECK, 13.0, Color::WHITE)));
    if preview_rgb.is_none() {
        swatch_dot = swatch_dot.border(1.0, t.sep);
    }
    let swatch = el()
        .key("accent-custom-swatch")
        .size(32.0, 32.0)
        .center()
        .radius(16.0)
        .role("radio")
        .label("Custom accent color")
        .checked(custom_active)
        .focusable(true)
        .cursor(rune::Cursor::Pointer)
        .hover(t.hover)
        .border(
            1.5,
            if custom_active {
                t.accent_text
            } else {
                Color::TRANSPARENT
            },
        )
        .child(swatch_dot)
        .on_press(|s: &mut Lyra, tx: &mut rune::Tx| {
            if !s.accent_hex_input.text.trim().is_empty() {
                s.apply_custom_accent_hex(tx);
            }
        });

    let has_error = s.accent_hex_error.is_some();
    let hex_field = row()
        .key("accent-hex-box")
        .w(116.0)
        .h(32.0)
        .px(10.0)
        .center_y()
        .radius(8.0)
        .fill(if t.dark { t.surface_alt } else { t.bg })
        .border(
            1.0,
            if has_error {
                t.red
            } else if t.dark {
                t.sep
            } else {
                Color::BLACK.alpha(0.14)
            },
        )
        .child(
            text_input(&s.accent_hex_input, theme::NUM)
                .key("accent-hex-input")
                .label("Custom accent hex")
                .single_line()
                .placeholder("#RRGGBB", t.text3)
                .color(t.text)
                .grow(1.0)
                .shrink()
                .on_edit(|s: &mut Lyra| &mut s.accent_hex_input)
                .on_input_change(|s: &mut Lyra, _| s.accent_hex_error = None)
                .on_submit(|s: &mut Lyra, tx: &mut rune::Tx| s.apply_custom_accent_hex(tx)),
        );

    let suggested_accent = s.active_custom_theme().and_then(|p| {
        let rgb = p.default_accent?;
        (s.accent != theme::Accent::custom(rgb)).then_some((p.name.as_str(), rgb))
    });

    let accent_header = row()
        .w_full()
        .flex_wrap()
        .gap(10.0)
        .center_y()
        .child(
            flex_col()
                .gap(2.0)
                .child(kit::label("Accent color", theme::BODY, t.text))
                .child(kit::label_wrap(
                    "Highlights buttons, active tabs, and progress bars (contrast-checked automatically).",
                    theme::SMALL,
                    t.text3,
                )),
        )
        .child_opt(suggested_accent.map(|(theme_name, rgb)| {
            row()
                .key("accent-match-theme")
                .h(28.0)
                .px(10.0)
                .gap(6.0)
                .center_y()
                .radius(14.0)
                .fill(t.control)
                .border(t.hair, t.sep)
                .hover(t.hover)
                .press(t.press)
                .motion(theme::SNAP)
                .role("button")
                .label(format!("Match {theme_name} accent"))
                .focusable(true)
                .cursor(rune::Cursor::Pointer)
                .on_press(Lyra::apply_theme_default_accent)
                .child(
                    el().size(10.0, 10.0)
                        .radius(5.0)
                        .fill(Color::srgb(rgb))
                        .a11y_hidden(),
                )
                .child(kit::label(
                    format!("Match {theme_name}"),
                    theme::SMALL_STRONG,
                    t.text,
                ))
        }));

    let controls_row = row()
        .key("accent-custom-row")
        .w_full()
        .min_h(32.0)
        .flex_wrap()
        .gap(10.0)
        .center_y()
        .child(colors)
        .child(el().px(2.0).center().child(kit::v_sep(18.0, t.sep, t)))
        .child(
            row()
                .gap(8.0)
                .center_y()
                .child(swatch)
                .child(hex_field)
                .child(
                    compact_secondary_btn("accent-hex-apply", "Apply", t)
                        .px(12.0)
                        .on_press(|s: &mut Lyra, tx: &mut rune::Tx| s.apply_custom_accent_hex(tx)),
                ),
        );

    col()
        .key("accent-section")
        .w_full()
        .gap(10.0)
        .child(accent_header)
        .child(controls_row)
        .child_opt(
            s.accent_hex_error
                .as_deref()
                .map(|msg| kit::label_wrap(msg, theme::SMALL, t.red).key("accent-hex-error")),
        )
}

const FONT_MENU_W: f32 = 204.0;

fn font_heading(title: &str, body: &str, t: Theme) -> El {
    flex_col()
        .gap(2.0)
        .child(kit::label(title, theme::BODY, t.text))
        .child(kit::label_wrap(body, theme::SMALL, t.text3))
}

fn interface_font_section(s: &Lyra, t: Theme) -> El {
    row()
        .key("interface-font-section")
        .w_full()
        .flex_wrap()
        .gap(10.0)
        .center_y()
        .child(font_heading(
            "Interface font",
            "Used everywhere except lyrics. Default is Inter, which comes with Lyra.",
            t,
        ))
        .child(font_menu::button(s, FontMenu::Interface, FONT_MENU_W, t))
}

fn lyrics_font_section(s: &Lyra, t: Theme) -> El {
    use theme::{LyricsSize, LyricsWeight};
    let size = segmented_choice(
        "lyrics-size",
        s.lyrics_size,
        LyricsSize::OPTIONS.map(|size| (size, size.label())),
        264.0,
        t,
        Lyra::set_lyrics_size,
    );
    let weight = segmented_choice(
        "lyrics-weight",
        s.lyrics_weight,
        [
            (LyricsWeight::Light, "Light"),
            (LyricsWeight::Default, "Default"),
            (LyricsWeight::Bold, "Bold"),
        ],
        264.0,
        t,
        Lyra::set_lyrics_weight,
    );
    let preview_meta = if s.lyrics_font.custom_name().is_some() {
        format!("Custom · {}", s.lyrics_font.label())
    } else {
        s.lyrics_font.description().to_string()
    };
    let preview = row()
        .key("lyrics-font-preview")
        .w_full()
        .px(14.0)
        .py(10.0)
        .gap(10.0)
        .center_y()
        .radius(10.0)
        .continuous_corners()
        .fill(if t.dark { t.surface_alt } else { t.bg })
        .border(t.hair, t.sep_subtle)
        .child(kit::ic(&icons::LYRICS, 15.0, t.accent_text))
        .child(
            text("Turn the lights down low and let the music carry you.")
                .font(s.lyrics_type().preview_style())
                .color(t.text)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .wrap(),
        )
        .child(
            kit::label(preview_meta, theme::TINY, t.text3)
                .max_w(160.0)
                .truncate(),
        );

    col()
        .key("lyrics-font-section")
        .w_full()
        .gap(10.0)
        .child(
            row()
                .w_full()
                .flex_wrap()
                .gap(10.0)
                .center_y()
                .child(font_heading(
                    "Lyrics font",
                    "Used in the lyrics drawer and full-screen Now Playing.",
                    t,
                ))
                .child(font_menu::button(s, FontMenu::Lyrics, FONT_MENU_W, t)),
        )
        .child(setting_row("Lyrics size", size, t))
        .child(setting_row("Lyrics weight", weight, t))
        .child(preview)
}

fn custom_font_section(s: &Lyra, t: Theme) -> El {
    let header = row()
        .w_full()
        .gap(10.0)
        .center_y()
        .child(font_heading(
            "Your own font",
            &format!(
                "Type the name of an installed font, or put .ttf, .otf or .ttc files in {} and reload.",
                settings_folder!("fonts")
            ),
            t,
        ))
        .child(
            compact_secondary_btn("custom-font-reload", "Reload Fonts", t)
                .on_press(|s: &mut Lyra, tx: &mut rune::Tx| s.load_custom_fonts(tx, true)),
        );
    let field = row()
        .key("custom-font-box")
        .grow(1.0)
        .min_w(200.0)
        .h(32.0)
        .px(10.0)
        .center_y()
        .radius(8.0)
        .fill(if t.dark { t.surface_alt } else { t.bg })
        .border(
            1.0,
            if s.custom_font_error.is_some() {
                t.red
            } else if t.dark {
                t.sep
            } else {
                Color::BLACK.alpha(0.14)
            },
        )
        .child(
            text_input(&s.custom_font_input, theme::SMALL)
                .key("custom-font-input")
                .label("Font name")
                .single_line()
                .placeholder("Font name, such as Playfair Display", t.text3)
                .color(t.text)
                .grow(1.0)
                .shrink()
                .on_edit(|s: &mut Lyra| &mut s.custom_font_input)
                .on_input_change(|s: &mut Lyra, _| s.custom_font_error = None)
                .on_submit(|s: &mut Lyra, tx: &mut rune::Tx| s.apply_custom_lyrics_font(tx)),
        );
    col()
        .key("custom-font-section")
        .w_full()
        .gap(10.0)
        .child(header)
        .child(
            row()
                .key("custom-font-row")
                .w_full()
                .flex_wrap()
                .gap(8.0)
                .center_y()
                .child(field)
                .child(
                    compact_secondary_btn("interface-font-custom-apply", "Use for Interface", t)
                        .on_press(|s: &mut Lyra, tx: &mut rune::Tx| {
                            s.apply_custom_interface_font(tx)
                        }),
                )
                .child(
                    compact_secondary_btn("lyrics-font-custom-apply", "Use for Lyrics", t)
                        .on_press(|s: &mut Lyra, tx: &mut rune::Tx| s.apply_custom_lyrics_font(tx)),
                ),
        )
        .child_opt(
            s.custom_font_error
                .as_deref()
                .map(|msg| kit::label_wrap(msg, theme::SMALL, t.red).key("custom-font-error")),
        )
}

fn fonts_card(s: &Lyra, t: Theme) -> El {
    card_sections(
        "fonts",
        "Fonts",
        "Choose typefaces for Lyra and for lyrics.",
        [
            interface_font_section(s, t),
            lyrics_font_section(s, t),
            custom_font_section(s, t),
        ],
        t,
    )
}

fn appearance_card(s: &Lyra, t: Theme) -> El {
    let active_custom = s.active_custom_theme();
    let mode_opts = [
        (Appearance::System, "System"),
        (Appearance::Light, "Light"),
        (Appearance::Dark, "Dark"),
    ];
    // Visually highlight System/Light/Dark ONLY when the Standard theme is active so the
    // user never sees two contradictory themes selected at once.
    let theme_row = active_custom.is_none().then(|| {
        let mut mode_seg = row()
            .w(216.0)
            .h(32.0)
            .padding(3.0)
            .gap(2.0)
            .radius(9.0)
            .fill(if t.dark { t.surface_alt } else { t.control })
            .border(t.hair, t.sep)
            .role("radiogroup")
            .label("Color mode");
        for (val, label) in mode_opts {
            let on = s.appearance == val;
            let fill = if on {
                if t.dark { t.surface } else { t.bg }
            } else {
                Color::TRANSPARENT
            };
            let mut cell = el()
                .key(format!("theme-{val:?}"))
                .grow(1.0)
                .h_full()
                .radius(6.5)
                .center()
                .fill(fill)
                .hover(if on { Color::TRANSPARENT } else { t.hover })
                .motion(theme::SNAP)
                .role("radio")
                .label(label)
                .checked(on)
                .focusable(true)
                .cursor(rune::Cursor::Pointer)
                .on_press(move |s: &mut Lyra, tx: &mut rune::Tx| s.select_appearance(val, tx))
                .child(kit::label(
                    label,
                    if on {
                        theme::SMALL_STRONG
                    } else {
                        theme::SMALL
                    },
                    if on { t.text } else { t.text2 },
                ));
            if on {
                cell = cell.shadow(1.0, 3.0, t.shadow_soft);
            }
            mode_seg = mode_seg.child(cell);
        }
        let theme_note = kit::label_wrap(
            match s.appearance {
                Appearance::System => "Follows your desktop light/dark mode.",
                Appearance::Light => "Always uses the light appearance.",
                Appearance::Dark => "Always uses the dark appearance.",
            },
            theme::SMALL,
            t.text3,
        )
        .key("theme-default-note");
        col()
            .key("appearance-mode-row")
            .w_full()
            .gap(4.0)
            .child(setting_row("Appearance mode", mode_seg, t))
            .child(el().w_full().min_h(18.0).center_y().child(theme_note))
    });
    let playbar_style = segmented_two(
        "playbar-style",
        s.playbar_style,
        [
            (PlaybarStyle::Floating, "Floating", "Lyra"),
            (PlaybarStyle::MacOs, "MacOs", "Apple Music"),
        ],
        216.0,
        t,
        Lyra::set_playbar_style,
    );
    let playbar_row = col()
        .w_full()
        .gap(4.0)
        .child(setting_row("Playback bar", playbar_style, t))
        .child(kit::label_wrap(
            "Choose Lyra's full-width capsule or Apple Music's centered macOS Tahoe Liquid Glass pill.",
            theme::SMALL,
            t.text3,
        ));
    let logos = segmented_choice(
        "sidebar-logo",
        s.sidebar_logo,
        [
            (SidebarLogo::AppleMusic, "Apple Music"),
            (SidebarLogo::Lyra, "Lyra"),
            (SidebarLogo::None, "None"),
        ],
        264.0,
        t,
        |s, logo, _| s.sidebar_logo = logo,
    );
    let mut sections = vec![theme_palette_section(s, t)];
    if let Some(mode_row) = theme_row {
        sections.push(mode_row);
    }
    sections.extend([
        accent_color_section(s, t),
        playbar_row,
        setting_row("Sidebar logo", logos, t),
        toggle_row(
            "rm-switch",
            "Reduce motion",
            "Use simple crossfades and hold background motion in Now Playing.",
            s.reduce_motion,
            t,
            |s| {
                s.reduce_motion = !s.reduce_motion;
                s.save_soon();
            },
        ),
        toggle_row(
            "rt-switch",
            "Reduce transparency",
            "Draw the sidebar and player as solid panels instead of glass.",
            s.reduce_transparency,
            t,
            |s| {
                s.reduce_transparency = !s.reduce_transparency;
                s.save_soon();
            },
        ),
    ]);
    card_sections(
        "appearance",
        "Appearance",
        "Customize color themes, accents, and interface chrome.",
        sections,
        t,
    )
}

fn desktop_card(s: &Lyra, own_frame: bool, t: Theme) -> El {
    let mut items = vec![
        toggle_row(
            "notify-switch",
            "Track change notifications",
            "Show a desktop notification with artwork when a new song starts while Lyra is in the background.",
            s.notifications,
            t,
            |s| {
                s.notifications = !s.notifications;
                s.save_soon();
            },
        ),
        toggle_row(
            "discord-presence",
            "Discord Rich Presence",
            "Show the song, artist, artwork and progress on your Discord profile while playing. Requires the Discord desktop app.",
            s.discord_presence,
            t,
            Lyra::toggle_discord,
        ),
        toggle_row(
            "mini-ontop-switch",
            "Keep MiniPlayer on top",
            "Float the MiniPlayer above other windows where supported.",
            s.mini.on_top,
            t,
            Lyra::toggle_mini_on_top,
        ),
    ];
    if s.frame_choice(own_frame) {
        let on = s.wants_own_frame();
        let subtitle = if on == s.frame_launch.own_frame {
            "Put the window buttons in Lyra's top bar in place of your desktop's titlebar. Custom KDE button layouts aren't mirrored yet."
        } else {
            "Restart Lyra to apply this change. Custom KDE button layouts aren't mirrored yet."
        };
        items.push(toggle_row_badge(
            "own-frame-switch",
            "Draw Lyra's own window frame",
            Some(kit::beta_badge("window-frame-beta", t)),
            subtitle,
            on,
            t,
            Lyra::toggle_own_frame,
        ));
    }
    card_sections(
        "desktop",
        "Desktop & MiniPlayer",
        "Track notifications and compact floating playback.",
        items,
        t,
    )
}

fn search_card(s: &Lyra, t: Theme) -> El {
    card_sections(
        "search-settings",
        "Search",
        "Live results as you type and inline Tab autocomplete inside the search box.",
        [toggle_row(
            "search-suggestions-popup-switch",
            "Search suggestions dialog",
            "Show a floating popover with query completions and matching artists, albums, and songs while typing. Inline Tab autocomplete always stays available.",
            s.search_suggestions_popup,
            t,
            Lyra::toggle_search_suggestions_popup,
        )],
        t,
    )
}

pub(super) fn toggle_row(
    key: &str,
    title: &str,
    subtitle: &str,
    on: bool,
    t: Theme,
    on_press: impl Fn(&mut Lyra) + Send + Sync + 'static,
) -> El {
    toggle_row_badge(key, title, None, subtitle, on, t, on_press)
}

pub(super) fn toggle_row_badge(
    key: &str,
    title: &str,
    badge: Option<El>,
    subtitle: &str,
    on: bool,
    t: Theme,
    on_press: impl Fn(&mut Lyra) + Send + Sync + 'static,
) -> El {
    let title_el = match badge {
        Some(b) => row()
            .gap(6.0)
            .center_y()
            .flex_wrap()
            .child(kit::label(title, theme::BODY, t.text))
            .child(b),
        None => kit::label(title, theme::BODY, t.text),
    };
    row()
        .w_full()
        .center_y()
        .gap(14.0)
        .child(flex_col().gap(2.0).child(title_el).child(kit::label_wrap(
            subtitle,
            theme::SMALL,
            t.text3,
        )))
        .child(switch(key, title, on, t).on_press(on_press))
}

fn quality_card(s: &Lyra, t: Theme) -> El {
    const OPTS: [(QualityPref, &str, &str, &str); 3] = [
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
    let mut list = col()
        .gap(0.0)
        .w_full()
        .role("radiogroup")
        .label("Audio quality");
    for (idx, (q, title, spec, desc)) in OPTS.into_iter().enumerate() {
        let on = s.pref == q;
        let row_el = row()
            .key(format!("q-{q:?}"))
            .w_full()
            .min_h(48.0)
            .px(10.0)
            .py(8.0)
            .gap(12.0)
            .center_y()
            .radius(8.0)
            .hover(t.hover)
            .motion(theme::SNAP)
            .role("radio")
            .label(title)
            .checked(on)
            .focusable(true)
            .on_press(move |s: &mut Lyra| s.set_quality(q))
            .child(
                el().size(17.0, 17.0)
                    .radius(8.5)
                    .center()
                    .border(
                        if on { 5.0 } else { 1.5 },
                        if on { t.accent } else { t.text3 },
                    )
                    .motion(theme::SNAP),
            )
            .child(
                flex_col()
                    .gap(1.0)
                    .child(kit::label_wrap(title, theme::BODY_STRONG, t.text))
                    .child(kit::label_wrap(desc, theme::SMALL, t.text3)),
            )
            .child(kit::label(
                spec,
                theme::NUM,
                if on { t.text } else { t.text2 },
            ));
        list = list.child(if on {
            row_el.fill(t.accent.alpha(if t.dark { 0.08 } else { 0.06 }))
        } else {
            row_el
        });
        if idx < 2 {
            list = list.child(el().w_full().px(10.0).child(kit::divider_subtle(t)));
        }
    }
    let mut c = settings_card("quality", t)
        .child(card_head(
            "Audio quality",
            "Streaming format for playback. Changing this restarts the current track at the same position.",
            t,
        ))
        .child(list)
        .child(kit::divider_subtle(t))
        .child(toggle_row(
            "dolby-atmos-switch",
            "Dolby Atmos",
            "Play Dolby Atmos when available. Tracks without Atmos use the quality above, and multichannel outputs receive surround audio.",
            s.dolby_atmos,
            t,
            Lyra::toggle_dolby_atmos,
        ));
    if s.dolby_atmos {
        c = c.child(kit::divider_subtle(t).key("atmos-spatial-sep")).child(
            toggle_row(
                "atmos-spatial-switch",
                "Only with surround or Spatial Audio",
                "Play Dolby Atmos on 5.1 and 7.1 outputs, and on headphones with Headphone Spatial Audio. Stereo outputs get the quality above.",
                s.atmos_spatial_only,
                t,
                Lyra::toggle_atmos_spatial_only,
            )
            .key("atmos-spatial-row"),
        );
        let spatial = segmented_choice(
            "spatial-audio",
            s.spatial_audio,
            [
                (SpatialMode::Auto, "Auto"),
                (SpatialMode::On, "On"),
                (SpatialMode::Off, "Off"),
            ],
            180.0,
            t,
            |s, mode, _| s.set_spatial_audio(mode),
        );
        c = c
            .child(kit::divider_subtle(t).key("spatial-audio-sep"))
            .child(
                row()
                    .key("spatial-audio-row")
                    .w_full()
                    .center_y()
                    .gap(14.0)
                    .child(
                        flex_col()
                            .gap(2.0)
                            .child(
                                row()
                                    .gap(6.0)
                                    .center_y()
                                    .flex_wrap()
                                    .child(kit::label(
                                        "Headphone Spatial Audio",
                                        theme::BODY,
                                        t.text,
                                    ))
                                    .child(kit::beta_badge("spatial-beta", t)),
                            )
                            .child(kit::label_wrap(
                                "Virtual 7.1.4 binaural HRTF on 2-channel outputs. Auto enables it on headphones, Bluetooth, and USB DACs.",
                                theme::SMALL,
                                t.text3,
                            )),
                    )
                    .child(spatial),
            );
    }
    c.child_opt(s.quality.as_ref().map(|q| {
        row()
            .key("q-now-row")
            .gap(8.0)
            .center_y()
            .pt(2.0)
            .child(kit::label("Now streaming:", theme::SMALL, t.text3))
            .child(kit::stream_readout("q-now", q, t.text2))
    }))
}

fn account_card(s: &Lyra, w: f32, t: Theme) -> El {
    let mut c = settings_card("account", t).child(card_head(
        "Apple Music account",
        if s.be.mock {
            "Offline demo. Open Lyra without --mock to use your Apple Music account."
        } else {
            "Sign in with your Apple ID to play music, load your library and stream lossless. Your password goes only to Apple and is never saved."
        },
        t,
    ));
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
        return c.child(sign_in_code(s, w, t));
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
            let msg = s.settings.expired_notice().map_or_else(
                || format!("Signed in · storefront {sf} · sign in with your Apple ID again to play music"),
                str::to_owned,
            );
            return c
                .child(status_row(t.amber, msg, Some(sign_out()), t))
                .child(sign_in_form(s, "Sign in", w, t));
        };
        return c.child(status_row(dot, msg, Some(sign_out()), t));
    }
    match &s.settings.account {
        AccountUi::Linking => {
            return c.child(status_row(
                t.amber,
                "Signed in. Loading your library…",
                None,
                t,
            ));
        }
        AccountUi::LinkFailed { message } if s.settings.expired_notice().is_none() => {
            let retry = secondary_btn("acct-retry", None, "Try again", t)
                .on_press(|s: &mut Lyra| s.link_drm_account());
            return c
                .child(status_row(t.amber, message.as_str(), None, t))
                .child(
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
    if !s.be.mock && (!s.settings.restored || s.drm_restoring()) {
        return c.child(status_row(
            t.amber,
            "Restoring your Apple Music account…",
            None,
            t,
        ));
    }
    if !s.native_sign_in_available() {
        let (dot, msg) = match &s.settings.lossless {
            Load::Ready(l) => (t.text3, format!("Sign-in isn't available · {}", l.detail)),
            Load::Failed(e) => (t.red, e.clone()),
            _ => (t.text3, "Checking Apple Music…".to_string()),
        };
        return c.child(status_row(dot, msg, None, t));
    }
    if let Some(notice) = s.settings.expired_notice() {
        c = c.child(status_row(t.amber, notice, Some(sign_out()), t));
    } else if let Some(notice) = &s.settings.session_notice {
        c = c.child(status_row(t.amber, notice.as_str(), None, t));
    }
    c.child(sign_in_form(s, "Sign in", w, t))
}

fn setup_block(s: &Lyra, t: Theme) -> El {
    let err = match &s.settings.drm {
        DrmUi::Failed(msg) => Some(kit::label_wrap(msg, theme::SMALL, t.red)),
        _ => None,
    };
    let action = if s.settings.installing {
        let pct = s
            .settings
            .install
            .as_deref()
            .and_then(|p| p.fraction())
            .map_or(0.0, |f| f * 100.0);
        kit::label(
            format!("Downloading and verifying… {pct:.0}%"),
            theme::BODY,
            t.text2,
        )
    } else {
        accent_btn("runtime-install", None, "Download libraries", t)
            .on_press(|s: &mut Lyra| s.install_runtime())
    };
    col()
        .key("runtime-setup")
        .gap(12.0)
        .w_full()
        .child(kit::label_wrap(
            "Lyra needs Apple’s FairPlay libraries before you can sign in. They download once, about 65 MB, and each file is verified.",
            theme::BODY,
            t.text2,
        ))
        .child_opt(err)
        .child(row().w_full().child(el().grow(1.0)).child(action))
}

pub(super) fn maybe_press(btn: El, busy: bool, on_press: fn(&mut Lyra)) -> El {
    if busy {
        btn.opacity(0.6)
    } else {
        btn.on_press(on_press)
    }
}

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
    col()
        .key("signin-code")
        .gap(12.0)
        .w_full()
        .child(kit::label_wrap("Enter the 6-digit verification code sent to your trusted devices.", theme::BODY, t.text2))
        .child(
            (if w < 420.0 { col() } else { row() })
                .gap(10.0)
                .items_end()
                .w_full()
                .child(field(
                    "f-code",
                    "Verification code",
                    text_input(&s.settings.code, theme::H3.tracking(5.0).features("'tnum' 1"))
                        .key("code-input")
                        .single_line()
                        .placeholder("000000", t.text3)
                        .color(t.text)
                        .on_edit(|s: &mut Lyra| &mut s.settings.code)
                        .on_input_change(|s: &mut Lyra, _| s.on_code_edited())
                        .on_submit(|s: &mut Lyra, _tx: &mut rune::Tx| s.drm_submit_code()),
                    t,
                ))
                .child(maybe_press(verify, busy, Lyra::drm_submit_code)),
        )
        .child(kit::label_wrap(
            "The code appears on your trusted Apple devices after you tap Allow. If it doesn't, turn on Airplane Mode on your iPhone, then open Settings, tap your name, then Sign-In & Security, and tap Get Verification Code.",
            theme::SMALL,
            t.text3,
        ))
        .child_opt(s.settings.code_error.as_deref().map(|err| kit::label_wrap(err, theme::SMALL, t.red)))
        .child(
            row()
                .gap(10.0)
                .center_y()
                .w_full()
                .child(secondary_btn("drm-cancel", None, "Cancel", t).on_press(Lyra::drm_cancel_code))
                .child(el().grow(1.0))
                .child(maybe_press(resend, busy, Lyra::drm_resend_code)),
        )
}

fn sign_in_form(s: &Lyra, cta: &str, w: f32, t: Theme) -> El {
    if s.on_code_step() {
        return sign_in_code(s, w, t);
    }
    let busy = s.settings.drm == DrmUi::Busy;
    let btn = accent_btn(
        "drm-in",
        Some(&icons::LOCK),
        if busy { "Signing in…" } else { cta },
        t,
    );
    let foot = row()
        .gap(12.0)
        .center_y()
        .w_full()
        .child(match &s.settings.drm {
            DrmUi::Failed(e) => kit::label_wrap(e, theme::SMALL, t.red).grow(1.0).shrink(),
            _ => el().grow(1.0),
        })
        .child(maybe_press(btn, busy, Lyra::sign_in));
    col()
        .key("signin-form")
        .gap(12.0)
        .w_full()
        .child(
            (if w < 500.0 { col() } else { row() })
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
        )
        .child(foot)
}

pub(super) fn field(key: &str, lbl: &str, input: El, t: Theme) -> El {
    flex_col()
        .key(key)
        .gap(5.0)
        .w_full()
        .child(kit::label(lbl, theme::SMALL_STRONG, t.text2))
        .child(
            row()
                .h(34.0)
                .px(11.0)
                .center_y()
                .radius(8.0)
                .w_full()
                .min_w(0.0)
                .fill(if t.dark { t.surface_alt } else { t.bg })
                .border(
                    1.0,
                    if t.dark {
                        t.sep
                    } else {
                        Color::BLACK.alpha(0.14)
                    },
                )
                .child(input.label(lbl).grow(1.0).shrink()),
        )
}

pub fn switch(key: &str, lbl: &str, on: bool, t: Theme) -> El {
    let (w, h, k) = (38.0, 22.0, 18.0);
    let inset = (h - k) / 2.0;
    el().key(key)
        .size(w, h)
        .radius(h / 2.0)
        .fill(if on { t.accent } else { t.control })
        .motion(theme::SNAP)
        .role("switch")
        .label(lbl)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{Page, Saved};
    use crate::backend::Backend;
    use rune::{Env, Runtime, TextEdit};

    #[test]
    fn discord_sharing_needs_only_one_switch() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Settings);
        let mut rt = Runtime::new(app, crate::ui::view, (1060.0, 3200.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.5);
        assert!(!rt.state.discord_presence);
        rt.click("discord-presence");
        rt.frame(0.3);
        assert!(rt.state.discord_presence);
        rt.click("discord-presence");
        assert!(!rt.state.discord_presence);
    }

    #[test]
    fn compact_sidebar_keeps_search_and_toggle_on_the_top_row() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Settings);
        let mut rt = Runtime::new(app, crate::ui::view, (1060.0, 2600.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.5);
        let (_, before) = rt.find("sidebar-search-box").unwrap();
        for logo in ["Lyra", "Apple Music"] {
            rt.click(&format!("sidebar-logo-{logo}"));
            rt.frame(0.3);
            assert!(rt.find("sidebar-wordmark").is_some());
            assert_eq!(rt.find("sidebar-search-box").unwrap().1, before);
        }
        rt.click("sidebar-logo-None");
        rt.frame(0.3);
        assert!(rt.find("sidebar-wordmark").is_none());
        let (x, y) = rt.find("sidebar-search-box").unwrap();
        let (bx, by) = rt.find("toggle-sidebar").unwrap();
        assert!(y < before && x < bx && (y - by).abs() < 1.0);
        rt.click("search-input");
        rt.frame(0.3);
        assert_eq!(rt.state.page, Page::Search);
        rt.state.query = TextEdit::new("song");
        rt.frame(0.3);
        rt.click("sidebar-search-clear");
        assert!(rt.state.query.text.is_empty());
        rt.click("toggle-sidebar");
        assert!(!rt.state.sidebar_open);
    }

    #[test]
    fn custom_theme_palette_and_accent_hex_controls_update_state_cleanly() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Settings);
        let mut rt = Runtime::new(app, crate::ui::view, (1060.0, 2200.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.5);

        assert_eq!(rt.state.custom_theme, None);
        assert!(rt.find("theme-palette-default").is_some());
        assert!(rt.find("theme-palette-nord").is_some());
        assert!(rt.find("appearance-mode-row").is_some());

        // Select built-in Nord dark theme: Appearance mode (System/Light/Dark) disappears because
        // fixed-palette custom themes do not support Light/Dark mode toggling.
        rt.click("theme-palette-nord");
        rt.frame(0.3);
        assert_eq!(rt.state.custom_theme.as_deref(), Some("nord"));
        assert!(rt.find("appearance-mode-row").is_none());
        let resolved_nord = rt.state.active_theme(false, 1.0);
        assert!(resolved_nord.dark);
        assert_eq!(resolved_nord.bg, Color::srgb(0x2E3440));

        // Switch to built-in Catppuccin Latte light theme: Appearance mode remains hidden.
        rt.click("theme-palette-catppuccin-latte");
        rt.frame(0.3);
        assert_eq!(rt.state.custom_theme.as_deref(), Some("catppuccin-latte"));
        assert!(rt.find("appearance-mode-row").is_none());
        assert!(!rt.state.active_theme(true, 1.0).dark);

        // Selecting Standard restores Appearance mode (System/Light/Dark) cleanly.
        rt.click("theme-palette-default");
        rt.frame(0.3);
        assert_eq!(rt.state.custom_theme, None);
        assert!(rt.find("appearance-mode-row").is_some());
        rt.click("theme-Dark");
        rt.frame(0.3);
        assert_eq!(rt.state.appearance, Appearance::Dark);

        // Invalid accent hex displays inline error and leaves accent untouched.
        rt.update(|s, _| s.accent_hex_input = TextEdit::new("#zzzzzz"));
        rt.frame(0.2);
        rt.click("accent-hex-apply");
        rt.frame(0.2);
        assert_eq!(rt.state.accent, theme::Accent::Red);
        assert!(rt.state.accent_hex_error.is_some());
        assert!(rt.find("accent-hex-error").is_some());

        // Valid custom accent hex applies Accent::Custom and clears the error.
        rt.update(|s, _| s.accent_hex_input = TextEdit::new("#3b82f6"));
        rt.frame(0.2);
        rt.click("accent-hex-apply");
        rt.frame(0.3);
        assert_eq!(rt.state.accent, theme::Accent::Custom(0x3B82F6));
        assert!(rt.state.accent_hex_error.is_none());
        assert_eq!(rt.state.accent_hex_input.text, "#3B82F6");
        assert!(rt.find("accent-hex-error").is_none());

        // Clicking a preset dot switches back cleanly.
        rt.click("accent-Green");
        rt.frame(0.2);
        assert_eq!(rt.state.accent, theme::Accent::Green);

        // Creating a sample theme in a temp dir reloads it and lets the UI select it.
        let dir = tempfile::tempdir().unwrap();
        rt.update(|s, _| s.create_sample_theme_in(dir.path()));
        rt.frame(0.3);
        assert!(rt.find("theme-palette-user:my-theme").is_some());
        rt.click("theme-palette-user:my-theme");
        rt.frame(0.3);
        assert_eq!(rt.state.custom_theme.as_deref(), Some("user:my-theme"));

        // Narrow window layout renders without panics or overflow.
        let mut narrow_app = Lyra::new(Backend::mock(), Saved::default());
        narrow_app.sync = true;
        narrow_app.boot();
        narrow_app.go(Page::Settings);
        narrow_app.custom_theme = Some("catppuccin-mocha".into());
        narrow_app.accent = theme::Accent::Custom(0xCBA6F7);
        let mut narrow_rt =
            Runtime::new(narrow_app, crate::ui::view, (580.0, 2200.0), Env::default());
        narrow_rt.frame(0.0);
        narrow_rt.frame(0.5);
        assert!(narrow_rt.find("theme-palette-catppuccin-mocha").is_some());
        assert!(narrow_rt.find("accent-hex-apply").is_some());
    }

    #[test]
    fn playbar_style_toggle_switches_live_and_theme_chips_never_shift_vertically() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Settings);
        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 2800.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.5);

        // Regression test for Bug 6 & fixed-palette mode hiding:
        // - Clicking custom theme chips must NEVER shift the chip grid vertically.
        // - Appearance mode (System/Light/Dark) is shown ONLY for Standard and hidden for
        //   fixed-palette custom themes that do not support light/dark toggling.
        assert!(rt.find("appearance-mode-row").is_some());
        let grid_y = |rt: &Runtime<Lyra>| rt.presented("theme-palette-grid").unwrap().0[1];
        let initial_y = grid_y(&rt);
        for (target, expect_mode_visible) in [
            ("theme-palette-nord", false),
            ("theme-palette-catppuccin-latte", false),
            ("theme-palette-catppuccin-mocha", false),
            ("theme-palette-default", true),
            ("theme-Dark", true),
        ] {
            rt.click(target);
            rt.frame(0.3);
            let now_y = grid_y(&rt);
            assert!(
                (now_y - initial_y).abs() < 0.5,
                "theme-palette-grid shifted after clicking {target}: initial y={initial_y}, now y={now_y}"
            );
            assert_eq!(
                rt.find("appearance-mode-row").is_some(),
                expect_mode_visible,
                "Appearance mode row visibility mismatch after clicking {target}"
            );
        }

        // Switching PlaybarStyle in Settings updates the rendered playbar live.
        assert_eq!(rt.state.playbar_style, PlaybarStyle::Floating);
        let floating_rect = rt.presented("player").unwrap().0;
        assert!((floating_rect[3] - crate::ui::BAR_H).abs() < 0.5);

        rt.click("playbar-style-MacOs");
        rt.frame(0.3);
        assert_eq!(rt.state.playbar_style, PlaybarStyle::MacOs);
        let macos_rect = rt.presented("player").unwrap().0;
        assert!((macos_rect[3] - 56.0).abs() < 0.5);
        assert!(((macos_rect[1] + macos_rect[3]) - (2800.0 - crate::ui::INSET)).abs() < 0.5);

        rt.click("playbar-style-Floating");
        rt.frame(0.3);
        assert_eq!(rt.state.playbar_style, PlaybarStyle::Floating);
        let back_rect = rt.presented("player").unwrap().0;
        assert!((back_rect[3] - crate::ui::BAR_H).abs() < 0.5);

        // Selecting a lyrics font updates state and keeps the live preview rendered.
        assert_eq!(rt.state.lyrics_font, theme::LyricsFont::Sans);
        rt.click("lyrics-font-menu");
        rt.frame(0.5);
        rt.click("lyrics-font-Editorial");
        rt.frame(0.2);
        assert_eq!(rt.state.font_menu, None);
        assert_eq!(rt.state.lyrics_font, theme::LyricsFont::Editorial);
        assert!(rt.find("lyrics-font-preview").is_some());

        // Applying a custom system font family works live and validates invalid input.
        rt.update(|s, _| s.custom_font_input = TextEdit::new("Bad;Font"));
        rt.frame(0.1);
        rt.click("lyrics-font-custom-apply");
        rt.frame(0.2);
        assert!(rt.state.custom_font_error.is_some());
        assert!(rt.find("custom-font-error").is_some());

        rt.update(|s, _| s.custom_font_input = TextEdit::new("EB Garamond"));
        rt.frame(0.1);
        rt.click("lyrics-font-custom-apply");
        rt.frame(0.2);
        assert_eq!(
            rt.state.lyrics_font,
            theme::LyricsFont::custom("EB Garamond").unwrap()
        );
        assert!(rt.find("custom-font-error").is_none());

        // A typed font stays in the menu after another one is chosen.
        rt.update(|s, tx| s.set_lyrics_font_tx(theme::LyricsFont::Sans, tx));
        rt.click("lyrics-font-menu");
        rt.frame(0.5);
        rt.click("lyrics-font-Custom");
        rt.frame(0.2);
        assert_eq!(
            rt.state.lyrics_font,
            theme::LyricsFont::custom("EB Garamond").unwrap()
        );

        // Picking a custom palette offers the 1-click "Match <Theme>" accent action.
        rt.click("theme-palette-nord");
        rt.frame(0.2);
        assert!(rt.find("accent-match-theme").is_some());
        rt.click("accent-match-theme");
        rt.frame(0.2);
        assert_eq!(rt.state.accent, theme::Accent::Custom(0x88C0D0));
        assert!(rt.find("accent-match-theme").is_none());
    }

    #[test]
    fn interface_font_and_lyrics_size_and_weight_apply_live() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Settings);
        let mut rt = Runtime::new(app, crate::ui::view, (1200.0, 3200.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.5);

        rt.click("interface-font-menu");
        rt.frame(0.5);
        rt.click("interface-font-Serif");
        rt.frame(0.2);
        assert_eq!(rt.state.interface_font, theme::InterfaceFont::Serif);
        assert_eq!(
            rt.font_families().0,
            theme::InterfaceFont::Serif.families().0
        );

        rt.update(|s, _| s.custom_font_input = TextEdit::new("Fira Sans"));
        rt.frame(0.1);
        rt.click("interface-font-custom-apply");
        rt.frame(0.2);
        assert_eq!(rt.font_families().0, "Fira Sans, Inter");
        assert_eq!(rt.state.lyrics_font, theme::LyricsFont::Sans);

        rt.click("interface-font-menu");
        rt.frame(0.5);
        assert!(rt.find("interface-font-Custom").is_some());
        rt.click("interface-font-Default");
        rt.frame(0.2);
        assert_eq!(rt.font_families().0, "Inter");

        rt.click("lyrics-size-Larger");
        rt.click("lyrics-weight-Bold");
        rt.frame(0.2);
        let ty = rt.state.lyrics_type();
        assert_eq!(ty.size, theme::LyricsSize::Larger);
        assert_eq!(ty.weight, theme::LyricsWeight::Bold);
    }

    #[test]
    fn offline_mode_toggle_works_and_wide_settings_column_is_centered() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Settings);
        let mut rt = Runtime::new(app, crate::ui::view, (2048.0, 1280.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.5);

        let frame = rt.presented("settings-frame").unwrap().0;
        let col_rect = rt.presented("settings").unwrap().0;
        assert!((col_rect[2] - 780.0).abs() < 0.5);
        let left_margin = col_rect[0] - frame[0];
        let right_margin = (frame[0] + frame[2]) - (col_rect[0] + col_rect[2]);
        assert!(
            (left_margin - right_margin).abs() < 1.5,
            "settings column should be centered on wide windows: left={left_margin}, right={right_margin}"
        );

        assert!(!rt.state.offline_mode);
        rt.click("offline-mode-switch");
        rt.frame(0.2);
        assert!(rt.state.offline_mode);
        rt.click("offline-mode-switch");
        rt.frame(0.2);
        assert!(!rt.state.offline_mode);
    }
}
