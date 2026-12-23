//! Text rules shared by the profile and the report.

use serde_json::Value;

/// Whether a JSON value counts as given (JavaScript truthiness).
pub fn given(v: &Value) -> bool {
    match v {
        Value::Null | Value::Bool(false) => false,
        Value::String(s) => !s.is_empty(),
        Value::Number(n) => n.as_f64() != Some(0.0),
        _ => true,
    }
}

/// A value inside a message: text as it is, anything else as JSON.
pub fn shown(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), str::to_owned)
}

/// The strings of a JSON list; empty when it is none.
pub fn strings(v: &Value) -> Vec<&str> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

pub fn items(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

/// Length in UTF-16 code units, as the page counts.
pub fn units(s: &str) -> usize {
    s.encode_utf16().count()
}

/// The first `max` UTF-16 code units, never half a character.
pub fn cut(s: &str, max: usize) -> &str {
    let mut n = 0;
    let end = s.char_indices().find_map(|(i, c)| {
        n += c.len_utf16();
        (n > max).then_some(i)
    });
    end.map_or(s, |i| &s[..i])
}

fn percent(s: &str, kept: &[u8]) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || kept.contains(&b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `encodeURIComponent`.
pub fn uri_component(s: &str) -> String {
    percent(s, b"-_.!~*'()")
}

/// One value of an `application/x-www-form-urlencoded` query.
pub fn query_value(s: &str) -> String {
    percent(s, b"*-._ ").replace(' ', "+")
}

/// Distinct `PROJECT-NUMBER` keys of `projects` in `text`, in order of appearance.
pub fn extract_keys(projects: &[&str], text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut keys: Vec<String> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let inside = i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        let end = if inside {
            None
        } else {
            projects.iter().find_map(|p| {
                let digits = bytes[i..].strip_prefix(p.as_bytes())?.strip_prefix(b"-")?;
                let n = digits.iter().take_while(|b| b.is_ascii_digit()).count();
                ((1..=9).contains(&n) && digits[0] != b'0').then_some(i + p.len() + 1 + n)
            })
        };
        if let Some(end) = end {
            let key = &text[i..end];
            if !keys.iter().any(|k| k == key) {
                keys.push(key.to_owned());
            }
            i = end;
        } else {
            i += 1;
        }
    }
    keys
}

/// Whether `glob` (`*` and `?` within a segment, `**` across) matches the whole path.
pub fn glob_matches(glob: &str, path: &str) -> bool {
    let path: Vec<char> = path.chars().collect();
    // reach[i]: the glob so far matches the first i characters.
    let mut reach = vec![false; path.len() + 1];
    reach[0] = true;
    let mut rest = glob;
    while let Some(c) = rest.chars().next() {
        let mut next = vec![false; reach.len()];
        if let Some(after) = rest.strip_prefix("**") {
            // `**/` also matches no folder at all.
            let folder = after.strip_prefix('/');
            let mut any = false;
            for i in 0..reach.len() {
                let after_slash = i > 0 && path[i - 1] == '/';
                next[i] = reach[i] || (any && (folder.is_none() || after_slash));
                any |= reach[i];
            }
            rest = folder.unwrap_or(after);
        } else {
            for i in 0..reach.len() {
                next[i] = match (c, i) {
                    ('*', 0) => reach[0],
                    ('*', _) => reach[i] || (next[i - 1] && path[i - 1] != '/'),
                    (_, 0) => false,
                    ('?', _) => reach[i - 1] && path[i - 1] != '/',
                    _ => reach[i - 1] && path[i - 1] == c,
                };
            }
            rest = &rest[c.len_utf8()..];
        }
        reach = next;
    }
    reach[path.len()]
}

/// The version label a tracker uses for `version` of `product`.
pub fn version_label(format: &str, product: &str, version: &str) -> String {
    format
        .replace("{product}", product)
        .replace("{version}", version)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        assert_eq!(
            extract_keys(
                &["ABC", "AB"],
                "ABC-1 xABC-2 AB-3,ABC-1 ABC-012 ABC-1234567890 é ABC-4_ABC-5"
            ),
            ["ABC-1", "AB-3", "ABC-4"]
        );
        assert!(extract_keys(&[], "ABC-1").is_empty());
    }

    #[test]
    fn globs() {
        for (glob, path, matches) in [
            ("**/pom.xml", "a/b/pom.xml", true),
            ("**/pom.xml", "pom.xml", true),
            ("**/pom.xml", "a/xpom.xml", false),
            ("package.json", "sub/package.json", false),
            ("*.json", "package.json", true),
            ("*.json", "a/package.json", false),
            ("a/**", "a/b/c", true),
            ("a/**", "ab", false),
            ("a?c", "abc", true),
            ("a?c", "a/c", false),
            ("a.c", "abc", false),
            ("**", "", true),
        ] {
            assert_eq!(glob_matches(glob, path), matches, "{glob} {path}");
        }
    }

    #[test]
    fn encoding_and_cutting() {
        assert_eq!(
            uri_component("a b&\"é\"{k}(*)"),
            "a%20b%26%22%C3%A9%22%7Bk%7D(*)"
        );
        assert_eq!(query_value("a b/c*~"), "a+b%2Fc*%7E");
        assert_eq!(cut("ab😀c", 3), "ab");
        assert_eq!(cut("ab😀c", 4), "ab😀");
    }
}
