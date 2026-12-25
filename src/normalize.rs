//! Text normalization for bypass-resistant badword matching.
//!
//! Pipeline: unicode NFD -> lowercase -> strip zero-width/format chars ->
//! leetspeak substitution -> optional repeated-character collapse.

use unicode_normalization::UnicodeNormalization;

/// Characters commonly used to visually substitute letters.
/// Applied after lowercase, so only lowercase targets are needed.
fn leetspeak(c: char) -> Option<char> {
    Some(match c {
        '0' => 'o',
        '1' => 'i',
        '3' => 'e',
        '4' => 'a',
        '5' => 's',
        '7' => 't',
        '8' => 'b',
        '9' => 'g',
        '2' => 'z',
        '6' => 'g',
        '@' => 'a',
        '$' => 's',
        '!' => 'i',
        '|' => 'l',
        '€' => 'e',
        '£' => 'e',
        '¢' => 'c',
        '+' => 't',
        _ => return None,
    })
}

pub(crate) fn is_zero_width(c: char) -> bool {
    matches!(
        c,
        '\u{200B}'
            | '\u{200C}'
            | '\u{200D}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'
            | '\u{202B}'
            | '\u{202C}'
            | '\u{202D}'
            | '\u{202E}'
            | '\u{2060}'
            | '\u{FEFF}'
            | '\u{00AD}'
            | '\u{034F}'
            | '\u{180E}'
    )
}

/// Nonspacing combining marks (Mn category ranges): after NFD decomposition
/// these are the accent codepoints, e.g. é -> e + U+0301.
fn is_combining_mark(c: char) -> bool {
    matches!(c, '\u{0300}'..='\u{036F}'
        | '\u{1AB0}'..='\u{1AFF}'
        | '\u{1DC0}'..='\u{1DFF}'
        | '\u{20D0}'..='\u{20FF}')
}

/// Normalizes text for matching:
/// - lowercased, NFD normalized (so composed accented chars decompose)
/// - zero-width characters and combining marks removed
/// - leetspeak digits/symbols substituted
/// - repeated characters collapsed when `collapse_repeats` is true
pub fn normalize_text(input: &str, collapse_repeats: bool) -> String {
    normalized::<false>(input, collapse_repeats)
}

fn normalized<const COMPACT: bool>(input: &str, collapse_repeats: bool) -> String {
    if input.is_ascii() {
        let mut out = String::with_capacity(input.len());
        let mut prev: Option<u8> = None;
        for b in input.bytes() {
            if COMPACT && matches!(b, b' ' | b'\t'..=b'\r') {
                continue;
            }
            let b = match b.to_ascii_lowercase() {
                b'0' => b'o',
                b'1' | b'!' => b'i',
                b'2' => b'z',
                b'3' => b'e',
                b'4' | b'@' => b'a',
                b'5' | b'$' => b's',
                b'6' | b'9' => b'g',
                b'7' | b'+' => b't',
                b'8' => b'b',
                b'|' => b'l',
                other => other,
            };
            if collapse_repeats && prev == Some(b) {
                continue;
            }
            prev = Some(b);
            out.push(b as char);
        }
        return out;
    }
    let mut out = String::with_capacity(input.len());
    let mut prev: Option<char> = None;
    for c in input.nfd().flat_map(|c| c.to_lowercase()) {
        if is_zero_width(c) || is_combining_mark(c) || (COMPACT && c.is_whitespace()) {
            continue;
        }
        let c = leetspeak(c).unwrap_or(c);
        if collapse_repeats && prev == Some(c) {
            continue;
        }
        prev = Some(c);
        out.push(c);
    }
    out
}

/// Normalized without letter-by-letter dedup (safer default: only collapse
/// when the admin explicitly enables it per pattern is not supported, so we
/// collapse nothing by default — see `matches_badword`).
pub fn normalize_lenient(input: &str) -> String {
    normalize_text(input, false)
}

/// Fully compacted form: leetspeak + all whitespace removed, so spaced-out
/// bypass attempts like "s c a m" match `scam`.
pub fn normalize_compact(input: &str) -> String {
    normalized::<true>(input, false)
}

/// Removes whitespace from an already lenient-normalized string.
pub fn compact_normalized(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for c in input.chars() {
        if !c.is_whitespace() {
            out.push(c);
        }
    }
    out
}

/// Checks a message against a compiled pattern, testing the raw text, the
/// normalized form, and the compacted (space-stripped) form.
pub fn matches_badword(raw: &str, normalized: &str, pattern: &regex::Regex) -> bool {
    pattern.is_match(raw)
        || pattern.is_match(normalized)
        || pattern.is_match(&normalize_compact(raw))
}

