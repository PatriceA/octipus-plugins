//! Text toolkit: local text analysis and whitespace cleanup (runtime `wasm`).
//! Text is processed in memory: no network, host API, store or files.

use icu_properties::props::{EnumeratedProperty, GeneralCategory};
use icu_segmenter::options::WordBreakInvariantOptions;
use icu_segmenter::{GraphemeClusterSegmenter, WordSegmenter};
use octipus_plugin_sdk::{Host, ToolError, serve};
use serde_json::{Map, Value, json};

/// UTF-16 code units, as the tool schemas' `maxLength` counts.
const MAX_TEXT: usize = 100_000;

fn text_argument<'a>(
    args: &'a Value,
    allowed: &[&str],
) -> Result<(&'a Map<String, Value>, &'a str), ToolError> {
    let map = args
        .as_object()
        .ok_or_else(|| ToolError::new("Arguments must be an object."))?;
    if map.keys().any(|k| !allowed.contains(&k.as_str())) {
        return Err(ToolError::new("Unknown argument."));
    }
    let text = map
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError::new("text must be a string."))?;
    if text.encode_utf16().count() > MAX_TEXT {
        return Err(ToolError::new(format!(
            "text must contain at most {MAX_TEXT} UTF-16 code units."
        )));
    }
    Ok((map, text))
}

/// CRLF and CR as LF.
fn unix_lines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// A letter or decimal digit: what makes a segment a word. (The segmenter's
/// own word type misses words that end in a combining mark.)
fn in_a_word(c: char) -> bool {
    c.is_alphabetic() || GeneralCategory::for_char(c) == GeneralCategory::DecimalNumber
}

fn analyze_text(args: &Value) -> Result<Value, ToolError> {
    let (_, text) = text_argument(args, &["text"])?;
    // Dictionary segmentation finds words in Chinese, Japanese, Thai, … too.
    let segmenter = WordSegmenter::new_dictionary(WordBreakInvariantOptions::default());
    let ends: Vec<usize> = segmenter.segment_str(text).collect();
    let words = ends
        .windows(2)
        .filter(|w| text[w[0]..w[1]].contains(in_a_word))
        .count();
    // The boundaries include the start of the text.
    let characters = GraphemeClusterSegmenter::new()
        .segment_str(text)
        .count()
        .saturating_sub(1);
    let lines = if text.is_empty() {
        0
    } else {
        unix_lines(text).split('\n').count()
    };
    Ok(json!({
        "words": words,
        "characters": characters,
        "lines": lines,
        // 200 words a minute.
        "readingTimeSeconds": (words * 60).div_ceil(200),
    }))
}

fn normalize_whitespace(args: &Value) -> Result<Value, ToolError> {
    let (map, text) = text_argument(args, &["text", "collapseBlankLines"])?;
    let collapse = match map.get("collapseBlankLines") {
        None => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(ToolError::new("collapseBlankLines must be true or false.")),
    };
    // Trailing spaces and tabs go at every line end, the Unicode line and
    // paragraph separators included.
    let mut cleaned = String::with_capacity(text.len());
    for line in unix_lines(text).split_inclusive(['\n', '\u{2028}', '\u{2029}']) {
        let body = line.trim_end_matches(['\n', '\u{2028}', '\u{2029}']);
        cleaned.push_str(body.trim_end_matches([' ', '\t']));
        cleaned.push_str(&line[body.len()..]);
    }
    let mut out = String::with_capacity(cleaned.len());
    let mut run = 0;
    for c in cleaned.trim_matches('\n').chars() {
        run = if c == '\n' { run + 1 } else { 0 };
        if run <= 2 || !collapse {
            out.push(c);
        }
    }
    let changed = out != text;
    Ok(json!({ "text": out, "changed": changed }))
}

fn handle(tool: &str, args: &Value, _host: Option<&Host>) -> Result<Value, ToolError> {
    match tool {
        "analyze_text" => analyze_text(args),
        "normalize_whitespace" => normalize_whitespace(args),
        _ => Err(ToolError::new("Unknown tool.")),
    }
}

fn tools() -> Value {
    serde_json::from_str(include_str!("tools.json")).expect("tools.json is valid JSON")
}

fn main() {
    serve("text-toolkit", env!("CARGO_PKG_VERSION"), &tools(), handle);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn analyze(text: &str) -> Value {
        analyze_text(&json!({ "text": text })).unwrap()
    }

    #[test]
    fn analysis_counts_unicode_characters_and_mixed_line_endings() {
        assert_eq!(
            analyze(""),
            json!({ "words": 0, "characters": 0, "lines": 0, "readingTimeSeconds": 0 })
        );
        assert_eq!(analyze("👨‍👩‍👧‍👦")["characters"], 1);
        assert_eq!(analyze("e\u{301}")["characters"], 1);
        assert_eq!(
            analyze("Hello world.\r\nMeet Octipus.\n"),
            json!({ "words": 4, "characters": 27, "lines": 3, "readingTimeSeconds": 2 })
        );
        assert_eq!(analyze("私は学生です。")["words"], 4);
        assert_eq!(analyze("cafe\u{301} नमस्ते, ½ — 🇫🇷 ٣")["words"], 3);
    }

    #[test]
    fn reading_time_is_an_estimate_at_200_words_a_minute() {
        assert_eq!(analyze(&["word"; 200].join(" "))["readingTimeSeconds"], 60);
    }

    #[test]
    fn cleanup_preserves_indentation_and_paragraph_boundaries() {
        for (args, text, changed) in [
            (
                json!({ "text": "\r\n  First  \r\n\r\n\r\n\tSecond\t\r\n" }),
                "  First\n\n\tSecond",
                true,
            ),
            (json!({ "text": "  unchanged" }), "  unchanged", false),
            (
                json!({ "text": "a\n\n\nb", "collapseBlankLines": false }),
                "a\n\n\nb",
                false,
            ),
            (json!({ "text": " \t\r\n" }), "", true),
            (json!({ "text": "a \u{2028}b" }), "a\u{2028}b", true),
        ] {
            assert_eq!(
                normalize_whitespace(&args).unwrap(),
                json!({ "text": text, "changed": changed })
            );
        }
    }

    #[test]
    fn invalid_inputs_fail_without_echoing_user_content() {
        for tool in ["analyze_text", "normalize_whitespace"] {
            for args in [
                json!(null),
                json!([]),
                json!({}),
                json!({ "text": 4 }),
                json!({ "text": "private-canary", "unexpected": true }),
                json!({ "text": "x".repeat(MAX_TEXT + 1) }),
            ] {
                let e = handle(tool, &args, None).unwrap_err();
                assert!(!e.message.contains("private-canary"));
            }
        }
        let e = normalize_whitespace(&json!({ "text": "a", "collapseBlankLines": "yes" }));
        assert!(e.unwrap_err().message.contains("true or false"));
        assert!(handle("constructor", &json!({}), None).is_err());
    }

    #[test]
    fn lists_exactly_the_declared_tools() {
        let manifest: Value = serde_json::from_str(include_str!("../octipus-plugin.json")).unwrap();
        let tools = tools();
        let listed: Vec<_> = tools
            .as_array()
            .unwrap()
            .iter()
            .map(|t| &t["name"])
            .collect();
        let declared: Vec<_> = manifest["tools"].as_object().unwrap().keys().collect();
        assert_eq!(listed, declared);
        assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
    }
}
