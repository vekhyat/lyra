//! Synchronised lyric selection, word-fill cadence, and auto-scroll following.

use std::time::Duration;

use lyra_core::Lyrics;
use rune::Tx;

use super::{Load, Lyra, Panel};

/// A single eased movement across the cue. Short lines share their available
/// time between the incoming and outgoing movements so the two never overlap.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Glide {
    from: usize,
    fraction: f32,
}

fn timing(ly: &Lyrics, i: usize) -> (f64, f64) {
    let cue = ly.lines[i].start_ms as f64;
    let before = cue - ly.lines[i - 1].start_ms as f64;
    let after = ly
        .lines
        .get(i + 1)
        .map_or(1000.0, |l| l.start_ms as f64 - cue);
    (
        cue - (before.max(0.0) * 0.36).min(230.0),
        cue + (after.max(0.0) * 0.64).min(410.0),
    )
}

fn glide_at(ly: &Lyrics, current: usize, pos: f64) -> Option<Glide> {
    for i in [current, current + 1] {
        if i == 0 || i >= ly.lines.len() {
            continue;
        }
        let (start, end) = timing(ly, i);
        if start <= pos && pos < end {
            let f = ((pos - start) / (end - start)) as f32;
            return Some(Glide {
                from: i - 1,
                fraction: f * f * (3.0 - 2.0 * f),
            });
        }
    }
    None
}

impl Lyra {
    pub(super) fn update_lyric_glide(&mut self, pos: f64, playing: bool, tx: &mut Tx) -> bool {
        let next = if !self.reduce_motion
            && self.lyrics_on_screen()
            && !self.lyric_hand.held(self.clock)
        {
            self.lyric_line
                .and_then(|i| glide_at(self.current_lyrics()?, i, pos))
        } else {
            None
        };
        if next.is_some() && playing {
            tx.wake_after(Duration::ZERO);
        }
        if next == self.lyric_glide {
            return false;
        }
        self.lyric_glide = next;
        self.lyric_scroll_pending = true;
        true
    }

    /// Focus and scroll share one playhead, including when playback pauses.
    pub fn lyric_transition(&self) -> Option<(usize, f32)> {
        self.lyric_glide.map(|g| (g.from, g.fraction))
    }

    fn lyric_target(&self, current: usize, y: impl Fn(usize) -> f32) -> f32 {
        if let Some(g) = self.lyric_glide {
            let start = y(g.from);
            start + (y(g.from + 1) - start) * g.fraction
        } else {
            y(current)
        }
    }

    pub fn current_lyrics(&self) -> Option<&Lyrics> {
        self.now
            .as_ref()
            .and_then(|t| self.lyrics.get(&t.id))
            .and_then(Load::ready)
    }

    /// The current song's lyrics are on their way, so it is too early to say it has none.
    pub fn lyrics_loading(&self) -> bool {
        self.now
            .as_ref()
            .and_then(|t| self.lyrics.get(&t.id))
            .is_some_and(|load| matches!(load, Load::Loading))
    }

    pub(super) fn lyrics_on_screen(&self) -> bool {
        if self.mini.active {
            self.mini.panel == Panel::Lyrics
        } else if self.fullscreen {
            self.fs_panel == Panel::Lyrics
        } else {
            self.panel == Panel::Lyrics
        }
    }

    pub fn open_fullscreen(&mut self) {
        self.fullscreen = true;
        if self.fs_panel == Panel::Lyrics {
            self.lyric_hand.clear();
            self.lyric_scroll_pending = true;
        }
    }

    pub fn toggle_fullscreen(&mut self) -> bool {
        if self.fullscreen {
            self.fullscreen = false;
            true
        } else if self.now.is_some() {
            self.open_fullscreen();
            true
        } else {
            false
        }
    }

    pub fn toggle_lyrics(&mut self, tx: &mut Tx) {
        if self.mini.active {
            self.toggle_mini_panel(Panel::Lyrics, tx);
        } else if self.fullscreen {
            let next = if self.fs_panel == Panel::Lyrics {
                Panel::None
            } else {
                Panel::Lyrics
            };
            self.set_fs_panel(next);
        } else {
            self.sidebar_overlay = false;
            self.panel = if self.panel == Panel::Lyrics {
                Panel::None
            } else {
                Panel::Lyrics
            };
            if self.panel == Panel::Lyrics {
                self.lyric_hand.clear();
                self.lyric_scroll_pending = true;
            }
        }
    }