// ---------------------------------------------------------------------------
// Untrusted / WebUI regex input (ReDoS / resource guards)
// ---------------------------------------------------------------------------

/// Max length of a user-supplied regex pattern (WebUI tester + badword add).
pub const USER_REGEX_MAX_PATTERN_BYTES: usize = 512;
/// Max length of sample text for the live regex tester.
pub const USER_REGEX_MAX_SAMPLE_BYTES: usize = 4096;
/// Approximate compiled NFA size cap (bytes) for user patterns.
const USER_REGEX_SIZE_LIMIT: usize = 100_000;
/// AST nesting depth cap for user patterns.
const USER_REGEX_NEST_LIMIT: u32 = 50;

/// Bounded process-local cache of compiled user regexes. `regex::Regex` wraps
/// an `Arc`, so identical patterns across guilds share one NFA/DFA allocation.
const COMPILED_REGEX_CACHE_MAX: usize = 512;

struct CompiledRegexCache {
    entries: std::collections::HashMap<String, regex::Regex>,
    order: std::collections::VecDeque<String>,
}

impl CompiledRegexCache {
    fn new() -> Self {
        Self {
            entries: std::collections::HashMap::new(),
            order: std::collections::VecDeque::new(),
        }
    }

    fn get(&self, pattern: &str) -> Option<regex::Regex> {
        self.entries.get(pattern).cloned()
    }

    fn insert(&mut self, pattern: String, compiled: regex::Regex) {
        if self.entries.contains_key(&pattern) {
            return;
        }
        while self.entries.len() >= COMPILED_REGEX_CACHE_MAX {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.order.push_back(pattern.clone());
        self.entries.insert(pattern, compiled);
    }
}

static COMPILED_REGEX_CACHE: std::sync::LazyLock<parking_lot::Mutex<CompiledRegexCache>> =
    std::sync::LazyLock::new(|| parking_lot::Mutex::new(CompiledRegexCache::new()));

/// Compiles a user-supplied regex with length + compile-size limits.
///
/// The `regex` crate matches in linear time, but untrusted patterns can still
/// exhaust memory/CPU at compile time (counted repetitions, deep nesting).
/// Call this for WebUI tester and before persisting badword patterns.
pub fn compile_user_regex(pattern: &str) -> Result<regex::Regex, String> {
    if pattern.is_empty() {
        return Err("pattern is empty".into());
    }
    if pattern.len() > USER_REGEX_MAX_PATTERN_BYTES {
        return Err(format!(
            "pattern too long (max {USER_REGEX_MAX_PATTERN_BYTES} bytes)"
        ));
    }
    if let Some(cached) = COMPILED_REGEX_CACHE.lock().get(pattern) {
        return Ok(cached);
    }
    let compiled = regex::RegexBuilder::new(pattern)
        .size_limit(USER_REGEX_SIZE_LIMIT)
        .dfa_size_limit(USER_REGEX_SIZE_LIMIT)
        .nest_limit(USER_REGEX_NEST_LIMIT)
        .build()
        .map_err(|e| format!("invalid regex: {e}"))?;
    COMPILED_REGEX_CACHE
        .lock()
        .insert(pattern.to_owned(), compiled.clone());
    Ok(compiled)
}

fn literal_badword_pattern_raw(word: &str) -> Result<String, String> {
    let word = word.trim().to_lowercase();
    if word.is_empty() || word.len() > 200 {
        return Err("each word or phrase must be 1–200 bytes".into());
    }
    let normalized = normalize_compact(&word);
    if normalized.is_empty() {
        return Err("word or phrase is empty after normalization".into());
    }
    static WORD_CHARACTER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"\w").expect("constant word-character regex")
    });
    let boundary = |c: char| {
        if WORD_CHARACTER.is_match(&c.to_string()) {
            r"\b"
        } else {
            ""
        }
    };
    let bounded = |text: &str, body: String| -> Result<String, String> {
        let (Some(first), Some(last)) = (text.chars().next(), text.chars().last()) else {
            return Err("word or phrase must not be empty".into());
        };
        Ok(format!("{}{}{}", boundary(first), body, boundary(last)))
    };
    let raw = bounded(&word, format!("(?P<jmg_word>{})", regex::escape(&word)))?;
    // Optional spaces preserve word boundaries even in a spaced-out message
    // surrounded by other words, where compacting the whole message loses them.
    let spaced = normalized
        .chars()
        .map(|c| regex::escape(&c.to_string()))
        .collect::<Vec<_>>()
        .join(r"\s*");
    Ok(format!("(?i:{raw}|{})", bounded(&normalized, spaced)?))
}

