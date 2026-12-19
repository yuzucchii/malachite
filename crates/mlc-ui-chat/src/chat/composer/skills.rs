//! `/skill:command` completion in the composer (package U2, docs/specs/skills.md section 15.3).
//!
//! The commands of the room agent's loaded skills come from the store (`StoreState::skill_commands_for`, derived
//! from the shelf, so a `SkillsChanged` event is all it takes to refresh them). Typing `/pdf:ex`, `/extract` or
//! `/pdftx` lists `/pdf-tools:extract`, ranked by [`rank`]. Accepting inserts `/skill:command ` (a trailing space
//! when the command takes arguments or the line goes on). The line is then an ordinary message: the daemon expands it
//! for the agent (`post_human`), nothing special happens client-side. `slash::parse` stays unaware of `/skill:cmd`,
//! so `/agent` and `/schedule` keep working.

use mlc_protocol::SkillCommandInfo;
use mlc_ui_kit::fuzzy_match;

/// Most rows the popover lists.
pub const MAX_SKILL_SUGGESTIONS: usize = 12;

/// One suggestion: the command, and which characters of `/skill:command` matched (for highlighting).
#[derive(Clone, Debug, PartialEq)]
pub struct SkillSuggestion {
    pub info: SkillCommandInfo,
    /// Char positions in [`SkillSuggestion::label`] (`skill:command`, no leading slash).
    pub positions: Vec<usize>,
}

impl SkillSuggestion {
    /// `skill:command`.
    pub fn label(&self) -> String { format!("{}:{}", self.info.skill, self.info.command) }
}

/// The first token of a line that starts with `/` (leading whitespace allowed), as `(start of the slash, end of
/// the token, token without the slash)`. `None` when the line does not start with `/`, spans several lines, or
/// `cursor` is past the first token (the arguments are being typed).
pub fn slash_token(text: &str, cursor: usize) -> Option<(usize, usize, &str)> {
    if text.contains('\n') {
        return None;
    }
    let start = text.len() - text.trim_start().len();
    let rest = &text[start..];
    let word = rest.strip_prefix('/')?;
    let end = start + 1 + word.find(char::is_whitespace).unwrap_or(word.len());
    // The caret must sit inside the token or at its end.
    if cursor < start + 1 || cursor > end {
        return None;
    }
    Some((start, end, &text[start + 1..end]))
}

