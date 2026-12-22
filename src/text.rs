//! Text rules shared by indexing, queries, and checks.

use unicode_normalization::UnicodeNormalization;

pub fn nfc(s: &str) -> String {
    s.nfc().collect()
}

/// Matches the whole of `s`. Only `*` is special: it matches any text, including `/`.
pub fn pattern_match(pattern: &str, s: &str) -> bool {
    let (pattern, s) = (pattern.as_bytes(), s.as_bytes());
    let (mut p, mut i) = (0, 0);
    // Retrying only the latest `*` is enough, which keeps the time at O(pattern * text).
    let mut last_star = None;
    while i < s.len() {
        if pattern.get(p) == Some(&b'*') {
            p += 1;
            last_star = Some((p, i));
        } else if pattern.get(p) == Some(&s[i]) {
            p += 1;
            i += 1;
        } else if let Some((after_star, star_end)) = last_star {
            p = after_star;
            i = star_end + 1;
            last_star = Some((after_star, i));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&byte| byte == b'*')
}

/// Converts a pattern so that SQLite `GLOB` gives the same result as [`pattern_match`].
pub fn pattern_to_glob(pattern: &str) -> String {
    // A `]` outside a bracket expression is already literal in GLOB.
    pattern.replace('[', "[[]").replace('?', "[?]")
}

/// Checks one name or tag level. `s` must be NFC.
pub fn is_kebab(s: &str) -> bool {
    s.split('-')
        .all(|word| !word.is_empty() && word.chars().all(is_kebab_char))
}

fn is_kebab_char(c: char) -> bool {
    c.is_ascii_digit() || (c.is_alphabetic() && c.to_lowercase().eq([c]))
}

/// The name that a wikilink target or a note name in a query refers to, in the form of
/// the `file.key` column. `None` when `raw` names no file, such as `#heading` or a URL.
pub fn link_key(raw: &str) -> Option<String> {
    let target = before_any(raw, &['#']).trim();
    if target.contains("://") {
        return None;
    }
    // In a table, `[[a\|b]]` leaves a backslash at the end of the target.
    let target = target.strip_suffix('\\').unwrap_or(target).trim_end();
    let name = target.rsplit('/').next().unwrap_or(target);
    let name = name.strip_suffix(".md").unwrap_or(name);
    (!name.is_empty()).then(|| nfc(name))
}

/// Resolves a Markdown link target to an NFC path relative to the vault root. `None` when
/// the target is a URL, is outside the vault, is hidden, or names no file.
pub fn join_link(src_path: &str, target: &str) -> Option<String> {
    if has_url_scheme(target) || target.starts_with("//") {
        return None;
    }
    let target = before_any(target, &['#', '?']);
    if target.is_empty() {
        return None;
    }

    let mut components: Vec<&str> = Vec::new();
    if !target.starts_with('/') {
        components.extend(src_path.split('/'));
        components.pop();
    }
    // Decoding comes before splitting, so an encoded `..` or `/` cannot escape the vault.
    let decoded = percent_decode(target);
    for component in decoded.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                components.pop()?;
            }
            name => components.push(name),
        }
    }
    if components.is_empty() || components.iter().any(|name| name.starts_with('.')) {
        return None;
    }
    Some(nfc(&components.join("/")))
}

fn before_any<'a>(s: &'a str, delimiters: &[char]) -> &'a str {
    s.find(delimiters).map_or(s, |end| &s[..end])
}

fn has_url_scheme(target: &str) -> bool {
    target.split_once(':').is_some_and(|(scheme, _)| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    })
}