    pub fn set_fs_panel(&mut self, panel: Panel) {
        self.fs_panel = panel;
        self.lyrics_options_open = false;
        self.font_menu = None;
        if panel == Panel::Lyrics {
            self.lyric_hand.clear();
            self.lyric_scroll_pending = true;
        }
    }

    /// The word-fill clock for the active line and how soon lyrics next need a frame:
    /// display-rate (`Duration::ZERO`, vsync-paced by Rune) while a word-timed line is on screen
    /// and playing, or at exact word/line boundaries otherwise. Pure local clock work: no extra
    /// status polls.
    pub(super) fn lyric_fill(&self, pos: f64, playing: bool) -> (Option<f64>, Option<Duration>) {
        if !self.lyrics_on_screen() {
            return (None, None);
        }
        let next_line_wake = || -> Option<Duration> {
            if !playing {
                return None;
            }
            let ly = self.current_lyrics()?;
            if !ly.synced {
                return None;
            }
            let next_i = self.lyric_line.map_or(0, |i| i + 1);
            let next_start = ly.lines.get(next_i)?.start_ms as f64;
            let wake_at = if !self.reduce_motion && next_i > 0 {
                let (start, _) = timing(ly, next_i);
                if start > pos { start } else { next_start }
            } else {
                next_start
            };
            let wait_ms = (wake_at - pos).ceil().clamp(0.0, 1000.0) as u64;
            Some(Duration::from_millis(wait_ms))
        };
        let Some(l) = self
            .lyric_line
            .and_then(|i| self.current_lyrics()?.lines.get(i))
            .filter(|l| crate::ui::lyrics::has_words(l))
        else {
            return (None, next_line_wake());
        };
        let next = l.words.iter().find(|w| w.start_ms as f64 > pos);
        if self.reduce_motion {
            // Snap to the end of the last word begun, so whole words light at once.
            let fill = l
                .words
                .iter()
                .rfind(|w| w.start_ms as f64 <= pos)
                .map_or(l.start_ms as f64, |w| w.end_ms as f64);
            let wake = next
                .map(|w| {
                    Duration::from_millis(((w.start_ms as f64 - pos).ceil() as u64).clamp(16, 1000))
                })
                .or_else(next_line_wake);
            return (Some(fill), wake.filter(|_| playing));
        }
        // Between words nothing moves, so sleep until the next one.
        let sung = l
            .words
            .iter()
            .any(|w| (w.start_ms as f64..w.end_ms as f64).contains(&pos));
        let wake = match next {
            _ if !playing => None,
            _ if sung => Some(Duration::ZERO),
            Some(w) => Some(Duration::from_millis(
                (w.start_ms as f64 - pos).ceil().clamp(0.0, 1000.0) as u64,
            )),
            None => next_line_wake(),
        };
        (Some(pos), wake)
    }

    /// The fullscreen lyric viewport changed size. Follow once the width is known.
    pub fn note_fs_lyric_box(&mut self, w: f32, h: f32, tx: &mut Tx) {
        if (self.fs_lyric_w - w).abs() < 0.5 && (self.fs_lyric_h - h).abs() < 0.5 {
            tx.live_only();
            return;
        }
        self.fs_lyric_w = w;
        self.fs_lyric_h = h;
        self.lyric_scroll_pending = true;
        self.follow_lyrics(tx);
    }

    /// The lyrics drawer viewport changed size (in logical points). Follow once size is known.
    pub fn note_drawer_lyric_box(&mut self, w: f32, h: f32, tx: &mut Tx) {
        if (self.drawer_lyric_w - w).abs() < 0.5 && (self.drawer_lyric_h - h).abs() < 0.5 {
            tx.live_only();
            return;
        }
        self.drawer_lyric_w = w;
        self.drawer_lyric_h = h;
        self.lyric_scroll_pending = true;
        self.follow_lyrics(tx);
    }

