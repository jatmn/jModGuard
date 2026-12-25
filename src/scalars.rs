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
