//! Coverage checks against Rune's monochrome icon rasterizer (`rune::text::icon_coverage`).
//! Headless scenes draw these same bodies; a blank, merged, or edge-clipped mask is what
//! showed up as a missing glyph.

use rune::text::icon_coverage;

use super::{
    AIRPLAY, ALBUM, ALERT, ARTIST, BACK, BLUETOOTH, CHECK, CHEVRON_DOWN, CHEVRON_RIGHT, CLOCK,
    CLOSE, DAC, DISPLAY, DOLBY, DOWNLOAD, EXPAND, FORWARD, GRIP, HEADPHONES, HOME, INFINITY, INFO,
    LOCK, LYRICS, MADE, MIC, MINI_SQUARE, MINI_STRIP, MORE, NEXT, NOTE, PAUSE, PIN, PLAY, PLAYLIST,
    PLUS, PREV, QUEUE, RADIO, REPEAT, REPEAT_ONE, SEARCH, SETTINGS, SHUFFLE, SIDEBAR, SLIDERS,
    SPEAKER, STAR, VIEW_GRID, VIEW_LIST, VOLUME, VOLUME_LOW, VOLUME_MUTED, WAVE,
};

fn all() -> [&'static rune::Icon; 54] {
    [
        &AIRPLAY,
        &ALERT,
        &PLAY,
        &PAUSE,
        &NEXT,
        &PREV,
        &INFINITY,
        &SHUFFLE,
        &REPEAT,
        &REPEAT_ONE,
        &HOME,
        &STAR,
        &RADIO,
        &SEARCH,
        &CLOCK,
        &ALBUM,
        &NOTE,
        &PLAYLIST,
        &ARTIST,
        &MADE,
        &SETTINGS,
        &SIDEBAR,
        &BACK,
        &FORWARD,
        &DOWNLOAD,
        &CHEVRON_DOWN,
        &CHEVRON_RIGHT,
        &LYRICS,
        &MIC,
        &QUEUE,
        &VOLUME,
        &VOLUME_LOW,
        &VOLUME_MUTED,
        &GRIP,
        &MORE,
        &CLOSE,
        &EXPAND,
        &CHECK,
        &INFO,
        &PLUS,
        &LOCK,
        &WAVE,
        &DOLBY,
        &SLIDERS,
        &PIN,
        &MINI_STRIP,
        &MINI_SQUARE,
        &VIEW_GRID,
        &VIEW_LIST,
        &SPEAKER,
        &HEADPHONES,
        &DISPLAY,
        &DAC,
        &BLUETOOTH,
    ]
}

struct Cov {
    px: u32,
    buf: Vec<u8>,
}

impl Cov {
    fn new(icon: &rune::Icon, px: u32) -> Self {
        Self {
            px,
            buf: icon_coverage(icon, px),
        }
    }

    fn at(&self, x: usize, y: usize) -> u8 {
        self.buf[y * self.px as usize + x]
    }

    fn max(&self) -> u8 {
        self.buf.iter().copied().max().unwrap_or(0)
    }

    fn ink(&self) -> usize {
        self.buf.iter().filter(|&&a| a > 0).count()
    }

    /// Border pixels above `min`: geometry the viewBox clipped.
    fn edge(&self, min: u8) -> usize {
        let n = self.px as usize;
        let mut n_edge = 0;
        for y in 0..n {
            for x in 0..n {
                if (x == 0 || y == 0 || x + 1 == n || y + 1 == n) && self.at(x, y) > min {
                    n_edge += 1;
                }
            }
        }
        n_edge
    }

    /// Vertical runs of columns that contain ink above `min`, separated by an empty column.
    fn peaks(&self, min: u8) -> usize {
        let n = self.px as usize;
        let mut peaks = 0;
        let mut on = false;
        for x in 0..n {
            let col = (0..n).any(|y| self.at(x, y) > min);
            if col && !on {
                peaks += 1;
            }
            on = col;
        }
        peaks
    }
}

