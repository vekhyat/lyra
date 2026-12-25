//! Lyra's visual system: neutral macOS-style dark & light themes, selectable accents,
//! restrained typography, and artwork palettes used only for full-screen Now Playing.

use std::cell::RefCell;
use std::fmt;
use std::thread::LocalKey;

use lyra_core::Artwork;
use rune::tok::{Family, TextStyle};
use rune::{Anim, AnimExt, Color, Curve, Easing, Spring, oklch};
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::custom_theme::CustomTheme;

const RGB_MASK: u32 = 0x00FF_FFFF;
const WCAG_AA_TEXT: f32 = 4.5;
const WCAG_AA_TARGET: f32 = 4.55;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Accent {
    #[default]
    Red,
    Orange,
    Green,
    Blue,
    Purple,
    Pink,
    /// User-supplied sRGB hex color (`0x00RRGGBB`), derived into WCAG-safe tokens in OKLCH.
    Custom(u32),
}

impl Accent {
    pub const OPTIONS: [(Self, &'static str); 6] = [
        (Self::Red, "Red"),
        (Self::Orange, "Orange"),
        (Self::Green, "Green"),
        (Self::Blue, "Blue"),
        (Self::Purple, "Purple"),
        (Self::Pink, "Pink"),
    ];

    pub const fn custom(rgb: u32) -> Self {
        Self::Custom(rgb & RGB_MASK)
    }

    // Solid controls use white glyphs. Text needs a lighter shade on dark surfaces.
    pub fn colors(self, dark: bool) -> (Color, Color) {
        let (bg, surface) = if dark {
            (Color::srgb(0x1E1E1E), Color::srgb(0x272729))
        } else {
            (Color::srgb(0xFFFFFF), Color::srgb(0xF5F5F7))
        };
        self.colors_on(dark, bg, surface)
    }

    /// Derives `(fill, accent_text)` guaranteed to be legible on solid controls (white foreground)
    /// and over the active theme's `bg` and `surface` colors.
    pub fn colors_on(self, dark: bool, bg: Color, surface: Color) -> (Color, Color) {
        match self {
            Self::Custom(rgb) => custom_accent_colors(rgb & RGB_MASK, dark, bg, surface),
            preset => {
                let (fill, light_text, dark_text) = match preset {
                    Self::Red => (if dark { 0xFA2D48 } else { 0xE8243E }, 0xC91430, 0xFF7183),
                    Self::Orange => (0xC55305, 0xA34200, 0xFFA456),
                    Self::Green => (0x148354, 0x096943, 0x53D99A),
                    Self::Blue => (0x1470DB, 0x075BBF, 0x69AEFF),
                    Self::Purple => (0x8451D4, 0x6C35B9, 0xBE98FF),
                    Self::Pink => (0xCE317F, 0xAC1F68, 0xFF83BC),
                    Self::Custom(_) => unreachable!(),
                };
                let fill = Color::srgb(fill);
                let raw_text = Color::srgb(if dark { dark_text } else { light_text });
                let accent_text = if min_contrast(raw_text, bg, surface) >= WCAG_AA_TEXT {
                    raw_text
                } else {
                    let [l0, c0, h0] = to_oklch(raw_text);
                    clamp_accent_text_oklch(l0, c0, h0, dark, bg, surface)
                };
                (fill, accent_text)
            }
        }
    }
}

impl Serialize for Accent {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match *self {
            Self::Red => serializer.serialize_str("Red"),
            Self::Orange => serializer.serialize_str("Orange"),
            Self::Green => serializer.serialize_str("Green"),
            Self::Blue => serializer.serialize_str("Blue"),
            Self::Purple => serializer.serialize_str("Purple"),
            Self::Pink => serializer.serialize_str("Pink"),
            Self::Custom(rgb) => serializer.serialize_str(&format_accent_hex(rgb)),
        }
    }
}

impl<'de> Deserialize<'de> for Accent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct AccentVisitor;

        #[derive(Deserialize)]
        #[serde(untagged)]
        enum CustomPayload {
            Number(u64),
            Text(String),
        }

        impl<'de> Visitor<'de> for AccentVisitor {
            type Value = Accent;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an accent preset name, hex color string, or {\"Custom\": rgb}")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                match v {
                    "Red" => Ok(Accent::Red),
                    "Orange" => Ok(Accent::Orange),
                    "Green" => Ok(Accent::Green),
                    "Blue" => Ok(Accent::Blue),
                    "Purple" => Ok(Accent::Purple),
                    "Pink" => Ok(Accent::Pink),
                    other => parse_accent_hex(other)
                        .map(Accent::custom)
                        .ok_or_else(|| E::custom(format!("invalid accent '{other}'"))),
                }
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut rgb = None;
                while let Some(key) = map.next_key::<String>()? {
                    if key != "Custom" {
                        return Err(de::Error::unknown_field(&key, &["Custom"]));
                    }
                    if rgb.is_some() {
                        return Err(de::Error::duplicate_field("Custom"));
                    }
                    let parsed = match map.next_value::<CustomPayload>()? {
                        CustomPayload::Number(n) if n <= u32::MAX as u64 => n as u32 & RGB_MASK,
                        CustomPayload::Number(n) => {
                            return Err(de::Error::custom(format!("rgb value out of range: {n}")));
                        }
                        CustomPayload::Text(s) => parse_accent_hex(&s).ok_or_else(|| {
                            de::Error::custom(format!("invalid accent hex '{s}'"))
                        })?,
                    };
                    rgb = Some(parsed);
                }
                rgb.map(Accent::custom)
                    .ok_or_else(|| de::Error::missing_field("Custom"))
            }
        }

        deserializer.deserialize_any(AccentVisitor)
    }
}

/// Parses `#RRGGBB`, `RRGGBB`, `#RGB`, or `RGB` (ignoring surrounding whitespace) into `0x00RRGGBB`.
pub fn parse_accent_hex(input: &str) -> Option<u32> {
    let trimmed = input.trim();
    let hex = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    match hex.len() {
        6 => u32::from_str_radix(hex, 16).ok().map(|v| v & RGB_MASK),
        3 => {
            let v = u32::from_str_radix(hex, 16).ok()?;
            let r = (v >> 8) & 0xF;
            let g = (v >> 4) & 0xF;
            let b = v & 0xF;
            Some(((r * 0x11) << 16) | ((g * 0x11) << 8) | (b * 0x11))
        }
        _ => None,
    }
}

/// Formats `0x00RRGGBB` as uppercase `#RRGGBB`.
pub fn format_accent_hex(rgb: u32) -> String {
    format!("#{:06X}", rgb & RGB_MASK)
}

/// WCAG 2.1 contrast ratio of `fg` (composited in sRGB if translucent) over opaque `bg`.
pub fn contrast_ratio(fg: Color, bg: Color) -> f32 {
    fn enc(c: f32) -> f32 {
        let c = c.clamp(0.0, 1.0);
        if c <= 0.0031308 {
            12.92 * c
        } else {
            1.055 * c.powf(1.0 / 2.4) - 0.055
        }
    }
    fn dec(c: f32) -> f32 {
        let c = c.clamp(0.0, 1.0);
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }
    let a = fg.a.clamp(0.0, 1.0);
    let mix = |f: f32, b: f32| dec(enc(f) * a + enc(b) * (1.0 - a));
    let painted = Color {
        r: mix(fg.r, bg.r),
        g: mix(fg.g, bg.g),
        b: mix(fg.b, bg.b),
        a: 1.0,
    };
    let (hi, lo) = {
        let (x, y) = (painted.luminance(), bg.luminance());
        if x > y { (x, y) } else { (y, x) }
    };
    (hi + 0.05) / (lo + 0.05)
}

fn min_contrast(fg: Color, bg: Color, surface: Color) -> f32 {
    contrast_ratio(fg, bg).min(contrast_ratio(fg, surface))
}

