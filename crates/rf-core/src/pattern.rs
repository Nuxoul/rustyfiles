//! Filename selection pattern compiler (wildcards `*.png;*.jpg`, `?`, and `regex:...`).

use regex::{Regex, RegexBuilder};

/// Compiled filename matcher for DOpus-style "Select by Pattern".
pub struct PatternMatcher {
    re: Regex,
}

impl PatternMatcher {
    /// Compiles a user-entered pattern string.
    ///
    /// - Prefix `regex:` (case-insensitive) compiles the remainder as a case-insensitive regex.
    /// - Otherwise `;`-separated glob patterns (`*` and `?`) are compiled case-insensitively.
    pub fn compile(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("empty".into());
        }
        let pattern = if let Some(rest) = trimmed.strip_prefix("regex:").or_else(|| trimmed.strip_prefix("REGEX:")) {
            if rest.is_empty() {
                return Err("empty".into());
            }
            rest.to_string()
        } else {
            let parts: Vec<String> = trimmed
                .split(';')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(glob_to_regex)
                .collect();
            if parts.is_empty() {
                return Err("empty".into());
            }
            format!("^(?:{})$", parts.join("|"))
        };
        let re = RegexBuilder::new(&pattern)
            .case_insensitive(true)
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self { re })
    }

    pub fn is_match(&self, name: &str) -> bool {
        self.re.is_match(name)
    }
}

fn glob_to_regex(glob: &str) -> String {
    let mut out = String::with_capacity(glob.len() * 2);
    for ch in glob.chars() {
        match ch {
            '*' => out.push_str(".*"),
            '?' => out.push('.'),
            other => {
                if regex_syntax_special(other) {
                    out.push('\\');
                }
                out.push(other);
            }
        }
    }
    out
}

fn regex_syntax_special(c: char) -> bool {
    matches!(c, '.' | '+' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$' | '\\')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_single_and_multi_semicolon() {
        let m = PatternMatcher::compile("*.png; *.jpg; report_??.pdf").unwrap();
        assert!(m.is_match("photo.PNG"));
        assert!(m.is_match("banner.jpg"));
        assert!(m.is_match("report_01.pdf"));
        assert!(!m.is_match("report_100.pdf"));
        assert!(!m.is_match("notes.txt"));
    }

    #[test]
    fn regex_prefix_and_invalid_regex() {
        let m = PatternMatcher::compile(r"regex:^IMG_\d{4}\.jpe?g$").unwrap();
        assert!(m.is_match("img_2026.jpg"));
        assert!(m.is_match("IMG_0001.jpeg"));
        assert!(!m.is_match("IMG_12.jpg"));
        assert!(PatternMatcher::compile("regex:[unclosed").is_err());
        assert!(PatternMatcher::compile("   ").is_err());
    }
}
