//! GHSA-8m95-fffc-h4c5 / CVE-2025-47736: invalid UTF-8 must not panic.

use fallible_iterator::FallibleIterator;
use libsql_sqlite3_parser::lexer::sql::Parser;

#[test]
fn invalid_utf8_debug_does_not_panic() {
    // Advisory PoC: `SELECT ? ` followed by overlong NUL bytes, then Debug.
    let mut sql = b"SELECT ? ".to_vec();
    sql.extend_from_slice(&[0xC0, 0x80]);
    let mut parser = Parser::new(&sql);
    let cmd = parser
        .next()
        .expect("parser error")
        .expect("expected a statement");
    let rendered = format!("{cmd:?}");
    assert!(
        !rendered.is_empty(),
        "Debug of a parsed command with invalid UTF-8 must succeed"
    );
}