pub(crate) fn to_oklch(c: Color) -> [f32; 3] {
    let [l, a, b, _] = c.to_oklab();
    let chroma = (a * a + b * b).sqrt();
    let hue = if chroma > 1e-4 {
        b.atan2(a).to_degrees()
    } else {
        0.0
    };
    [l, chroma, hue]
}

fn oklch_to_linear_srgb(l: f32, c: f32, h_deg: f32) -> [f32; 3] {
    let rad = h_deg.to_radians();
    let a = c * rad.cos();
    let b = c * rad.sin();
    let l_ = l + 0.396_337_78 * a + 0.215_803_76 * b;
    let m_ = l - 0.105_561_35 * a - 0.063_854_17 * b;
    let s_ = l - 0.089_484_18 * a - 1.291_485_5 * b;
    let l3 = l_ * l_ * l_;
    let m3 = m_ * m_ * m_;
    let s3 = s_ * s_ * s_;
    [
        4.076_741_7 * l3 - 3.307_711_6 * m3 + 0.230_969_93 * s3,
        -1.268_438 * l3 + 2.609_757_4 * m3 - 0.341_319_4 * s3,
        -0.004_196_086_4 * l3 - 0.703_418_6 * m3 + 1.707_614_7 * s3,
    ]
}

fn in_srgb_gamut(rgb: [f32; 3]) -> bool {
    const EPS: f32 = 1e-4;
    rgb.into_iter().all(|v| (-EPS..=1.0 + EPS).contains(&v))
}

