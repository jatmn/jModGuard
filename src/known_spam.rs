//! Exact saved samples using Badwords normalization, plus DNS/path wildcards.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::LazyLock;

pub const MAX_ENTRIES: usize = 1024;
pub const MAX_SAMPLE_BYTES: usize = 4096;
pub const MAX_URL_BYTES: usize = 512;
pub const MAX_NOTE_BYTES: usize = 512;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    #[serde(
        serialize_with = "crate::ids::ser_i64_str",
        deserialize_with = "crate::ids::de_i64"
    )]
    pub id: i64,
    #[serde(
        serialize_with = "crate::ids::ser_i64_str",
        deserialize_with = "crate::ids::de_i64"
    )]
    pub guild_id: i64,
    pub kind: String,
    pub value: String,
    pub note: Option<String>,
}

impl Entry {
    pub fn new(kind: &str, value: &str, note: Option<&str>) -> Result<Self> {
        let value = value.trim();
        let value = match kind {
            "sample" => {
                ensure!(
                    !crate::normalize::normalize_compact(value).is_empty(),
                    "sample is empty"
                );
                ensure!(
                    value.len() <= MAX_SAMPLE_BYTES,
                    "sample exceeds {MAX_SAMPLE_BYTES} bytes"
                );
                value.to_owned()
            }
            "url" => UrlPattern::parse(value)?.canonical(),
            _ => anyhow::bail!("kind must be sample or url"),
        };
        let note = note.map(str::trim).filter(|s| !s.is_empty());
        ensure!(
            note.is_none_or(|s| s.len() <= MAX_NOTE_BYTES && !s.chars().any(char::is_control)),
            "note must be at most {MAX_NOTE_BYTES} bytes without control characters"
        );
        Ok(Self {
            id: 0,
            guild_id: 0,
            kind: kind.into(),
            value,
            note: note.map(str::to_owned),
        })
    }

    pub fn match_key(&self) -> String {
        if self.kind == "sample" {
            crate::normalize::normalize_compact(&self.value)
        } else {
            self.value.clone()
        }
    }
}