    /// Follow the interpolated line anchor, including during untimed word gaps.
    /// A recent hand scroll leaves the request pending instead.
    pub fn follow_lyrics(&mut self, tx: &mut Tx) {
        if self.lyric_hand.held(self.clock) {
            self.lyric_scroll_pending = true;
            return;
        }
        let done = if self.mini.active {
            self.mini.panel != Panel::Lyrics || self.follow_drawer_lyrics(tx)
        } else if self.fullscreen {
            self.fs_panel != Panel::Lyrics || self.follow_fs_lyrics(tx)
        } else if self.panel == Panel::Lyrics {
            self.follow_drawer_lyrics(tx)
        } else {
            true
        };
        if done {
            self.lyric_scroll_pending = false;
        }
    }

    fn scroll_lyrics(&self, tx: &mut Tx, key: &str, y: f32) {
        if self.reduce_motion || self.lyric_glide.is_some() {
            tx.scroll_to_instant(key, 0.0, y);
        } else {
            tx.scroll_to_with(key, 0.0, y, rune::Spring::new(0.56, 0.0));
        }
    }

    /// False when the fullscreen column has not been measured yet, so the caller keeps pending.
    fn follow_fs_lyrics(&self, tx: &mut Tx) -> bool {
        use crate::ui::lyrics as ly;
        if self.fs_lyric_w < 1.0 || self.fs_lyric_h < 1.0 {
            return false;
        }
        let (Some(i), Some(lyrics)) = (self.lyric_line, self.current_lyrics()) else {
            return true;
        };
        if !lyrics.synced {
            return true;
        }
        let y = self.lyric_target(i, |n| {
            ly::fs_scroll_y(
                lyrics,
                self.fs_lyric_w,
                self.fs_lyric_h,
                n,
                self.lyrics_type(),
            )
        });
        self.scroll_lyrics(tx, ly::FS_SCROLL, y);
        true
    }

    fn follow_drawer_lyrics(&self, tx: &mut Tx) -> bool {
        use crate::ui::lyrics as ly;
        let (Some(i), Some(lyrics)) = (self.lyric_line, self.current_lyrics()) else {
            return true;
        };
        if !lyrics.synced {
            return true;
        }
        let drawer_w = if self.drawer_lyric_w >= 1.0 {
            self.drawer_lyric_w
        } else if self.mini.active {
            340.0
        } else {
            crate::ui::INSPECTOR_W
        };
        let w = (drawer_w - 2.0 * ly::DRAWER_PAD_X).max(120.0);
        let y = self.lyric_target(i, |n| {
            ly::drawer_scroll_y(lyrics, w, self.drawer_lyric_h, n, self.lyrics_type())
        });
        self.scroll_lyrics(tx, "drawer-scroll", y);
        true
    }

    pub(super) fn lyric_index(&self, pos_ms: f64) -> Option<usize> {
        let ly = self.current_lyrics().filter(|l| l.synced)?;
        let lines = &ly.lines;
        if let Some(cur) = self.lyric_line
            && let Some(line) = lines.get(cur)
            && (line.start_ms as f64) <= pos_ms
        {
            if lines
                .get(cur + 1)
                .is_none_or(|next| pos_ms < next.start_ms as f64)
            {
                return Some(cur);
            }
            if lines
                .get(cur + 2)
                .is_none_or(|after| pos_ms < after.start_ms as f64)
            {
                return Some(cur + 1);
            }
        }
        lines
            .partition_point(|l| (l.start_ms as f64) <= pos_ms)
            .checked_sub(1)
    }
}

#[cfg(test)]
mod tests {
    use lyra_core::Track;
    use rune::Tx;

    use super::*;
    use crate::app::{Panel, Saved};
    use crate::backend::Backend;
    use crate::queue::Start;

    fn player() -> Lyra {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app
    }

    fn song(id: &str, dur: u64) -> Track {
        Track {
            id: id.into(),
            title: id.into(),
            duration_ms: dur,
            ..Default::default()
        }
    }

