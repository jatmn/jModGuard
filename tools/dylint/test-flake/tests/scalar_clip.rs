#![allow(dead_code)]

fn direct_chars_take(name: &str, max: usize) -> String {
    name.chars().take(max).collect()
}

fn commented_chars_take(label: &str) -> String {
    label
        .chars() // prefix
        .take(3)
        .collect()
}

fn bound_chars_take(text: &str) -> String {
    let iter = text.chars();
    iter.take(3).collect()
}

fn by_ref_chars_take(text: &str) -> String {
    let mut iter = text.chars();
    iter.by_ref().take(3).collect()
}

fn ufcs_iterator_take(text: &str) -> String {
    std::iter::Iterator::take(text.chars(), 3).collect()
}

fn fn_item_iterator_take(text: &str) -> String {
    let take_fn = <std::str::Chars<'_> as std::iter::Iterator>::take;
    take_fn(text.chars(), 3).collect()
}

fn boxed_chars_take(text: &str) -> String {
    Box::new(text.chars()).take(3).collect()
}

fn peekable_chars_take(text: &str) -> String {
    text.chars().peekable().take(3).collect()
}

fn chained_adapter_chars_take(text: &str) -> Vec<(usize, char)> {
    text.chars().fuse().enumerate().take(3).collect()
}

/// Do not use `label.chars().take(limit)`.
#[doc = "label.chars().take(limit)"]
fn documented() -> &'static str {
    "text.chars().take(3)"
}

fn char_indices_offset_inspection(text: &str) -> Vec<usize> {
    text.char_indices().take(3).map(|(idx, _)| idx).collect()
}

fn slice_iter_take(text: &str, limit: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    chars.iter().take(chars.len().min(limit)).collect()
}

fn lines_take(text: &str) -> Vec<&str> {
    text.lines().take(2).collect()
}

struct FakeIter;
impl FakeIter {
    fn take(self, _limit: usize) -> &'static str {
        ""
    }
}

struct FakeText;
impl FakeText {
    fn chars(&self) -> FakeIter {
        FakeIter
    }
}

fn custom_chars_take(fake: &FakeText) -> &'static str {
    fake.chars().take(3)
}

fn chars_rev_take(text: &str) -> String {
    text.chars().rev().take(3).collect()
}

fn chars_nth_clip(text: &str, limit: usize) -> &str {
    let mut chars = text.chars();
    if chars.nth(limit - 1).is_none() {
        return text;
    }
    let rest = chars.as_str();
    &text[..text.len() - rest.len()]
}
