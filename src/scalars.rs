//! Shared Unicode scalar prefixes.
//!
//! [`clip`] is the one prefix used by display clipping, including the
//! short-string exit.

/// How many Unicode scalars `text` has relative to the requested limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScalarFit {
    /// Fewer than the limit. The prefix is the whole text.
    Under,
    /// Exactly the limit. The prefix is the whole text.
    Exact,
    /// More than the limit. The prefix is the first `limit` scalars.
    Over,
}

/// Longest prefix of `text` with at most `limit` Unicode scalars.
pub fn clip(text: &str, limit: usize) -> (&str, ScalarFit) {
    if limit == 0 {
        return (
            "",
            if text.is_empty() {
                ScalarFit::Exact
            } else {
                ScalarFit::Over
            },
        );
    }
    // A scalar is at least one byte, so a shorter byte length is under the limit.
    if text.len() < limit {
        return (text, ScalarFit::Under);
    }
    if text.len() == limit && text.is_ascii() {
        return (text, ScalarFit::Exact);
    }
    // `Chars::nth` is the #1229 excerpt path: it skips ASCII in bulk, and
    // `char_indices` decodes every scalar up to the limit.
    let mut chars = text.chars();
    if chars.nth(limit - 1).is_none() {
        return (text, ScalarFit::Under);
    }
    let rest = chars.as_str();
    if rest.is_empty() {
        (text, ScalarFit::Exact)
    } else {
        (&text[..text.len() - rest.len()], ScalarFit::Over)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oracle(text: &str, limit: usize) -> (String, ScalarFit) {
        let chars: Vec<char> = text.chars().collect();
        let fit = match chars.len().cmp(&limit) {
            std::cmp::Ordering::Less => ScalarFit::Under,
            std::cmp::Ordering::Equal => ScalarFit::Exact,
            std::cmp::Ordering::Greater => ScalarFit::Over,
        };
        let prefix: String = chars.iter().take(chars.len().min(limit)).collect();
        (prefix, fit)
    }

    #[test]
    fn prefix_matches_scalar_count_for_clipping_limits() {
        let samples = [
            "",
            "a",
            "abc",
            "é",
            "éé",
            "🦀",
            "🦀x",
            "a🦀",
            "👩‍🔧",
            "a\u{301}b",
            "hello",
        ];
        for text in samples {
            for limit in 0..=text.chars().count() + 2 {
                let (prefix, fit) = clip(text, limit);
                let (expected, expected_fit) = oracle(text, limit);
                assert_eq!(prefix, expected, "{text:?} limit {limit}");
                assert_eq!(fit, expected_fit, "{text:?} limit {limit}");
                assert!(text.is_char_boundary(prefix.len()));
            }
        }
    }

    #[test]
    fn server_name_shortening_drops_only_scalars_past_the_limit() {
        // #1226 shortens an owned server name in place at this limit.
        let name = format!("{}é", "n".repeat(8));
        let (prefix, fit) = clip(&name, 8);
        assert_eq!(fit, ScalarFit::Over);
        assert_eq!(prefix, "n".repeat(8));
        let exact = "n".repeat(8);
        assert_eq!(clip(&exact, 8), (exact.as_str(), ScalarFit::Exact));
    }

    #[test]
    fn long_ascii_excerpt_keeps_the_limit_prefix() {
        // #1229 clips a 4_000-scalar automod excerpt at 2_000.
        let text = "a".repeat(4_000);
        let (prefix, fit) = clip(&text, 2_000);
        assert_eq!(fit, ScalarFit::Over);
        assert_eq!(prefix.len(), 2_000);
        assert!(prefix.bytes().all(|byte| byte == b'a'));
    }

    #[test]
    fn excerpt_limit_is_reached_when_the_scalar_count_is_equal() {
        // #1229 adds an ellipsis once the scalar count meets the limit.
        for (text, limit, reached) in [
            ("", 0, true),
            ("abc", 3, true),
            ("abc", 4, false),
            ("🦀éx", 2, true),
            ("🦀éx", 3, true),
            ("🦀éx", 4, false),
        ] {
            let (_, fit) = clip(text, limit);
            assert_eq!(fit != ScalarFit::Under, reached, "{text:?} {limit}");
        }
    }
}
