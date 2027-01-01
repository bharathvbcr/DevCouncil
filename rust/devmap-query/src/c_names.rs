//! Which words of a C or C++ text can declare something outside of a function.
//!
//! The grammar does not expand macros, so most C and C++ that uses them is parsed
//! in part. What such a text declares is not known, but much of what it mentions
//! is no declaration: a comment, what a function body calls, the name of a
//! parameter. This reads tokens and braces only. It errs towards a word that can
//! declare: where it loses its place, every word of the text counts. The one
//! guess the other way is a macro with arguments in front of a brace, as in
//! `TEST(a, b) {`, which is taken for a function.

/// Calls `found` with every word of `text` that can be the name of a declaration.
/// A word can come more than once.
pub(crate) fn for_each_declarable<'t>(text: &'t str, mut found: impl FnMut(&'t str)) {
    let tokens = tokens_of(text).unwrap_or_default();
    match scan(&tokens).filter(|_| !tokens.is_empty()) {
        Some(indices) => indices.into_iter().for_each(|at| found(tokens[at].text)),
        None => text
            .split(|c| !is_word(c))
            .filter(|word| !word.is_empty())
            .for_each(found),
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Word,
    /// One character, or a literal, of which only the quote is kept.
    Mark,
    /// The `#` that starts a directive.
    Directive,
    /// The end of the line a directive is on.
    EndOfDirective,
}

#[derive(Clone, Copy, Debug)]
struct Token<'t> {
    kind: Kind,
    text: &'t str,
    /// Where it starts, to tell `NAME(a)` from `NAME (a)` in a macro.
    at: usize,
}

/// The tokens of `text`, or `None` when a comment or a raw string in it has no end.
fn tokens_of(text: &str) -> Option<Vec<Token<'_>>> {
    let bytes = text.as_bytes();
    let mut tokens: Vec<Token<'_>> = Vec::new();
    let mut at = 0;
    let mut is_line_start = true;
    let mut in_directive = false;
    // Up to here a quote has no partner, so it is not looked for again.
    let mut lone_quotes_until = 0;
    // The end of the line, past every line that a backslash continues.
    let line_end = |mut from: usize| loop {
        let Some(end) = bytes[from..].iter().position(|&b| b == b'\n') else {
            return bytes.len();
        };
        let line = text[from..from + end].trim_end_matches('\r');
        if !line.ends_with('\\') {
            return from + end;
        }
        from += end + 1;
    };
    while at < bytes.len() {
        let byte = bytes[at];
        let start = at;
        let mut push = |kind, end: usize| {
            tokens.push(Token {
                kind,
                text: &text[start..end],
                at: start,
            })
        };
        match byte {
            b'\n' => {
                if in_directive {
                    push(Kind::EndOfDirective, at + 1);
                }
                in_directive = false;
                is_line_start = true;
                at += 1;
                continue;
            }
            // A continued line is one line.
            b'\\' if matches!(&bytes[at + 1..], [b'\n', ..]) => {
                at += 2;
                continue;
            }
            b'\\' if matches!(&bytes[at + 1..], [b'\r', b'\n', ..]) => {
                at += 3;
                continue;
            }
            b'/' if bytes.get(at + 1) == Some(&b'/') => {
                at = line_end(at);
                continue;
            }
            b'/' if bytes.get(at + 1) == Some(&b'*') => {
                at += 2 + text[at + 2..].find("*/")? + 2;
                continue;
            }
            b'#' if is_line_start => {
                in_directive = true;
                push(Kind::Directive, at + 1);
                at += 1;
            }
            b'"' | b'\'' => {
                at += 1;
                if start >= lone_quotes_until {
                    match end_of_literal(text, start) {
                        Ok(end) => at = end,
                        Err(line_end) => lone_quotes_until = line_end,
                    }
                }
                push(Kind::Mark, start + 1);
            }
            _ if byte.is_ascii_whitespace() => {
                at += 1;
                continue;
            }
            _ => {
                let rest = &text[at..];
                let end = rest.find(|c| !is_word(c)).unwrap_or(rest.len());
                if end == 0 {
                    at += rest.chars().next().map_or(1, char::len_utf8);
                    push(Kind::Mark, at);
                } else {
                    let word = &rest[..end];
                    let quote = bytes.get(at + end);
                    let is_raw =
                        word.ends_with('R') && matches!(word, "R" | "LR" | "uR" | "UR" | "u8R");
                    if quote == Some(&b'"') && is_raw {
                        at = end_of_raw_string(text, at + end)?;
                        push(Kind::Mark, start + 1);
                    } else if byte.is_ascii_digit() {
                        // A number, whose digits a quote can part: 1'000.
                        at += end;
                        while bytes.get(at) == Some(&b'\'')
                            && bytes.get(at + 1).is_some_and(u8::is_ascii_alphanumeric)
                        {
                            let rest = &text[at + 1..];
                            at += 1 + rest.find(|c| !is_word(c)).unwrap_or(rest.len());
                        }
                        push(Kind::Mark, at);
                    } else {
                        at += end;
                        push(Kind::Word, at);
                    }
                }
            }
        }
        is_line_start = false;
    }
    if in_directive {
        tokens.push(Token {
            kind: Kind::EndOfDirective,
            text: "",
            at,
        });
    }
    Some(tokens)
}

