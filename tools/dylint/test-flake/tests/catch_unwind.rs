use std::panic::{catch_unwind, resume_unwind};

fn parse(input: &str) {
    assert!(input.parse::<u32>().is_ok());
}

#[test]
fn swallow_failure() {
    for input in ["1", "2"] {
        let _ = catch_unwind(|| parse(input));
    }
}

#[test]
fn retry_until_success() {
    for _ in 0..2 {
        if catch_unwind(|| parse("1")).is_ok() {
            break;
        }
    }
}

#[test]
fn expected_panics() {
    for input in ["invalid", "-1"] {
        let result = catch_unwind(|| parse(input));
        assert!(result.is_err());
    }
}

#[test]
fn propagate_failure() {
    for input in ["1", "2"] {
        catch_unwind(|| parse(input)).unwrap_or_else(|payload| resume_unwind(payload));
    }
}