/// Evaluates OKLCH while shrinking chroma into the sRGB gamut so lightness clamps preserve hue.
pub(crate) fn oklch_gamut(l: f32, c: f32, h_deg: f32) -> Color {
    let l = l.clamp(0.0, 1.0);
    let c = c.max(0.0);
    if c <= 1e-4 || l <= 1e-4 || l >= 1.0 - 1e-4 {
        return oklch(l, 0.0, 0.0);
    }
    if in_srgb_gamut(oklch_to_linear_srgb(l, c, h_deg)) {
        return oklch(l, c, h_deg);
    }
    let (mut lo, mut hi) = (0.0f32, c);
    for _ in 0..16 {
        let mid = 0.5 * (lo + hi);
        if in_srgb_gamut(oklch_to_linear_srgb(l, mid, h_deg)) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    oklch(l, lo, h_deg)
}

/// The exact values of `N` colours, as part of a cache key.
type Bits<const N: usize> = [[u32; 4]; N];

/// The latest results of a colour search, newest last.
type Memo<K, V> = RefCell<Vec<(K, V)>>;

/// `build()`, or its earlier result for the same `key`. Views resolve the same one or two themes
/// on every commit, and each search tries dozens of colours.
fn memoized<K: PartialEq, V: Copy>(
    cache: &'static LocalKey<Memo<K, V>>,
    key: K,
    build: impl FnOnce() -> V,
) -> V {
    const KEEP: usize = 16;
    cache.with_borrow_mut(|entries| {
        if let Some((_, v)) = entries.iter().find(|(k, _)| *k == key) {
            return *v;
        }
        let v = build();
        if entries.len() == KEEP {
            entries.remove(0);
        }
        entries.push((key, v));
        v
    })
}

/// `c`'s exact value, for cache and memo keys.
pub fn color_bits(c: Color) -> [u32; 4] {
    [c.r, c.g, c.b, c.a].map(f32::to_bits)
}

fn custom_accent_colors(rgb: u32, dark: bool, bg: Color, surface: Color) -> (Color, Color) {
    thread_local! {
        static CACHE: Memo<(u32, bool, Bits<2>), (Color, Color)> = const { RefCell::new(Vec::new()) };
    }
    memoized(&CACHE, (rgb, dark, [bg, surface].map(color_bits)), || {
        search_accent_colors(rgb, dark, bg, surface)
    })
}

fn search_accent_colors(rgb: u32, dark: bool, bg: Color, surface: Color) -> (Color, Color) {
    let base = Color::srgb(rgb);
    let [l0, c0, h0] = to_oklch(base);

    // Solid button fill: keep enough lightness that black/very dark inputs stay visible on dark
    // surfaces, and darken light/yellow/cyan inputs in OKLCH so white labels stay >= 4.5:1.
    let min_fill_l = if dark { 0.36 } else { 0.26 };
    let fill_start = l0.max(min_fill_l);
    let fill_candidate = oklch_gamut(fill_start, c0, h0);
    let fill = if contrast_ratio(Color::WHITE, fill_candidate) >= WCAG_AA_TEXT {
        fill_candidate
    } else {
        let (mut lo, mut hi) = (0.0f32, fill_start);
        for _ in 0..22 {
            let mid = 0.5 * (lo + hi);
            if contrast_ratio(Color::WHITE, oklch_gamut(mid, c0, h0)) >= WCAG_AA_TARGET {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        oklch_gamut(lo, c0, h0)
    };

    let accent_text = clamp_accent_text_oklch(l0, c0, h0, dark, bg, surface);
    (fill, accent_text)
}

fn clamp_accent_text_oklch(
    l0: f32,
    c0: f32,
    h0: f32,
    dark: bool,
    bg: Color,
    surface: Color,
) -> Color {
    if dark {
        let start = l0.clamp(0.62, 0.90);
        let candidate = oklch_gamut(start, c0, h0);
        if min_contrast(candidate, bg, surface) >= WCAG_AA_TEXT {
            return candidate;
        }
        let (mut lo, mut hi) = (start, 1.0f32);
        for _ in 0..22 {
            let mid = 0.5 * (lo + hi);
            if min_contrast(oklch_gamut(mid, c0, h0), bg, surface) >= WCAG_AA_TARGET {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        oklch_gamut(hi, c0, h0)
    } else {
        let start = l0.clamp(0.24, 0.62);
        let candidate = oklch_gamut(start, c0, h0);
        if min_contrast(candidate, bg, surface) >= WCAG_AA_TEXT {
            return candidate;
        }
        let (mut lo, mut hi) = (0.0f32, start);
        for _ in 0..22 {
            let mid = 0.5 * (lo + hi);
            if min_contrast(oklch_gamut(mid, c0, h0), bg, surface) >= WCAG_AA_TARGET {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        oklch_gamut(lo, c0, h0)
    }
}

fn derive_readable_text(
    text: Color,
    bg: Color,
    surface: Color,
    base_alpha: f32,
    min_ratio: f32,
) -> Color {
    thread_local! {
        static CACHE: Memo<(Bits<3>, [u32; 2]), Color> = const { RefCell::new(Vec::new()) };
    }
    let key = (
        [text, bg, surface].map(color_bits),
        [base_alpha, min_ratio].map(f32::to_bits),
    );
    memoized(&CACHE, key, || {
        search_readable_text(text, bg, surface, base_alpha, min_ratio)
    })
}

fn search_readable_text(
    text: Color,
    bg: Color,
    surface: Color,
    base_alpha: f32,
    min_ratio: f32,
) -> Color {
    let base = text.alpha(base_alpha);
    if min_contrast(base, bg, surface) >= min_ratio {
        return base;
    }
    let (mut lo, mut hi) = (base_alpha, 1.0f32);
    for _ in 0..16 {
        let mid = 0.5 * (lo + hi);
        if min_contrast(text.alpha(mid), bg, surface) >= min_ratio + 0.05 {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    text.alpha(hi)
}

/// All surface, border, text and accent tokens for the current appearance (dark or light).
#[derive(Clone, Copy, Debug)]
pub struct Theme {
    pub dark: bool,
    pub hair: f32,
    /// Solid content background (`#1E1E1E` dark / `#FFFFFF` light).
    pub bg: Color,
    /// Grouped cards, popovers, search box.
    pub surface: Color,
    /// Recessed input / segmented track surface.
    pub surface_alt: Color,
    /// Neutral rounded-rect selection fill in the sidebar.
    pub sidebar_sel: Color,
    /// Subtle alternating row fill in track lists.
    pub row_alt: Color,
    pub hover: Color,
    pub press: Color,
    /// Primary hairline divider (toolbar bottom, sidebar right, page header).
    pub sep: Color,
    /// Lighter hairline divider between track rows.
    pub sep_subtle: Color,
    /// Subtle 1 px border around album artwork.
    pub art_border: Color,
    /// Monochrome outlined badge border (Lossless / Hi-Res / Atmos).
    pub badge_border: Color,
    pub text: Color,
    pub text2: Color,
    pub text3: Color,
    /// Neutral control background (switches off, secondary buttons).
    pub control: Color,
    /// Active segmented control indicator fill over `surface_alt`.
    pub seg_active: Color,
    /// Slider / scrubber unfilled track.
    pub track: Color,
    /// Accent fill for Play / Shuffle buttons, progress fill, active switches.
    pub accent: Color,
    /// Accent tuned for text, artist links, sidebar icons and active lyric highlights.
    pub accent_text: Color,
    pub shadow: Color,
    pub shadow_soft: Color,
    pub green: Color,
    pub amber: Color,
    pub red: Color,
    /// Liquid Glass chrome (sidebar, player capsule, floating buttons, inspector).
    pub glass: Glass,
    /// The app or the system asks for less motion.
    pub reduced_motion: bool,
}

/// Tokens for the Liquid Glass chrome. `solid` is set under Reduce Transparency: panels then
/// draw an opaque fill with the same rim and shadow, and no backdrop blur.
#[derive(Clone, Copy, Debug)]
pub struct Glass {
    pub solid: bool,
    /// Tint over the blurred backdrop for large panels (sidebar, inspector).
    pub panel: Color,
    /// Heavier tint for the player capsule, so its text stays legible over busy artwork.
    pub bar: Color,
    /// Small floating capsule buttons.
    pub button: Color,
    /// Opaque fallback under Reduce Transparency.
    pub opaque: Color,
    /// Specular rim: lit top edge fading to a faint bottom edge.
    pub rim_top: Color,
    pub rim_bottom: Color,
    /// Inner top highlight (inset shadow) that reads as the glass's thickness.
    pub sheen: Color,
    /// Contact and ambient drop shadows.
    pub contact: Color,
    pub ambient: Color,
    /// Backdrop filter: saturation and brightness lift of what is seen through the glass.
    pub saturate: f32,
    pub brighten: f32,
    /// Selection fill inside glass (sidebar rows, toggled buttons).
    pub sel: Color,
    pub hover: Color,
}

impl Theme {
    /// Opaque chrome for Reduce Transparency.
    pub fn solid_chrome(mut self) -> Self {
        self.glass.solid = true;
        self
    }

    pub fn resolve(dark: bool, scale: f32, color: Accent) -> Self {
        let (accent, accent_text) = color.colors(dark);
        let hair = (1.0 / scale.max(1.0)).min(1.0);
        let ink = if dark { Color::WHITE } else { Color::BLACK };
        macro_rules! pick {
            ($d:expr, $l:expr) => {
                if dark { $d } else { $l }
            };
        }
        Self {
            dark,
            hair,
            bg: Color::srgb(pick!(0x1E1E1E, 0xFFFFFF)),
            surface: Color::srgb(pick!(0x272729, 0xF5F5F7)),
            surface_alt: Color::srgb(pick!(0x1C1C1E, 0xEBEBF0)),
            sidebar_sel: ink.alpha(pick!(0.11, 0.085)),
            row_alt: ink.alpha(pick!(0.028, 0.024)),
            hover: ink.alpha(pick!(0.06, 0.045)),
            press: ink.alpha(pick!(0.10, 0.08)),
            sep: ink.alpha(0.095),
            sep_subtle: ink.alpha(0.065),
            art_border: ink.alpha(pick!(0.10, 0.09)),
            badge_border: ink.alpha(0.24),
            text: Color::srgb(pick!(0xF5F5F7, 0x1D1D1F)),
            // Secondary stays a step above tertiary. Tertiary is the quietest
            // label that still clears 4.5:1 on the lightest dark surface.
            text2: ink.alpha(pick!(0.64, 0.68)),
            text3: ink.alpha(pick!(0.52, 0.55)),
            control: ink.alpha(pick!(0.11, 0.075)),
            seg_active: if dark {
                Color::srgb(0x3A3A3D)
            } else {
                Color::WHITE
            },
            track: ink.alpha(pick!(0.18, 0.16)),
            accent,
            accent_text,
            shadow: Color::BLACK.alpha(pick!(0.42, 0.16)),
            shadow_soft: Color::BLACK.alpha(pick!(0.22, 0.08)),
            green: Color::srgb(pick!(0x30D158, 0x248A3D)),
            amber: Color::srgb(pick!(0xFFD60A, 0xB25000)),
            red: Color::srgb(pick!(0xFF453A, 0xD70015)),
            glass: Glass {
                solid: false,
                panel: Color::srgba(pick!(0x2A2A_2CA8, 0xF7F7_F9A6)),
                bar: Color::srgba(pick!(0x2222_25D8, 0xF9F9_FBE0)),
                button: Color::srgba(pick!(0x3030_32B8, 0xFFFF_FFC0)),
                opaque: Color::srgb(pick!(0x29292B, 0xF4F4F6)),
                rim_top: Color::WHITE.alpha(pick!(0.20, 0.96)),
                rim_bottom: ink.alpha(pick!(0.04, 0.10)),
                sheen: Color::WHITE.alpha(pick!(0.09, 0.74)),
                contact: Color::BLACK.alpha(pick!(0.32, 0.12)),
                ambient: Color::BLACK.alpha(pick!(0.34, 0.15)),
                saturate: pick!(1.7, 1.8),
                brighten: pick!(1.06, 1.04),
                sel: ink.alpha(pick!(0.12, 0.075)),
                hover: ink.alpha(pick!(0.07, 0.045)),
            },
            reduced_motion: false,
        }
    }

    /// Resolves a built-in or user JSON [`CustomTheme`] into a complete [`Theme`], deriving
    /// contrast-checked accent and muted text tokens against the palette's own `bg` and `surface`.
    pub fn resolve_custom(palette: &CustomTheme, scale: f32, color: Accent) -> Self {
        let dark = palette.dark;
        let hair = (1.0 / scale.max(1.0)).min(1.0);
        let bg = Color::srgb(palette.bg & RGB_MASK);
        let surface = Color::srgb(palette.surface & RGB_MASK);
        let surface_alt = Color::srgb(palette.surface_alt & RGB_MASK);
        let text = Color::srgb(palette.text & RGB_MASK);
        let ink = text;
        macro_rules! pick {
            ($d:expr, $l:expr) => {
                if dark { $d } else { $l }
            };
        }
        let text2 = palette
            .text2
            .map(|rgb| Color::srgb(rgb & RGB_MASK))
            .unwrap_or_else(|| derive_readable_text(text, bg, surface, pick!(0.72, 0.76), 5.5));
        let text3 = palette
            .text3
            .map(|rgb| Color::srgb(rgb & RGB_MASK))
            .unwrap_or_else(|| {
                derive_readable_text(text, bg, surface, pick!(0.56, 0.60), WCAG_AA_TEXT)
            });
        let (accent, accent_text) = color.colors_on(dark, bg, surface);
        let panel_base = Color::srgb(palette.glass_panel.unwrap_or(palette.surface) & RGB_MASK);
        let bar_base = Color::srgb(palette.glass_bar.unwrap_or(palette.bg) & RGB_MASK);
        Self {
            dark,
            hair,
            bg,
            surface,
            surface_alt,
            sidebar_sel: ink.alpha(pick!(0.12, 0.085)),
            row_alt: ink.alpha(pick!(0.032, 0.028)),
            hover: ink.alpha(pick!(0.065, 0.05)),
            press: ink.alpha(pick!(0.11, 0.085)),
            sep: ink.alpha(0.11),
            sep_subtle: ink.alpha(pick!(0.075, 0.07)),
            art_border: ink.alpha(pick!(0.11, 0.10)),
            badge_border: ink.alpha(0.26),
            text,
            text2,
            text3,
            control: ink.alpha(pick!(0.12, 0.08)),
            seg_active: if dark { surface.mix(text, 0.10) } else { bg },
            track: ink.alpha(pick!(0.18, 0.16)),
            accent,
            accent_text,
            shadow: Color::BLACK.alpha(pick!(0.44, 0.16)),
            shadow_soft: Color::BLACK.alpha(pick!(0.24, 0.08)),
            green: Color::srgb(palette.green.unwrap_or(pick!(0x30D158, 0x248A3D)) & RGB_MASK),
            amber: Color::srgb(palette.amber.unwrap_or(pick!(0xFFD60A, 0xB25000)) & RGB_MASK),
            red: Color::srgb(palette.red.unwrap_or(pick!(0xFF453A, 0xD70015)) & RGB_MASK),
            glass: Glass {
                solid: false,
                panel: panel_base.alpha(pick!(0.68, 0.68)),
                bar: bar_base.alpha(pick!(0.85, 0.88)),
                button: panel_base.alpha(pick!(0.74, 0.78)),
                opaque: panel_base,
                rim_top: Color::WHITE.alpha(pick!(0.19, 0.92)),
                rim_bottom: ink.alpha(pick!(0.045, 0.10)),
                sheen: Color::WHITE.alpha(pick!(0.08, 0.68)),
                contact: Color::BLACK.alpha(pick!(0.32, 0.12)),
                ambient: Color::BLACK.alpha(pick!(0.34, 0.15)),
                saturate: pick!(1.65, 1.75),
                brighten: pick!(1.05, 1.03),
                sel: ink.alpha(pick!(0.13, 0.08)),
                hover: ink.alpha(pick!(0.075, 0.05)),
            },
            reduced_motion: false,
        }
    }
}

// ── Typography ───────────────────────────────────────────────────────────────

pub const PAGE_TITLE: TextStyle = TextStyle::new(28.0, 720.0).tracking(-0.55).lh(34.0);
pub const ALBUM_TITLE: TextStyle = TextStyle::new(26.0, 720.0).tracking(-0.45).lh(31.0);
pub const SECTION: TextStyle = TextStyle::new(20.0, 700.0).tracking(-0.3).lh(25.0);
pub const ARTIST_LINK: TextStyle = TextStyle::new(20.0, 480.0).tracking(-0.2).lh(25.0);
pub const H3: TextStyle = TextStyle::new(16.0, 620.0).tracking(-0.15);
pub const BODY: TextStyle = TextStyle::new(13.5, 440.0);
pub const BODY_STRONG: TextStyle = TextStyle::new(13.5, 600.0);
pub const CARD_TITLE: TextStyle = TextStyle::new(13.0, 560.0);
pub const CARD_SUB: TextStyle = TextStyle::new(12.5, 440.0);
pub const SIDEBAR_ITEM: TextStyle = TextStyle::new(13.0, 480.0);
pub const SIDEBAR_ITEM_ON: TextStyle = TextStyle::new(13.0, 600.0);
pub const SIDEBAR_SECTION: TextStyle = TextStyle::new(11.5, 620.0);
pub const SMALL: TextStyle = TextStyle::new(12.0, 450.0);
pub const SMALL_STRONG: TextStyle = TextStyle::new(12.0, 600.0);
pub const TINY: TextStyle = TextStyle::new(10.5, 520.0);
pub const NUM: TextStyle = TextStyle::new(12.0, 460.0).features("'tnum' 1");
pub const NUM_TINY: TextStyle = TextStyle::new(10.5, 500.0).features("'tnum' 1");

/// Lyra's bundled interface typeface.
const DEFAULT_SANS: &str = "Inter";
/// Families behind Rune's mono slot. The interface font setting leaves them alone.
const DEFAULT_MONO: &str = "ui-monospace";
/// Sans lyrics name their typeface, so changing the interface font leaves them alone.
/// Fonts bundled with Lyra (`scripts/build-fonts.sh`). Each has every weight the lyrics settings
/// can ask for. Letters they lack come from the system.
const BUNDLED_FONTS: [&[u8]; 8] = [
    include_bytes!("../assets/fonts/Sans.ttf"),
    include_bytes!("../assets/fonts/Serif.ttf"),
    include_bytes!("../assets/fonts/Poetic.ttf"),
    include_bytes!("../assets/fonts/Editorial.ttf"),
    include_bytes!("../assets/fonts/Display.ttf"),
    include_bytes!("../assets/fonts/Script.ttf"),
    include_bytes!("../assets/fonts/Rounded.ttf"),
    include_bytes!("../assets/fonts/Mono.ttf"),
];

/// Makes the bundled fonts available. Call it before the first frame.
pub fn add_bundled_fonts() {
    for bytes in BUNDLED_FONTS {
        rune::text::full_faces::add_static_font(bytes);
    }
}

/// Apple Music sets lyrics in SF Pro, which only Apple may distribute. It is used where the
/// user installed it. Inter's display cut, bundled as `Lyra Sans`, is the closest open font.
const LYRICS_SANS_FAMILIES: &str = "SF Pro Display, SF Pro, Lyra Sans, Inter";
const SERIF_FAMILIES: &str = "Lyra Serif, Noto Serif, serif";
const POETIC_FAMILIES: &str = "Lyra Poetic, Noto Serif, serif";
const EDITORIAL_FAMILIES: &str = "Lyra Editorial, Noto Serif, serif";
const DISPLAY_FAMILIES: &str = "Lyra Display, Inter";
const SCRIPT_FAMILIES: &str = "Lyra Script, Noto Serif, serif";
const ROUNDED_FAMILIES: &str = "Lyra Rounded, Noto Sans, sans-serif";
const MONO_FAMILIES: &str = "Lyra Mono, monospace";

/// Maximum length in bytes of a user-entered custom font family or CSS fallback stack.
pub const MAX_CUSTOM_FONT_NAME_BYTES: usize = 120;
const MAX_INTERNED_CUSTOM_FONTS: usize = 128;

/// Sanitizes and interns a user-supplied font family name (or comma-separated fallback stack)
/// into a bounded process-wide `&'static str` table for `rune::Family::Named`.
pub fn intern_custom_font_family(raw: &str) -> Result<&'static str, &'static str> {
    let mut normalized = String::with_capacity(raw.len().min(MAX_CUSTOM_FONT_NAME_BYTES));
    let mut prev_space = true;
    for ch in raw.trim().chars() {
        if ch.is_control() || matches!(ch, ';' | '{' | '}' | '\\' | '<' | '>') {
            return Err("Font name contains unsupported characters.");
        }
        if ch.is_whitespace() {
            if !prev_space {
                normalized.push(' ');
                prev_space = true;
            }
        } else {
            normalized.push(ch);
            prev_space = false;
        }
    }
    let normalized = normalized.trim();
    if normalized.is_empty() {
        return Err("Enter a font family name (e.g. Playfair Display or JetBrains Mono).");
    }
    if normalized.len() > MAX_CUSTOM_FONT_NAME_BYTES {
        return Err("Font family name is too long (max 120 characters).");
    }

    static POOL: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<&'static str>>> =
        std::sync::OnceLock::new();
    let pool = POOL.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
    let mut guard = pool.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&existing) = guard.get(normalized) {
        return Ok(existing);
    }
    if guard.len() >= MAX_INTERNED_CUSTOM_FONTS {
        return Err("Custom font limit reached for this session; restart Lyra to add more.");
    }
    let leaked: &'static str = Box::leak(normalized.to_owned().into_boxed_str());
    guard.insert(leaked);
    Ok(leaked)
}

/// User-selectable typography preset or custom installed/loaded font for Lyrics views.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum LyricsFont {
    /// Clean modern sans-serif (default Apple Music look).
    #[default]
    Sans,
    /// Warm classic editorial serif.
    Serif,
    /// Expressive italic serif for a poetic liner-notes feel.
    Italic,
    /// Refined light-weight magazine serif with generous tracking.
    Editorial,
    /// Heavy high-impact geometric display sans.
    Display,
    /// Expressive lyrical calligraphy / cursive.
    Script,
    /// Soft rounded geometric sans.
    Rounded,
    /// Crisp studio monospace lyric sheet.
    Mono,
    /// User-chosen system font family or `.ttf`/`.otf`/`.ttc` face from `~/.config/lyra/fonts/`.
    Custom(&'static str),
}

/// How a font setting is stored: a preset's name, or `{"Custom": "Family Name"}`.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum FontWire {
    Preset(String),
    Custom {
        #[serde(rename = "Custom")]
        custom: String,
    },
}

impl FontWire {
    fn new(preset: &str, custom: Option<&str>) -> Self {
        match custom {
            Some(name) => Self::Custom {
                custom: name.to_owned(),
            },
            None => Self::Preset(preset.to_owned()),
        }
    }
}

impl Serialize for LyricsFont {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        FontWire::new(self.key_suffix(), self.custom_name()).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for LyricsFont {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        match FontWire::deserialize(deserializer)? {
            FontWire::Preset(name) => Self::OPTIONS
                .into_iter()
                .find(|f| f.key_suffix() == name)
                .ok_or_else(|| D::Error::custom(format!("unknown lyrics font preset: {name}"))),
            FontWire::Custom { custom } => Self::custom(&custom).map_err(D::Error::custom),
        }
    }
}

impl LyricsFont {
    pub const OPTIONS: [Self; 8] = [
        Self::Sans,
        Self::Serif,
        Self::Italic,
        Self::Editorial,
        Self::Display,
        Self::Script,
        Self::Rounded,
        Self::Mono,
    ];

    /// Creates a validated custom lyrics font backed by a system or `~/.config/lyra/fonts/` family.
    pub fn custom(name: &str) -> Result<Self, &'static str> {
        intern_custom_font_family(name).map(Self::Custom)
    }

    pub const fn custom_name(self) -> Option<&'static str> {
        match self {
            Self::Custom(name) => Some(name),
            _ => None,
        }
    }

    pub const fn key_suffix(self) -> &'static str {
        match self {
            Self::Sans => "Sans",
            Self::Serif => "Serif",
            Self::Italic => "Italic",
            Self::Editorial => "Editorial",
            Self::Display => "Display",
            Self::Script => "Script",
            Self::Rounded => "Rounded",
            Self::Mono => "Mono",
            Self::Custom(_) => "Custom",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Sans => "Sans",
            Self::Serif => "Serif",
            Self::Italic => "Poetic",
            Self::Editorial => "Editorial",
            Self::Display => "Display",
            Self::Script => "Script",
            Self::Rounded => "Rounded",
            Self::Mono => "Mono",
            Self::Custom(name) => name,
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::Sans => "Clean sans-serif",
            Self::Serif => "Classic serif",
            Self::Italic => "Italic serif",
            Self::Editorial => "Refined magazine",
            Self::Display => "Bold geometric",
            Self::Script => "Lyrical script",
            Self::Rounded => "Soft rounded",
            Self::Mono => "Studio monospace",
            Self::Custom(_) => "Custom font",
        }
    }

    /// The font at `size` points, as Sans would look at that size. Fonts with smaller letters
    /// are set larger, so that one lyrics size looks the same in all of them.
    const fn style(self, size: f32) -> TextStyle {
        // Scale to match Sans, weight, tracking and line height, the last two in ems.
        let (families, scale, weight, tracking, lh) = match self {
            Self::Sans => (LYRICS_SANS_FAMILIES, 1.0, 700.0, -0.015, 1.32),
            Self::Serif => (SERIF_FAMILIES, 1.1, 640.0, -0.005, 1.3),
            Self::Italic => (POETIC_FAMILIES, 1.04, 620.0, -0.003, 1.32),
            Self::Editorial => (EDITORIAL_FAMILIES, 1.28, 500.0, 0.004, 1.3),
            Self::Display => (DISPLAY_FAMILIES, 1.12, 720.0, -0.015, 1.24),
            Self::Script => (SCRIPT_FAMILIES, 1.3, 560.0, 0.0, 1.3),
            Self::Rounded => (ROUNDED_FAMILIES, 1.08, 700.0, 0.0, 1.32),
            Self::Mono => (MONO_FAMILIES, 0.92, 620.0, -0.01, 1.42),
            Self::Custom(name) => (name, 1.02, 650.0, -0.005, 1.33),
        };
        let size = size * scale;
        let style = TextStyle::new(size, weight)
            .family(Family::Named(families))
            .tracking(size * tracking)
            .lh(size * lh);
        match self {
            Self::Italic => style.italic(),
            _ => style,
        }
    }

    /// Style for the font's own name in the font menus.
    pub const fn menu_style(self) -> TextStyle {
        self.style(14.0).lh(20.0)
    }

    /// Style for the live sample lyric line inside Settings → Appearance.
    pub const fn preview_style(self) -> TextStyle {
        self.style(15.5)
    }

    /// Style for the Lyrics inspector drawer (and MiniPlayer lyrics panel).
    pub const fn drawer_style(self) -> TextStyle {
        self.style(18.0)
    }

    /// Style for full-screen Now Playing lyrics (`compact` for narrow/short windows).
    pub const fn fullscreen_style(self, compact: bool) -> TextStyle {
        self.style(if compact { 24.0 } else { 32.0 })
    }
}

/// Lyrics text size, relative to the chosen font's own size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LyricsSize {
    Small,
    #[default]
    Default,
    Large,
    Larger,
}

impl LyricsSize {
    pub const OPTIONS: [Self; 4] = [Self::Small, Self::Default, Self::Large, Self::Larger];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Small => "Small",
            Self::Default => "Default",
            Self::Large => "Large",
            Self::Larger => "Larger",
        }
    }

    /// The size `by` steps larger, stopping at the ends.
    pub fn step(self, by: isize) -> Self {
        let last = Self::OPTIONS.len() - 1;
        Self::OPTIONS[(self as usize).saturating_add_signed(by).min(last)]
    }

    const fn scale(self) -> f32 {
        match self {
            Self::Small => 0.85,
            Self::Default => 1.0,
            Self::Large => 1.15,
            Self::Larger => 1.3,
        }
    }
}

/// Lyrics stroke weight, relative to the chosen font's own weight.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LyricsWeight {
    Light,
    #[default]
    Default,
    Bold,
}

