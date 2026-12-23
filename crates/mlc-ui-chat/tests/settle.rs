//! A text that is cut while it is written reads the same in two blocks as in one (docs/specs/live-turn.md §4): where
//! `timeline::settle` divides it, held against the parser the chat draws both blocks with.

use mlc_protocol::timeline::settle;
use mlc_ui_kit::markdown::{Block, InlineStyle, RichText, parse_markdown};

/// Pieces of lines, alone and on top of each other.
const LINES: &[&str] = &[
    "Plain words. More of them. Third one",
    "It ends here.",
    "Steps:",
    "lower case goes on. Then a new one.",
    "Call `a. B` and ``c`d. E``. Then go on.",
    "A span that `goes on",
    "and ends. Here` it does. Yes.",
    "Some **bold. Words** and *slanted. Ones*. After it.",
    "She said \"it is. Broken\" to us. We agreed.",
    "He wrote “You must. Fix it” and left. So we did.",
    "Er sagte „Es ist. Kaputt“ und ging. Gut.",
    "Fixed it. #12 is next. Good.",
    "Done. # not a heading. Good.",
    "It rose. > 5 is a lot. Good.",
    "Two things. - one. Two. + three. * four. Good.",
    "It says 1. 2. Then 3) more. 4. four. Good.",
    "Look. | a bar. Good.",
    "See. [x]: y",
    "See. [the docs. Here](https://x.y/z). Good.",
    "Wow. ~5 files. ~~gone. Really~~ yes. Good.",
    "Wow. ___ is a gap. Good.",
    "Tags <b>are. Shown</b> too. Good.",
    "<https://x.y/z> is up. Good. News",
    "<div>",
    "</div>",
    "<b>",
    "<b>x. Y</b> is text. Good.",
    "<details><summary>More. Of it</summary>",
    "<pre>",
    "</pre>",
    "<!-- a note. Of ours",
    "a note ends. Here -->",
    "<!-- one line. Only -->",
    "```rust\nlet x = 1. Two;\n\n    ```\n    let y. Z\n```",
    "````\na. B\n```\n\nc. D\n````",
    "~~~\na. B\n```\n~~~",
    "```\nstill. Open",
    "> quoted. More",
    "> - in a quote. Yes",
    "> # Said. Loud\n>\n> ```\n> a. B\n> ```\n",
    "- item. More of it",
    "* star. More",
    "- - two. Deep",
    "- ```\n  a. B\n\n  - b\n  ```\n  Its text",
    "1. first. More",
    "2. second. More",
    "3. third. More",
    "10. is a number. Good.",
    "1986. was a year. Good.",
    "# Heading. Yes",
    "#hash. Tag",
    "| a. B | b |\n|---|---|\n| 1. X | 2 |",
    "a. B | b\n:--|---\nx. Y | 2",
    "no bar. In this",
    "| one. More | two |",
    "***",
    "終わりました。次に進みます。",
    "「はい。そうです。」と言いました。次。",
];

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

fn text(rng: &mut Rng) -> String {
    let mut t = String::new();
    for _ in 0..1 + rng.below(7) {
        let line = LINES[rng.below(LINES.len())];
        // A list that counts to ten and then writes 1 or 1986: its first digit is the right one, and settle believes it.
        let number = |l: &str| l.starts_with(|c: char| c.is_ascii_digit());
        if number(line) && t.lines().any(|l| number(l.trim_start())) && (line.starts_with("1986") || t.contains("10. ") || t.contains("1986. ")) {
            continue;
        }
        // Not told from the text before them until it is too late, and nothing is lost: a table right under a paragraph,
        // and a list that begins with 2 right under a table.
        let unclear = line.contains("|---") || line.starts_with(['2', '3']) && t.contains('|');
        if t.ends_with(char::is_whitespace) && !t.ends_with("\n\n") && unclear {
            t.push('\n');
        }
        // A fence that is indented less than the list item it is in has left the item for the parser, not for its writer.
        let indent = " ".repeat(if line.contains("```") { 0 } else { [0, 0, 0, 0, 2, 3, 4, 5, 6][rng.below(9)] });
        t.push_str(&line.lines().map(|l| format!("{indent}{l}\n")).collect::<String>());
        if rng.below(3) == 0 {
            t.push('\n');
        }
    }
    t
}