fn ascii(c: &Cov) -> String {
    let n = c.px as usize;
    let mut art = String::new();
    for y in 0..n {
        for x in 0..n {
            let a = c.at(x, y);
            art.push(if a > 180 {
                '#'
            } else if a > 40 {
                '+'
            } else if a > 0 {
                '.'
            } else {
                ' '
            });
        }
        art.push('\n');
    }
    art
}

#[test]
fn every_icon_paints_at_toolbar_size() {
    let mut problems = Vec::new();
    for icon in all() {
        let c = Cov::new(icon, 16);
        // A hairline that the rasterizer drops (the old more-dots) stays under this.
        if c.max() < 200 || c.ink() < 16 {
            problems.push(format!(
                "{} blank at 16px max={} ink={}\n{}",
                icon.name,
                c.max(),
                c.ink(),
                ascii(&c)
            ));
        }
        let edge = c.edge(40);
        if edge > 0 {
            problems.push(format!(
                "{} clipped at 16px ({edge} border px)\n{}",
                icon.name,
                ascii(&c)
            ));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn more_is_three_solid_dots_at_row_size() {
    // Album rows draw this at 14 pt. The old 0.1-unit strokes peaked at alpha 10.
    let c = Cov::new(&MORE, 14);
    assert!(
        c.max() >= 200,
        "more max {} at 14px\n{}",
        c.max(),
        ascii(&c)
    );
    assert_eq!(c.peaks(80), 3, "more should be three dots\n{}", ascii(&c));
    assert_eq!(c.edge(20), 0, "more clipped\n{}", ascii(&c));
}

#[test]
fn wave_bars_stay_separate_at_badge_size() {
    // Lossless badges draw this at 10.5 pt. Hairline caps vanished and the rest merged.
    let c = Cov::new(&WAVE, 11);
    assert!(
        c.max() >= 180,
        "wave max {} at 11px\n{}",
        c.max(),
        ascii(&c)
    );
    assert!(
        c.peaks(100) >= 4,
        "wave peaks {} (want 4 bars) at 11px\n{}",
        c.peaks(100),
        ascii(&c)
    );
    assert_eq!(c.edge(20), 0, "wave clipped\n{}", ascii(&c));
}

#[test]
fn settings_reads_as_a_cog_at_sidebar_size() {
    // Sidebar draws this at 15.5 pt. The stroked zigzag's valleys closed, leaving a ring.
    let c = Cov::new(&SETTINGS, 16);
    let mid = 8usize;
    assert_eq!(c.at(mid, mid), 0, "cog hub should be open\n{}", ascii(&c));
    // Six teeth: cardinals and the two upper diagonals. Valleys between them stay empty,
    // which the old stroked zigzag did not (it closed into a ring).
    assert!(c.at(mid, 2) > 80, "missing top tooth\n{}", ascii(&c));
    assert!(c.at(mid, 13) > 80, "missing bottom tooth\n{}", ascii(&c));
    assert!(c.at(3, 5) > 80, "missing upper-left tooth\n{}", ascii(&c));
    assert!(c.at(12, 5) > 80, "missing upper-right tooth\n{}", ascii(&c));
    assert!(
        c.at(2, 2) < 40,
        "valley between top and upper-left filled\n{}",
        ascii(&c)
    );
    assert!(
        c.at(13, 2) < 40,
        "valley between top and upper-right filled\n{}",
        ascii(&c)
    );
    assert_eq!(c.edge(40), 0, "cog clipped\n{}", ascii(&c));
}

#[test]
fn dolby_is_two_marks_not_a_stroke() {
    let c = Cov::new(&DOLBY, 11);
    assert_eq!(c.peaks(80), 2, "dolby\n{}", ascii(&c));
    assert!(
        c.max() == 255,
        "dolby should be a solid fill, max {}",
        c.max()
    );
    assert_eq!(c.edge(20), 0);
}
