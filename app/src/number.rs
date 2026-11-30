//! Accessible number entry.
//!
//! A single native edit field instead of a spin control. Spin controls are
//! composite windows on Windows and macOS (an edit plus arrow buttons inside
//! a wrapper), and the accessible name lands on the wrapper while focus goes
//! to the unnamed inner edit, so screen readers announce no label. A plain
//! edit picks up its label everywhere.
//!
//! Keys:
//! * Up/Down: one step; Page Up/Page Down: ten steps; Ctrl+Up/Ctrl+Down: a
//!   tenth of a step (fine adjustment, as in Reaper).
//! * Ctrl+Home/Ctrl+End: the bottom/top of the normal range.
//!
//! The new value is spoken. Typing works as in any edit field, and a typed
//! value may go beyond the normal range up to the field's hard limits (for
//! more extreme effects); the arrow keys stop at the normal range's ends.

use std::cell::Cell;
use std::rc::Rc;

use wxdragon::prelude::*;

use crate::state::with;

#[derive(Clone)]
pub struct NumberField {
    pub text: TextCtrl,
    /// Normal range: where the arrow keys stop.
    min: f64,
    max: f64,
    /// Hard limits for typed values.
    lo: f64,
    hi: f64,
    digits: u32,
    /// Last valid value, used while the text doesn't parse.
    last: Rc<Cell<f64>>,
}

impl NumberField {
    /// A field whose hard limits are its normal range.
    pub fn new(parent: &dyn WxWidget, label: &str, min: f64, max: f64, value: f64, step: f64, digits: u32) -> Self {
        Self::with_limits(parent, label, min, max, (min, max), value, step, digits)
    }

    /// A field that accepts typed values out to `limits`.
    #[allow(clippy::too_many_arguments)]
    pub fn with_limits(
        parent: &dyn WxWidget,
        label: &str,
        min: f64,
        max: f64,
        limits: (f64, f64),
        value: f64,
        step: f64,
        digits: u32,
    ) -> Self {
        let (lo, hi) = (limits.0.min(min), limits.1.max(max));
        let value = value.clamp(lo, hi);
        let text = TextCtrl::builder(parent).with_value(&format_num(value, digits)).build();
        text.set_accessibility_label(label);
        let f = NumberField { text, min, max, lo, hi, digits, last: Rc::new(Cell::new(value)) };
        let g = f.clone();
        f.text.on_key_down(move |e: WindowEventData| {
            let mut handled = false;
            if let WindowEventData::Keyboard(k) = &e {
                if !k.alt_down() && !k.shift_down() {
                    let ctrl = k.control_down();
                    let code = k.get_key_code().unwrap_or(0);
                    let fine = step / 10.0;
                    let target = match (code, ctrl) {
                        (WXK_UP, false) => Some(g.stepped(step)),
                        (WXK_DOWN, false) => Some(g.stepped(-step)),
                        (WXK_PAGEUP, false) => Some(g.stepped(step * 10.0)),
                        (WXK_PAGEDOWN, false) => Some(g.stepped(-step * 10.0)),
                        (WXK_UP, true) => Some(g.stepped(fine)),
                        (WXK_DOWN, true) => Some(g.stepped(-fine)),
                        (WXK_HOME, true) => Some(g.min),
                        (WXK_END, true) => Some(g.max),
                        _ => None,
                    };
                    if let Some(v) = target {
                        g.set_value(v);
                        let s = g.text.get_value();
                        with(|st| st.say(&s));
                        handled = true;
                    }
                }
            }
            e.skip(!handled);
        });
        f
    }

    /// The value moved by `delta`, snapped to multiples of `|delta|` so
    /// repeated presses stay tidy. Stays within the normal range, except that
    /// a typed value already beyond it can be stepped back towards it.
    fn stepped(&self, delta: f64) -> f64 {
        let v = self.value();
        let unit = delta.abs();
        let moved = ((v + delta) / unit).round() * unit;
        let (lo, hi) = (self.min.min(v), self.max.max(v));
        moved.clamp(lo, hi)
    }

    /// Current value, clamped to the hard limits. Text that doesn't parse
    /// yields the last valid value.
    pub fn value(&self) -> f64 {
        match parse_num(&self.text.get_value()) {
            Some(v) => {
                let v = v.clamp(self.lo, self.hi);
                self.last.set(v);
                v
            }
            None => self.last.get(),
        }
    }

    pub fn set_value(&self, v: f64) {
        let v = v.clamp(self.lo, self.hi);
        self.last.set(v);
        self.text.change_value(&format_num(v, self.digits));
        self.text.set_insertion_point_end();
    }

    pub fn set_focus(&self) {
        self.text.set_focus();
        self.text.select_all();
    }
}

/// At least `digits` decimals, and up to two more when the value needs them
/// (fine steps), without trailing zeros beyond `digits`.
fn format_num(v: f64, digits: u32) -> String {
    let mut s = format!("{v:.*}", digits as usize + 2);
    if let Some(dot) = s.find('.') {
        let keep = dot + 1 + digits as usize;
        while s.len() > keep && s.ends_with('0') {
            s.pop();
        }
        if s.ends_with('.') {
            s.pop();
        }
    }
    // Avoid speaking "minus 0".
    if s.trim_start_matches('-').chars().all(|c| c == '0' || c == '.') { s.trim_start_matches('-').to_string() } else { s }
}

/// Parse a number, tolerating surrounding spaces, a unit suffix ("3 dB")
/// and a comma decimal separator.
fn parse_num(s: &str) -> Option<f64> {
    let s = s.trim().replace(',', ".");
    let end = s
        .char_indices()
        .find(|&(i, c)| !(c.is_ascii_digit() || c == '.' || ((c == '-' || c == '+') && i == 0)))
        .map_or(s.len(), |(i, _)| i);
    s[..end].parse().ok().filter(|v: &f64| v.is_finite())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_loosely() {
        assert_eq!(parse_num(" 3.5 "), Some(3.5));
        assert_eq!(parse_num("-6 dB"), Some(-6.0));
        assert_eq!(parse_num("2,25"), Some(2.25));
        assert_eq!(parse_num("abc"), None);
        assert_eq!(parse_num(""), None);
    }

    #[test]
    fn formats_without_negative_zero() {
        assert_eq!(format_num(-0.0001, 1), "0.0");
        assert_eq!(format_num(-1.5, 1), "-1.5");
        assert_eq!(format_num(12.0, 0), "12");
    }

    #[test]
    fn formats_fine_steps_with_extra_decimals() {
        assert_eq!(format_num(50.5, 0), "50.5");
        assert_eq!(format_num(2.55, 1), "2.55");
        assert_eq!(format_num(2.5, 1), "2.5");
        assert_eq!(format_num(3.0, 2), "3.00");
        assert_eq!(format_num(440.0, 1), "440.0");
    }
}