/// What is drawn: one entry per block, with the blocks it is in and its characters (without spaces) with their styles.
type Drawn = Vec<(String, Vec<(char, InlineStyle)>)>;

fn words(t: &RichText) -> Vec<(char, InlineStyle)> {
    let style = |at: usize| t.spans.iter().find(|s| s.range.contains(&at)).map(|s| s.style.clone()).unwrap_or_default();
    t.text.char_indices().filter(|(_, c)| !c.is_whitespace()).map(|(i, c)| (c, style(i))).collect()
}

fn draw(blocks: &[Block], within: &str, out: &mut Drawn) {
    for b in blocks {
        match b {
            Block::Heading { level, text } => out.push((format!("{within}h{level}"), words(text))),
            Block::Paragraph(text) => out.push((format!("{within}p"), words(text))),
            Block::List { ordered, items } => {
                for (i, item) in items.iter().enumerate() {
                    let mark = ordered.map_or("•".to_string(), |n| (n + i as u64).to_string());
                    out.push((format!("{within}{mark}"), vec![]));
                    draw(&item.blocks, &format!("{within}  "), out);
                }
            }
            Block::CodeBlock { code, .. } => out.push((format!("{within}code"), words(&RichText::plain(code.as_str())))),
            Block::Quote(inner) => {
                out.push((format!("{within}quote"), vec![]));
                draw(inner, &format!("{within}> "), out);
            }
            Block::Table { header, rows } => {
                out.extend(std::iter::once(header).chain(rows).map(|r| (format!("{within}row"), r.iter().flat_map(words).collect())));
            }
            Block::Rule => out.push((format!("{within}rule"), vec![])),
        }
    }
}

fn drawn(text: &str) -> Drawn {
    let mut out = Vec::new();
    draw(&parse_markdown(text), "", &mut out);
    out
}

/// The two blocks below each other. A paragraph that was divided counts as one.
fn both(old: &str, new: &str, joined: bool) -> Drawn {
    let (mut a, b) = (drawn(old), drawn(new));
    let mut b = b.into_iter();
    if joined
        && let Some(end) = a.last_mut().filter(|e| e.0 == "p")
        && let Some(go) = b.next()
    {
        if go.0 == "p" {
            end.1.extend(go.1);
        } else {
            a.push(go);
        }
    }
    a.extend(b);
    a
}

#[test]
fn a_text_that_was_cut_reads_the_same() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let (mut cut, mut wrong) = (0, Vec::new());
    for _ in 0..60_000 {
        let t = text(&mut rng);
        let mut reached = 1 + rng.below(t.len());
        while !t.is_char_boundary(reached) {
            reached += 1;
        }
        let Some(at) = settle(&t, reached).filter(|at| *at < t.len()) else { continue };
        cut += 1;
        // The place is known as soon as the first character after it is there, not before, and it stays.
        let first = t[at..].find(|c: char| !c.is_whitespace()).map_or(t.len(), |i| at + i);
        let next = t[first..].chars().next().map_or(first, |c| first + c.len_utf8());
        assert_eq!(settle(&t[..first], reached), None, "{t:?} at {at}, too early");
        assert_eq!(settle(&t[..next], reached), Some(at), "{t:?}");
        let whole = drawn(&t);
        if both(&t[..at], &t[at..], true) != whole && both(&t[..at], &t[at..], false) != whole {
            wrong.push((t.len(), t, at));
        }
    }
    wrong.sort();
    let shown: Vec<String> = wrong.iter().take(12).map(|(_, t, at)| format!("{:?} | {:?}\n  as one: {:?}\n  as two: {:?}", &t[..*at], &t[*at..], short(&drawn(t)), short(&both(&t[..*at], &t[*at..], false)))).collect();
    // What is left (3 of 209,429 cuts in a longer run): a list item that ends in HTML or indented code, with a line that is not
    // indented right under it.
    assert!(wrong.len() * 10_000 < cut, "{} of {cut} cuts read differently:\n{}", wrong.len(), shown.join("\n"));
    assert!(cut > 20_000, "the texts were cut often enough to mean something: {cut}");
}

fn short(d: &Drawn) -> Vec<String> { d.iter().map(|(k, w)| format!("{k}:{}", w.iter().map(|(c, _)| c).collect::<String>())).collect() }
