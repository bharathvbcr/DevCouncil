//! Enough JSON for the parity fixture. Anything else in the file fails the test.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

pub enum Json {
    Bool(bool),
    Number(f64),
    Text(String),
    List(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl Json {
    pub fn find(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Object(o) => o.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => panic!("not an object"),
        }
    }
    pub fn get(&self, key: &str) -> &Json {
        self.find(key).unwrap_or_else(|| panic!("no key {key}"))
    }
    pub fn text(&self) -> &str {
        match self {
            Json::Text(s) => s,
            _ => panic!("not a string"),
        }
    }
    pub fn number(&self) -> f64 {
        match self {
            Json::Number(n) => *n,
            _ => panic!("not a number"),
        }
    }
    pub fn bool(&self) -> bool {
        match self {
            Json::Bool(b) => *b,
            _ => panic!("not a bool"),
        }
    }
    pub fn list(&self) -> &[Json] {
        match self {
            Json::List(l) => l,
            _ => panic!("not a list"),
        }
    }
}

pub fn parse(text: &str) -> Json {
    let mut p = text.chars().peekable();
    let v = value(&mut p);
    space(&mut p);
    assert!(p.next().is_none(), "text after the JSON value");
    v
}

type Chars<'a> = std::iter::Peekable<std::str::Chars<'a>>;

fn space(p: &mut Chars) {
    while p.next_if(|c| c.is_whitespace()).is_some() {}
}

fn want(p: &mut Chars, c: char) {
    space(p);
    assert_eq!(p.next(), Some(c));
}

/// Consumes `end` or a comma; true when the list or object is over.
fn over(p: &mut Chars, end: char, first: bool) -> bool {
    space(p);
    if p.next_if_eq(&end).is_some() {
        return true;
    }
    if !first {
        want(p, ',');
        space(p);
    }
    false
}

fn value(p: &mut Chars) -> Json {
    space(p);
    match p.peek().expect("a value") {
        '{' => {
            p.next();
            let mut out = Vec::new();
            while !over(p, '}', out.is_empty()) {
                let key = string(p);
                want(p, ':');
                out.push((key, value(p)));
            }
            Json::Object(out)
        }
        '[' => {
            p.next();
            let mut out = Vec::new();
            while !over(p, ']', out.is_empty()) {
                out.push(value(p));
            }
            Json::List(out)
        }
        '"' => Json::Text(string(p)),
        _ => {
            let mut word = String::new();
            while let Some(c) = p.next_if(|c| c.is_ascii_alphanumeric() || "+-.".contains(*c)) {
                word.push(c);
            }
            match word.as_str() {
                "true" => Json::Bool(true),
                "false" => Json::Bool(false),
                n => Json::Number(n.parse().unwrap_or_else(|_| panic!("bad value {n:?}"))),
            }
        }
    }
}

fn string(p: &mut Chars) -> String {
    want(p, '"');
    let mut out = String::new();
    loop {
        match p.next().expect("a closing quote") {
            '"' => return out,
            '\\' => match p.next() {
                Some(c @ ('"' | '\\' | '/')) => out.push(c),
                other => panic!("escape {other:?} is not handled"),
            },
            c => out.push(c),
        }
    }
}
