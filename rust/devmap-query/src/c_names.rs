//! Which words of a C or C++ text can declare something outside of a function.
//!
//! The grammar does not expand macros, so most C and C++ that uses them is parsed
//! in part. What such a text declares is not known, but much of what it mentions
//! is no declaration: a comment, what a function body calls, the name of a
//! parameter. This reads tokens and braces only, and leaves out a word only where
//! no macro can make it a declaration: what is unclear counts, and where the reader
//! loses its place, every word of the text does.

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

/// A token takes 32 bytes, and a text can have one for each of its bytes.
const MAX_TOKENS: usize = 4_000_000;

/// The tokens of `text`, or `None` when a comment or a raw string in it has no end or
/// there are more than [`MAX_TOKENS`].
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
        if tokens.len() == MAX_TOKENS {
            return None;
        }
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

/// Where the reader is in the text.
#[derive(Clone, Default)]
struct Place {
    braces: Vec<Brace>,
    /// How many of them are [`Brace::Inner`].
    inner: usize,
    /// Where the declaration starts that the reader is in.
    head: usize,
    parens: usize,
    is_value: bool,
    /// Whether the declaration has a list of parameters, so that a brace after it
    /// holds the body of a function.
    is_function: bool,
    /// Whether it opens a namespace or a linkage, or a type with bases, whatever
    /// parentheses it has.
    is_scope: bool,
    has_type_keyword: bool,
}

/// A conditional that is open.
struct Conditional {
    /// Where each of its branches starts from.
    start: Place,
    /// Where the branches before this one ended.
    ends: Vec<Place>,
    has_else: bool,
}

/// Deeper than any source is. Every `#if` keeps copies of the open braces.
const MAX_DEPTH: usize = 1_000;

/// The tokens that can be a declared name, or `None` when the braces do not match.
fn scan(tokens: &[Token<'_>]) -> Option<Vec<usize>> {
    let mut found = Vec::new();
    let mut place = Place::default();
    let mut open: Vec<Conditional> = Vec::new();
    let mut at = 0;
    while at < tokens.len() {
        if place.braces.len().max(open.len()) > MAX_DEPTH {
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
                    "if" | "ifdef" | "ifndef" => open.push(Conditional {
                        start: place.clone(),
                        ends: Vec::new(),
                        has_else: false,
                    }),
                    "else" | "elif" | "elifdef" | "elifndef" => {
                        let conditional = open.last_mut()?;
                        conditional.has_else |= name == "else";
                        let end = std::mem::replace(&mut place, conditional.start.clone());
                        conditional.keep(end)?;
                    }
                    "endif" => {
                        let mut conditional = open.pop()?;
                        if !conditional.has_else {
                            let skipped = conditional.start.clone();
                            conditional.keep(skipped)?;
                        }
                        for end in &conditional.ends {
                            place.join(end)?;
                        }
                    }
                    "define" => scan_macro(tokens, at + 2, end, &mut found),
                    // `#pragma weak alpha = beta`
                    "pragma" => {
                        found.extend((at + 2..end).filter(|&at| tokens[at].kind == Kind::Word));
                    }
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
                if place.parens == 0 {
                    place.is_scope |= matches!(token.text, "namespace" | "extern");
                    place.has_type_keyword |=
                        matches!(token.text, "class" | "struct" | "union" | "enum");
                }
                found.push(at);
            }
            Kind::Mark => match token.text {
                "{" => {
                    let is_body = place.is_function && !place.is_scope && place.parens == 0;
                    match is_body || place.is_value {
                        true => place.open(Brace::Inner),
                        false => {
                            place.open(Brace::Scope);
                            place.start(at + 1);
                        }
                    }
                }
                "}" => place.close(at)?,
                ";" => place.start(at + 1),
                "=" if place.parens == 0 && is_assignment(tokens, at) => place.is_value = true,
                // `int a = 1, b;` names a second variable.
                "," if place.parens == 0 => place.is_value = false,
                // `class W : public MIXIN(W) {`, but not `struct s W::f(int a) {`.
                ":" if place.parens == 0 && place.has_type_keyword => {
                    let is_colon = |at: usize| tokens.get(at).is_some_and(|t| t.text == ":");
                    place.is_scope |= !is_colon(at - 1) && !is_colon(at + 1);
                }
                "(" if place.parens == 0
                    && !place.is_value
                    && is_declarator(tokens, place.head, at) =>
                {
                    at = scan_parameters(tokens, at, &mut found)?;
                    place.is_function = true;
                    continue;
                }
                "(" => place.parens += 1,
                ")" => place.parens = place.parens.checked_sub(1)?,
                _ => {}
            },
        }
        at += 1;
    }
    let is_closed = place.braces.is_empty() && open.is_empty() && place.parens == 0;
    is_closed.then_some(found)
}

