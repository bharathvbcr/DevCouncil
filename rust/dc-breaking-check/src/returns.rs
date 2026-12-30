//! What the text of a route handler says it returns.
//!
//! The text is scanned and not parsed, in every language alike. The scan answers
//! for `return { .. }` with its keys written out. For any other way to return a
//! value it says that it does not know.

use std::collections::BTreeSet;
use std::path::Path;

/// The text of one handler, or of all handlers of a route.
#[derive(Clone, Debug)]
pub struct HandlerText {
    /// Every word outside a comment, also inside a string.
    pub words: BTreeSet<String>,
    /// The fields that a `return` writes out.
    pub returned: BTreeSet<String>,
    /// Whether `returned` is all that is returned.
    pub in_full: bool,
}

impl HandlerText {
    /// Reads the text of a handler in the file at `path`.
    pub fn read(path: &str, text: &str) -> Self {
        let tokens = tokens(path, text);
        let mut read = Self {
            words: tokens.iter().flat_map(Token::words).collect(),
            returned: BTreeSet::new(),
            in_full: true,
        };
        let is_return = |token: &Token| matches!(token, Token::Word(word) if word == "return");
        let mut returns = 0;
        for (at, _) in tokens.iter().enumerate().filter(|(_, t)| is_return(t)) {
            returns += 1;
            read.in_full &= read_literals(&tokens[at + 1..], &mut read.returned).is_some();
        }
        read.in_full &= returns > 0;
        read
    }

    /// The handlers of one route taken together.
    pub fn join(texts: impl IntoIterator<Item = Self>) -> Self {
        let none = Self {
            words: BTreeSet::new(),
            returned: BTreeSet::new(),
            in_full: true,
        };
        texts.into_iter().fold(none, |mut all, text| {
            all.words.extend(text.words);
            all.returned.extend(text.returned);
            all.in_full &= text.in_full;
            all
        })
    }

    /// Whether the handler can return `field`: it writes it out, or it names it and
    /// does not write out in full what it returns.
    pub fn can_return(&self, field: &str) -> bool {
        self.returned.contains(field) || (!self.in_full && self.words.contains(field))
    }
}

#[derive(Debug, PartialEq)]
enum Token {
    Word(String),
    /// The inside of a string literal.
    Text(String),
    Sign(char),
    Newline,
}

