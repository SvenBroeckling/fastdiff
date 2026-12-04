//! Automatic coverage: credit for changed lines that are on screen while the reader is
//! actually reading. A pure function of frames, so it can be simulated and tested.
//!
//! Each changed line has a cost (reading effort). Every tick hands out a budget of
//! `rate × dt` cost units to the visible unread lines, nearest to the reader's focus first,
//! then top to bottom, and only while the window is focused, the reader gave input in the
//! last minute and the view is not moving fast. More lines on screen don't mean more read:
//! they share the budget.

use serde::{Deserialize, Serialize};

/// Reading speed presets, in cost units (about one average line) per second.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Speed {
    Skim,
    #[default]
    Normal,
    Careful,
}

impl Speed {
    pub fn rate(self) -> f32 {
        match self {
            Speed::Skim => 6.0,
            Speed::Normal => 2.0,
            Speed::Careful => 0.3,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Speed::Skim => "Skim (about 6 lines/s)",
            Speed::Normal => "Normal (about 2 lines/s)",
            Speed::Careful => "Careful (about 0.3 lines/s)",
        }
    }
}

/// When credit stops.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Seconds without input after which the clock stops.
    pub idle: f32,
    /// Scrolling faster than this (screens per second) gives no credit.
    pub fast_scroll: f32,
    /// Lines this many rows around the focus row are read first.
    pub focus_rows: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { idle: 60.0, fast_scroll: 0.5, focus_rows: 6 }
    }
}

/// A changed line on screen.
#[derive(Clone, Copy, Debug)]
pub struct Visible {
    /// The caller's id for the line.
    pub id: usize,
    /// Display row (for reading order and distance from the focus).
    pub row: u32,
    /// Cost still missing (cost − credit); lines with nothing missing are skipped.
    pub missing: f32,
}

/// One tick.
#[derive(Clone, Debug, Default)]
pub struct Frame {
    /// Seconds since the last tick.
    pub dt: f32,
    /// The window has focus, isn't minimized, and nothing covers the diff.
    pub attentive: bool,
    /// Seconds since the last input (scroll, key, mouse over the window).
    pub since_input: f32,
    /// Scroll speed in screens per second.
    pub scroll_speed: f32,
    /// The row the reader looks at: cursor, selection, search hit or resting mouse.
    pub focus_row: Option<u32>,
    pub visible: Vec<Visible>,
}

/// Credit for this frame: (id, credit) pairs, never more than a line's `missing`.
pub fn tick(rate: f32, limits: &Limits, frame: &Frame) -> Vec<(usize, f32)> {
    if !frame.attentive || frame.since_input > limits.idle || frame.scroll_speed > limits.fast_scroll || frame.dt <= 0.0 {
        return Vec::new();
    }
    // A long pause between ticks (a stalled frame) doesn't buy a burst of credit.
    let mut budget = rate * frame.dt.min(0.5);
    let mut lines: Vec<&Visible> = frame.visible.iter().filter(|v| v.missing > 0.0).collect();
    lines.sort_by_key(|v| {
        let near = frame.focus_row.is_some_and(|f| v.row.abs_diff(f) <= limits.focus_rows);
        // Near the focus first (from the focus row downwards, then upwards), then top to bottom.
        let key = match frame.focus_row {
            Some(f) if near && v.row >= f => v.row - f,
            Some(f) if near => limits.focus_rows + 1 + (f - v.row),
            _ => 0,
        };
        (!near, key, v.row)
    });
    let mut out = Vec::new();
    for v in lines {
        if budget <= 0.0 {
            break;
        }
        let c = v.missing.min(budget);
        budget -= c;
        out.push((v.id, c));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(n: usize) -> Vec<Visible> {
        (0..n).map(|i| Visible { id: i, row: i as u32, missing: 1.0 }).collect()
    }

    /// Simulate `secs` of reading at 10 ticks per second; returns credit per line.
    fn simulate(secs: f32, frame: impl Fn(f32) -> Frame, n: usize) -> Vec<f32> {
        let mut credit = vec![0.0f32; n];
        let mut t = 0.0;
        while t < secs {
            let mut f = frame(t);
            for v in &mut f.visible {
                v.missing = (1.0 - credit[v.id]).max(0.0);
            }
            for (id, c) in tick(Speed::Normal.rate(), &Limits::default(), &f) {
                credit[id] += c;
            }
            t += 0.1;
        }
        credit
    }

    fn reading(t: f32) -> Frame {
        Frame { dt: 0.1, attentive: true, since_input: t % 20.0, scroll_speed: 0.0, focus_row: None, visible: screen(60) }
    }

    #[test]
    fn a_screen_takes_its_time() {
        let read = |c: &Vec<f32>| c.iter().filter(|&&c| c >= 0.999).count();
        // 60 average lines at about 2 lines/s: half after 15 s, all after 30 s.
        assert!((28..=32).contains(&read(&simulate(15.0, reading, 60))));
        assert_eq!(read(&simulate(31.0, reading, 60)), 60);
    }

    #[test]
    fn no_credit_without_attention() {
        let idle = |t: f32| Frame { since_input: 61.0 + t, ..reading(t) };
        assert!(simulate(30.0, idle, 60).iter().all(|&c| c == 0.0), "idle over lunch");
        let away = |t: f32| Frame { attentive: false, ..reading(t) };
        assert!(simulate(30.0, away, 60).iter().all(|&c| c == 0.0), "window not focused");
        let skim = |t: f32| Frame { scroll_speed: 2.0, ..reading(t) };
        assert!(simulate(30.0, skim, 60).iter().all(|&c| c == 0.0), "scrolling past");
    }

    #[test]
    fn the_focus_is_read_first() {
        let at = |t: f32| Frame { focus_row: Some(40), ..reading(t) };
        let c = simulate(3.0, at, 60);
        assert!(c[40] >= 0.999 && c[41] >= 0.999, "{:?}", &c[38..44]);
        assert_eq!(c[0], 0.0);
    }
}