/// Past the literal that starts at `at`, or the end of its line when it has no end
/// there. Then it is no literal, but an apostrophe in a text that is not compiled.
fn end_of_literal(text: &str, at: usize) -> Result<usize, usize> {
    let bytes = text.as_bytes();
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

/// What a brace holds.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Brace {
    /// A namespace, a type, or something that was not recognised.
    Scope,
    /// The body of a function, or the value of a variable.
    Inner,
}

/// The state that a branch of `#if` starts from, and each `#else` again.
#[derive(Clone, Default)]
struct Place {
    braces: Vec<Brace>,
    /// How many of them are [`Brace::Inner`].
    inner: usize,
    /// Where the declaration starts that the reader is in.
    head: usize,
    parens: usize,
    is_value: bool,
}

/// Deeper than any source is. Every `#if` keeps a copy of the open braces.
const MAX_DEPTH: usize = 1_000;

/// The tokens that can be a declared name, or `None` when the braces do not match.
fn scan(tokens: &[Token<'_>]) -> Option<Vec<usize>> {
    let mut found = Vec::new();
    let mut place = Place::default();
    let mut branches: Vec<Place> = Vec::new();
    let mut at = 0;
    while at < tokens.len() {
        if place.braces.len().max(branches.len()) > MAX_DEPTH {
            return None;
        }
        let token = tokens[at];
        match token.kind {
            Kind::Directive => {
                let end = (at..tokens.len())
                    .find(|&at| tokens[at].kind == Kind::EndOfDirective)
                    .unwrap_or(tokens.len());
                let name = tokens.get(at + 1).map_or("", |token| token.text);
                match name {
                    "if" | "ifdef" | "ifndef" => branches.push(place.clone()),
                    "else" | "elif" | "elifdef" | "elifndef" => {
                        place = branches.last()?.clone();
                    }
                    "endif" => {
                        branches.pop()?;
                    }
                    "define" => scan_macro(tokens, at + 2, end, &mut found),
                    _ => {}
                }
                at = end + 1;
                continue;
            }
            Kind::EndOfDirective => {}
            Kind::Mark if place.inner > 0 => match token.text {
                "{" => place.open(Brace::Inner),
                "}" => place.close(at)?,
                _ => {}
            },
            Kind::Word if place.inner > 0 || place.is_value => {}
            Kind::Word => {
                if token.text == "template" && tokens.get(at + 1).is_some_and(|t| t.text == "<") {
                    // A default in it is no value that the declaration has.
                    at = scan_template(tokens, at + 1, &mut found)?;
                    continue;
                }
                found.push(at);
            }
            Kind::Mark => match token.text {
                "{" => {
                    let is_inner = place.is_value || place.parens > 0;
                    let brace = match is_inner {
                        true => Brace::Inner,
                        false => brace_after(&tokens[place.head.min(at)..at]),
                    };
                    place.open(brace);
                    if brace == Brace::Scope {
                        place.head = at + 1;
                    }
                }
                "}" => place.close(at)?,
                ";" => {
                    place.head = at + 1;
                    place.parens = 0;
                    place.is_value = false;
                }
                "=" if place.parens == 0 && is_assignment(tokens, at) => place.is_value = true,
                // `int a = 1, b;` names a second variable.
                "," if place.parens == 0 => place.is_value = false,
                "(" if place.parens == 0
                    && !place.is_value
                    && is_declarator(tokens, place.head, at) =>
                {
                    at = scan_parameters(tokens, at, &mut found)?;
                    continue;
                }
                "(" => place.parens += 1,
                ")" => place.parens = place.parens.checked_sub(1)?,
                _ => {}
            },
        }
        at += 1;
    }
    let is_closed = place.braces.is_empty() && branches.is_empty() && place.parens == 0;
    is_closed.then_some(found)
}

impl Place {
    fn open(&mut self, brace: Brace) {
        self.braces.push(brace);
        self.inner += usize::from(brace == Brace::Inner);
    }

    /// Closes the last brace, at `at`. There is none when the text is not read right.
    fn close(&mut self, at: usize) -> Option<()> {
        match self.braces.pop()? {
            Brace::Scope => {
                self.head = at + 1;
                self.parens = 0;
                // The last of an enum can have a value.
                self.is_value = false;
            }
            Brace::Inner => {
                self.inner -= 1;
                // The body of a function ends its declaration. A value goes on.
                if self.inner == 0 && !self.is_value && self.parens == 0 {
                    self.head = at + 1;
                }
            }
        }
        Some(())
    }
}

/// Whether a value follows the `=` at `at`. After a comparison, `operator=` or
/// `operator+=` none does.
fn is_assignment(tokens: &[Token<'_>], at: usize) -> bool {
    let is_part = |at: Option<usize>| {
        at.and_then(|at| tokens.get(at))
            .is_some_and(|token| matches!(token.text, "=" | "<" | ">" | "!"))
    };
    let is_operator = tokens[..at]
        .iter()
        .rev()
        .take(3)
        .take_while(|token| token.kind == Kind::Word || !"(){};,".contains(token.text))
        .any(|token| token.text == "operator");
    !is_operator && !is_part(at.checked_sub(1)) && !is_part(Some(at + 1))
}

/// Reads the parameters of a template from the `<` at `open`, and returns where
/// they end.
fn scan_template(tokens: &[Token<'_>], open: usize, found: &mut Vec<usize>) -> Option<usize> {
    let (mut angles, mut parens) = (0usize, 0usize);
    for (at, token) in tokens.iter().enumerate().skip(open) {
        match token.text {
            "<" if parens == 0 => angles += 1,
            ">" if parens == 0 => angles -= 1,
            "(" => parens += 1,
            ")" => parens = parens.checked_sub(1)?,
            "{" | ";" => return None,
            _ if token.kind == Kind::Word => found.push(at),
            _ => {}
        }
        if angles == 0 {
            return Some(at + 1);
        }
    }
    None
}

/// What the brace holds that follows `head`, the tokens since the last declaration.
fn brace_after(head: &[Token<'_>]) -> Brace {
    let mut depth = 0usize;
    for token in head {
        match token.text {
            "(" => depth += 1,
            ")" => depth = depth.saturating_sub(1),
            // `namespace std _VISIBILITY(default) {`
            "namespace" | "extern" if depth == 0 => return Brace::Scope,
            _ => {}
        }
    }
    // The body of a function follows its parameters. In `class ALIGN(8) W final {`
    // a name stands between.
    let last = head.iter().rev().find(|token| {
        !matches!(
            token.text,
            "const" | "volatile" | "noexcept" | "override" | "final" | "&"
        )
    });
    match last.is_some_and(|token| token.text == ")") {
        true => Brace::Inner,
        false => Brace::Scope,
    }
}

/// Whether the parenthesis at `open` follows a declared name: one with a type in
/// front of it. `DEFINE(alpha)` is none, and can declare `alpha`.
fn is_declarator(tokens: &[Token<'_>], head: usize, open: usize) -> bool {
    let Some(name) = open.checked_sub(1).filter(|&name| name > head) else {
        return false;
    };
    let before = tokens[name - 1];
    tokens[name].kind == Kind::Word
        && (before.kind == Kind::Word
            || matches!(before.text, "*" | "&" | ">" | ":" | "~" | "]" | ")"))
}

/// Reads the list that starts at `open`, and returns where it ends. A parameter
/// has a type and a name, which declare nothing here. What stands alone can be the
/// argument of a macro, as in `static DEFINE(alpha)`.
fn scan_parameters(tokens: &[Token<'_>], open: usize, found: &mut Vec<usize>) -> Option<usize> {
    let mut depth = 0usize;
    let mut piece = Vec::new();
    for (at, token) in tokens.iter().enumerate().skip(open) {
        if token.kind != Kind::Word {
            match token.text {
                "(" | "[" | "{" => depth += 1,
                ")" | "]" | "}" => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        let is_end = depth == 0;
        if is_end || (depth == 1 && token.text == ",") {
            // `int (*name)(int)` has a name in the first of its lists.
            let is_name = piece.len() == 1
                || piece
                    .first()
                    .is_some_and(|&first: &usize| tokens[first].kind == Kind::Mark);
            if is_name {
                let words = piece.iter().filter(|&&at| tokens[at].kind == Kind::Word);
                found.extend(words);
            }
            piece.clear();
            if is_end {
                return Some(at + 1);
            }
        } else if at > open {
            piece.push(at);
        }
    }
    None
}

/// The name of a macro, and the words of its text that a type stands in front of.
fn scan_macro(tokens: &[Token<'_>], name: usize, end: usize, found: &mut Vec<usize>) {
    if name >= end {
        return;
    }
    found.push(name);
    const NO_TYPES: [&str; 9] = [
        "return", "else", "do", "sizeof", "goto", "case", "throw", "delete", "new",
    ];
    let has_arguments = tokens.get(name + 1).is_some_and(|open| {
        open.text == "(" && open.at == tokens[name].at + tokens[name].text.len()
    });
    let body = match has_arguments {
        true => (name..end)
            .find(|&at| tokens[at].text == ")")
            .map_or(end, |close| close + 1),
        false => name + 1,
    };
    for at in body + 1..end {
        let before = tokens[at - 1];
        let has_type = match before.kind {
            Kind::Word => !NO_TYPES.contains(&before.text),
            _ => matches!(before.text, "*" | "&" | ">" | ":" | "~"),
        };
        if tokens[at].kind == Kind::Word && has_type {
            found.push(at);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(text: &str) -> Vec<&str> {
        let mut names = Vec::new();
        for_each_declarable(text, |name| names.push(name));
        names
    }

    /// `alpha` is declared in each, or can be.
    #[test]
    fn a_word_that_can_be_declared_is_found() {
        for text in [
            "int alpha(int a) { return a; }",
            "static int __init alpha(void)\n{\n\treturn 1;\n}\n",
            "struct alpha *make(int a) { return 0; }\nint alpha;",
            "class API_EXPORT alpha : public Base { Q_OBJECT };",
            "class API_EXPORT W final { public: int alpha() const { return 1; } };",
            "DEFINE(alpha)",
            "static DEFINE(alpha);",
            "static DEFINE(int, alpha) { return 1; }",
            "#define alpha(a) a",
            "#define DECLARE int alpha(void)",
            "#define X(a) a\n#undef X\nX(alpha)",
            "__BEGIN_DECLS\nint alpha(void);\n__END_DECLS",
            "namespace std _VISIBILITY(default) { int alpha(); }",
            "extern \"C\" {\nint alpha();\n}",
            "#ifdef __cplusplus\nextern \"C\" {\n#endif\nint alpha();\n#ifdef __cplusplus\n}\n#endif",
            "#if A\nint f(int a) {\n#else\nint f(long a) {\n#endif\n  return 1;\n}\nint alpha();",
            "template <class T = int> void alpha(T a);",
            "template <int N = (1 > 2), class T = A<B<C>>> struct S { void alpha(); };",
            "W& operator=(const W& o);\nint alpha();",
            "bool operator==(W a, W b) { return 1; }\nint alpha();",
            "enum { A = 1, B = 2 };\nint alpha();",
            "int a[] = { f(1), g(2) }, alpha;",
            "int a = 1;\nint alpha();",
            "struct { int a; } alpha;",
            "typedef int (*alpha)(int a);",
            "const char *s = R\"x( } \" )\" )x\";\nint alpha();",
            "char c = '{', d = '\\'', e = '\"';\nint alpha();",
            "int big = 1'000'000;\nint alpha();",
            "EXPORT(int) alpha(int a) { return a; }",
            "int f(int a\n#ifdef X\n, int b)\n#else\n)\n#endif\n{ return 1; }\nint alpha();",
            "W::W() : a(1), b{2} { a = 1; }\nint alpha();",
            "// don't {\nint alpha();",
            "#error don't {\nint alpha();",
            "int f(a) int a; { return a; }\nint alpha();",
            "a \\\n b\nint alpha();",
            "class ALIGN(8) W final { void alpha(); };",
            "void (*alpha(int a))(int);",
            // The braces do not match, so that every word counts.
            "void f() { alpha();",
            "} void f() { alpha(); }",
            "int f(int a { alpha();",
            "int a = (1;\n)\nvoid f() { alpha(); }",
        ] {
            assert!(names(text).contains(&"alpha"), "{text}: {:?}", names(text));
        }
    }

    /// `alpha` is only mentioned.
    #[test]
    fn a_word_that_is_only_mentioned_is_left_out() {
        for text in [
            "int f(int alpha);",
            "int f(struct a *alpha, int b) { return alpha->b; }",
            "extern int f (const char *__restrict alpha) __attribute__ ((nonnull (1)));",
            "static int __init start(void)\n{\n\treturn alpha(1);\n}\nmodule_init(start);",
            "// alpha\nint f();",
            "/* alpha\n alpha */ int f();",
            "const char *s = \"alpha\";",
            "const char *s = R\"(alpha \" alpha)\";",
            "class W { Q_OBJECT\n int f() const { return alpha(); } };",
            "static struct ops o = { .open = alpha, .b = { alpha } };",
            "int a = alpha;",
            "#include <alpha.h>\n#ifdef alpha\n#endif",
            "#define F(a) do { alpha(a); } while (0)",
            "template <class T> T f(T alpha) { return alpha; }",
            "TEST(a, b) { alpha(); }",
            "struct s *f(struct t *a)\n{\n\tif (a) { alpha(); }\n}",
        ] {
            assert!(!names(text).contains(&"alpha"), "{text}: {:?}", names(text));
        }
    }

    /// Nothing here is C. It must end, and quickly.
    #[test]
    fn a_text_that_is_no_source_is_read_in_bounded_time() {
        let n = 200_000;
        for unit in [
            "{",
            "}",
            "(",
            ")",
            "#if a\n",
            "#else\n",
            "template<",
            "a(",
            "'",
            "\"",
            "R\"(",
            "/*",
            "\\",
            "\\\n",
            "=",
            "a b(c,",
            "{(",
            "#define a(\n",
            "é\\é'",
            "int a = ",
            "struct a {",
            "f() {",
            "'\\é",
            "'\\",
            "R\"x(",
            "\"'\\",
        ] {
            let started = std::time::Instant::now();
            for_each_declarable(&unit.repeat(n), |_| {});
            let took = started.elapsed();
            assert!(
                took < std::time::Duration::from_secs(20),
                "{unit:?} took {took:?}"
            );
        }
    }
}
