//! Reads C and C++ without its comments.
//!
//! The grammar does not expand macros, so most C and C++ that uses them is parsed in
//! part, and what such a text declares is not known. A comment declares nothing.
//! Anything else can: a macro makes a declaration of an argument, of a word in
//! another macro, and of what looks like a call or a value.

/// Calls `found` with each part of `text` between comments. A part that holds a
/// literal still holds it. When a comment or a raw string has no end, this is no C and
/// the rest of the text is one part.
pub(crate) fn for_each_part<'t>(text: &'t str, mut found: impl FnMut(&'t str)) {
    let bytes = text.as_bytes();
    let (mut at, mut part) = (0, 0);
    // Up to here a quote of this kind has no partner, so it is not looked for again.
    let (mut lone_double, mut lone_single) = (0, 0);
    while at < bytes.len() {
        let end = match (bytes[at], bytes.get(at + 1)) {
            (b'/', Some(b'/')) => Some(end_of_line(bytes, at)),
            (b'/', Some(b'*')) => match text[at + 2..].find("*/") {
                Some(length) => Some(at + 2 + length + 2),
                None => break,
            },
            (b'"', _) if is_raw(bytes, at) => match end_of_raw_string(text, at) {
                Some(end) => {
                    at = end;
                    continue;
                }
                None => break,
            },
            (quote @ (b'"' | b'\''), _) => {
                let lone = match quote {
                    b'"' => &mut lone_double,
                    _ => &mut lone_single,
                };
                let is_separator = quote == b'\'' && is_in_number(bytes, at);
                at += 1;
                if at > *lone && !is_separator {
                    match end_of_literal(bytes, at - 1) {
                        Ok(end) => at = end,
                        Err(line_end) => *lone = line_end,
                    }
                }
                continue;
            }
            _ => None,
        };
        match end {
            Some(end) => {
                found(&text[part..at]);
                (at, part) = (end, end);
            }
            None => at += 1,
        }
    }
    found(&text[part..]);
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || !byte.is_ascii()
}

/// The end of the line that `at` is on, past each line that a backslash continues. A
/// compiler also ends a line at a carriage return of its own.
fn end_of_line(bytes: &[u8], at: usize) -> usize {
    let is_end = |byte: &u8| matches!(byte, b'\n' | b'\r');
    let mut from = at;
    while let Some(length) = bytes[from..].iter().position(is_end) {
        let end = from + length;
        if !bytes[from..end].ends_with(b"\\") {
            return end;
        }
        from = end + 1 + usize::from(bytes[end..].starts_with(b"\r\n"));
    }
    bytes.len()
}

/// The word that ends at `at`. A prefix of a literal and a number are short.
fn word_before(bytes: &[u8], at: usize) -> &[u8] {
    let start = at.saturating_sub(64);
    let length = bytes[start..at]
        .iter()
        .rev()
        .take_while(|&&byte| is_word_byte(byte) || byte == b'\'')
        .count();
    &bytes[at - length..at]
}

fn is_raw(bytes: &[u8], quote: usize) -> bool {
    matches!(
        word_before(bytes, quote),
        b"R" | b"LR" | b"uR" | b"UR" | b"u8R"
    )
}

/// Whether the quote at `at` parts the digits of a number: `1'000`.
fn is_in_number(bytes: &[u8], at: usize) -> bool {
    word_before(bytes, at)
        .first()
        .is_some_and(u8::is_ascii_digit)
        && bytes.get(at + 1).is_some_and(u8::is_ascii_alphanumeric)
}

/// Past the literal that starts at `at`, or the end of its line when it has no end
/// there. Then it is an apostrophe in a text that is not compiled.
fn end_of_literal(bytes: &[u8], at: usize) -> Result<usize, usize> {
    let mut end = at + 1;
    while end < bytes.len() {
        match bytes[end] {
            b'\\' if bytes[end + 1..].starts_with(b"\r\n") => end += 3,
            b'\\' => end += 2,
            b'\n' => return Err(end),
            byte if byte == bytes[at] => return Ok(end + 1),
            _ => end += 1,
        }
    }
    Err(bytes.len())
}

/// Past the raw string whose quote is at `at`.
fn end_of_raw_string(text: &str, at: usize) -> Option<usize> {
    let rest = &text[at + 1..];
    // The standard allows a delimiter of 16 characters.
    let open = rest.bytes().take(17).position(|byte| byte == b'(')?;
    let close = format!("){}\"", &rest[..open]);
    let end = rest[open..].find(&close)?;
    Some(at + 1 + open + end + close.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn without_comments(text: &str) -> String {
        let mut parts = Vec::new();
        for_each_part(text, |part| parts.push(part));
        parts.join(" ")
    }

    #[test]
    fn only_comments_are_left_out() {
        for (text, left) in [
            ("int a; // b\nint c;", "int a;  \nint c;"),
            ("int a; // b \\\n c\nint d;", "int a;  \nint d;"),
            ("int a; // b \\\r\n c\r\nint d;", "int a;  \r\nint d;"),
            ("int a; // b\rint c;", "int a;  \rint c;"),
            ("int a; // b \\\r c\rint d;", "int a;  \rint d;"),
            ("int /* b\n * c */ a;", "int   a;"),
            ("/**/a/***/b", " a b"),
            ("a / b /= c * /d", "a / b /= c * /d"),
            // What looks like a comment in a literal is none.
            ("f(\"//\"); a", "f(\"//\"); a"),
            ("f(\"\\\"/*\"); a", "f(\"\\\"/*\"); a"),
            ("f(\"x \\\n /*\"); a", "f(\"x \\\n /*\"); a"),
            ("f('\"'); a // b", "f('\"'); a  "),
            ("f(L'\"', \"/*\"); a // b", "f(L'\"', \"/*\"); a  "),
            ("R\"(/* \" )\"; a // b", "R\"(/* \" )\"; a  "),
            ("u8R\"x()\" // )x\"; a // b", "u8R\"x()\" // )x\"; a  "),
            ("int a = 1'000; b // '", "int a = 1'000; b  "),
            ("f(0xa'b, '/*'); a", "f(0xa'b, '/*'); a"),
            // An apostrophe in a text that is not compiled ends with its line, and
            // does not hide the other kind of quote.
            ("#error don't\na // b\n'", "#error don't\na  \n'"),
            ("#error don't use \"/*\"\na", "#error don't use \"/*\"\na"),
            // This is no C.
            ("a /* b", "a /* b"),
            ("a R\"(b // c", "a R\"(b // c"),
            ("caf\u{e9} // \u{e9}\n\u{e9}", "caf\u{e9}  \n\u{e9}"),
            ("", ""),
        ] {
            assert_eq!(without_comments(text), left, "{text}");
        }
    }

    #[test]
    fn a_text_that_is_no_source_is_read_in_bounded_time() {
        for unit in [
            "/",
            "/*",
            "*/",
            "//",
            "//\\\n",
            "\"",
            "'",
            "\\",
            "\\'",
            "\\\"",
            "'\"",
            "R\"(",
            "R\"(\"",
            "1'",
            "a",
            "\n",
            "\u{e9}",
            "/**/",
            "'\\'\"\\\"",
        ] {
            let text = unit.repeat(4_000_000 / unit.len());
            let start = std::time::Instant::now();
            for_each_part(&text, |_| {});
            for_each_part(&format!("'\"{text}"), |_| {});
            let took = start.elapsed();
            assert!(took.as_secs() < 20, "{unit:?} took {took:?}");
        }
    }
}