impl Conditional {
    /// Keeps where a branch ended. Most end like the one before.
    fn keep(&mut self, end: Place) -> Option<()> {
        match self.ends.first_mut() {
            Some(first) => first.join(&end),
            None => {
                self.ends.push(end);
                Some(())
            }
        }
    }
}

impl Place {
    /// Starts the next declaration at `head`.
    fn start(&mut self, head: usize) {
        let braces = std::mem::take(&mut self.braces);
        *self = Self {
            braces,
            inner: self.inner,
            head,
            ..Self::default()
        };
    }

    fn open(&mut self, brace: Brace) {
        self.braces.push(brace);
        self.inner += usize::from(brace == Brace::Inner);
    }

    /// Closes the last brace, at `at`. There is none when the text is not read right.
    fn close(&mut self, at: usize) -> Option<()> {
        match self.braces.pop()? {
            Brace::Scope => self.start(at + 1),
            Brace::Inner => {
                self.inner -= 1;
                // The body of a function ends its declaration. A value goes on.
                if self.inner == 0 && !self.is_value {
                    self.start(at + 1);
                }
            }
        }
        Some(())
    }

    /// Goes on after two branches of a conditional, of which one is compiled. `None`
    /// when what follows is in a function after one of them only.
    fn join(&mut self, other: &Self) -> Option<()> {
        if (self.inner > 0) != (other.inner > 0) || self.parens != other.parens {
            return None;
        }
        self.head = self.head.max(other.head);
        self.is_value &= other.is_value;
        self.is_function &= other.is_function;
        self.is_scope |= other.is_scope;
        self.has_type_keyword |= other.has_type_keyword;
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
            _ if token.kind == Kind::Directive => return None,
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

/// Words that stand in front of a name and are no type, so that the name can be the
/// one of a macro: `static DEFINE(int alpha)`.
const NO_TYPES: [&str; 20] = [
    "static",
    "extern",
    "inline",
    "typedef",
    "virtual",
    "constexpr",
    "consteval",
    "explicit",
    "friend",
    "register",
    "const",
    "volatile",
    "mutable",
    "public",
    "protected",
    "private",
    "using",
    "return",
    "else",
    "typename",
];

/// Whether the parenthesis at `open` follows the name of a function: one with a type
/// in front of it, that is not written like a macro or an attribute.
fn is_declarator(tokens: &[Token<'_>], head: usize, open: usize) -> bool {
    let Some(name) = open.checked_sub(1).filter(|&name| name > head) else {
        return false;
    };
    let before = tokens[name - 1];
    let is_name = tokens[name].kind == Kind::Word
        && tokens[name].text.contains(char::is_lowercase)
        && !matches!(
            tokens[name].text,
            "__attribute__" | "__attribute" | "__declspec" | "alignas" | "_Alignas" | "decltype"
        );
    let has_type = match before.kind {
        Kind::Word => !NO_TYPES.contains(&before.text),
        _ => matches!(before.text, "*" | "&" | ">" | ":" | "~" | "]" | ")"),
    };
    is_name && has_type
}

/// Where the list ends that starts at `open`.
fn end_of_list(tokens: &[Token<'_>], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (at, token) in tokens.iter().enumerate().skip(open) {
        match token.text {
            _ if token.kind == Kind::Word => {}
            // What a branch of a conditional holds can close it.
            _ if token.kind == Kind::Directive => return None,
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => depth = depth.checked_sub(1)?,
            _ => {}
        }
        if depth == 0 {
            return Some(at);
        }
    }
    None
}

/// Reads the list that starts at `open`, and returns where it ends. A parameter has
/// a type and a name, which declare nothing here. What stands alone can be the
/// argument of a macro, as in `int define(alpha)`.
fn scan_parameters(tokens: &[Token<'_>], open: usize, found: &mut Vec<usize>) -> Option<usize> {
    let (mut open, mut end) = (open, end_of_list(tokens, open)?);
    let words = |from: usize, to: usize| (from..to).filter(|&at| tokens[at].kind == Kind::Word);
    if tokens.get(end + 1).is_some_and(|token| token.text == "(") {
        // `typedef int (CALLBACK *alpha)(int a);` has the name in the first of two.
        found.extend(words(open, end));
        open = end + 1;
        end = end_of_list(tokens, open)?;
    }
    let mut depth = 0usize;
    let mut start = open + 1;
    for at in open + 1..=end {
        match tokens[at].text {
            "," if depth == 0 => {}
            _ if at == end => {}
            "(" | "[" | "{" => {
                depth += 1;
                continue;
            }
            ")" | "]" | "}" => {
                depth -= 1;
                continue;
            }
            _ => continue,
        }
        // `DECLARE(int alpha, (int a))` is no list of parameters.
        if at > start && tokens[start].text == "(" {
            found.extend(words(open, end));
            break;
        }
        if at == start + 1 || tokens.get(start).is_some_and(|t| t.kind == Kind::Mark) {
            found.extend(words(start, at));
        }
        start = at + 1;
    }
    Some(end + 1)
}

/// The name of a macro and the words of its text, which can declare something where it
/// is used. A statement and an expression cannot.
fn scan_macro(tokens: &[Token<'_>], name: usize, end: usize, found: &mut Vec<usize>) {
    if name >= end {
        return;
    }
    found.push(name);
    let has_arguments = tokens.get(name + 1).is_some_and(|open| {
        open.text == "(" && open.at == tokens[name].at + tokens[name].text.len()
    });
    let body = match has_arguments {
        true => (name..end)
            .find(|&at| tokens[at].text == ")")
            .map_or(end, |close| close + 1),
        false => name + 1,
    };
    let is_statement = body < end && tokens[body].text == "do";
    // `(alpha)` can be a name.
    let is_expression = end > body + 3
        && tokens[body].text == "("
        && end_of_list(&tokens[..end], body) == Some(end - 1);
    if !is_statement && !is_expression {
        found.extend((body..end).filter(|&at| tokens[at].kind == Kind::Word));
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
            "struct W __attribute__((packed)) { void alpha(); };",
            "struct W PACKED(4) { void alpha(); };",
            "struct alignas(8) W { void alpha(); };",
            "enum class E : U(8) { alpha };",
            "class API W : public MIXIN(W) { public: int alpha(int a); };",
            "class API W : public mixin(W) { public: int alpha(int a); };",
            "class W : public decltype(f(0)) { int alpha(int a); };",
            "DECLARE_INTERFACE_(W, IUnknown) { int alpha(int a); };",
            "TEST(a, b) { alpha(); }",
            "typedef int (WINAPI *alpha)(int a, int b);",
            "typedef LRESULT (CALLBACK *alpha)(int a);",
            "static int (WINAPI alpha)(int a) { return a; }",
            "static int (__stdcall *alpha[3])(int);",
            "static PROTO(int alpha, (int a))\n{\n\treturn a;\n}",
            "static proto(int alpha, int a);",
            "int beta __p((int alpha));",
            "static THREAD_LOCAL(int alpha);",
            "API THREAD_LOCAL(int alpha);",
            "static PyObject *METHOD(Foo::alpha)(int a) { return 0; }",
            "static PyObject *method(Foo::alpha)(int a) { return 0; }",
            "#define OPS(X) X(alpha) X(beta)",
            "#define impl alpha\nint __init impl(int a) { return a; }",
            "#define impl (alpha)",
            "#pragma weak alpha = beta",
            // What follows is in a function with one half of the conditional only.
            "#ifdef A\nvoid f(int a) {\n#endif\nint alpha();\n#ifdef A\n}\n#endif",
            "#ifdef A\nvoid f(int a) {\n#else\nstruct s {\n#endif\nint alpha();\n};",
            "void f(int a,\n#ifdef A\n  int b) { g(); }\n#else\n  long b);\n#endif\nint alpha();",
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
            "#define F(a, b) ((a) + alpha(b))",
            "struct alignas(8) W { int a; };\nint f(int a) { alpha(); }",
            "struct s *W::f(int alpha) { return alpha(); }",
            "bool W::operator()(int alpha) const { return alpha(); }",
            "#if A\nint f(int a) {\n#else\nint f(long a) {\n#endif\n  return alpha();\n}",
            "struct s *f(struct t *a)\n{\n\tif (a) { alpha(); }\n}",
        ] {
            assert!(!names(text).contains(&"alpha"), "{text}: {:?}", names(text));
        }
    }

    /// Nothing here is C. It must end, and quickly.
    #[test]
    fn a_text_that_is_no_source_is_read_in_bounded_time() {
        let n = 200_000;
        let is_quick = |text: &str, what: &str| {
            let started = std::time::Instant::now();
            for_each_declarable(text, |_| {});
            let took = started.elapsed();
            assert!(
                took < std::time::Duration::from_secs(20),
                "{what:?} took {took:?}"
            );
        };
        let units = [
            "{",
            "}",
            "(",
            ")",
            "#if a\n",
            "#else\n",
            "#endif\n",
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
            "a b(",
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
            "a {\n",
            "a b(c) {\n",
            "#define a (b\n",
            ":",
            "a b(c)(",
        ];
        for unit in units {
            is_quick(&unit.repeat(n), unit);
            // Each branch of a conditional starts where the first one does.
            is_quick(&format!("#if a\n{unit}\n").repeat(900), unit);
            for head in ["#if a\n", "a b(c) {\n", "a b {\n", "a b(", "int a = "] {
                let text = format!("{head}{}", format!("#else\n{unit}\n").repeat(n));
                is_quick(&text, &format!("{head}{unit}"));
            }
        }
    }
}