/// Keeps a `%` that does not start a valid escape. Bytes that are not UTF-8 become U+FFFD,
/// so the link is still reported as broken.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let hex = |at: usize| bytes.get(at).and_then(|&b| char::from(b).to_digit(16));
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let (Some(high), Some(low)) = (hex(i + 1), hex(i + 2))
        {
            decoded.push((high * 16 + low) as u8);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::*;

    const NFD_GA: &str = "\u{1100}\u{1161}";

    #[test]
    fn nfc_composes_hangul() {
        assert_eq!(nfc(NFD_GA), "가");
        assert_eq!(nfc("가"), "가");
    }

    #[test]
    fn pattern_match_treats_only_star_as_special() {
        for (pattern, s, expected) in [
            ("", "", true),
            ("", "a", false),
            ("*", "", true),
            ("a", "a", true),
            ("a", "A", false),
            ("a", "ab", false),
            ("a*", "a", true),
            ("para/*", "para/areas/a.md", true),
            ("*.md", "a.md.txt", false),
            ("*ab", "aab", true),
            ("a**b", "a/x/b", true),
            ("*a*b*", "xxbxa", false),
            ("a?c", "abc", false),
            ("a?c", "a?c", true),
            ("[a]", "a", false),
            ("[a]", "[a]", true),
            ("a%_\\", "a%_\\", true),
            ("a_", "ab", false),
            ("가*다", "가나다", true),
            ("가*다", "가나", false),
        ] {
            assert_eq!(pattern_match(pattern, s), expected, "{pattern:?} on {s:?}");
        }
    }

    #[test]
    fn pattern_match_with_many_stars_is_fast() {
        let pattern = "a*".repeat(200) + "b";
        assert!(!pattern_match(&pattern, &"a".repeat(5_000)));
    }

    #[test]
    fn glob_agrees_with_pattern_match() {
        let conn = Connection::open_in_memory().unwrap();
        let mut glob = conn.prepare("SELECT ?1 GLOB ?2").unwrap();

        let mut words = vec![String::new()];
        let mut previous = words.clone();
        for _ in 0..3 {
            previous = previous
                .iter()
                .flat_map(|word| {
                    ["*", "?", "[", "]", "^", "-", "a", "가"].map(|c| format!("{word}{c}"))
                })
                .collect();
            words.extend_from_slice(&previous);
        }
        for pattern in &words {
            let converted = pattern_to_glob(pattern);
            for s in &words {
                let matched: bool = glob.query_row([s, &converted], |row| row.get(0)).unwrap();
                assert_eq!(matched, pattern_match(pattern, s), "{pattern:?} on {s:?}");
            }
        }
    }

    #[test]
    fn kebab_accepts_lowercase_digits_and_hangul() {
        for s in ["a", "2026", "vpc-peering-2", "인덱싱-성능", "é"] {
            assert!(is_kebab(s), "{s:?}");
        }
    }

    #[test]
    fn kebab_rejects_other_forms() {
        for s in [
            "", "-", "-a", "a-", "a--b", "A", "aB", "a_b", "a b", "a.b", "a/b", "É",
        ] {
            assert!(!is_kebab(s), "{s:?}");
        }
    }

    #[test]
    fn link_key_keeps_only_the_file_name() {
        for (raw, expected) in [
            ("x", "x"),
            ("x.md", "x"),
            ("dir/sub/x.md", "x"),
            (" x ", "x"),
            ("x#heading", "x"),
            ("x #heading", "x"),
            ("x#^block", "x"),
            ("x#see http://a", "x"),
            ("x\\", "x"),
            ("x \\", "x"),
            ("image.png", "image.png"),
            (NFD_GA, "가"),
        ] {
            assert_eq!(link_key(raw).as_deref(), Some(expected), "{raw:?}");
        }
    }

    #[test]
    fn link_key_ignores_targets_without_a_file() {
        for raw in ["", "  ", "#heading", "dir/", ".md", "https://example.com/a"] {
            assert_eq!(link_key(raw), None, "{raw:?}");
        }
    }

    #[test]
    fn join_link_resolves_inside_the_vault() {
        for (src, target, expected) in [
            ("a.md", "b.md", "b.md"),
            ("dir/a.md", "b.md", "dir/b.md"),
            ("dir/a.md", "./sub//b.md", "dir/sub/b.md"),
            ("dir/a.md", "../b.md", "b.md"),
            ("dir/a.md", "/b.md", "b.md"),
            ("dir/a.md", "b.md#h?x", "dir/b.md"),
            ("dir/a.md", "b.md?x#h", "dir/b.md"),
            ("dir/a.md", "my%20note.md", "dir/my note.md"),
            ("dir/a.md", "%2E%2E%2Fb.md", "b.md"),
            ("dir/a.md", "%2Fb.md", "dir/b.md"),
            ("dir/a.md", "what%3F%23.md", "dir/what?#.md"),
            ("dir/a.md", "a%3Ab.md", "dir/a:b.md"),
            ("dir/a.md", "100%.md", "dir/100%.md"),
            ("dir/a.md", "%zz%4.md", "dir/%zz%4.md"),
            ("dir/a.md", "%EA%B0%80.md", "dir/가.md"),
            ("dir/a.md", "%252E%252E/b.md", "dir/%2E%2E/b.md"),
            ("dir/a.md", "%FF.md", "dir/\u{fffd}.md"),
        ] {
            assert_eq!(
                join_link(src, target).as_deref(),
                Some(expected),
                "{target:?} from {src:?}"
            );
        }
        let nfd_source = format!("{NFD_GA}/a.md");
        let nfd_target = format!("{NFD_GA}.md");
        assert_eq!(
            join_link(&nfd_source, &nfd_target).as_deref(),
            Some("가/가.md")
        );
    }

    #[test]
    fn join_link_ignores_targets_outside_the_vault() {
        for target in [
            "",
            "#heading",
            "?query",
            "/",
            "..",
            "../../b.md",
            "../../dir/b.md",
            "/../b.md",
            "%2e%2e/%2E%2E/b.md",
            "..%2F..%2Fb.md",
            "%2F..%2F..%2Fb.md",
            "https://example.com/b.md",
            "mailto:a@example.com",
            "//example.com/b.md",
            ".git/config",
            "%2Egit/config",
            "sub/.hidden.md",
        ] {
            assert_eq!(join_link("dir/a.md", target), None, "{target:?}");
        }
    }
}