#[derive(Debug)]
struct UrlPattern {
    host: String,
    subdomains: bool,
    path: String,
}
impl UrlPattern {
    fn parse(raw: &str) -> Result<Self> {
        ensure!(
            raw.len() <= MAX_URL_BYTES && !raw.is_empty(),
            "URL pattern must be 1–{MAX_URL_BYTES} bytes"
        );
        ensure!(
            raw.is_ascii()
                && !raw.chars().any(|c| c.is_control() || c.is_whitespace())
                && !raw.contains(['?', '#', '@', '\\']),
            "invalid URL pattern"
        );
        let without_scheme = if raw
            .get(..8)
            .is_some_and(|s| s.eq_ignore_ascii_case("https://"))
        {
            &raw[8..]
        } else if raw
            .get(..7)
            .is_some_and(|s| s.eq_ignore_ascii_case("http://"))
        {
            &raw[7..]
        } else {
            raw
        };
        let (host, path) = without_scheme
            .split_once('/')
            .map_or((without_scheme, "/*".to_owned()), |(h, p)| {
                (h, format!("/{p}"))
            });
        let (subdomains, host) = host.strip_prefix("*.").map_or((false, host), |h| (true, h));
        let labels: Vec<_> = host.split('.').collect();
        ensure!(
            host.len() <= 253
                && labels.len() >= 2
                && labels.iter().all(|label| !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
                && labels
                    .last()
                    .is_some_and(|s| s.len() >= 2 && s.chars().all(|c| c.is_ascii_alphabetic())),
            "expected a DNS host; only a leading *. host wildcard is supported"
        );
        ensure!(
            !path.split('/').any(|s| s == "." || s == "..")
                && !path.contains(['<', '>', '"', '\'', '`', '{', '}', '[', ']']),
            "invalid URL path pattern"
        );
        Ok(Self {
            host: host.to_ascii_lowercase(),
            subdomains,
            path,
        })
    }
    fn canonical(&self) -> String {
        format!(
            "{}{}{}",
            if self.subdomains { "*." } else { "" },
            self.host,
            self.path
        )
    }
    fn matches(&self, url: &url::Url) -> bool {
        let Some(host) = url.host_str() else {
            return false;
        };
        let host_match = if self.subdomains {
            host.strip_suffix(&self.host)
                .is_some_and(|prefix| prefix.len() > 1 && prefix.ends_with('.'))
        } else {
            host.eq_ignore_ascii_case(&self.host)
        };
        host_match && path_glob(&self.path, url.path())
    }
}

// Literal path segments with * as the only metacharacter. Never user regexes.
fn path_glob(pattern: &str, path: &str) -> bool {
    let (p, s) = (pattern.as_bytes(), path.as_bytes());
    let (mut pi, mut si, mut star, mut retry) = (0, 0, None, 0);
    while si < s.len() {
        if pi < p.len() && p[pi] == b'*' {
            star = Some(pi);
            pi += 1;
            retry = si;
        } else if pi < p.len() && p[pi] == s[si] {
            pi += 1;
            si += 1;
        } else if let Some(at) = star {
            retry += 1;
            si = retry;
            pi = at + 1;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

// Once a path, query or fragment starts, keep its delimiters inside the span.
// Otherwise a foreign URL's components could become independent bare links.
static URL_TOKENS: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r#"[^\s<>()\[\]{}\"'`/?#]+(?:[/?#][^\s<>]*)?"#)
        .expect("static URL token expression")
});

// A Markdown destination has an explicit closing boundary. Resume extraction
// there so an adjacent link is checked too, without splitting raw URL contents.
fn url_tokens(content: &str) -> impl Iterator<Item = &str> {
    let mut offset = 0;
    let mut pending = None;
    std::iter::from_fn(move || {
        if let Some(token) = pending.take() {
            return Some(token);
        }
        let token = URL_TOKENS.find_at(content, offset)?;
        let mut start;
        let mut end = token.end();
        // Detect visible URLs despite invisible destination padding, even when
        // the markup is not a valid rendered link. Reuse Badwords' format set.
        let is_padding = |c: char| c.is_whitespace() || crate::normalize::is_zero_width(c);
        if content[..token.start()]
            .trim_end_matches(is_padding)
            .ends_with("](")
        {
            // Non-whitespace format characters can be inside the regex token.
            let destination = token.as_str().trim_start_matches(is_padding);
            start = token.end() - destination.len();
            let mut depth = 0;
            let mut escaped = false;
            for (i, byte) in destination.bytes().enumerate() {
                if escaped {
                    escaped = false;
                    continue;
                }
                match byte {
                    b'\\' => escaped = true,
                    b'(' => depth += 1,
                    b')' if depth == 0 => {
                        end = start + i;
                        break;
                    }
                    b')' => depth -= 1,
                    _ => {}
                }
            }
        } else {
            let bare = token
                .as_str()
                .trim_start_matches(crate::normalize::is_zero_width);
            // HTTP(S) parsing also treats backslashes as path separators.
            let head = bare.split(['/', '\\', '?', '#']).next().unwrap_or_default();
            // Invisibles before `@` are a username; keep them for the exclusion.
            start = if head.contains('@') {
                token.start()
            } else {
                token.end() - bare.len()
            };
            // Keep structural userinfo on the complete candidate for exclusion.
            if let Some(i) = head.find(crate::normalize::is_zero_width)
                && !head.contains('@')
            {
                let prefix = &head[..i];
                let candidate = bare[i..].trim_start_matches(crate::normalize::is_zero_width);
                let text = url_token_text(candidate);
                if starts_with_url_scheme(text) {
                    // Keep paired openers belonging to this URL token (#521).
                    // A marker after prose may close that prose instead.
                    start = if starts_with_url_scheme(url_token_text(bare)) {
                        token.end() - bare.len()
                    } else {
                        token.end() - candidate.len()
                    };
                } else if ((!prefix.contains(['.', ':', '\u{3002}', '\u{ff0e}', '\u{ff61}'])
                    && !["%2e", "%e3%80%82", "%ef%bc%8e", "%ef%bd%a1"]
                        .iter()
                        .any(|separator| {
                            prefix
                                .as_bytes()
                                .windows(separator.len())
                                .any(|part| part.eq_ignore_ascii_case(separator.as_bytes()))
                        }))
                    || prefix.chars().all(|c| c == ':'))
                    && text
                        .split(['/', '?', '#'])
                        .next()
                        .is_some_and(|host| host.contains('.'))
                {
                    // Prose and host fragments can look alike. Try the complete
                    // host first so URL parsing retains its normalization; only
                    // then try a new host after glued prose, never a URL path.
                    pending = Some(candidate);
                }
            }
        }
        offset = end;
        Some(&content[start..end])
    })
}

// Discord message formatting markers that can wrap a URL as a pair.
const FORMAT_MARKERS: [&str; 6] = ["**", "__", "~~", "*", "_", "~"];

fn starts_with_url_scheme(text: &str) -> bool {
    ["http://", "https://"].iter().any(|scheme| {
        text.get(..scheme.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme))
    })
}

// Emphasis markers belong to Discord message formatting, not the URL path.
// Remove only paired outer markers so a literal trailing path * stays literal.
fn url_token_text(mut token: &str) -> &str {
    token = token.trim_end_matches(['.', ',', ';', '!', '?', ':']);
    // Keep balanced parentheses in the URL, removing only prose/Markdown closers.
    let opens = token.bytes().filter(|&c| c == b'(').count();
    let closes = token.bytes().filter(|&c| c == b')').count();
    let mut unmatched = closes.saturating_sub(opens);
    while unmatched > 0 && token.ends_with(')') {
        token = token[..token.len() - 1].trim_end_matches(['.', ',', ';', '!', '?', ':']);
        unmatched -= 1;
    }
    while let Some(inner) = FORMAT_MARKERS.iter().find_map(|marker| {
        token
            .strip_prefix(marker)
            .and_then(|inner| inner.strip_suffix(marker))
            .map(|inner| {
                let head = inner
                    .split(['/', '\\', '?', '#'])
                    .next()
                    .unwrap_or_default();
                if head.contains('@') {
                    // Preserve invisible-only usernames for credential exclusion.
                    inner
                } else {
                    // An invisible prefix can hide inside the opener (#521).
                    inner.trim_start_matches(crate::normalize::is_zero_width)
                }
            })
    }) {
        token = inner;
    }
    token.trim_end_matches(['.', ',', ';', '!', '?', ':'])
}

#[derive(Default)]
pub struct CompiledList {
    raw: HashSet<String>,
    normalized: HashSet<String>,
    compact: HashSet<String>,
    urls: Vec<UrlPattern>,
}
impl CompiledList {
    pub fn new(rows: &[Entry]) -> Self {
        let mut out = Self::default();
        for row in rows.iter().take(MAX_ENTRIES * 2) {
            // Restored/legacy invalid values are not enforceable.
            let Ok(entry) = Entry::new(&row.kind, &row.value, row.note.as_deref()) else {
                continue;
            };
            if entry.kind == "sample" {
                let normalized = crate::normalize::normalize_lenient(&entry.value);
                out.raw.insert(entry.value.clone());
                out.compact
                    .insert(crate::normalize::compact_normalized(&normalized));
                out.normalized.insert(normalized);
            } else if let Ok(pattern) = UrlPattern::parse(&entry.value) {
                out.urls.push(pattern);
            }
        }
        out
    }
    pub fn matches(&self, content: &str) -> bool {
        self.matches_forms(
            content,
            &crate::normalize::normalize_lenient(content),
            &crate::normalize::normalize_compact(content),
        )
    }
    pub fn matches_forms(&self, raw: &str, normalized: &str, compact: &str) -> bool {
        self.matches_lazy_forms(raw, || normalized, || compact)
    }
    /// Requests normalized forms only when a saved sample needs them.
    pub fn matches_lazy_forms<'a>(
        &self,
        raw: &str,
        normalized: impl FnOnce() -> &'a str,
        compact: impl FnOnce() -> &'a str,
    ) -> bool {
        if !self.raw.is_empty()
            && (self.raw.contains(raw.trim())
                || self.normalized.contains(normalized().trim())
                || self.compact.contains(compact()))
        {
            return true;
        }
        if self.urls.is_empty() {
            return false;
        }
        url_tokens(raw).any(|token| {
            let token = url_token_text(token);
            // Recognize the scheme before normalization: cleaning must never
            // turn a malformed scheme into an HTTP(S) URL.
            let scheme_len = ["http://", "https://"]
                .iter()
                .find(|scheme| {
                    token
                        .get(..scheme.len())
                        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme))
                })
                .map_or(0, |scheme| scheme.len());
            let cleaned;
            let token = if token.contains(crate::normalize::is_zero_width) {
                // HTTP(S) parsing skips extra slashes/backslashes before the
                // authority. Locate userinfo there, not in the scheme prefix.
                let authority_start =
                    token.len() - token[scheme_len..].trim_start_matches(['/', '\\']).len();
                let authority_end = authority_start
                    + token[authority_start..]
                        .find(['/', '\\', '?', '#'])
                        .unwrap_or(token.len() - authority_start);
                let host_start = token[authority_start..authority_end]
                    .rfind('@')
                    .map_or(authority_start, |i| authority_start + i + 1);
                let host_end = host_start
                    + token[host_start..authority_end]
                        .find(':')
                        .unwrap_or(authority_end - host_start);
                // Removing the entire host would let the HTTP parser promote
                // a later path component into the authority (https:///host).
                if token[host_start..host_end]
                    .chars()
                    .all(crate::normalize::is_zero_width)
                {
                    return false;
                }
                let path_end = authority_end
                    + token[authority_end..]
                        .find(['?', '#'])
                        .unwrap_or(token.len() - authority_end);
                // Only host/path invisibles may be removed. Preserve userinfo,
                // ports, queries and fragments for the existing parser checks.
                cleaned = token
                    .char_indices()
                    .filter(|(i, c)| {
                        !((host_start..host_end).contains(i)
                            || (authority_end..path_end).contains(i))
                            || !crate::normalize::is_zero_width(*c)
                    })
                    .map(|(_, c)| c)
                    .collect::<String>();
                cleaned.as_str()
            } else {
                token
            };
            let parsed = if scheme_len != 0 {
                url::Url::parse(token)
            } else {
                url::Url::parse(&format!("https://{token}"))
            };
            parsed.is_ok_and(|url| {
                matches!(url.scheme(), "http" | "https")
                    && url.username().is_empty()
                    && url.password().is_none()
                    && self.urls.iter().any(|p| p.matches(&url))
            })
        })
    }
}

