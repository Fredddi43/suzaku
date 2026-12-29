//! Canonical SQLite search escaping primitives shared across `phoenix-db`, `phoenixd`, and
//! `phoenix-desktop`.

/// Wraps `text` as a quoted FTS5 phrase `MATCH` expression, doubling embedded `"` so FTS5
/// operators (`*`, `-`, `:`, `OR`, `AND`, `NEAR`, etc.) are treated as literals.
pub fn fts_phrase(text: &str) -> String {
    format!("\"{}\"", text.replace('"', "\"\""))
}

/// Builds a `LIKE … ESCAPE '\'` substring pattern matching `text` anywhere, escaping `\`, `%`,
/// and `_` so user input is matched literally.
pub fn like_pattern(text: &str) -> String {
    let mut pattern = String::with_capacity(text.len() + 2);
    pattern.push('%');
    for ch in text.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            pattern.push('\\');
        }
        pattern.push(ch);
    }
    pattern.push('%');
    pattern
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fts_phrase_escapes_quotes_and_preserves_unicode_and_operators() {
        assert_eq!(fts_phrase(""), "\"\"");
        assert_eq!(fts_phrase("hello"), "\"hello\"");
        assert_eq!(fts_phrase(r#"a"b"#), r#""a""b""#);
        assert_eq!(fts_phrase(r#""""#), r#""""""""#);
        assert_eq!(
            fts_phrase("foo* -bar:baz OR qux"),
            "\"foo* -bar:baz OR qux\""
        );
        assert_eq!(fts_phrase("東京 \"駅\""), "\"東京 \"\"駅\"\"\"");
    }

    #[test]
    fn like_pattern_escapes_backslash_percent_and_underscore() {
        assert_eq!(like_pattern(""), "%%");
        assert_eq!(like_pattern("abc"), "%abc%");
        assert_eq!(like_pattern(r"\"), "%\\\\%");
        assert_eq!(like_pattern("%"), r"%\%%");
        assert_eq!(like_pattern("_"), r"%\_%");
        assert_eq!(like_pattern(r"\%_"), r"%\\\%\_%");
        assert_eq!(like_pattern(r"100%_a\b"), r"%100\%\_a\\b%");
        assert_eq!(like_pattern("東京_100%\\駅"), r"%東京\_100\%\\駅%");
    }
}