/// Rank `items` for `query` (what follows the slash). Order of preference:
/// 1. `skill:command` equals the query, 2. it starts with it, 3. the command part starts with it (`/extract` finds
/// `pdf-tools:extract`), 4. a fuzzy match, best score first. Ties keep the input order (skill, then command).
/// An empty query lists everything in order. At most [`MAX_SKILL_SUGGESTIONS`].
pub fn rank(items: &[SkillCommandInfo], query: &str) -> Vec<SkillSuggestion> {
    let q = query.trim().to_lowercase();
    let mut scored: Vec<(i64, usize, SkillSuggestion)> = Vec::new();
    for (ix, info) in items.iter().enumerate() {
        let label = format!("{}:{}", info.skill, info.command);
        let lower = label.to_lowercase();
        let (score, positions) = if q.is_empty() {
            (0, Vec::new())
        } else if lower == q {
            (1_000_000, (0..label.chars().count()).collect())
        } else if lower.starts_with(&q) {
            (900_000, (0..q.chars().count()).collect())
        } else if info.command.to_lowercase().starts_with(&q) {
            let from = info.skill.chars().count() + 1;
            (800_000, (from..from + q.chars().count()).collect())
        } else if let Some(m) = fuzzy_match(&q, &label) {
            (m.score, m.positions)
        } else {
            continue;
        };
        scored.push((score, ix, SkillSuggestion { info: info.clone(), positions }));
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored.into_iter().take(MAX_SKILL_SUGGESTIONS).map(|(_, _, s)| s).collect()
}

/// Whether accepting `info` leaves the caret after a space (the command takes arguments).
pub fn takes_args(info: &SkillCommandInfo) -> bool { info.args_hint.as_deref().is_some_and(|h| !h.trim().is_empty()) }

/// What accepting a suggestion inserts for the token `start..end`: `/skill:command` (the composer adds the space).
pub fn completion(info: &SkillCommandInfo) -> String { info.slash() }

/// Is the token already the whole command (so Enter sends instead of completing again)? A command that takes
/// arguments always completes (it adds the space the arguments need).
pub fn typed_in_full(info: &SkillCommandInfo, token: &str) -> bool { !takes_args(info) && token.eq_ignore_ascii_case(&format!("{}:{}", info.skill, info.command)) }

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(skill: &str, command: &str, hint: Option<&str>) -> SkillCommandInfo {
        SkillCommandInfo { skill: skill.into(), command: command.into(), description: format!("{command} things"), args_hint: hint.map(Into::into), kind: "script".into() }
    }

    fn shelf() -> Vec<SkillCommandInfo> {
        vec![
            cmd("docs-tools", "extract", Some("<file>")),
            cmd("docs-tools", "ref-style-guide", None),
            cmd("pdf-tools", "extract", Some("<file> [--fast]")),
            cmd("pdf-tools", "merge", None),
            cmd("web-scrape", "fetch", None),
        ]
    }

    fn labels(v: &[SkillSuggestion]) -> Vec<String> { v.iter().map(|s| s.label()).collect() }

    #[test]
    fn empty_query_lists_everything_in_order() {
        let r = rank(&shelf(), "");
        assert_eq!(labels(&r), vec!["docs-tools:extract", "docs-tools:ref-style-guide", "pdf-tools:extract", "pdf-tools:merge", "web-scrape:fetch"]);
        assert!(r.iter().all(|s| s.positions.is_empty()));
    }

    #[test]
    fn prefix_beats_command_prefix_beats_fuzzy() {
        let r = rank(&shelf(), "pdf");
        assert_eq!(labels(&r)[..2], ["pdf-tools:extract", "pdf-tools:merge"], "skill-name prefix first");
        let r = rank(&shelf(), "extract");
        assert_eq!(labels(&r), vec!["docs-tools:extract", "pdf-tools:extract"], "the command name alone finds it, in shelf order");
        assert_eq!(r[0].positions, (11..18).collect::<Vec<_>>(), "highlights the command part");
        let r = rank(&shelf(), "pdftmer");
        assert_eq!(labels(&r), vec!["pdf-tools:merge"], "fuzzy across the colon");
    }

    #[test]
    fn exact_and_colon_queries() {
        let r = rank(&shelf(), "pdf-tools:extract");
        assert_eq!(labels(&r)[0], "pdf-tools:extract");
        let r = rank(&shelf(), "pdf-tools:");
        assert_eq!(labels(&r), vec!["pdf-tools:extract", "pdf-tools:merge"]);
        let r = rank(&shelf(), "PDF-TOOLS:MER");
        assert_eq!(labels(&r), vec!["pdf-tools:merge"], "case does not matter");
    }

    #[test]
    fn no_match_and_cap() {
        assert!(rank(&shelf(), "zzz").is_empty());
        assert!(rank(&[], "x").is_empty());
        let many: Vec<_> = (0..40).map(|i| cmd("s", &format!("c{i}"), None)).collect();
        assert_eq!(rank(&many, "").len(), MAX_SKILL_SUGGESTIONS);
    }

    #[test]
    fn slash_tokens() {
        assert_eq!(slash_token("/pdf:ex", 7), Some((0, 7, "pdf:ex")));
        assert_eq!(slash_token("  /pdf", 6), Some((2, 6, "pdf")));
        assert_eq!(slash_token("/pdf:extract a.pdf", 18), None, "the caret is in the arguments");
        assert_eq!(slash_token("/pdf:extract a.pdf", 5), Some((0, 12, "pdf:extract")), "caret inside the token");
        assert_eq!(slash_token("hello /pdf", 10), None, "only a line-start slash");
        assert_eq!(slash_token("/a\n/b", 2), None, "one line only");
        assert_eq!(slash_token("/", 1), Some((0, 1, "")));
        assert_eq!(slash_token("/pdf", 0), None, "caret before the slash");
    }

    #[test]
    fn completion_rules() {
        let with = cmd("pdf-tools", "extract", Some("<file>"));
        let without = cmd("pdf-tools", "merge", None);
        assert_eq!(completion(&with), "/pdf-tools:extract");
        assert!(takes_args(&with) && !takes_args(&without));
        assert!(!takes_args(&cmd("a", "b", Some("  "))));
        assert!(!typed_in_full(&with, "pdf-tools:extract"), "it needs its space and arguments first");
        assert!(typed_in_full(&without, "pdf-tools:merge"));
        assert!(typed_in_full(&without, "PDF-tools:Merge"));
        assert!(!typed_in_full(&without, "pdf-tools:merg"));
    }
}
