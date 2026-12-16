//! Smooth transport progress without per-frame view work.
//!
//! While playing, the bar is bound to a render-time linear `Tween` from the current fraction to
//! 1.0 over the time left, so the renderer animates it on its own clock. The periodic status poll
//! only re-anchors it (one view commit) when the player drifts, seeks, pauses or changes track;
//! between polls nothing but two `LiveText` labels are touched. Paused or scrubbing, the bar is a
//! plain `Live<f32>`.

use rune::{Live, LiveText, Tween};

use crate::theme::fmt_time;

pub struct Progress {
    still: Live<f32>,
    run: Option<Tween<f32>>,
    pub elapsed: LiveText,
    pub remaining: LiveText,
    anchor_ms: f64,
    anchor_t: f64,
    dur_ms: f64,
    playing: bool,
    shown_sec: i64,
    /// Scrub preview fraction while the user drags the bar.
    pub scrub: Option<f32>,
    /// Seek the player has not echoed yet. Status polls far from this are stale.
    seek_pin: Option<f64>,
}

impl Default for Progress {
    fn default() -> Self {
        Progress {
            still: Live::new(0.0),
            run: None,
            elapsed: LiveText::new("0:00"),
            remaining: LiveText::new("-0:00"),
            anchor_ms: 0.0,
            anchor_t: 0.0,
            dur_ms: 0.0,
            playing: false,
            shown_sec: -1,
            scrub: None,
            seek_pin: None,
        }
    }
}

/// How far a status poll may be from a user seek and still count as caught up.
const SEEK_CATCHUP_MS: f64 = 2_500.0;