/// Everything the user picks about how lyrics are set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct LyricsType {
    pub font: LyricsFont,
    pub size: LyricsSize,
    pub weight: LyricsWeight,
}

impl LyricsType {
    fn apply(self, style: TextStyle) -> TextStyle {
        let k = self.size.scale();
        TextStyle {
            size: style.size * k,
            line_height: style.line_height * k,
            tracking: style.tracking * k,
            weight: match self.weight {
                LyricsWeight::Light => (style.weight - 220.0).max(300.0),
                LyricsWeight::Default => style.weight,
                LyricsWeight::Bold => (style.weight + 160.0).min(900.0),
            },
            ..style
        }
    }

    pub fn preview_style(self) -> TextStyle {
        self.apply(self.font.preview_style())
    }

    pub fn drawer_style(self) -> TextStyle {
        self.apply(self.font.drawer_style())
    }

    pub fn fullscreen_style(self, compact: bool) -> TextStyle {
        self.apply(self.font.fullscreen_style(compact))
    }
}

/// Typeface for everything except lyrics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum InterfaceFont {
    /// Inter, bundled with Lyra.
    #[default]
    Default,
    /// The desktop's own sans-serif font.
    System,
    Rounded,
    Serif,
    Mono,
    /// An installed family, or one loaded from `~/.config/lyra/fonts/`.
    Custom(&'static str),
}

