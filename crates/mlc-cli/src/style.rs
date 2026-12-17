//! Tiny ANSI styling helpers. Colour is off unless [`set_color`] turned it on
//! (the CLI does so when stdout is a terminal, `NO_COLOR` is unset and
//! `--no-color` was not given). Tests never enable it.

use std::io::IsTerminal;
use std::sync::atomic::{AtomicBool, Ordering};

static COLOR: AtomicBool = AtomicBool::new(false);

pub fn set_color(on: bool) {
    COLOR.store(on, Ordering::Relaxed);
}

pub fn color_enabled() -> bool {
    COLOR.load(Ordering::Relaxed)
}

/// Should colour be used for stdout?
pub fn detect_color(no_color_flag: bool) -> bool {
    !no_color_flag && std::env::var_os("NO_COLOR").is_none() && std::io::stdout().is_terminal()
}

/// Wrap `s` in an SGR sequence when colour is enabled.
pub fn paint(code: &str, s: &str) -> String {
    if color_enabled() && !s.is_empty() {
        format!("\x1b[{code}m{s}\x1b[0m")
    } else {
        s.to_string()
    }
}

pub fn bold(s: &str) -> String {
    paint("1", s)
}
pub fn dim(s: &str) -> String {
    paint("2", s)
}
pub fn reasoning(s: &str) -> String {
    paint("2;3", s)
}
pub fn red(s: &str) -> String {
    paint("31", s)
}
pub fn green(s: &str) -> String {
    paint("32", s)
}
pub fn yellow(s: &str) -> String {
    paint("33", s)
}
pub fn blue(s: &str) -> String {
    paint("34", s)
}
pub fn magenta(s: &str) -> String {
    paint("35", s)
}
pub fn cyan(s: &str) -> String {
    paint("36", s)
}

/// Stable per-name colour (bold) for agent names.
pub fn name_color(name: &str) -> String {
    const CODES: [&str; 6] = ["1;36", "1;35", "1;34", "1;33", "1;32", "1;91"];
    let h = name
        .bytes()
        .fold(5381u32, |h, b| h.wrapping_mul(33) ^ b as u32);
    paint(CODES[(h as usize) % CODES.len()], name)
}

/// Display width of `s`, ignoring ANSI escape sequences.
pub fn visible_width(s: &str) -> usize {
    let mut n = 0;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // CSI: ESC [ ... final byte in @..~
            for c2 in chars.by_ref() {
                if ('@'..='~').contains(&c2) && c2 != '[' {
                    break;
                }
            }
        } else {
            n += 1;
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn width_ignores_escapes() {
        assert_eq!(visible_width("\x1b[1;36mabc\x1b[0m"), 3);
        assert_eq!(visible_width("héllo"), 5);
    }

    #[test]
    fn paint_off_by_default() {
        assert_eq!(bold("x"), "x");
    }
}
