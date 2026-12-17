//! KDE Plasma window buttons in Lyra's top bar, in place of Rune's round GNOME-style ones
//! (`app::FrameLaunch::breeze`), and the glass capsule behind whichever window buttons show.
//!
//! They are drawn as Breeze draws them (`kdecoration/breezebutton.cpp`): bare symbols on its
//! 18-point grid, a circle under the pointer filled with the text colour (light red for close)
//! with the symbol in the background colour, darker while pressed. The symbols are stroked as
//! heavily as Lyra's own icons, and the row mirrors the back/forward capsule across the window:
//! the close symbol's centre is as far from the right edge as the back arrow's is from the left,
//! the buttons are as far apart, and they share the capsule's centre line. Breeze's two
//! chevrons sit half a point off centre, one down and one up; here both are centred on it.

use rune::{Anim, Color, Curve, El, Icon, Spring, Tx, el, icon, row};

use crate::app::Lyra;
use crate::theme::{self, Theme};

use super::kit::{Tint, glass};
use super::{INSET, TOP};

/// One button's cell, a back/forward segment's size: its symbol's centre is the cell's.
const CELL: f32 = 36.0;
/// The cells' height and the backdrop capsule's: the back/forward capsule's.
const H: f32 = 34.0;
/// The circle under the pointer.
const CIRCLE: f32 = 24.0;
/// The symbol's box: Breeze's 18-point grid drawn at the size of Lyra's 15-point icons.
const SYMBOL: f32 = 16.0;

/// Breeze's buttons, in their default order on the titlebar's right. Rune reads KWin's button
/// layout only for its own buttons, so a custom layout in `kwinrc` isn't followed here.
const BUTTONS: [CaptionButton; 3] = [
    CaptionButton::Minimize,
    CaptionButton::Maximize,
    CaptionButton::Close,
];

/// Rune's round caption buttons, as its frame draws them where Lyra keeps them (GNOME, or Lyra's
/// frame on another desktop): a row of 34-point cells, each centred in the titlebar's height,
/// this far from the window's edge.
const ROUND_PAD: f32 = 7.0;

/// `#da4453`, Breeze's negative text: the close button's red.
const RED: u32 = 0xDA44_53FF;
/// `RED.lighter()`, under the pointer in an active window.
const RED_LIGHT: u32 = 0xFF98_A2FF;
/// `RED.darker()`, pressed.
const RED_DARK: u32 = 0x6D22_29FF;

/// What the buttons sit over, which decides where they line up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    /// The window's top bar: on the back/forward capsule's centre line (top 9, 34 tall), the
    /// capsule's backdrop 10 from the window's edge, the close symbol's centre 28 from it.
    TopBar,
    /// Full-screen Now Playing: on its top bar's centre line, mirroring its 34-point close
    /// button at the 22-point side margin.
    NowPlaying,
}

impl Place {
    fn centre_y(self) -> f32 {
        match self {
            Place::TopBar => TOP / 2.0,
            Place::NowPlaying => (TOP + 6.0) / 2.0,
        }
    }

    /// From the window's trailing edge to the close symbol's centre.
    fn close_centre(self) -> f32 {
        match self {
            Place::TopBar => INSET + 18.0,
            Place::NowPlaying => 22.0 + 17.0,
        }
    }

    /// From the window's trailing edge to the row of cells.
    fn edge(self) -> f32 {
        self.close_centre() - CELL / 2.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptionButton {
    Minimize,
    Maximize,
    Close,
}

macro_rules! breeze_symbol {
    ($name:ident, $id:literal, $body:literal) => {
        static $name: Icon = Icon {
            name: $id,
            view: 18.0,
            body: concat!(
                r#"<g fill="none" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" "#,
                $body,
                "</g>"
            ),
        };
    };
}

breeze_symbol!(
    MINIMIZE,
    "breeze-minimize",
    r#"stroke-linejoin="miter"><polyline points="4,6.5 9,11.5 14,6.5"/>"#
);
breeze_symbol!(
    MAXIMIZE,
    "breeze-maximize",
    r#"stroke-linejoin="miter"><polyline points="4,11.5 9,6.5 14,11.5"/>"#
);
breeze_symbol!(
    RESTORE,
    "breeze-restore",
    r#"stroke-linejoin="round"><polygon points="4,9 9,4 14,9 9,14"/>"#
);
breeze_symbol!(
    CLOSE,
    "breeze-close",
    r#"stroke-linejoin="miter"><path d="M5 5L13 13M13 5L5 13"/>"#
);

/// The Breeze buttons to show, in order: as Rune does with its own, minimize and maximize are
/// left out when the window manager says the window can't do them. Close always shows.
pub fn shown(actions: rune::WindowActions) -> Vec<CaptionButton> {
    BUTTONS
        .into_iter()
        .filter(|b| match b {
            CaptionButton::Minimize => actions.minimize != Some(false),
            CaptionButton::Maximize => actions.maximize != Some(false),
            CaptionButton::Close => true,
        })
        .collect()
}

/// Points `n` buttons take from the window's trailing edge at `place`, for `chrome_trail`.
pub fn width(place: Place, n: usize) -> f32 {
    place.edge() + CELL * n as f32
}

/// The row of `shown` buttons pinned to the window's top-right corner, lined up for `place`. In
/// the top bar, with `backdrop`, a glass capsule fades in behind them as the page scrolls content
/// under it, the back/forward capsule's mirror image, so they stay legible over artwork.
pub fn buttons(
    s: &Lyra,
    place: Place,
    shown: &[CaptionButton],
    maximized: bool,
    backdrop: bool,
    t: Theme,
) -> El {
    let cells: Vec<El> = shown.iter().map(|&b| button(s, b, maximized, t)).collect();
    let w = CELL * shown.len() as f32;
    let mut e = el()
        .key("breeze-caption")
        .pin(
            None,
            Some(place.centre_y() - H / 2.0),
            Some(place.edge()),
            None,
        )
        .size(w, H)
        .role("group")
        .label("Window controls")
        // Between the circles the bar still moves the window.
        .window_drag();
    if place == Place::TopBar && backdrop {
        e = e.child(scroll_glass(
            s,
            el().pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0)),
            t,
        ));
    }
    e.child(
        row()
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .children(cells),
    )
}

