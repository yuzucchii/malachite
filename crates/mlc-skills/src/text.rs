//! Text helpers shared by the parser, the command derivation, the scanner and the prompt: sanitizing untrusted text
//! for display and for the model, and spotting the characters that smuggle instructions.

/// Unicode tag characters (U+E0000 to U+E007F): invisible "ASCII smuggling".
pub fn is_tag_char(c: char) -> bool { ('\u{E0000}'..='\u{E007F}').contains(&c) }
/// Bidirectional overrides and isolates that reorder how text looks.
pub fn is_bidi_control(c: char) -> bool { matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}') }
/// Zero-width and other invisible format characters (a leading U+FEFF is a BOM and is judged by the caller).
pub fn is_invisible(c: char) -> bool { matches!(c, '\u{200B}'..='\u{200F}' | '\u{2060}' | '\u{FEFF}' | '\u{061C}' | '\u{00AD}' | '\u{180E}') }

/// A character that must never reach a one-line display or the model prompt.
pub fn is_hidden_or_control(c: char) -> bool { (c.is_control() && c != '\n' && c != '\t') || is_tag_char(c) || is_bidi_control(c) || is_invisible(c) }

/// One-line, display-safe text: hidden and control characters dropped, whitespace collapsed, cut at `max` characters
/// (`…` marks a cut).
pub fn clean_line(s: &str, max: usize) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut pending_space = false;
    for c in s.chars() {
        if is_hidden_or_control(c) {
            continue;
        }
        if c.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space {
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        if count >= max {
            out.push('…');
            return out;
        }
        out.push(c);
        count += 1;
    }
    out
}

/// Multi-line safe text for the model and the detail view: hidden and control characters (but not `\n` and `\t`)
/// removed, `\r` dropped.
pub fn clean_block(s: &str) -> String { s.chars().filter(|c| !is_hidden_or_control(*c) && *c != '\r').collect() }

/// An excerpt of one line for a finding: control, bidi, tag and invisible characters become `\u{..}`, and the text is
/// cut at 160 characters around `near` (a byte offset in `line`, usually the match start).
pub fn excerpt(line: &str, near: usize) -> String {
    const MAX: usize = 160;
    let line = line.trim_end_matches(['\r', '\n']);
    let near = near.min(line.len());
    // start a little before the match when the line is long
    let mut start = 0usize;
    if line.chars().count() > MAX {
        let before: Vec<(usize, char)> = line[..near].char_indices().collect();
        if before.len() > 40 {
            start = before[before.len() - 40].0;
        }
    }
    let mut out = String::new();
    let mut count = 0usize;
    if start > 0 {
        out.push('…');
        count += 1;
    }
    for c in line[start..].chars() {
        let piece = if (c.is_control() && c != '\t') || is_tag_char(c) || is_bidi_control(c) || is_invisible(c) {
            format!("\\u{{{:x}}}", c as u32)
        } else if c == '\t' {
            " ".to_string()
        } else {
            c.to_string()
        };
        let n = piece.chars().count();
        if count + n > MAX - 1 {
            out.push('…');
            return out;
        }
        out.push_str(&piece);
        count += n;
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_line_drops_hidden_and_collapses() {
        assert_eq!(clean_line("  a\u{200b}b \n\t c\u{202e}d\u{7} ", 100), "ab cd");
        assert_eq!(clean_line("x\u{e0041}y", 10), "xy");
        let long = "a".repeat(500);
        let c = clean_line(&long, 200);
        assert_eq!(c.chars().count(), 201);
        assert!(c.ends_with('…'));
    }

    #[test]
    fn excerpt_escapes_and_cuts() {
        assert_eq!(excerpt("ab\u{202e}cd\u{e0041}", 0), "ab\\u{202e}cd\\u{e0041}");
        let long = format!("{}NEEDLE{}", "a".repeat(400), "b".repeat(400));
        let e = excerpt(&long, 400);
        assert!(e.chars().count() <= 160, "{}", e.chars().count());
        assert!(e.contains("NEEDLE"), "the match stays in view: {e}");
        assert_eq!(excerpt("x\u{0}y", 0), "x\\u{0}y");
    }
}
