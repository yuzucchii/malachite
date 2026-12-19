//! HTML to readable text. **Owner: package S2 (`safe-fetch`).**
//!
//! Drops `script`, `style`, `noscript`, `svg`, `iframe`, comments and hidden elements; keeps headings, paragraphs,
//! lists, links (as `text (url)`), code and tables as plain lines; collapses whitespace; decodes entities.
//! Never panics on malformed input.

/// The page's title, if it has one.
pub fn title(_html: &str) -> Option<String> { None }

/// Readable text of `html`.
pub fn to_text(html: &str) -> String { html.to_string() }