impl Serialize for InterfaceFont {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        FontWire::new(self.label(), self.custom_name()).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for InterfaceFont {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        match FontWire::deserialize(deserializer)? {
            FontWire::Preset(name) => Self::OPTIONS
                .into_iter()
                .find(|f| f.label() == name)
                .ok_or_else(|| D::Error::custom(format!("unknown interface font: {name}"))),
            FontWire::Custom { custom } => Self::custom(&custom).map_err(D::Error::custom),
        }
    }
}

impl InterfaceFont {
    pub const OPTIONS: [Self; 5] = [
        Self::Default,
        Self::System,
        Self::Rounded,
        Self::Serif,
        Self::Mono,
    ];

    pub fn custom(name: &str) -> Result<Self, &'static str> {
        intern_custom_font_family(name).map(Self::Custom)
    }

    pub const fn custom_name(self) -> Option<&'static str> {
        match self {
            Self::Custom(name) => Some(name),
            _ => None,
        }
    }

    /// Name shown in Settings, and stored in prefs for the presets.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Default => "Default",
            Self::System => "System",
            Self::Rounded => "Rounded",
            Self::Serif => "Serif",
            Self::Mono => "Mono",
            Self::Custom(name) => name,
        }
    }

    const fn family_list(self) -> &'static str {
        match self {
            Self::Default => DEFAULT_SANS,
            Self::System => "sans-serif",
            Self::Rounded => ROUNDED_FAMILIES,
            Self::Serif => SERIF_FAMILIES,
            Self::Mono => MONO_FAMILIES,
            Self::Custom(name) => name,
        }
    }

    /// Family lists for Rune's sans and mono slots. Inter stands in for a missing font.
    pub fn families(self) -> (String, &'static str) {
        let sans = match self {
            Self::Default => DEFAULT_SANS.to_owned(),
            _ => format!("{}, {DEFAULT_SANS}", self.family_list()),
        };
        (sans, DEFAULT_MONO)
    }

    /// Style for the font's own name in the font menu.
    pub const fn menu_style(self) -> TextStyle {
        TextStyle::new(14.0, 500.0)
            .family(Family::Named(self.family_list()))
            .lh(20.0)
    }
}

