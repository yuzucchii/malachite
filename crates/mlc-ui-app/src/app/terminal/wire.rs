//! What a key or a mouse button is to a program in the terminal (xterm's sequences).
use std::borrow::Cow;

use alacritty_terminal::term::TermMode;
use gpui::{Keystroke, Modifiers};

/// The bytes of a key that is not plain text; `None` for text, which arrives through the input handler.
pub(super) fn encode(key: &Keystroke, mode: TermMode) -> Option<Cow<'static, [u8]>> {
    let m = key.modifiers;
    if m.platform || m.function && key.key.len() == 1 {
        return None;
    }
    // xterm's number for the keys held down.
    let held = 1 + u8::from(m.shift) + 2 * u8::from(m.alt) + 4 * u8::from(m.control);
    let letter = |c: char| -> Cow<'static, [u8]> {
        match (held, mode.contains(TermMode::APP_CURSOR)) {
            (1, true) => format!("\x1bO{c}").into_bytes().into(),
            (1, false) => format!("\x1b[{c}").into_bytes().into(),
            _ => format!("\x1b[1;{held}{c}").into_bytes().into(),
        }
    };
    let number = |n: u8| -> Cow<'static, [u8]> {
        if held == 1 { format!("\x1b[{n}~") } else { format!("\x1b[{n};{held}~") }.into_bytes().into()
    };
    let with_alt = |bytes: &'static [u8]| -> Cow<'static, [u8]> { if m.alt { [b"\x1b", bytes].concat().into() } else { bytes.into() } };
    Some(match key.key.as_str() {
        "enter" => with_alt(b"\r"),
        "tab" if m.shift => b"\x1b[Z".into(),
        "tab" => with_alt(b"\t"),
        "escape" => with_alt(b"\x1b"),
        // Ctrl+Backspace deletes a word, as in any text field.
        "backspace" if m.control => b"\x17".into(),
        "backspace" => with_alt(b"\x7f"),
        "up" => letter('A'),
        "down" => letter('B'),
        "right" => letter('C'),
        "left" => letter('D'),
        "home" => letter('H'),
        "end" => letter('F'),
        "insert" => number(2),
        "delete" => number(3),
        "pageup" => number(5),
        "pagedown" => number(6),
        "f1" | "f2" | "f3" | "f4" => {
            let c = char::from(b'P' + key.key.as_bytes()[1] - b'1');
            if held == 1 { format!("\x1bO{c}") } else { format!("\x1b[1;{held}{c}") }.into_bytes().into()
        }
        "f5" => number(15),
        "f6" => number(17),
        "f7" => number(18),
        "f8" => number(19),
        "f9" => number(20),
        "f10" => number(21),
        "f11" => number(23),
        "f12" => number(24),
        // AltGr is Ctrl+Alt on Windows and types a character.
        _ if m.control && m.alt && key.key_char.is_some() => return None,
        name if m.control => {
            let byte = control(name)?;
            if m.alt { vec![0x1b, byte].into() } else { vec![byte].into() }
        }
        // On a Mac, Option types characters.
        name if m.alt && !cfg!(target_os = "macos") => {
            let text = key.key_char.clone().unwrap_or_else(|| if name == "space" { " ".into() } else { name.to_owned() });
            if text.chars().count() != 1 {
                return None;
            }
            format!("\x1b{text}").into_bytes().into()
        }
        _ => return None,
    })
}

/// Ctrl and a key: the control character.
fn control(name: &str) -> Option<u8> {
    if name == "space" {
        return Some(0);
    }
    let &[c] = name.as_bytes() else { return None };
    Some(match c.to_ascii_lowercase() {
        c @ b'a'..=b'z' => c - b'a' + 1,
        b'@' | b'2' => 0,
        b'[' => 0x1b,
        b'\\' => 0x1c,
        b']' => 0x1d,
        b'^' | b'6' => 0x1e,
        b'_' | b'/' | b'-' => 0x1f,
        _ => return None,
    })
}

/// Pasted text. A program that asked for it is told where the text starts and ends, so the shell does not run its lines;
/// the text itself cannot end the paste.
pub(super) fn paste(text: &str, mode: TermMode) -> Vec<u8> {
    let text: String = text.replace("\r\n", "\r").replace('\n', "\r").chars().filter(|c| !c.is_control() || matches!(c, '\r' | '\t')).collect();
    if mode.contains(TermMode::BRACKETED_PASTE) { format!("\x1b[200~{text}\x1b[201~").into_bytes() } else { text.into_bytes() }
}

/// What the mouse did.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Mouse {
    Press,
    Release,
    Move,
}