/// Compile ordinary entries into the existing regex store. Named capture preserves
/// the display text without adding a second list or rewriting legacy patterns.
pub fn literal_badword_pattern(word: &str) -> Result<String, String> {
    let pattern = literal_badword_pattern_raw(word)?;
    compile_user_regex(&pattern)?;
    Ok(pattern)
}

/// Recognize only our canonical encoding. Other stored regexes retain their
/// exact text and semantics, including any unrelated named captures.
pub fn badword_literal(pattern: &str) -> Option<String> {
    let (_, encoded) = pattern.split_once("(?P<jmg_word>")?;
    let mut chars = encoded.chars();
    let mut word = String::new();
    while let Some(c) = chars.next() {
        match c {
            '\\' => word.push(chars.next()?),
            ')' => break,
            _ => word.push(c),
        }
    }
    (literal_badword_pattern_raw(&word).ok()?.as_str() == pattern).then_some(word)
}

/// Bound and validate a whole paste before any mutation. Empty separators are
/// ignored and duplicate canonical literals in the same paste are collapsed.
pub fn badword_patterns(input: &str) -> Result<Vec<String>, String> {
    if input.len() > USER_REGEX_MAX_SAMPLE_BYTES {
        return Err("word list too long (max 4096 bytes)".into());
    }
    let words: Vec<_> = input
        .split([',', '\n', '\r'])
        .map(str::trim)
        .filter(|w| !w.is_empty())
        .collect();
    if words.is_empty() || words.len() > 32 {
        return Err("enter 1–32 words or phrases separated by commas or newlines".into());
    }
    let mut patterns = Vec::new();
    for word in words {
        let pattern = literal_badword_pattern(word)?;
        if !patterns.contains(&pattern) {
            patterns.push(pattern);
        }
    }
    Ok(patterns)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_badword_tries_the_spaced_normalized_form() {
        // Only the lenient form matches: the raw text keeps its digits and the
        // compact form loses the space the pattern needs.
        let re = regex::Regex::new(r"free nitro").unwrap();
        let raw = "FR33 N1TR0";
        assert!(!re.is_match(raw));
        assert!(!re.is_match(&normalize_compact(raw)));
        assert!(matches_badword(raw, &normalize_lenient(raw), &re));
    }

    #[test]
    fn leetspeak_ground_truth_for_every_substitution() {
        // ASCII digits and symbols, through both the ASCII and Unicode paths.
        let ascii = "0123456789@$!|+";
        assert_eq!(normalize_lenient(ascii), "oizeasgtbgasilt");
        assert_eq!(
            normalize_lenient(&format!("\u{200b}{ascii}")),
            "oizeasgtbgasilt"
        );
        // Currency signs only exist on the Unicode path.
        assert_eq!(normalize_lenient("\u{20ac}\u{a3}\u{a2}"), "eec");
        assert_eq!(
            normalize_lenient("fr\u{20ac}\u{20ac} \u{a2}oin"),
            "free coin"
        );
    }

    #[test]
    fn combining_marks_outside_the_basic_block_are_stripped() {
        // U+1AB0 (extended), U+1DC0 (supplement) and U+20D0 (for symbols)
        // ranges, plus the basic U+0300 block.
        for mark in [
            '\u{0301}', '\u{1AB0}', '\u{1AFF}', '\u{1DC0}', '\u{1DFF}', '\u{20D0}', '\u{20FF}',
        ] {
            assert_eq!(
                normalize_lenient(&format!("sc{mark}am")),
                "scam",
                "U+{:04X}",
                u32::from(mark)
            );
        }
        // The codepoint just past the U+1AFF and U+20FF ranges is kept.
        // (Past U+1DFF, NFD splits U+1E00 into A + U+0325, a basic-block
        // mark, so it cannot probe that boundary.)
        for kept in ['\u{1B00}', '\u{2100}'] {
            assert_eq!(
                normalize_lenient(&format!("a{kept}")),
                format!("a{kept}"),
                "U+{:04X}",
                u32::from(kept)
            );
        }
    }

    #[test]
    fn compile_user_regex_enforces_project_size_limit() {
        let pattern = r"\w{4}";
        regex::Regex::new(pattern).expect("pattern fits the default size limit");
        let err = compile_user_regex(pattern).unwrap_err();
        assert!(err.contains("size limit"), "unexpected: {err}");
    }

    #[test]
    fn compile_user_regex_enforces_project_nesting_limit() {
        let pattern = format!("{}a{}", "(".repeat(60), ")".repeat(60));
        regex::Regex::new(&pattern).expect("pattern fits the default nesting limit");
        let err = compile_user_regex(&pattern).unwrap_err();
        assert!(err.contains("nested"), "unexpected: {err}");
    }
}