// ── Motion ───────────────────────────────────────────────────────────────────

/// Hover lift and small control transitions.
pub const SNAP: Spring = Spring::new(0.24, 0.0);
/// Sidebar collapse, drawers and page navigation.
pub const GLIDE: Spring = Spring::new(0.36, 0.0);
/// Drawers and panels leaving.
pub const GLIDE_EXIT: Spring = Spring::new(0.24, 0.0);
/// The selection sliding from one segment or tab to another.
pub const TAB_SLIDE: Spring = Spring::new(0.28, 0.0);
/// Dialogs.
pub const SHEET_IN: Spring = Spring::new(0.34, 0.0);
/// Menus and popovers growing out of their button, and sinking back into it.
pub const POPOVER_IN: Spring = Spring::new(0.22, 0.0);
pub const POPOVER_OUT: Spring = Spring::new(0.18, 0.0);
/// Shared-element artwork flights into album pages and Now Playing.
pub const FLIGHT: Spring = Spring::new(0.46, 0.06);
/// Slow artwork colour crossfade in full-screen Now Playing.
pub const WASH: Spring = Spring::new(1.2, 0.0);

/// Opacity curves `(enter, exit)` of a menu, dialog or message.
pub fn quick_fade() -> (Anim, Anim) {
    (
        Curve::tween(0.14, Easing::EASE_OUT).into(),
        Curve::tween(0.11, Easing::EASE_OUT).into(),
    )
}

/// Opacity curves `(enter, exit)` of one page or panel replacing another. The old one is nearly
/// gone before the new one shows, so their text never overlaps.
pub fn page_fade() -> (Anim, Anim) {
    (
        Curve::tween(0.18, Easing::EASE_OUT).delay(0.06),
        Curve::tween(0.10, Easing::EASE_OUT).into(),
    )
}

// ── Artwork palette (used only for full-screen Now Playing & placeholders) ───

/// Colours extracted from a track's artwork for the full-screen Now Playing backdrop.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    pub bg: Color,
    pub accent: Color,
    pub secondary: Color,
}

impl Default for Palette {
    fn default() -> Self {
        Palette {
            bg: Color::srgb(0x1E242E),
            accent: Color::srgb(0x3E4E68),
            secondary: Color::srgb(0x2C3644),
        }
    }
}

impl Palette {
    /// From Apple's `bgColor` / `textColor1` / `textColor2` hints.
    pub fn from_artwork(art: Option<&Artwork>) -> Palette {
        let Some(art) = art else {
            return Palette::default();
        };
        let bg = art.bg_color.as_deref().and_then(parse_hex);
        let c1 = art.text_color1.as_deref().and_then(parse_hex);
        let c2 = art.text_color2.as_deref().and_then(parse_hex);
        match (bg, c1, c2) {
            (Some(bg), Some(c1), Some(c2)) => Palette {
                bg,
                accent: c1,
                secondary: c2,
            },
            (Some(bg), Some(c1), None) => Palette::from_pair(bg, c1),
            (Some(bg), None, _) => Palette::from_pair(bg, bg),
            _ => Palette::default(),
        }
    }

    pub fn from_pair(bg: Color, fg: Color) -> Palette {
        let [l, a, b, _] = bg.to_oklab();
        let (c, h) = ((a * a + b * b).sqrt(), b.atan2(a).to_degrees());
        let secondary = oklch(l.clamp(0.28, 0.55), c.clamp(0.04, 0.14), h + 32.0);
        Palette {
            bg,
            accent: fg,
            secondary,
        }
    }

    pub fn from_rgb(dominant: [u8; 3], vivid_rgb: [u8; 3]) -> Palette {
        let bg = Color::srgb_u8(dominant[0], dominant[1], dominant[2]);
        let fg = Color::srgb_u8(vivid_rgb[0], vivid_rgb[1], vivid_rgb[2]);
        Palette::from_pair(bg, fg)
    }

    /// Deep, legibility-safe base colour for full-screen Now Playing so white lyrics stay sharp.
    pub fn fs_base(&self) -> Color {
        let [l, a, b, _] = self.bg.to_oklab();
        let (c, h) = ((a * a + b * b).sqrt(), b.atan2(a).to_degrees());
        oklch(l.clamp(0.14, 0.24), c.clamp(0.02, 0.08), h)
    }
}

/// Exact artwork `bg_color` if provided, else a neutral placeholder surface for the current theme.
pub fn placeholder_bg(art: Option<&Artwork>, t: Theme) -> Color {
    art.and_then(|a| a.bg_color.as_deref())
        .and_then(parse_hex)
        .unwrap_or(t.surface)
}

pub fn parse_hex(s: &str) -> Option<Color> {
    let s = s.trim_start_matches('#');
    if s.len() != 6 {
        return None;
    }
    u32::from_str_radix(s, 16).ok().map(Color::srgb)
}