/// What the bar's width binds to this commit.
pub enum Bar<'a> {
    Still(&'a Live<f32>),
    Running(&'a Tween<f32>),
}

impl Progress {
    pub fn bar(&self) -> Bar<'_> {
        match (&self.run, self.scrub) {
            (Some(t), None) => Bar::Running(t),
            _ => Bar::Still(&self.still),
        }
    }

    pub fn duration_ms(&self) -> f64 {
        self.dur_ms
    }

    pub fn position_ms(&self, t: f64) -> f64 {
        let raw = if self.playing {
            self.anchor_ms + (t - self.anchor_t).max(0.0) * 1000.0
        } else {
            self.anchor_ms
        };
        if self.dur_ms > 0.0 {
            raw.clamp(0.0, self.dur_ms)
        } else {
            raw.max(0.0)
        }
    }

    /// Remember a user seek until the player reports a position near it.
    pub fn pin_seek(&mut self, pos_ms: f64) {
        self.seek_pin = Some(pos_ms);
    }

    /// A status position that has not caught up to [`Self::pin_seek`].
    pub fn seek_pending_mismatch(&self, engine_ms: f64) -> bool {
        self.seek_pin
            .is_some_and(|target| (engine_ms - target).abs() > SEEK_CATCHUP_MS)
    }

    pub fn clear_seek_pin(&mut self) {
        self.seek_pin = None;
    }

    pub fn fraction(&self, t: f64) -> f32 {
        if self.dur_ms <= 0.0 {
            0.0
        } else {
            (self.position_ms(t) / self.dur_ms).clamp(0.0, 1.0) as f32
        }
    }

    /// Re-anchors at `pos_ms` (a view commit follows: the bar's binding changes).
    pub fn sync(&mut self, pos_ms: f64, dur_ms: f64, playing: bool, t: f64) {
        self.scrub = None;
        self.seek_pin = None;
        self.dur_ms = dur_ms.max(0.0);
        // Unknown duration must not freeze the playhead at 0. The bar stays empty; elapsed still counts.
        self.anchor_ms = if self.dur_ms > 0.0 {
            pos_ms.clamp(0.0, self.dur_ms)
        } else {
            pos_ms.max(0.0)
        };
        self.anchor_t = t;
        self.playing = playing;
        let frac = self.fraction(t);
        self.still.set(frac);
        self.run = (self.playing && self.dur_ms > 0.0).then(|| {
            let left = ((self.dur_ms - self.anchor_ms) / 1000.0).max(0.01);
            Tween::linear(frac, 1.0, std::time::Duration::from_secs_f64(left))
        });
        self.shown_sec = -1;
        self.tick_text(t);
    }

    /// A status poll's position: re-anchors only on drift, pause/resume or a new duration.
    /// Returns whether it did (and so whether the view must commit).
    pub fn sync_soft(&mut self, pos_ms: f64, dur_ms: f64, playing: bool, t: f64) -> bool {
        // A drag owns the bar until mouse-up. A pause poll must not yank it back to the playhead.
        if self.scrub.is_some() {
            return false;
        }
        let drift = (self.position_ms(t) - pos_ms).abs();
        if playing != self.playing || (dur_ms - self.dur_ms).abs() > 1.0 || drift > 700.0 {
            self.sync(pos_ms, dur_ms, playing, t);
            return true;
        }
        false
    }

    /// Updates the elapsed/remaining labels when the second changes (no view commit).
    pub fn tick_text(&mut self, t: f64) {
        let p = match self.scrub {
            Some(f) => f as f64 * self.dur_ms,
            None => self.position_ms(t),
        };
        let sec = (p / 1000.0) as i64;
        if sec == self.shown_sec {
            return;
        }
        self.shown_sec = sec;
        self.elapsed.set(fmt_time(p as u64));
        if self.dur_ms > 0.0 {
            self.remaining
                .set(format!("-{}", fmt_time((self.dur_ms - p).max(0.0) as u64)));
        } else {
            self.remaining.set("-:--");
        }
    }

    /// Drag preview: the bar follows the pointer through `Live` (no commit per move).
    pub fn preview(&mut self, frac: f32) {
        self.still.set(frac.clamp(0.0, 1.0));
        self.scrub = Some(frac.clamp(0.0, 1.0));
        self.shown_sec = -1;
        self.tick_text(0.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_duration_still_counts_elapsed() {
        let mut p = Progress::default();
        p.sync(0.0, 0.0, true, 0.0);
        assert!(
            p.playing,
            "a song with no duration yet must not look stopped"
        );
        assert!((p.position_ms(3.0) - 3_000.0).abs() < 1.0);
        p.tick_text(3.0);
        assert_eq!(p.elapsed.get().as_ref(), "0:03");
        assert_eq!(p.remaining.get().as_ref(), "-:--");
        assert!(p.run.is_none(), "no duration means no tween to the end");
    }

    #[test]
    fn pause_poll_does_not_yank_a_scrub() {
        let mut p = Progress::default();
        p.sync(10_000.0, 180_000.0, true, 0.0);
        p.preview(0.5);
        assert!((p.still.get() - 0.5).abs() < 0.001);
        let changed = p.sync_soft(10_000.0, 180_000.0, false, 1.0);
        assert!(!changed, "a pause poll committed over the drag");
        assert!(p.scrub.is_some());
        assert!(
            (p.still.get() - 0.5).abs() < 0.001,
            "the bar jumped back to the playhead while dragging"
        );
    }

    #[test]
    fn track_change_clears_a_stuck_scrub_label() {
        let mut p = Progress::default();
        p.sync(0.0, 100_000.0, true, 0.0);
        p.preview(0.8);
        assert_eq!(p.elapsed.get().as_ref(), "1:20");
        p.sync(0.0, 200_000.0, true, 1.0);
        assert!(p.scrub.is_none());
        assert_eq!(p.elapsed.get().as_ref(), "0:00");
        assert_eq!(p.remaining.get().as_ref(), "-3:20");
    }

    #[test]
    fn seek_pin_ignores_a_position_that_has_not_caught_up() {
        let mut p = Progress::default();
        p.sync(12_000.0, 180_000.0, true, 1.0);
        p.pin_seek(12_000.0);
        assert!(p.seek_pending_mismatch(180_000.0));
        assert!(!p.seek_pending_mismatch(12_400.0));
        p.clear_seek_pin();
        assert!(!p.seek_pending_mismatch(180_000.0));
    }
}