/// The glass capsule behind Rune's own round caption buttons, which take `room` points from the
/// window's leading edge, or its trailing edge, of the top bar. Rune draws its buttons over the
/// whole view, so the capsule goes under them wherever the view puts it.
pub fn round_backdrop(s: &Lyra, room: f32, leading: bool, t: Theme) -> El {
    let (left, right) = if leading {
        (Some(ROUND_PAD), None)
    } else {
        (None, Some(ROUND_PAD))
    };
    scroll_glass(
        s,
        el().pin(left, Some(TOP / 2.0 - H / 2.0), right, None)
            .size((room - ROUND_PAD).max(0.0), H),
        t,
    )
}

/// `e` as the capsule behind window buttons: the back/forward capsule's glass, faded in as the
/// page scrolls content under the top bar and out as it returns to the top. The spring rounds
/// off a wheel's jumps.
fn scroll_glass(s: &Lyra, e: El, t: Theme) -> El {
    glass(
        e.key("caption-backdrop").a11y_hidden(),
        H / 2.0,
        Tint::Button,
        t,
    )
    .live_opacity(s.scroll_shade.smooth_with(SHADE_MOTION))
}

/// The scroll over which the buttons' backdrop fades in, in points.
const SHADE_RAMP: f32 = 24.0;
const SHADE_MOTION: Anim = Anim::new(Curve::Spring(Spring::new(0.2, 0.0)));

/// A page scroller's offset observer: it drives `Lyra::scroll_shade`, the buttons' backdrop,
/// from 0 at the top to 1 once `SHADE_RAMP` points have scrolled under the top bar. It runs
/// when a page's scroller is first laid out too, so a new page starts from its own offset.
pub fn follow_scroll(s: &Lyra) -> impl Fn(rune::ScrollPos) + 'static {
    let shade = s.scroll_shade.clone();
    move |at| {
        shade.set((at.offset[1] / SHADE_RAMP).clamp(0.0, 1.0));
    }
}

fn button(s: &Lyra, b: CaptionButton, maximized: bool, t: Theme) -> El {
    let hovered = s.caption_hover == Some(b);
    // An inactive window's symbols dim, as Breeze's do.
    let fg = if s.window_focused { t.text } else { t.text3 };
    let (fill, pressed) = match b {
        CaptionButton::Close => (
            Color::srgba(if s.window_focused { RED_LIGHT } else { RED }),
            Color::srgba(RED_DARK),
        ),
        _ => (fg, t.bg.mix(fg, 0.3)),
    };
    let (key, label, symbol) = match b {
        CaptionButton::Minimize => ("breeze-minimize", "Minimize", &MINIMIZE),
        CaptionButton::Maximize if maximized => ("breeze-maximize", "Restore", &RESTORE),
        CaptionButton::Maximize => ("breeze-maximize", "Maximize", &MAXIMIZE),
        CaptionButton::Close => ("breeze-close", "Close", &CLOSE),
    };
    let circle = el()
        .key(key)
        .size(CIRCLE, CIRCLE)
        .radius(CIRCLE / 2.0)
        .center()
        .role("button")
        .label(label)
        .focusable(false)
        .fill(if hovered { fill } else { Color::TRANSPARENT })
        .press_fill(pressed)
        .motion(theme::SNAP)
        .on_hover_change(move |s: &mut Lyra, on: bool, _: &mut Tx| {
            if on {
                s.caption_hover = Some(b);
            } else if s.caption_hover == Some(b) {
                s.caption_hover = None;
            }
        })
        .on_press(move |s: &mut Lyra, tx: &mut Tx| {
            s.caption_hover = None;
            match b {
                CaptionButton::Minimize => tx.minimize(),
                CaptionButton::Maximize => tx.toggle_maximized(),
                CaptionButton::Close => tx.close_window(),
            }
        })
        .child(icon(symbol, SYMBOL).color(if hovered { t.bg } else { fg }));
    row().size(CELL, H).center().child(circle)
}