pub fn push_time(out: &mut String, ms: u64) {
    use std::fmt::Write;
    let s = ms / 1000;
    if s >= 3600 {
        let _ = write!(out, "{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60);
    } else {
        let _ = write!(out, "{}:{:02}", s / 60, s % 60);
    }
}

pub fn fmt_time(ms: u64) -> String {
    let mut out = String::with_capacity(8);
    push_time(&mut out, ms);
    out
}

pub fn fmt_total(ms: u64) -> String {
    let min = (ms / 60_000).max(1);
    if min >= 60 {
        format!("{} hr {} min", min / 60, min % 60)
    } else {
        format!("{min} minutes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accent_text_is_readable_in_both_appearances() {
        for (color, name) in Accent::OPTIONS {
            for dark in [true, false] {
                let t = Theme::resolve(dark, 1.0, color);
                assert!(
                    contrast_ratio(t.accent_text, t.surface) >= 4.5,
                    "{name} dark={dark}"
                );
                assert!(contrast_ratio(Color::WHITE, t.accent) >= 3.0, "{name}");
            }
        }
    }

    #[test]
    fn dark_and_light_themes_are_neutral_and_high_contrast() {
        let dark = Theme::resolve(true, 1.0, Accent::Red);
        let light = Theme::resolve(false, 2.0, Accent::Red);
        assert!(dark.bg.luminance() < 0.05);
        assert!(dark.text.luminance() > 0.8);
        assert!(light.bg.luminance() > 0.95);
        assert!(light.text.luminance() < 0.05);
        assert!((light.hair - 0.5).abs() < 1e-4);
        assert!(
            contrast_ratio(dark.text3, dark.glass.opaque) >= 4.5,
            "dark tertiary {}",
            contrast_ratio(dark.text3, dark.glass.opaque)
        );
        assert!(
            contrast_ratio(dark.text3, dark.surface) >= 4.5,
            "dark tertiary on surface"
        );
        assert!(
            contrast_ratio(light.text3, Color::WHITE) >= 4.5,
            "light tertiary {}",
            contrast_ratio(light.text3, Color::WHITE)
        );
        assert!(
            contrast_ratio(light.text3, light.surface_alt) >= 4.5,
            "light tertiary on alt"
        );
        assert!(
            contrast_ratio(dark.text2, dark.glass.opaque)
                > contrast_ratio(dark.text3, dark.glass.opaque)
        );
        assert!(
            contrast_ratio(light.text2, Color::WHITE) > contrast_ratio(light.text3, Color::WHITE)
        );
    }

    #[test]
    fn bar_glass_preserves_wcag_aa_contrast_over_extreme_artwork() {
        fn enc(c: f32) -> f32 {
            let c = c.clamp(0.0, 1.0);
            if c <= 0.0031308 {
                12.92 * c
            } else {
                1.055 * c.powf(1.0 / 2.4) - 0.055
            }
        }
        fn dec(c: f32) -> f32 {
            let c = c.clamp(0.0, 1.0);
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        }
        fn composite_over(fg: Color, bg: Color) -> Color {
            let a = fg.a.clamp(0.0, 1.0);
            let mix = |f: f32, b: f32| dec(enc(f) * a + enc(b) * (1.0 - a));
            Color {
                r: mix(fg.r, bg.r),
                g: mix(fg.g, bg.g),
                b: mix(fg.b, bg.b),
                a: 1.0,
            }
        }
        for dark in [true, false] {
            let t = Theme::resolve(dark, 1.0, Accent::Red);
            let worst_backdrop = if dark { Color::WHITE } else { Color::BLACK };
            let bar_surface = composite_over(t.glass.bar, worst_backdrop);
            assert!(
                contrast_ratio(t.text, bar_surface) >= WCAG_AA_TEXT,
                "dark={dark} bar text contrast {:.2} < 4.5",
                contrast_ratio(t.text, bar_surface)
            );
            assert!(
                contrast_ratio(t.text2, bar_surface) >= WCAG_AA_TEXT,
                "dark={dark} bar text2 contrast {:.2} < 4.5",
                contrast_ratio(t.text2, bar_surface)
            );
        }
    }

    #[test]
    fn parse_accent_hex_handles_valid_and_invalid_inputs() {
        assert_eq!(parse_accent_hex("#ff00aa"), Some(0xFF00AA));
        assert_eq!(parse_accent_hex("ff00aa"), Some(0xFF00AA));
        assert_eq!(parse_accent_hex("  #FF00AA  "), Some(0xFF00AA));
        assert_eq!(parse_accent_hex("#f0a"), Some(0xFF00AA));
        assert_eq!(parse_accent_hex("f0a"), Some(0xFF00AA));
        assert_eq!(parse_accent_hex("#000"), Some(0x000000));
        assert_eq!(parse_accent_hex("#fff"), Some(0xFFFFFF));

        for bad in [
            "",
            "   ",
            "#",
            "#zzzzzz",
            "##ff00aa",
            "#12345",
            "#1234567",
            "+12345",
            "Red",
            "rgb(1,2,3)",
        ] {
            assert_eq!(parse_accent_hex(bad), None, "should reject '{bad}'");
        }
    }

    #[test]
    fn custom_accent_meets_wcag_contrast_for_extreme_colors() {
        let extremes = [
            0x000000, 0x111111, 0x123456, 0xFF2D55, 0xFFFF00, 0x00FFFF, 0xF5F5F7, 0xFFFFFF,
        ];
        for rgb in extremes {
            for dark in [true, false] {
                let t = Theme::resolve(dark, 1.0, Accent::Custom(rgb));
                let fill_ratio = contrast_ratio(Color::WHITE, t.accent);
                let text_bg = contrast_ratio(t.accent_text, t.bg);
                let text_surface = contrast_ratio(t.accent_text, t.surface);
                assert!(
                    fill_ratio >= 4.5,
                    "#{rgb:06X} dark={dark} fill contrast {fill_ratio:.2} < 4.5"
                );
                assert!(
                    text_bg >= 4.5,
                    "#{rgb:06X} dark={dark} accent_text vs bg {text_bg:.2} < 4.5"
                );
                assert!(
                    text_surface >= 4.5,
                    "#{rgb:06X} dark={dark} accent_text vs surface {text_surface:.2} < 4.5"
                );
            }
        }
    }

    #[test]
    fn accent_serde_is_backwards_compatible_and_supports_custom_hex() {
        for (preset, name) in Accent::OPTIONS {
            let json = serde_json::to_string(&preset).unwrap();
            assert_eq!(json, format!("\"{name}\""));
            let back: Accent = serde_json::from_str(&json).unwrap();
            assert_eq!(back, preset);
        }

        let custom = Accent::Custom(0xFF12_AB34);
        let json = serde_json::to_string(&custom).unwrap();
        assert_eq!(json, "\"#12AB34\"");
        let back: Accent = serde_json::from_str(&json).unwrap();
        assert_eq!(back, Accent::Custom(0x12AB34));

        assert_eq!(
            serde_json::from_str::<Accent>("\"12ab34\"").unwrap(),
            Accent::Custom(0x12AB34)
        );
        assert_eq!(
            serde_json::from_str::<Accent>("\"#f0a\"").unwrap(),
            Accent::Custom(0xFF00AA)
        );
        assert_eq!(
            serde_json::from_str::<Accent>(r#"{"Custom": 1193046}"#).unwrap(),
            Accent::Custom(0x123456)
        );
        assert_eq!(
            serde_json::from_str::<Accent>(r#"{"Custom": 4279383126}"#).unwrap(),
            Accent::Custom(0x123456)
        );
        assert_eq!(
            serde_json::from_str::<Accent>(r##"{"Custom": "#3b82f6"}"##).unwrap(),
            Accent::Custom(0x3B82F6)
        );

        for invalid in [
            "\"unknown\"",
            "\"#zzzzzz\"",
            "\"\"",
            r#"{"Other": 123}"#,
            r#"{"Custom": -1}"#,
            r#"{"Custom": "not-hex"}"#,
            r#"{"Custom": "xyz"}"#,
        ] {
            assert!(
                serde_json::from_str::<Accent>(invalid).is_err(),
                "expected error for {invalid}"
            );
        }
    }

    #[test]
    fn lyrics_font_presets_are_distinct_and_round_trip() {
        assert_eq!(LyricsFont::default(), LyricsFont::Sans);
        for font in LyricsFont::OPTIONS {
            let json = serde_json::to_string(&font).unwrap();
            let back: LyricsFont = serde_json::from_str(&json).unwrap();
            assert_eq!(back, font);
            assert!(font.drawer_style().line_height > font.drawer_style().size);
            assert!(font.fullscreen_style(false).line_height > font.fullscreen_style(false).size);
        }
        assert_ne!(
            LyricsFont::Sans.drawer_style(),
            LyricsFont::Serif.drawer_style()
        );
        assert_ne!(
            LyricsFont::Serif.drawer_style(),
            LyricsFont::Italic.drawer_style()
        );
        assert_ne!(
            LyricsFont::Rounded.drawer_style(),
            LyricsFont::Mono.drawer_style()
        );
        assert_ne!(
            LyricsFont::Editorial.drawer_style(),
            LyricsFont::Display.drawer_style()
        );
        assert_ne!(
            LyricsFont::Script.drawer_style(),
            LyricsFont::Italic.drawer_style()
        );

        let custom = LyricsFont::custom("  EB   Garamond ").unwrap();
        assert_eq!(custom.custom_name(), Some("EB Garamond"));
        assert_eq!(custom.label(), "EB Garamond");
        let custom_json = serde_json::to_string(&custom).unwrap();
        assert_eq!(custom_json, r#"{"Custom":"EB Garamond"}"#);
        let custom_back: LyricsFont = serde_json::from_str(&custom_json).unwrap();
        assert_eq!(custom_back, custom);
        assert!(LyricsFont::custom("").is_err());
        assert!(LyricsFont::custom("Bad;Font").is_err());
    }

    #[test]
    fn lyrics_size_and_weight_scale_every_preset_and_default_changes_nothing() {
        for font in LyricsFont::OPTIONS {
            let base = LyricsType {
                font,
                ..Default::default()
            };
            assert_eq!(base.drawer_style(), font.drawer_style());
            assert_eq!(base.fullscreen_style(false), font.fullscreen_style(false));
            let big = LyricsType {
                size: LyricsSize::Larger,
                ..base
            };
            assert!(big.drawer_style().size > base.drawer_style().size);
            assert!(big.drawer_style().line_height > big.drawer_style().size);
            let weight = |weight| LyricsType { weight, ..base }.drawer_style().weight;
            assert!(weight(LyricsWeight::Light) < weight(LyricsWeight::Default));
            assert!(weight(LyricsWeight::Default) < weight(LyricsWeight::Bold));
            assert!(weight(LyricsWeight::Bold) <= 900.0);
        }
    }

    /// Each weight setting changes the letters of every preset, and one size setting gives them
    /// all about the same height.
    #[test]
    fn every_lyrics_preset_has_all_weights_and_matching_sizes() {
        super::add_bundled_fonts();
        let ink = |font, weight, text| {
            let ty = LyricsType {
                font,
                weight,
                ..Default::default()
            };
            let [_, _, w, h] = rune::text::ink(text, ty.fullscreen_style(false))
                .unwrap()
                .bounds;
            [w, h]
        };
        let [_, sans] = ink(LyricsFont::Sans, LyricsWeight::Default, "x");
        for font in LyricsFont::OPTIONS {
            let [light, normal, bold] = [
                LyricsWeight::Light,
                LyricsWeight::Default,
                LyricsWeight::Bold,
            ]
            .map(|weight| ink(font, weight, "l")[0]);
            assert!(
                light + 0.2 < normal && normal + 0.2 < bold,
                "{font:?}: {light} {normal} {bold}"
            );
            let [_, x] = ink(font, LyricsWeight::Default, "x");
            assert!((x / sans - 1.0).abs() < 0.12, "{font:?}: {x}, not {sans}");
        }
    }

    #[test]
    fn interface_fonts_round_trip_and_fall_back_to_the_bundled_font() {
        assert_eq!(InterfaceFont::Default.families().0, "Inter");
        let custom = InterfaceFont::custom("Fira Sans").unwrap();
        for font in InterfaceFont::OPTIONS.into_iter().chain([custom]) {
            let json = serde_json::to_string(&font).unwrap();
            assert_eq!(serde_json::from_str::<InterfaceFont>(&json).unwrap(), font);
            assert!(font.families().0.ends_with("Inter"));
        }
        assert!(serde_json::from_str::<InterfaceFont>(r#""Nope""#).is_err());
        assert!(serde_json::from_str::<InterfaceFont>(r#"{"Custom":"Bad;Font"}"#).is_err());
    }

    #[test]
    fn subtle_control_pills_clear_wcag_aa_contrast_in_dark_and_light() {
        fn composite_srgb(fg: Color, bg: Color) -> Color {
            let a = fg.a.clamp(0.0, 1.0);
            let enc = |c: f32| {
                let c = c.clamp(0.0, 1.0);
                if c <= 0.0031308 {
                    12.92 * c
                } else {
                    1.055 * c.powf(1.0 / 2.4) - 0.055
                }
            };
            let dec = |c: f32| {
                if c <= 0.04045 {
                    c / 12.92
                } else {
                    ((c + 0.055) / 1.055).powf(2.4)
                }
            };
            let mix = |f: f32, b: f32| dec(enc(f) * a + enc(b) * (1.0 - a));
            Color {
                r: mix(fg.r, bg.r),
                g: mix(fg.g, bg.g),
                b: mix(fg.b, bg.b),
                a: 1.0,
            }
        }
        for dark in [true, false] {
            for accent in [
                Accent::Red,
                Accent::Custom(0x707070),
                Accent::Custom(0x909090),
                Accent::Custom(0x000000),
                Accent::Custom(0xFFFFFF),
            ] {
                let t = Theme::resolve(dark, 1.0, accent);
                let summary_bg = composite_srgb(t.control, t.bg);
                let limit_bg = composite_srgb(t.control.alpha(t.control.a * 0.65), t.bg);

                let summary_cr = contrast_ratio(t.text2, summary_bg);
                let limit_cr = contrast_ratio(t.text2, limit_bg);
                // `recent-searches-clear` is a transparent bordered ghost pill over `t.bg`.
                let clear_cr = contrast_ratio(t.accent_text, t.bg);

                assert!(
                    summary_cr >= WCAG_AA_TEXT,
                    "dark={dark} accent={accent:?} sp-summary contrast {summary_cr:.2} < {WCAG_AA_TEXT}"
                );
                assert!(
                    limit_cr >= WCAG_AA_TEXT,
                    "dark={dark} accent={accent:?} sp-limit-chip contrast {limit_cr:.2} < {WCAG_AA_TEXT}"
                );
                assert!(
                    clear_cr >= WCAG_AA_TEXT,
                    "dark={dark} accent={accent:?} recent-searches-clear contrast {clear_cr:.2} < {WCAG_AA_TEXT}"
                );
            }
        }
    }

    #[test]
    fn beta_badge_and_seg_active_clear_contrast_across_all_palettes() {
        fn composite_srgb(fg: Color, bg: Color) -> Color {
            let a = fg.a.clamp(0.0, 1.0);
            let enc = |c: f32| {
                let c = c.clamp(0.0, 1.0);
                if c <= 0.0031308 {
                    12.92 * c
                } else {
                    1.055 * c.powf(1.0 / 2.4) - 0.055
                }
            };
            let dec = |c: f32| {
                if c <= 0.04045 {
                    c / 12.92
                } else {
                    ((c + 0.055) / 1.055).powf(2.4)
                }
            };
            let mix = |f: f32, b: f32| dec(enc(f) * a + enc(b) * (1.0 - a));
            Color {
                r: mix(fg.r, bg.r),
                g: mix(fg.g, bg.g),
                b: mix(fg.b, bg.b),
                a: 1.0,
            }
        }

        let mut themes: Vec<(String, Theme)> = vec![
            (
                "standard-dark".into(),
                Theme::resolve(true, 1.0, Accent::Red),
            ),
            (
                "standard-light".into(),
                Theme::resolve(false, 1.0, Accent::Red),
            ),
        ];
        for p in crate::custom_theme::builtin_themes() {
            themes.push((p.id.clone(), Theme::resolve_custom(&p, 1.0, Accent::Red)));
        }

        for (name, t) in themes {
            for (surf_name, base) in [("bg", t.bg), ("surface", t.surface)] {
                let badge_bg = composite_srgb(t.control, base);
                let cr = contrast_ratio(t.text, badge_bg);
                assert!(
                    cr >= 5.4,
                    "{name} beta_badge on {surf_name} contrast {cr:.2} < 5.4"
                );
            }
            let seg_cr = contrast_ratio(t.text, t.seg_active);
            assert!(
                seg_cr >= WCAG_AA_TEXT,
                "{name} text on seg_active contrast {seg_cr:.2} < {WCAG_AA_TEXT}"
            );
        }
    }
}
