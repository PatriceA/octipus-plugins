//! Text a listing shows: no bidi controls and nothing invisible (L5); a
//! lookalike mix of scripts is a warning for the reviewer.

use regex::Regex;
use std::sync::LazyLock;

/// Bidi controls (Trojan Source), zero-width and other format characters, controls, private use, line separators.
static HIDDEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{Cf}\p{Cc}\p{Co}\p{Zl}\p{Zp}\x{115F}\x{1160}\x{3164}\x{FFA0}\x{034F}\x{180E}\x{FE00}-\x{FE0F}\x{E0100}-\x{E01EF}]").unwrap());
/// Any space but the ASCII one.
static ODD_SPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^\S ]|\p{Zs}").unwrap());
static WORD_SPLIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\s\p{P}\p{S}]+").unwrap());
static LATIN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{Script=Latin}").unwrap());
static LOOKALIKE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{Script=Cyrillic}\p{Script=Greek}\p{Script=Armenian}\p{Script=Cherokee}]").unwrap());

fn u(ch: char) -> String {
    format!("U+{:04X}", ch as u32)
}

/// Why `s` cannot be shown as a title, summary or name, or None.
pub fn display_text_problem(s: Option<&str>) -> Option<String> {
    let Some(s) = s else { return Some("not a string".into()) };
    let mut buf = [0u8; 4];
    for ch in s.chars() {
        if ch == ' ' {
            continue;
        }
        let c: &str = ch.encode_utf8(&mut buf);
        if HIDDEN.is_match(c) {
            return Some(format!("contains an invisible or bidi control character {}", u(ch)));
        }
        if ODD_SPACE.is_match(c) {
            return Some(format!("contains a space other than U+0020 ({})", u(ch)));
        }
    }
    None
}

/// A word mixing Latin with Cyrillic, Greek or another lookalike script, as a
/// lookalike name is made: guidance for the reviewer, not a refusal.
pub fn display_text_warning(s: Option<&str>) -> Option<String> {
    let s = s?;
    for word in WORD_SPLIT.split(s) {
        if LATIN.is_match(word) && LOOKALIKE.is_match(word) {
            return Some(format!(
                "the word \"{word}\" mixes Latin with Cyrillic, Greek or another lookalike script: check it is not imitating another name"
            ));
        }
    }
    None
}

/// The README and CHANGELOG caps (bytes), in check and in publish (L5).
pub const README_BYTES: u64 = 64 * 1024;
pub const CHANGELOG_BYTES: u64 = 32 * 1024;
pub const LISTING_BYTES: u64 = 16 * 1024;
pub const MANIFEST_BYTES: u64 = 256 * 1024;
