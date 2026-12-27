#![allow(dead_code)]

fn chars_take(text: &str) -> String {
    text.chars().take(3).collect()
}

fn adapted_by_ref_take(text: &str) -> String {
    let mut iter = text.chars().peekable();
    iter.by_ref().take(3).collect()
}

fn other_iterators_take(text: &str) -> (Vec<&str>, String) {
    let chars: Vec<char> = text.chars().collect();
    (
        text.lines().take(2).collect(),
        chars.iter().take(3).collect(),
    )
}
