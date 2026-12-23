//! Text as key strokes. The companion (1.7.8) has no event for text, a simulator reads keys through the layout of
//! its language, and what `simctl pbcopy` puts on its pasteboard is not pasted by apps. So: a table per layout.

/// The modifier held, if any, and the HID usage of the key.
pub(crate) type Stroke = (Option<u64>, u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Layout {
    Us,
    /// Spanish outside Spain (read off a simulator set to `es_CO`).
    LatinAmerican,
    /// No table: only what sits in the same place everywhere is typed.
    Other,
}

impl Layout {
    pub fn of(locale: &str) -> Self {
        let (language, region) = locale.split_once('_').unwrap_or((locale, ""));
        match language {
            "en" => Self::Us,
            "es" if !region.starts_with("ES") => Self::LatinAmerican,
            _ => Self::Other,
        }
    }
}

const SHIFT: Option<u64> = Some(0xE1);
const OPTION: Option<u64> = Some(0xE2);
const SPACE: u64 = 0x2C;

/// Letters, digits and the few signs that do not move between layouts.
fn common(c: char) -> Option<Stroke> {
    Some(match c {
        'a'..='z' => (None, 0x04 + u64::from(c as u8 - b'a')),
        'A'..='Z' => (SHIFT, 0x04 + u64::from(c as u8 - b'A')),
        '1'..='9' => (None, 0x1E + u64::from(c as u8 - b'1')),
        '0' => (None, 0x27),
        '!' => (SHIFT, 0x1E),
        '\n' => (None, 0x28),
        '\t' => (None, 0x2B),
        ' ' => (None, SPACE),
        ',' => (None, 0x36),
        '.' => (None, 0x37),
        _ => return None,
    })
}

fn us(c: char) -> Option<Stroke> {
    // Usages 0x2D..=0x38; 0x32 is not on this keyboard.
    const PLAIN: &str = "-=[]\\\0;'`,./";
    const SHIFTED: &str = "_+{}|\0:\"~<>?";
    let at = |set: &str| set.chars().position(|p| p == c && p != '\0').map(|i| 0x2D + i as u64);
    match "!@#$%^&*()".chars().position(|p| p == c) {
        Some(i) => Some((SHIFT, 0x1E + i as u64)),
        None => at(PLAIN).map(|k| (None, k)).or_else(|| at(SHIFTED).map(|k| (SHIFT, k))),
    }
}

fn latin_american(c: char) -> Option<Stroke> {
    Some(match c {
        '"' => (SHIFT, 0x1F),
        '#' => (SHIFT, 0x20),
        '$' => (SHIFT, 0x21),
        '%' => (SHIFT, 0x22),
        '&' => (SHIFT, 0x23),
        '/' => (SHIFT, 0x24),
        '(' => (SHIFT, 0x25),
        ')' => (SHIFT, 0x26),
        '=' => (SHIFT, 0x27),
        '\'' => (None, 0x2D),
        '?' => (SHIFT, 0x2D),
        '¿' => (None, 0x2E),
        '¡' => (SHIFT, 0x2E),
        '+' => (None, 0x30),
        '*' => (SHIFT, 0x30),
        '}' => (None, 0x31),
        ']' => (SHIFT, 0x31),
        'ñ' => (None, 0x33),
        'Ñ' => (SHIFT, 0x33),
        '{' => (None, 0x34),
        '[' => (SHIFT, 0x34),
        '<' => (None, 0x35),
        '>' => (SHIFT, 0x35),
        ';' => (SHIFT, 0x36),
        ':' => (SHIFT, 0x37),
        '-' => (None, 0x38),
        '_' => (SHIFT, 0x38),
        '|' => (None, 0x64),
        '@' => (OPTION, 0x14),
        '\\' => (OPTION, 0x2D),
        _ => return None,
    })
}

/// Characters that take two or more strokes: a dead key, then what it goes on.
fn latin_american_dead(c: char) -> Option<[Stroke; 2]> {
    let acute = (None, 0x2F);
    let on = |dead: Stroke, base: char| common(base).map(|stroke| [dead, stroke]);
    match c {
        'á' => on(acute, 'a'),
        'é' => on(acute, 'e'),
        'í' => on(acute, 'i'),
        'ó' => on(acute, 'o'),
        'ú' => on(acute, 'u'),
        'Á' => on(acute, 'A'),
        'É' => on(acute, 'E'),
        'Í' => on(acute, 'I'),
        'Ó' => on(acute, 'O'),
        'Ú' => on(acute, 'U'),
        'ü' => on((SHIFT, 0x2F), 'u'),
        'Ü' => on((SHIFT, 0x2F), 'U'),
        '~' => on((OPTION, 0x11), ' '),
        '`' => on((OPTION, 0x31), ' '),
        '^' => on((OPTION, 0x34), ' '),
        _ => None,
    }
}

/// The strokes of `text`, or the first character the layout has none for (then nothing is typed).
pub(crate) fn typed(text: &str, layout: Layout) -> Result<Vec<Stroke>, char> {
    let mut strokes = Vec::new();
    for c in text.chars() {
        let one = common(c).or_else(|| match layout {
            Layout::Us => us(c),
            Layout::LatinAmerican => latin_american(c),
            Layout::Other => None,
        });
        match one {
            Some(stroke) => strokes.push(stroke),
            None => match latin_american_dead(c).filter(|_| layout == Layout::LatinAmerican) {
                Some(two) => strokes.extend(two),
                None => return Err(c),
            },
        }
    }
    Ok(strokes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_of_printable_ascii_can_be_typed_on_both_tables() {
        for layout in [Layout::Us, Layout::LatinAmerican] {
            for c in ' '..='~' {
                assert!(typed(&c.to_string(), layout).is_ok(), "{c:?} on {layout:?}");
            }
        }
    }

    #[test]
    fn the_layout_follows_the_locale_and_an_unknown_one_types_only_what_is_common() {
        assert_eq!(Layout::of("es_CO"), Layout::LatinAmerican);
        assert_eq!(Layout::of("es_ES"), Layout::Other);
        assert_eq!(Layout::of("en_US@rg=cozzzz"), Layout::Us);
        assert_eq!(typed("a-b", Layout::Other), Err('-'));
        assert!(typed("Hola, 42!", Layout::Other).is_ok());
    }
}
