//! Accessible number entry.
//!
//! A single native edit field instead of a spin control. Spin controls are
//! composite windows on Windows and macOS (an edit plus arrow buttons inside
//! a wrapper), and the accessible name lands on the wrapper while focus goes
//! to the unnamed inner edit, so screen readers announce no label. A plain
//! edit picks up its label everywhere.
//!
//! Keys: Up/Down step by `step`, Page Up/Page Down by ten steps; the new
//! value is spoken. Typing a number works as in any edit field.

use std::cell::Cell;
use std::rc::Rc;

use wxdragon::prelude::*;

use crate::state::with;

#[derive(Clone)]
pub struct NumberField {
    pub text: TextCtrl,
    min: f64,
    max: f64,
    digits: u32,
    /// Last valid value, used while the text doesn't parse.
    last: Rc<Cell<f64>>,
}

impl NumberField {
    pub fn new(parent: &dyn WxWidget, label: &str, min: f64, max: f64, value: f64, step: f64, digits: u32) -> Self {
        let value = value.clamp(min, max);
        let text = TextCtrl::builder(parent).with_value(&format_num(value, digits)).build();
        text.set_accessibility_label(label);
        let f = NumberField { text, min, max, digits, last: Rc::new(Cell::new(value)) };
        let g = f.clone();
        f.text.on_key_down(move |e: WindowEventData| {
            let mut handled = false;
            if let WindowEventData::Keyboard(k) = &e {
                if !k.control_down() && !k.alt_down() {
                    let delta = match k.get_key_code().unwrap_or(0) {
                        WXK_UP => Some(step),
                        WXK_DOWN => Some(-step),
                        WXK_PAGEUP => Some(step * 10.0),
                        WXK_PAGEDOWN => Some(-step * 10.0),
                        _ => None,
                    };
                    if let Some(d) = delta {
                        let v = g.value() + d;
                        // Snap to the step grid so repeated presses stay tidy.
                        let v = ((v / step).round() * step).clamp(g.min, g.max);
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

    /// Current value, clamped to the range. Text that doesn't parse yields
    /// the last valid value.
    pub fn value(&self) -> f64 {
        match parse_num(&self.text.get_value()) {
            Some(v) => {
                let v = v.clamp(self.min, self.max);
                self.last.set(v);
                v
            }
            None => self.last.get(),
        }
    }

    pub fn set_value(&self, v: f64) {
        let v = v.clamp(self.min, self.max);
        self.last.set(v);
        self.text.change_value(&format_num(v, self.digits));
        self.text.set_insertion_point_end();
    }

    pub fn set_focus(&self) {
        self.text.set_focus();
        self.text.select_all();
    }
}

fn format_num(v: f64, digits: u32) -> String {
    let s = format!("{v:.*}", digits as usize);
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
}
