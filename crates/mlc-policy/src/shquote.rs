//! The one quoting function for every command line the policy builds from separate words.

/// Single-quote `s` for `bash`: nothing inside is expanded (`$()`, backticks, `!`, globs, newlines are inert).
pub fn sh_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

/// `words` quoted and joined by single spaces.
pub fn sh_join<S: AsRef<str>>(words: &[S]) -> String {
    words.iter().map(|w| sh_quote(w.as_ref())).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_is_inert() {
        assert_eq!(sh_quote("a b"), "'a b'");
        assert_eq!(sh_quote("it's"), "'it'\\''s'");
        assert_eq!(sh_quote(""), "''");
        let out = std::process::Command::new("/bin/bash")
            .arg("-c")
            .arg(format!("printf %s {}", sh_quote("$(echo pwn)`id`;\n'\"\\!*")))
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "$(echo pwn)`id`;\n'\"\\!*");
    }
}