pub fn action() -> crate::types::ActionDef {
    crate::types::ActionDef {
        at: 1,
        action: "ban".into(),
        duration_minutes: 0,
        delete_days: 0,
        purge_last_hour: true,
        reason: "Known spam message".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const STOCKS: &str = "📈 **Looking for a community focused on stocks and trading?**\n\nJoin our growing community to learn from experienced investors, share market insights, discuss stock ideas, and exchange trading strategies.\nNo spam or aggressive promotion—just practical market discussions.\nWe welcome active investors and value your thoughts and feedback.\n👇 Interested? Join us here:";
    const AI: &str = "I used to work as Full Stack AI developer at several software companies but I’m currently available and working remotely because my last contract ended. Right now I am resting at home. If you have any AI projects or need support, I’d be happy to help, just reach out.";
    fn list(kind: &str, value: &str) -> CompiledList {
        CompiledList::new(&[Entry::new(kind, value, None).unwrap()])
    }
    #[test]
    fn known_spam_samples_match_normalized_whole_messages_only() {
        for sample in [STOCKS, AI] {
            let compiled = list("sample", sample);
            for variant in [
                sample.to_owned(),
                sample.to_uppercase(),
                sample.replace(' ', " \n "),
                sample.replace('e', "3").replace('a', "@"),
                sample.replace('o', "ó").replace('i', "i\u{200b}"),
                sample.chars().filter(|c| !c.is_whitespace()).collect(),
            ] {
                assert!(compiled.matches(&variant), "{variant}");
            }
            assert!(!compiled.matches("I enjoy developing software and trading ideas."));
            assert!(!compiled.matches(&format!("Someone wrote: {sample}")));
            assert!(!compiled.matches(""));
        }
    }

    #[test]
    fn known_spam_urls_match_adjacent_markdown_destinations() {
        let compiled = list("url", "tinyurl.com/*");
        for text in [
            "[a](https://safe.example/x)[b](https://tinyurl.com/a)",
            "[b](https://tinyurl.com/a)[a](https://safe.example/x)",
            "[a](safe.example/x)[b](tinyurl.com/a)",
            "[a](https://safe.example/a(b))[b](https://tinyurl.com/a)",
            "[a](https://safe.example/?q=(other.example/a))[b](https://tinyurl.com/a)",
            r"[a](https://safe.example/a\)b)[b](https://tinyurl.com/a)",
            "[a](https://safe.example/x)[b](https://other.example/y)[c](https://tinyurl.com/a)",
            "[🦀](https://safe.example/🦀)[b](HTTPS://TINYURL.COM/a)",
            "[a](<https://safe.example/x>)[b](<https://tinyurl.com/a>)",
        ] {
            assert!(compiled.matches(text), "{text}");
        }
        let exact = list("url", "tinyurl.com/a(b)");
        for text in [
            "[a](https://safe.example/x)[b](https://tinyurl.com/a(b))",
            "[b](https://tinyurl.com/a(b))[a](https://safe.example/x)",
        ] {
            assert!(exact.matches(text), "{text}");
        }
        assert!(!compiled.matches("[a](https://safe.example/x)[b](https://other.example/y)"));
    }
    #[test]
    fn known_spam_urls_handle_empty_and_blank_line_destinations() {
        let compiled = list("url", "spam.example/*");
        for whitespace in ["", " ", "\t", "\n ", "\r\n", "\n\n", "\r\n\r\n"] {
            let empty = format!("[a]({whitespace})[b](https://safe.example)");
            assert!(!compiled.matches(&empty), "{empty:?}");
            let spam = format!("{empty}[c](https://spam.example)");
            assert!(compiled.matches(&spam), "{spam:?}");
        }
        // A blank line is not a CommonMark link, but a visible blocked URL is
        // still a detection target. It must not hide the next blocked URL either.
        for text in [
            "[a](\n\nhttps://spam.example)",
            "[a](\n\nhttps://safe.example)[b](https://spam.example)",
            "[a](\r\n\r\nhttps://safe.example)[b](https://spam.example)",
        ] {
            assert!(compiled.matches(text), "{text:?}");
        }
    }
    // Explicit fixtures independent of the production padding predicate.
    fn unicode_destination_prefixes() -> impl Iterator<Item = String> {
        [
            "\u{0085}", "\u{00a0}", "\u{1680}", "\u{2000}", "\u{2001}", "\u{2002}", "\u{2003}",
            "\u{2004}", "\u{2005}", "\u{2006}", "\u{2007}", "\u{2008}", "\u{2009}", "\u{200a}",
            "\u{2028}", "\u{2029}", "\u{202f}", "\u{205f}", "\u{3000}", "\u{200b}", "\u{200c}",
            "\u{200d}", "\u{200e}", "\u{200f}", "\u{202a}", "\u{202b}", "\u{202c}", "\u{202d}",
            "\u{202e}", "\u{2060}", "\u{feff}", "\u{00ad}", "\u{034f}", "\u{180e}",
        ]
        .into_iter()
        .flat_map(|padding| {
            [
                padding.to_owned(),
                format!(" \t{padding}\r\n "),
                format!("{padding}\n \u{200b}\t\u{00a0}{padding}"),
            ]
        })
    }
    #[test]
    fn known_spam_urls_match_unicode_destination_padding() {
        let compiled = list("url", "spam.example/*");
        let exact = list("url", "spam.example/a(b)");
        let mut missed = Vec::new();
        for padding in ["", " ", "\n ", "\n", "\t", "\r\n", "\r\n \t"]
            .into_iter()
            .map(str::to_owned)
            .chain(unicode_destination_prefixes())
        {
            for text in [
                format!("[a]({padding}https://spam.example)"),
                format!("[a]({padding}https://spam.example)[b](https://safe.example)"),
                format!("[a](https://safe.example)[b]({padding}https://spam.example)"),
                format!("[a]({padding}https://safe.example)[b](https://spam.example)"),
                format!(
                    "[a](https://safe.example)[b]({padding}https://spam.example)[c](https://safe.example)"
                ),
                format!("[a]({padding}spam.example/a)[b](safe.example/x)"),
                format!(r"[a]({padding}https://safe.example/a\)b)[b](https://spam.example)"),
            ] {
                if !compiled.matches(&text) {
                    missed.push(text);
                }
            }
            let text = format!("[a]({padding}https://spam.example/a(b))[b](https://safe.example)");
            if !exact.matches(&text) {
                missed.push(text);
            }
        }
        assert!(missed.is_empty(), "missed destinations: {missed:?}");
    }
    #[test]
    fn known_spam_urls_preserve_safe_boundaries_with_unicode_padding() {
        let compiled = list("url", "tinyurl.com/*");
        for padding in [" ", "\n ", "\n", "\t", "\r\n \t"]
            .into_iter()
            .map(str::to_owned)
            .chain(unicode_destination_prefixes())
        {
            for destination in [
                "https://safe.example/",
                "https://safe.example/?q=(tinyurl.com/a)",
                "https://safe.example/(tinyurl.com/a)",
                "https://safe.example/#(tinyurl.com/a)",
                "https://safe.example/?u=[tinyurl.com/a]",
                "https://safe.example/?u=\"tinyurl.com/a\"",
                "https://safe.example/?u='tinyurl.com/a'",
                "https://safe.example/?u={tinyurl.com/a}",
                "https://safe.example/tinyurl.com/a",
                "https://safe.example/?u=(https://tinyurl.com/a)",
                "https://safe.example/?q=[b](https://tinyurl.com/a)",
                "safe.example/?q=(tinyurl.com/a)",
            ] {
                let safe = format!("[a]({padding}{destination})[b](https://other.example)");
                assert!(!compiled.matches(&safe), "{safe:?}");
                let spam = format!("{safe}[c]({padding}https://tinyurl.com/a)");
                assert!(compiled.matches(&spam), "{spam:?}");
            }
        }
    }
    #[test]
    fn known_spam_urls_handle_unicode_padding_only_destinations() {
        let compiled = list("url", "spam.example/*");
        for padding in unicode_destination_prefixes() {
            let empty = format!("[a]({padding})[b](https://safe.example)");
            assert!(!compiled.matches(&empty), "{empty:?}");
            for text in [
                format!("{empty}[c](https://spam.example)"),
                format!("{empty}[c]({padding}https://spam.example)[d](https://safe.example)"),
            ] {
                assert!(compiled.matches(&text), "{text:?}");
            }
            // Padding at EOF must also make forward progress.
            assert!(!compiled.matches(&format!("[a]({padding}")));
        }
    }
    #[test]
    fn known_spam_urls_keep_utf8_boundaries_with_unicode_padding() {
        let compiled = list("url", "spam.example/a(b)");
        for padding in unicode_destination_prefixes() {
            for text in [
                format!("é🦀[🦀]({padding}https://spam.example/a(b))[é](https://safe.example/🦀)"),
                format!(
                    "[é]({padding}https://safe.example/🦀)[🦀]({padding}https://spam.example/a(b))"
                ),
            ] {
                assert!(compiled.matches(&text), "{text:?}");
                let tokens: Vec<_> = url_tokens(&text).collect();
                assert!(tokens.contains(&"https://spam.example/a(b)"), "{tokens:?}");
            }
        }
    }
    #[test]
    fn known_spam_bare_urls_match_invisible_prefix_runs() {
        let compiled = list("url", "tinyurl.com/*");
        let mut missed = Vec::new();
        // Reuse the explicit #507 fixtures, including every shared invisible
        // and Unicode whitespace, independently of the production predicate.
        for padding in unicode_destination_prefixes() {
            for prefix in [
                padding.clone(),
                format!("\u{200b}\u{2060}{padding}\u{feff}"),
            ] {
                for before in ["", " ", "word", "(", "!", "é🦀:"] {
                    for url in ["https://tinyurl.com/a", "http://tinyurl.com/a"] {
                        let text = format!("{before}{prefix}{url}");
                        if !compiled.matches(&text) {
                            missed.push(text);
                        }
                    }
                }
            }
        }
        assert!(missed.is_empty(), "missed bare URLs: {missed:?}");
    }
    #[test]
    fn known_spam_bare_urls_distinguish_path_at_from_userinfo() {
        let compiled = list("url", "tinyurl.com/*");
        for padding in ["\u{200e}", "\u{202e}"] {
            for before in ["", "word "] {
                for path in ["\\@someone", "/@someone", "?user=@someone", "#@someone"] {
                    let text = format!("{before}{padding}tinyurl.com{path}");
                    assert!(compiled.matches(&text), "{text:?}");
                }
                let text = format!("{before}{padding}@tinyurl.com\\@someone");
                assert!(!compiled.matches(&text), "{text:?}");
            }
            let text = format!("safe.example\\{padding}tinyurl.com/@someone");
            assert!(!compiled.matches(&text), "{text:?}");
        }
        assert!(compiled.matches("tinyurl.com\\@someone"));
    }
    #[test]
    fn known_spam_bare_urls_reject_invisible_only_usernames() {
        let compiled = list("url", "tinyurl.com/*");
        let mut false_positives = Vec::new();
        for username in [
            "\u{200b}",
            "\u{00ad}",
            "\u{feff}",
            "\u{200b}\u{2060}\u{034f}",
        ] {
            for before in ["", "word ", "word"] {
                for rest in ["@tinyurl.com", "@tinyurl.com/a", ":@tinyurl.com/a"] {
                    let text = format!("{before}{username}{rest}");
                    if compiled.matches(&text) {
                        false_positives.push(text);
                    }
                    for marker in FORMAT_MARKERS {
                        let text = format!("{before}{marker}{username}{rest}{marker}");
                        if compiled.matches(&text) {
                            false_positives.push(text);
                        }
                    }
                }
            }
        }
        assert!(false_positives.is_empty(), "{false_positives:?}");
        // A plain empty username has no userinfo to exclude.
        assert!(compiled.matches("@tinyurl.com/a"));
        assert!(compiled.matches("\u{200b} @tinyurl.com/a"));
        assert!(compiled.matches("\u{200b}https://tinyurl.com/a"));
        for marker in FORMAT_MARKERS {
            assert!(compiled.matches(&format!("{marker}@tinyurl.com/a{marker}")));
        }
    }
    #[test]
    fn known_spam_urls_match_emphasis_wrapped_invisible_prefixes() {
        // Issue #521: an invisible character between the emphasis opener and
        // the URL must not defeat paired-marker stripping, so exact-path rules
        // keep matching emphasized URLs.
        let exact = list("url", "example.com/Promo");
        let schemeless = list("url", "tinyurl.com/a");
        let wildcard = list("url", "tinyurl.com/*");
        // Literal issue examples. The wildcard rules already matched on main;
        // the exact-path rules are the reported failure.
        assert!(wildcard.matches("**\u{200b}https://tinyurl.com/a**"));
        assert!(wildcard.matches("__\u{200b}tinyurl.com/a__"));
        assert!(exact.matches("\u{200b}**https://example.com/Promo**"));
        let mut missed = Vec::new();
        for padding in unicode_destination_prefixes()
            .filter(|padding| !padding.chars().any(char::is_whitespace))
        {
            for marker in ["**", "__", "~~", "*", "_", "~"] {
                for text in [
                    format!("{marker}{padding}https://example.com/Promo{marker}"),
                    format!("{marker}{padding}http://example.com/Promo{marker}"),
                ] {
                    if !exact.matches(&text) {
                        missed.push(text);
                    }
                }
                for text in [
                    format!("{marker}{padding}https://tinyurl.com/a{marker}"),
                    format!("{marker}{padding}tinyurl.com/a{marker}"),
                ] {
                    if !schemeless.matches(&text) {
                        missed.push(text);
                    }
                }
            }
        }
        assert!(missed.is_empty(), "missed emphasized URLs: {missed:?}");
        // Unpaired or mismatched trailing markers stay literal for exact rules.
        for padding in unicode_destination_prefixes()
            .filter(|padding| !padding.chars().any(char::is_whitespace))
        {
            for text in [
                format!("**{padding}https://example.com/Promo*"),
                format!("*{padding}https://example.com/Promo**"),
                format!("__{padding}https://example.com/Promo**"),
            ] {
                assert!(!exact.matches(&text), "{text:?}");
            }
        }
        assert!(!exact.matches("https://example.com/Promo*"));
    }
    #[test]
    fn known_spam_urls_preserve_literal_markers_after_emphasized_prose() {
        let exact = list("url", "example.com/Promo");
        for padding in unicode_destination_prefixes()
            .filter(|padding| !padding.chars().any(char::is_whitespace))
        {
            for marker in FORMAT_MARKERS {
                for scheme in ["http://", "https://"] {
                    let text =
                        format!("{marker}word{marker}{padding}{scheme}example.com/Promo{marker}");
                    assert!(!exact.matches(&text), "{text:?}");
                    let text = format!("{marker}word{marker}{padding}{scheme}example.com/Promo");
                    assert!(exact.matches(&text), "{text:?}");
                }
            }
        }
    }
    #[test]
    fn known_spam_bare_urls_preserve_host_separator_boundaries() {
        let compiled = list("url", "tinyurl.com/*");
        assert!(!compiled.matches("safe.\u{200b}tinyurl.com/a"));
        for separator in [
            "\u{3002}",
            "\u{ff0e}",
            "\u{ff61}",
            "%2e",
            "%2E",
            "%E3%80%82",
            "%EF%BC%8E",
            "%EF%BD%A1",
        ] {
            let text = format!("safe{separator}\u{200b}tinyurl.com/a");
            assert!(!compiled.matches(&text), "{separator:?}: {text:?}");
        }
    }
    #[test]
    fn known_spam_urls_ignore_invisible_characters_inside_scheme_urls() {
        // Explicit fixtures independent of the production zero-width predicate.
        for invisible in [
            '\u{200b}', '\u{200c}', '\u{200d}', '\u{200e}', '\u{200f}', '\u{202a}', '\u{202b}',
            '\u{202c}', '\u{202d}', '\u{202e}', '\u{2060}', '\u{feff}', '\u{00ad}', '\u{034f}',
            '\u{180e}',
        ] {
            let compiled = list("url", "tinyurl.com/*");
            let mut missed = Vec::new();
            for url in [
                format!("https://ti{invisible}nyurl.com/a"),
                format!("http://ti{invisible}nyurl.com/a"),
                format!("https://tinyurl.com{invisible}/a"),
                format!("https://tinyurl.com/a{invisible}"),
            ] {
                if !compiled.matches(&url) {
                    missed.push(url);
                }
            }
            assert!(missed.is_empty(), "missed scheme URLs: {missed:?}");
        }
    }
    #[test]
    fn known_spam_urls_preserve_invisible_credentials_schemes_and_ports() {
        let compiled = list("url", "tinyurl.com/*");
        let mut false_positives = Vec::new();
        for invisible in [
            "\u{200b}",
            "\u{00ad}",
            "\u{feff}",
            "\u{200b}\u{2060}\u{034f}",
        ] {
            for scheme in ["http", "https", "hTtPs"] {
                for url in [
                    format!("{scheme}://{invisible}@tinyurl.com/a"),
                    format!("{scheme}://{invisible}/tinyurl.com/a"),
                    format!("{scheme}://{invisible}/{invisible}@tinyurl.com/a"),
                    format!("{scheme}://:{invisible}@tinyurl.com/a"),
                    format!("{scheme}:///{invisible}@tinyurl.com/a"),
                    format!("{scheme}://\\{invisible}@tinyurl.com/a"),
                    format!("{scheme}://user@{invisible}tinyurl.com/a"),
                    format!("{scheme}://user{invisible}@tinyurl.com/a"),
                    format!("{scheme}://user:pw{invisible}@tinyurl.com/a"),
                    format!("{scheme}://safe.example/{invisible}tinyurl.com/a"),
                    format!("{scheme}://safe.example/?q={invisible}tinyurl.com/a"),
                    format!("{scheme}://safe.{invisible}tinyurl.com/a"),
                    format!("{scheme}://tinyurl.com:{invisible}443/a"),
                    format!("{scheme}://ti{invisible}nyurl.com:4{invisible}43/a"),
                    format!("h{invisible}{}://tinyurl.com/a", &scheme[1..]),
                ] {
                    for text in [url.clone(), format!("[join]({url})")] {
                        if compiled.matches(&text) {
                            false_positives.push(text);
                        }
                    }
                }
            }
        }
        assert!(
            false_positives.is_empty(),
            "false positives: {false_positives:?}"
        );
    }
    #[test]
    fn known_spam_urls_match_next_to_punctuation() {
        let compiled = list("url", "tinyurl.com/*");
        for text in [
            "https://tinyurl.com/a.",
            "https://tinyurl.com/a,",
            "(https://tinyurl.com/a)",
            "[https://tinyurl.com/a]",
            "<https://tinyurl.com/a>",
            "\"https://tinyurl.com/a\"",
            "'https://tinyurl.com/a'",
            "([a](https://safe.example/x)[b](https://tinyurl.com/a)).",
            "[a](https://safe.example/x)[b](https://tinyurl.com/a),",
            "\"[a](https://safe.example/x)[b](https://tinyurl.com/a)\"",
        ] {
            assert!(compiled.matches(text), "{text}");
        }
    }

    #[test]
    fn known_spam_root_only_path_matches_just_the_root() {
        let entry = Entry::new("url", "example.com/", None).unwrap();
        assert_eq!(entry.value, "example.com/");
        let root = list("url", "example.com/");
        for text in ["https://example.com/", "example.com", "http://EXAMPLE.com/"] {
            assert!(root.matches(text), "{text}");
        }
        for text in ["https://example.com/a", "example.com/promo"] {
            assert!(!root.matches(text), "{text}");
        }
    }

    #[test]
    fn known_spam_url_paths_keep_percent_escapes_literal() {
        let entry = Entry::new("url", "example.com/a%20b/*", None).unwrap();
        assert_eq!(entry.value, "example.com/a%20b/*");
        let escaped = list("url", "example.com/a%20b/*");
        assert!(escaped.matches("https://example.com/a%20b/c"));
        assert!(!escaped.matches("https://example.com/a%2520b/c"));
        assert!(!escaped.matches("https://example.com/a%2fb/c"));
    }

    #[test]
    fn known_spam_punycode_patterns_match_unicode_hosts() {
        // Patterns are ASCII. Links are parsed, so an IDN host compares as punycode.
        assert!(Entry::new("url", "b\u{fc}cher.example/*", None).is_err());
        let idn = list("url", "xn--bcher-kva.example/*");
        assert!(idn.matches("https://b\u{fc}cher.example/x"));
        assert!(idn.matches("B\u{dc}CHER.example/x"));
        assert!(idn.matches("https://xn--bcher-kva.example/x"));
        assert!(!idn.matches("https://bucher.example/x"));
    }

    #[test]
    fn known_spam_notes_reject_control_characters() {
        for note in ["bad\u{7}note", "line\nbreak", "tab\tinside", "del\u{7f}"] {
            assert!(Entry::new("sample", AI, Some(note)).is_err(), "{note:?}");
        }
        assert!(Entry::new("sample", AI, Some("caf\u{e9} \u{1f4c8}")).is_ok());
    }

    #[test]
    fn compiled_list_reads_at_most_twice_max_entries_rows() {
        let rows: Vec<Entry> = (0..=MAX_ENTRIES * 2)
            .map(|i| Entry::new("sample", &format!("spam sample {i}"), None).unwrap())
            .collect();
        let compiled = CompiledList::new(&rows);
        assert!(compiled.matches("spam sample 0"));
        assert!(compiled.matches(&format!("spam sample {}", MAX_ENTRIES * 2 - 1)));
        assert!(!compiled.matches(&format!("spam sample {}", MAX_ENTRIES * 2)));
    }
}
