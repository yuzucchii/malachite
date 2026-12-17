//! Unified diffs (imara-diff, histogram algorithm).

use imara_diff::intern::InternedInput;
use imara_diff::{Algorithm, UnifiedDiffBuilder};

/// Inputs larger than this are not diffed line by line.
pub const MAX_DIFF_INPUT: usize = 4 << 20;
/// Diff text is truncated beyond this many bytes.
pub const MAX_DIFF_OUTPUT: usize = 256 << 10;

/// Heuristic: NUL byte in the first 8 KiB, or not UTF-8.
pub fn is_binary(data: &[u8]) -> bool {
    data[..data.len().min(8192)].contains(&0) || std::str::from_utf8(data).is_err()
}

/// A git-style unified diff of `path` from `old` to `new` (`None` = absent).
pub fn unified_diff(path: &str, old: Option<&[u8]>, new: Option<&[u8]>) -> String {
    let a_name = if old.is_some() { format!("a/{path}") } else { "/dev/null".to_string() };
    let b_name = if new.is_some() { format!("b/{path}") } else { "/dev/null".to_string() };
    let o = old.unwrap_or(&[]);
    let n = new.unwrap_or(&[]);
    if is_binary(o) || is_binary(n) {
        return format!("Binary files {a_name} and {b_name} differ\n");
    }
    if o.len() > MAX_DIFF_INPUT || n.len() > MAX_DIFF_INPUT {
        return format!("--- {a_name}\n+++ {b_name}\n(file too large to diff: {} -> {} bytes)\n", o.len(), n.len());
    }
    let os = std::str::from_utf8(o).unwrap_or("");
    let ns = std::str::from_utf8(n).unwrap_or("");
    let input = InternedInput::new(os, ns);
    let body = imara_diff::diff(Algorithm::Histogram, &input, UnifiedDiffBuilder::new(&input));
    let mut out = format!("--- {a_name}\n+++ {b_name}\n");
    if body.is_empty() {
        if o != n {
            out.push_str("(only line endings / trailing newline changed)\n");
        }
    } else if body.len() > MAX_DIFF_OUTPUT {
        let mut cut = MAX_DIFF_OUTPUT;
        while !body.is_char_boundary(cut) {
            cut -= 1;
        }
        out.push_str(&body[..cut]);
        out.push_str("\n… diff truncated …\n");
    } else {
        out.push_str(&body);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simple() {
        let d = unified_diff("f.txt", Some(b"a\nb\nc\n"), Some(b"a\nB\nc\n"));
        assert!(d.starts_with("--- a/f.txt\n+++ b/f.txt\n@@ -1,3 +1,3 @@\n"), "{d}");
        assert!(d.contains("-b\n+B\n"));
        let d = unified_diff("new", None, Some(b"x\n"));
        assert!(d.contains("--- /dev/null") && d.contains("+x"));
        assert!(unified_diff("bin", Some(b"\0\x01"), Some(b"\0\x02")).starts_with("Binary"));
    }
}
