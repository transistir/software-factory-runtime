//! Path patterns for protected paths: `**` matches any number of segments, `*` any
//! run of characters inside one segment, and every other character itself.

/// Whether `path` (relative, `/`-separated) matches `pattern`.
pub fn matches(pattern: &str, path: &str) -> bool {
    let pattern: Vec<&str> = pattern.split('/').collect();
    let path: Vec<&str> = path.split('/').collect();
    segments(&pattern, &path)
}

fn segments(pattern: &[&str], path: &[&str]) -> bool {
    match pattern.split_first() {
        None => path.is_empty(),
        Some((&"**", rest)) => (0..=path.len()).any(|skip| segments(rest, &path[skip..])),
        Some((first, rest)) => path.split_first().is_some_and(|(seg, tail)| {
            segment(first.as_bytes(), seg.as_bytes()) && segments(rest, tail)
        }),
    }
}

fn segment(pattern: &[u8], text: &[u8]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some((b'*', rest)) => (0..=text.len()).any(|skip| segment(rest, &text[skip..])),
        Some((c, rest)) => text
            .split_first()
            .is_some_and(|(t, tail)| t == c && segment(rest, tail)),
    }
}

#[cfg(test)]
mod tests {
    use super::matches;

    #[test]
    fn protected_path_patterns() {
        assert!(matches(".github/**", ".github/workflows/ci.yml"));
        assert!(matches(".github/**", ".github"));
        assert!(matches("apps/app/eas.json", "apps/app/eas.json"));
        assert!(matches("src/*.ts", "src/a.ts"));
        assert!(!matches("src/*.ts", "src/x/a.ts"));
        assert!(matches("**/vercel.json", "apps/web/vercel.json"));
        assert!(!matches(".github/**", "docs/.github.md"));
        assert!(!matches("apps/app/eas.json", "apps/app/eas.json.bak"));
    }
}