/// Left, middle and right button, none (a plain move), wheel up and down.
pub(super) const LEFT: u8 = 0;
pub(super) const MIDDLE: u8 = 1;
pub(super) const RIGHT: u8 = 2;
pub(super) const NONE: u8 = 3;
pub(super) const WHEEL_UP: u8 = 64;
pub(super) const WHEEL_DOWN: u8 = 65;

/// A mouse report for the cell at `column`, `line` (from 0), when the program asked for this kind.
pub(super) fn mouse(what: Mouse, button: u8, (column, line): (usize, usize), m: Modifiers, mode: TermMode) -> Option<Vec<u8>> {
    let wanted = match what {
        Mouse::Press | Mouse::Release => mode.intersects(TermMode::MOUSE_MODE),
        Mouse::Move if button == NONE => mode.contains(TermMode::MOUSE_MOTION),
        Mouse::Move => mode.intersects(TermMode::MOUSE_MOTION | TermMode::MOUSE_DRAG),
    };
    if !wanted {
        return None;
    }
    let code = button + 4 * u8::from(m.shift) + 8 * u8::from(m.alt) + 16 * u8::from(m.control) + if what == Mouse::Move { 32 } else { 0 };
    if mode.contains(TermMode::SGR_MOUSE) {
        let end = if what == Mouse::Release { 'm' } else { 'M' };
        return Some(format!("\x1b[<{code};{};{}{end}", column + 1, line + 1).into_bytes());
    }
    // The old form has a byte for each: no cell past 223, and a release does not say which button.
    let code = if what == Mouse::Release { code - button + NONE } else { code };
    let at = |n: usize| u8::try_from(n + 33).ok();
    Some(vec![0x1b, b'[', b'M', 32 + code, at(column)?, at(line)?])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(text: &'static str) -> Keystroke { Keystroke::parse(text).unwrap() }
    fn sent(text: &'static str, mode: TermMode) -> Option<String> { encode(&key(text), mode).map(|b| String::from_utf8(b.into_owned()).unwrap()) }

    #[test]
    fn keys_are_what_xterm_sends() {
        let plain = TermMode::empty();
        for (name, bytes) in [
            ("enter", "\r"),
            ("shift-tab", "\x1b[Z"),
            ("backspace", "\x7f"),
            ("ctrl-backspace", "\x17"),
            ("up", "\x1b[A"),
            ("ctrl-left", "\x1b[1;5D"),
            ("shift-home", "\x1b[1;2H"),
            ("delete", "\x1b[3~"),
            ("ctrl-delete", "\x1b[3;5~"),
            ("f1", "\x1bOP"),
            ("f12", "\x1b[24~"),
            ("ctrl-c", "\x03"),
            ("ctrl-space", "\0"),
            ("ctrl-\\", "\x1c"),
            ("alt-b", "\x1bb"),
        ] {
            assert_eq!(sent(name, plain).as_deref(), Some(bytes), "{name}");
        }
        assert_eq!(sent("up", TermMode::APP_CURSOR).as_deref(), Some("\x1bOA"));
        assert_eq!(sent("a", plain), None, "text is not a key");
        assert_eq!(sent("shift-a", plain), None);
        // AltGr+2 on a Spanish keyboard.
        let at = Keystroke { key_char: Some("@".into()), ..key("ctrl-alt-2") };
        assert_eq!(encode(&at, plain), None);
    }

    #[test]
    fn a_paste_cannot_end_itself() {
        assert_eq!(paste("ls\r\npwd\n", TermMode::empty()), b"ls\rpwd\r");
        assert_eq!(paste("a\x1b[201~\nrm", TermMode::BRACKETED_PASTE), b"\x1b[200~a[201~\rrm\x1b[201~");
    }

    #[test]
    fn mouse_reports_only_what_was_asked_for() {
        let (click, sgr) = (TermMode::MOUSE_REPORT_CLICK, TermMode::SGR_MOUSE);
        let none = Modifiers::default();
        assert_eq!(mouse(Mouse::Press, LEFT, (0, 0), none, TermMode::empty()), None);
        assert_eq!(mouse(Mouse::Move, LEFT, (0, 0), none, click), None);
        assert_eq!(mouse(Mouse::Press, LEFT, (4, 2), none, click | sgr).unwrap(), b"\x1b[<0;5;3M");
        assert_eq!(mouse(Mouse::Release, RIGHT, (4, 2), none, click | sgr).unwrap(), b"\x1b[<2;5;3m");
        assert_eq!(mouse(Mouse::Press, LEFT, (4, 2), none, click).unwrap(), b"\x1b[M %#");
        assert_eq!(mouse(Mouse::Press, LEFT, (400, 2), none, click), None);
    }
}