impl Token {
    fn words(&self) -> Vec<String> {
        match self {
            Self::Word(word) => vec![word.clone()],
            Self::Text(text) => {
                let words = text.split(|c| !is_word(c)).filter(|word| !word.is_empty());
                words.map(str::to_string).collect()
            }
            Self::Sign(_) | Self::Newline => Vec::new(),
        }
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// `text` without its comments. A string that is not closed ends with its line,
/// unless its quotes let it go on.
fn tokens(path: &str, text: &str) -> Vec<Token> {
    let extension = Path::new(path).extension().and_then(|e| e.to_str());
    let extension = extension.unwrap_or("").to_ascii_lowercase();
    let hash_only = matches!(extension.as_str(), "py" | "pyi" | "rb" | "ex" | "exs");
    let hash = hash_only || extension == "php";
    let mut tokens = Vec::new();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let after = &rest[c.len_utf8()..];
        if is_word(c) {
            let end = rest.find(|c| !is_word(c)).unwrap_or(rest.len());
            tokens.push(Token::Word(rest[..end].to_string()));
            rest = &rest[end..];
        } else if (c == '#' && hash) || (!hash_only && rest.starts_with("//")) {
            rest = &rest[rest.find('\n').unwrap_or(rest.len())..];
        } else if !hash_only && rest.starts_with("/*") {
            rest = rest[2..].split_once("*/").map_or("", |(_, after)| after);
        } else if matches!(c, '"' | '\'' | '`') {
            let (inside, after) = string(rest, c);
            tokens.push(Token::Text(inside.to_string()));
            rest = after;
        } else {
            if c == '\n' {
                tokens.push(Token::Newline);
            } else if !c.is_whitespace() {
                tokens.push(Token::Sign(c));
            }
            rest = after;
        }
    }
    tokens
}

/// The inside of the string literal that `text` starts with, and what follows it.
fn string(text: &str, quote: char) -> (&str, &str) {
    let triple = quote.to_string().repeat(3);
    if let Some(body) = text.strip_prefix(&triple) {
        return body.split_once(&triple).unwrap_or((body, ""));
    }
    let body = &text[1..];
    let mut escaped = false;
    for (at, c) in body.char_indices() {
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == quote {
            return (&body[..at], &body[at + 1..]);
        } else if c == '\n' && quote != '`' {
            return body.split_at(at);
        }
    }
    (body, "")
}

/// Adds the keys of the object literals that a `return` before `tokens` returns,
/// one or several of them joined with `|`. `None` when it returns anything else, or
/// when a literal has an entry that does not write its key out.
fn read_literals(tokens: &[Token], returned: &mut BTreeSet<String>) -> Option<()> {
    let mut rest = tokens;
    loop {
        rest = read_literal(rest.strip_prefix(&[Token::Sign('{')])?, returned)?;
        match rest.first() {
            Some(Token::Sign('|')) => rest = &rest[1..],
            // A comma is followed by a status.
            None | Some(Token::Newline | Token::Sign(',' | ';' | '}')) => return Some(()),
            Some(_) => return None,
        }
    }
}

/// Reads an object literal after its `{` and answers with what follows its `}`.
fn read_literal<'t>(tokens: &'t [Token], returned: &mut BTreeSet<String>) -> Option<&'t [Token]> {
    let skip_lines = |tokens: &'t [Token]| {
        let lines = tokens.iter().take_while(|token| **token == Token::Newline);
        &tokens[lines.count()..]
    };
    let mut in_full = true;
    let mut rest = skip_lines(tokens);
    while rest.first()? != &Token::Sign('}') {
        let after = skip_lines(&rest[1..]);
        match (&rest[0], after.first()?) {
            // `{name}` is short for `{name: name}`.
            (Token::Word(key), Token::Sign(':' | ',' | '}'))
            | (Token::Text(key), Token::Sign(':')) => {
                returned.insert(key.clone());
            }
            _ => in_full = false,
        }
        // To the next entry.
        let mut depth = 0usize;
        loop {
            match rest.first()? {
                Token::Sign('{' | '[' | '(') => depth += 1,
                Token::Sign('}') if depth == 0 => break,
                Token::Sign('}' | ']' | ')') => depth = depth.saturating_sub(1),
                Token::Sign(',') if depth == 0 => {
                    rest = skip_lines(&rest[1..]);
                    break;
                }
                _ => {}
            }
            rest = &rest[1..];
        }
    }
    in_full.then_some(&rest[1..])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fields, with `?` after them when the text can return others.
    fn returned(path: &str, text: &str) -> String {
        let read = HandlerText::read(path, text);
        let fields = Vec::from_iter(read.returned).join(" ");
        fields + if read.in_full { "" } else { "?" }
    }

    #[test]
    fn the_keys_of_a_returned_literal_are_its_own() {
        let ts = |text: &str| returned("s.ts", text);
        assert_eq!(
            ts("return {a: 1, 'b': {c: 2}, d, \"e\": f(g, h)};"),
            "a b d e"
        );
        assert_eq!(ts("return {\n  a: x ? y : z,\n\n  b,\n}\nlog(c)"), "a b");
        assert_eq!(ts("if (x) { return {a} }\nreturn {b: '}, c: 1'}"), "a b");
        assert_eq!(ts("return {}"), "");
        // What follows an unreadable entry is still read.
        assert_eq!(ts("return {a, ...b, c}"), "a c?");
        assert_eq!(ts("return {a, [b]: 1, get c() { return 1 }}"), "a?");
        for open in [
            "",
            "a: 1",
            "return a",
            "return ({a})",
            "return {a",
            "return {a}.b",
        ] {
            assert!(ts(open).ends_with('?'), "{open}");
        }
        assert_eq!(returned("s.py", "return {'a': 1} | {'b': 2}, 200"), "a b");
        assert_eq!(returned("s.py", "return {'a': 1, **b}"), "a?");
    }

    #[test]
    fn a_comment_names_nothing_and_a_string_does() {
        let words = |path: &str, text: &str| {
            let read = HandlerText::read(path, text);
            Vec::from_iter(read.words).join(" ")
        };
        assert_eq!(words("s.py", "a # b\n'# c' // d"), "a c d");
        assert_eq!(words("s.ts", "a // b\n'// c' /* d\n */ e.#f"), "a c e f");
        assert_eq!(words("s.php", "a # b\nc // d\n\"\\\"e\""), "a c e");
        assert_eq!(words("s.py", "\"\"\"a # b\n'c\"\"\" d # e"), "a b c d");
        assert_eq!(words("s.rs", "&'a str // b\nc"), "a b c str");
        assert_eq!(words("s.ts", "`a\n${b}` 'é' /* c"), "$ a b é");
    }
}