    #[test]
    fn glide_crosses_cue_without_a_jump_and_finishes_on_the_anchor() {
        let mut app = player();
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        app.panel = Panel::Lyrics;
        let mut tx = Tx::default();
        let mut samples = Vec::new();
        for ms in (3750..=4450).step_by(10) {
            let pos = f64::from(ms);
            app.lyric_line = app.lyric_index(pos);
            app.update_lyric_glide(pos, true, &mut tx);
            samples.push(app.lyric_target(app.lyric_line.unwrap(), |i| i as f32 * 110.0));
        }
        assert_eq!(samples[0], 0.0);
        assert_eq!(samples.last(), Some(&110.0));
        assert!(
            samples
                .windows(2)
                .all(|pair| (0.0..3.0).contains(&(pair[1] - pair[0])))
        );
        assert!((25.0..45.0).contains(&samples[25]));
        app.reduce_motion = true;
        app.update_lyric_glide(4000.0, true, &mut tx);
        assert!(app.lyric_glide.is_none());
    }

    #[test]
    fn word_animation_follows_seek_pause_and_reduced_motion() {
        let mut app = player();
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        app.panel = Panel::Lyrics;
        app.seek_ms(4_100.0);
        assert_eq!(app.lyric_line, Some(1));
        assert_eq!(app.lyric_fill(4100.0, false), (Some(4100.0), None));
        assert_eq!(app.lyric_fill(4100.0, true).1, Some(Duration::ZERO));
        app.reduce_motion = true;
        let (fill, wake) = app.lyric_fill(4100.0, true);
        assert!(fill.unwrap() > 4100.0);
        assert!(wake.unwrap() > Duration::ZERO);
    }

    #[test]
    fn word_animation_rests_between_words() {
        let mut app = player();
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        app.panel = Panel::Lyrics;
        let word = |text: &str, start_ms, end_ms| lyra_core::LyricWord {
            text: text.into(),
            start_ms,
            end_ms,
            ..Default::default()
        };
        let line = lyra_core::LyricLine {
            start_ms: 1_000,
            end_ms: 3_000,
            text: "One two".into(),
            agent: None,
            words: vec![word("One ", 1_000, 1_400), word("two", 2_000, 2_600)],
        };
        app.lyrics.insert(
            "a".into(),
            Load::Ready(Lyrics {
                synced: true,
                lines: vec![line],
            }),
        );
        app.lyric_line = Some(0);
        let wake = |pos| app.lyric_fill(pos, true).1;
        assert_eq!(wake(1_200.0), Some(Duration::ZERO));
        assert_eq!(wake(1_400.0), Some(Duration::from_millis(600)));
        assert_eq!(wake(2_000.0), Some(Duration::ZERO));
        assert_eq!(wake(2_700.0), None, "the last word is lit");
    }

    #[test]
    fn hidden_lyrics_skip_line_commits_and_catch_up_when_opened() {
        let mut app = player();
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        let mut tx = Tx::default();
        assert!(!app.tick(4.1, &mut tx));
        assert_eq!(app.lyric_line, None);
        app.panel = Panel::Lyrics;
        assert!(app.tick(4.1, &mut tx));
        assert_eq!(app.lyric_line, Some(1));
        assert!(app.lyric_fill_ms.is_some());
    }

    #[test]
    fn hand_scroll_defers_lyric_follow_until_it_expires() {
        let mut app = player();
        app.play_tracks(vec![song("a", 180_000)], Start::Track(0));
        app.panel = Panel::Lyrics;
        app.clock = 1.0;
        app.progress.sync(1_000.0, 180_000.0, true, 1.0);
        let mut tx = Tx::default();
        app.tick(1.0, &mut tx);
        assert!(app.lyric_line.is_some());
        assert!(!app.lyric_scroll_pending);
        // The follow above armed the next hand-scroll report; a glide clears that.
        app.lyric_hand.note(false, 1.0);
        app.lyric_hand.note(true, 1.0);
        app.progress.sync(13_000.0, 180_000.0, true, 3.0);
        app.tick(3.0, &mut tx);
        assert!(
            app.lyric_scroll_pending,
            "follow ran while the user was scrolling"
        );
        app.tick(7.0, &mut tx);
        assert!(!app.lyric_scroll_pending);
    }
}
