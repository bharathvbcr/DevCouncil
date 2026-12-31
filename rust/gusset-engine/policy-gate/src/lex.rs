//! Reads a shell script into the commands it holds.
//!
//! It follows bash's grammar where a mistake would hide a command: quotes,
//! escapes, line continuations, comments, here-documents, substitutions and
//! `${..}`. All of them are read by one lexer on one stream, so a quote inside
//! a substitution or a comment cannot shift where the next command begins.
//! Where shells disagree, or where reading on needs more of the grammar than
//! there is here, it stops with [`Stop::Unreadable`].

use std::iter::Peekable;
use std::str::Chars;

/// Why a scan ends early.
pub(crate) enum Stop {
    /// Found something destructive.
    Deny(&'static str),
    /// Could not read the command.
    Unreadable(&'static str),
    /// The caller stopped waiting.
    Cancelled(String),
}

pub(crate) type Scan = Result<(), Stop>;

/// Deepest nesting of scripts in scripts.
pub(crate) const MAX_DEPTH: usize = 16;

const UNCLOSED: Stop = Stop::Unreadable("a quote or a substitution is not closed");
const HEREDOC: Stop = Stop::Unreadable("a here-document the scan does not read");

/// `<`, `>` and their longer forms.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Redirect {
    pub reads: bool,
    pub writes: bool,
    /// `<<`, and whether it is `<<-`.
    here: Option<bool>,
}

/// One shell word after quotes are removed.
#[derive(Debug, Default, Clone)]
pub(crate) struct Word {
    /// What is known of the word: an expansion adds nothing to it.
    pub text: String,
    /// Holds a variable or a substitution, so its value is not known here.
    pub expands: bool,
    /// The expansion can become several words, or none.
    pub splits: bool,
    /// Holds an unquoted `*`, `?`, `[` or `{`.
    pub glob: bool,
    /// Part of it was quoted or escaped.
    pub quoted: bool,
    /// The redirection before it, if it names a file.
    pub redirect: Option<Redirect>,
}

impl Word {
    pub fn lower(&self) -> String {
        self.text.to_lowercase()
    }

    /// The word itself, with nothing quoted or expanded.
    fn is(&self, text: &str) -> bool {
        !self.quoted && !self.expands && self.text == text
    }

    /// An assignment, a reserved word or a redirection before a command.
    pub fn precedes_command(&self) -> bool {
        self.redirect.is_some() || is_assignment(&self.text) || is_reserved(&self.text)
    }
}

fn is_reserved(text: &str) -> bool {
    matches!(
        text,
        "if" | "then" | "else" | "elif" | "while" | "until" | "do" | "!" | "{" | "}"
    )
}

pub(crate) fn is_assignment(text: &str) -> bool {
    text.split_once('=').is_some_and(|(name, _)| {
        let name = name.strip_suffix('+').unwrap_or(name);
        let name = match name.split_once('[') {
            Some((array, index)) if index.ends_with(']') => array,
            _ => name,
        };
        name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// One simple command, or the start of a function.
#[derive(Debug, Default)]
pub(crate) struct Command {
    pub words: Vec<Word>,
    /// Reads what the command before it writes.
    pub piped: bool,
    /// Runs beside the next command: `|` or `&` follows it.
    pub beside: bool,
    /// How many groups are open around it.
    pub level: usize,
    /// The name of the function whose body follows, one level deeper.
    pub defines: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum Group {
    Paren,
    Brace,
    /// `a=(..)`, whose words are data.
    Array,
}

struct Heredoc {
    end: String,
    strip: bool,
    quoted: bool,
}

/// The state of one list of commands. A substitution starts a new one.
#[derive(Default)]
struct List {
    commands: Vec<Command>,
    words: Vec<Word>,
    /// How many of `words` precede the command itself.
    prefix: usize,
    word: Option<Word>,
    piped: bool,
    redirect: Option<Redirect>,
    groups: Vec<Group>,
    heredocs: Vec<Heredoc>,
    /// Inside a substitution.
    nested: bool,
    case: bool,
    /// Where a command began if `&>` is `&` and `>`, as in a plain POSIX shell.
    split: Option<usize>,
    /// After `name[`: an index may hold `<<` and `#` as operators.
    index: bool,
}

/// See the module documentation.
pub(crate) struct Lexer<'a> {
    rest: Peekable<Chars<'a>>,
    list: List,
    depth: usize,
    /// Reading the body of a here-document.
    here: bool,
    /// Every list of commands found, the outermost last.
    pub lists: Vec<Vec<Command>>,
    /// Text between backticks: scripts of their own.
    pub scripts: Vec<String>,
    /// Text that is not run as it stands: comments, here-documents and
    /// arithmetic. Some shells read these differently.
    pub texts: Vec<String>,
}

impl<'a> Lexer<'a> {
    pub fn new(input: &'a str) -> Self {
        Self {
            rest: input.chars().peekable(),
            list: List::default(),
            depth: 0,
            here: false,
            lists: Vec::new(),
            scripts: Vec::new(),
            texts: Vec::new(),
        }
    }

    /// Reads all of the input.
    pub fn run(&mut self) -> Scan {
        self.commands(false)?;
        let list = std::mem::take(&mut self.list);
        self.lists.push(list.commands);
        Ok(())
    }

    /// The next character, over any `\` and newline before it.
    fn peek(&mut self) -> Option<char> {
        while self.rest.peek() == Some(&'\\') {
            let mut ahead = self.rest.clone();
            ahead.next();
            if ahead.next() != Some('\n') {
                break;
            }
            self.rest = ahead;
        }
        self.rest.peek().copied()
    }

    fn take(&mut self, want: impl Fn(char) -> bool) -> Option<char> {
        self.peek()
            .filter(|c| want(*c))
            .and_then(|_| self.rest.next())
    }

    /// The next character inside a quote or a substitution. A line that ends
    /// there while a here-document waits for its body is read differently by
    /// different shells.
    fn inner(&mut self) -> Result<char, Stop> {
        let c = self.rest.next().ok_or(UNCLOSED)?;
        if c == '\n' && !self.list.heredocs.is_empty() {
            return Err(HEREDOC);
        }
        Ok(c)
    }

    fn current(&mut self) -> &mut Word {
        let redirect = &mut self.list.redirect;
        self.list.word.get_or_insert_with(|| Word {
            redirect: redirect.take(),
            ..Word::default()
        })
    }

    fn quoted(&mut self) -> &mut Word {
        let word = self.current();
        word.quoted = true;
        word
    }

    fn expanded(&mut self, splits: bool) {
        let word = self.current();
        word.expands = true;
        word.splits |= splits;
    }

    fn at_start(&self) -> bool {
        self.list.words.len() == self.list.prefix
    }

    /// The command read so far is `name` or `function name`.
    fn function_name(&self, last: Option<&Word>) -> Option<String> {
        let words = self.list.words.get(self.list.prefix..)?;
        let name = match (words, last) {
            ([name], None) => name,
            ([], Some(name)) => name,
            ([f, name], None) | ([f], Some(name)) if f.is("function") => name,
            _ => return None,
        };
        (name.redirect.is_none() && !name.text.is_empty()).then(|| name.text.clone())
    }

    fn define(&mut self, name: String) -> Scan {
        self.list.word = None;
        self.list.words.truncate(self.list.prefix);
        self.end_command(false, false)?;
        self.list.commands.push(Command {
            level: self.list.groups.len(),
            defines: Some(name),
            ..Command::default()
        });
        Ok(())
    }

    fn end_word(&mut self) -> Scan {
        let Some(word) = self.list.word.take() else {
            return Ok(());
        };
        if let Some(strip) = word.redirect.and_then(|r| r.here) {
            if word.expands || word.text.contains('\n') {
                return Err(HEREDOC);
            }
            self.list.heredocs.push(Heredoc {
                end: word.text,
                strip,
                quoted: word.quoted,
            });
            return Ok(());
        }
        let start = self.at_start();
        if word.redirect.is_none() {
            // The `)` of a pattern would be taken for the end of `$(`.
            if self.list.nested && (word.is("case") || word.is("in")) {
                if self.list.case || (start && word.text == "case") {
                    return Err(Stop::Unreadable("a case inside a substitution"));
                }
                self.list.case = word.text == "case";
            }
            if word.is("{") {
                let words = self.list.words.get(self.list.prefix..);
                if words.is_some_and(|w| w.first().is_some_and(|f| f.is("function"))) {
                    if let Some(name) = self.function_name(None) {
                        self.define(name)?;
                    }
                }
                if self.at_start() {
                    self.list.groups.push(Group::Brace);
                }
            }
            if start && word.is("}") && self.list.groups.last() == Some(&Group::Brace) {
                self.list.groups.pop();
            }
        }
        if self.at_start() && word.precedes_command() {
            self.list.prefix += 1;
        }
        self.list.words.push(word);
        Ok(())
    }

    /// Ends a command. A pipe with nothing after it yet feeds the next one.
    fn end_command(&mut self, pipes: bool, beside: bool) -> Scan {
        self.end_word()?;
        let list = &mut self.list;
        list.redirect = None;
        list.prefix = 0;
        let words = std::mem::take(&mut list.words);
        let rest = list.split.take().and_then(|at| words.get(at..));
        if let Some(rest) = rest.filter(|r| r.iter().any(|w| w.redirect.is_none())) {
            list.commands.push(Command {
                words: rest.to_vec(),
                level: list.groups.len(),
                ..Command::default()
            });
        }
        if words.is_empty() {
            list.piped |= pipes;
            return Ok(());
        }
        if list.groups.last() != Some(&Group::Array) {
            list.commands.push(Command {
                words,
                piped: list.piped,
                beside,
                level: list.groups.len(),
                defines: None,
            });
        }
        list.piped = pipes;
        Ok(())
    }

    /// Reads commands up to the end, or up to the `)` of a substitution.
    fn commands(&mut self, closes: bool) -> Scan {
        while let Some(c) = self.rest.next() {
            if matches!(c, ';' | '|' | '&' | '<' | '>' | '(')
                && self.list.groups.last() == Some(&Group::Array)
            {
                // An error to bash, which then runs the next line.
                return Err(Stop::Unreadable("an array the scan does not read"));
            }
            match c {
                '\\' => match self.rest.next() {
                    Some('\n') => {}
                    Some(next) => self.quoted().text.push(next),
                    None => self.quoted().text.push('\\'),
                },
                '\'' => self.single()?,
                '"' => self.double()?,
                '`' => self.backtick(false)?,
                '$' => self.dollar(false)?,
                '#' if self.list.word.is_none() => self.comment()?,
                ' ' | '\t' => self.end_word()?,
                '\r' if matches!(self.rest.peek(), None | Some('\n')) => self.end_word()?,
                '\r' => return Err(Stop::Unreadable("command holds a control character")),
                '\n' => {
                    self.end_command(false, false)?;
                    self.heredocs()?;
                }
                ';' => self.end_command(false, false)?,
                '(' => self.open()?,
                ')' => {
                    self.end_command(false, false)?;
                    while self.list.groups.last() == Some(&Group::Brace) {
                        self.list.groups.pop();
                    }
                    if self.list.groups.pop().is_none() && closes {
                        return if self.list.heredocs.is_empty() {
                            Ok(())
                        } else {
                            Err(HEREDOC)
                        };
                    }
                }
                '|' => {
                    let or = self.take(|c| c == '|').is_some();
                    self.take(|c| c == '&');
                    self.end_command(!or, !or)?;
                }
                '&' if self.peek() == Some('>') => {
                    self.end_word()?;
                    self.list.split.get_or_insert(self.list.words.len());
                }
                '&' => {
                    let and = self.take(|c| c == '&').is_some();
                    self.end_command(false, !and)?;
                }
                '>' | '<' => self.redirect(c)?,
                c => {
                    let word = self.current();
                    word.glob |=
                        matches!(c, '*' | '?' | '[') || (c == '{' && !word.text.is_empty());
                    let index = c == '[' && !word.text.is_empty();
                    word.text.push(c);
                    // A brace list at the start of a word, not the `{` keyword.
                    word.glob |= word.text.len() > 1 && word.text.starts_with('{');
                    self.list.index = (self.list.index || index) && c != ']';
                }
            }
        }
        if closes || self.list.groups.contains(&Group::Array) {
            return Err(UNCLOSED);
        }
        self.end_command(false, false)?;
        if self.list.heredocs.is_empty() {
            Ok(())
        } else {
            Err(HEREDOC)
        }
    }

    /// To the end of the line.
    fn comment(&mut self) -> Scan {
        if self.list.index {
            return Err(Stop::Unreadable("an array index the scan does not read"));
        }
        let mut text = String::new();
        while let Some(c) = self.rest.next_if(|c| *c != '\n') {
            text.push(c);
        }
        self.texts.push(text);
        Ok(())
    }

    /// An unquoted `(`.
    fn open(&mut self) -> Scan {
        if let Some(name) = self.function_name(self.list.word.as_ref()) {
            let mut ahead = self.rest.clone();
            while ahead.next_if(|c| matches!(c, ' ' | '\t')).is_some() {}
            if ahead.next() == Some(')') {
                self.rest = ahead;
                return self.define(name);
            }
        }
        let mut group = Group::Paren;
        let double = self.peek() == Some('(');
        match &self.list.word {
            None if double => {
                self.rest.next();
                self.arithmetic()?;
                return self.end_command(false, false);
            }
            None => {}
            Some(w)
                if !w.quoted && !w.expands && w.text.ends_with('=') && is_assignment(&w.text) =>
            {
                group = Group::Array;
            }
            Some(w) if !w.quoted && !w.expands && is_reserved(&w.text) => {}
            // `!(..)`, `@(..)` and the calls of other languages.
            Some(_) => {
                return Err(Stop::Unreadable(
                    "a pattern or a call the scan does not read",
                ))
            }
        }
        self.end_command(false, false)?;
        self.list.groups.push(group);
        Ok(())
    }

    /// `<`, `>` and what may follow them.
    fn redirect(&mut self, first: char) -> Scan {
        // The `2` of `2>file` is a descriptor, not a word.
        self.list.word = self
            .list
            .word
            .take()
            .filter(|w| w.quoted || w.expands || !w.text.chars().all(|c| c.is_ascii_digit()));
        self.end_word()?;
        if self.take(|c| c == '(').is_some() {
            self.substitution()?;
            self.expanded(false);
            return Ok(());
        }
        let mut operator = String::from(first);
        while !operator.ends_with(['&', '|']) {
            let Some(next) = self.take(|c| matches!(c, '<' | '>' | '&' | '|')) else {
                break;
            };
            operator.push(next);
        }
        let mut here = None;
        if operator == "<<" {
            if self.list.index {
                return Err(HEREDOC);
            }
            here = Some(self.take(|c| c == '-').is_some());
        }
        self.list.redirect = Some(Redirect {
            reads: first == '<',
            writes: operator.contains('>'),
            here,
        });
        Ok(())
    }

    /// Reads the bodies of the here-documents of the line that just ended.
    fn heredocs(&mut self) -> Scan {
        for here in std::mem::take(&mut self.list.heredocs) {
            let mut body = String::new();
            loop {
                let mut line = String::new();
                let mut last = String::new();
                let mut joined = false;
                if self.rest.peek().is_none() {
                    return Err(HEREDOC);
                }
                while let Some(c) = self.rest.next() {
                    match c {
                        '\n' => break,
                        '\\' if !here.quoted => match self.rest.next() {
                            Some('\n') => {
                                joined = true;
                                last.clear();
                            }
                            next => {
                                line.push(c);
                                line.extend(next);
                                last.push(c);
                                last.extend(next);
                            }
                        },
                        c => {
                            line.push(c);
                            last.push(c);
                        }
                    }
                }
                let tabs = |s: &'_ str| match here.strip {
                    true => s.trim_start_matches('\t').to_string(),
                    false => s.to_string(),
                };
                let line = tabs(&line);
                // Shells differ on a joined line that looks like the end.
                if joined && (line == here.end || tabs(&last) == here.end) {
                    return Err(HEREDOC);
                }
                if line == here.end {
                    break;
                }
                body.push_str(&line);
                body.push('\n');
            }
            if !here.quoted {
                let mut inside = Lexer::new(&body);
                inside.here = true;
                inside.depth = self.depth;
                inside.expansions()?;
                self.lists.append(&mut inside.lists);
                self.scripts.append(&mut inside.scripts);
                self.texts.append(&mut inside.texts);
            }
            self.texts.push(body);
        }
        Ok(())
    }

    /// The substitutions in the body of a here-document.
    fn expansions(&mut self) -> Scan {
        while let Some(c) = self.rest.next() {
            match c {
                '\\' => {
                    self.rest.next();
                }
                '`' => self.backtick(true)?,
                '$' => self.dollar(true)?,
                _ => {}
            }
        }
        Ok(())
    }

    fn single(&mut self) -> Scan {
        self.quoted();
        loop {
            match self.inner()? {
                '\'' => return Ok(()),
                c => self.current().text.push(c),
            }
        }
    }

    fn double(&mut self) -> Scan {
        self.quoted();
        loop {
            match self.inner()? {
                '"' => return Ok(()),
                '`' => self.backtick(true)?,
                '$' => self.dollar(true)?,
                '\\' => match self.inner()? {
                    '\n' => {}
                    c @ ('"' | '\\' | '$' | '`') => self.current().text.push(c),
                    c => self.current().text.extend(['\\', c]),
                },
                c => self.current().text.push(c),
            }
        }
    }

    fn backtick(&mut self, quoted: bool) -> Scan {
        self.not_in_delimiter()?;
        let mut body = String::new();
        loop {
            match self.inner()? {
                '`' => break,
                '\\' => match self.inner()? {
                    c @ ('`' | '\\' | '$') => body.push(c),
                    '"' if quoted => {
                        return Err(Stop::Unreadable("a quote the scan does not read"));
                    }
                    c => body.extend(['\\', c]),
                },
                c => body.push(c),
            }
        }
        self.scripts.push(body);
        self.expanded(!quoted);
        Ok(())
    }

    /// Shells do not agree on expansions in the word after `<<`.
    fn not_in_delimiter(&self) -> Scan {
        let word = self.list.word.as_ref().and_then(|w| w.redirect);
        match word.or(self.list.redirect).and_then(|r| r.here) {
            Some(_) => Err(HEREDOC),
            None => Ok(()),
        }
    }

    fn dollar(&mut self, quoted: bool) -> Scan {
        self.not_in_delimiter()?;
        match self.peek() {
            Some('\'') if !quoted => {
                self.rest.next();
                self.ansi_c()
            }
            Some('"') if !quoted => Ok(()),
            Some('(') => {
                self.rest.next();
                if self.take(|c| c == '(').is_some() {
                    self.arithmetic()?;
                } else {
                    self.substitution()?;
                }
                self.expanded(!quoted);
                Ok(())
            }
            Some('{') => {
                self.rest.next();
                self.braced(quoted)
            }
            Some('[') => Err(Stop::Unreadable("arithmetic the scan does not read")),
            Some(c) if c.is_ascii_alphabetic() || c == '_' => {
                while self
                    .take(|c| c.is_ascii_alphanumeric() || c == '_')
                    .is_some()
                {}
                self.expanded(!quoted);
                Ok(())
            }
            Some(c) if c.is_ascii_digit() || "@*#?$!-".contains(c) => {
                self.rest.next();
                self.expanded(!quoted || c == '@');
                Ok(())
            }
            _ => {
                self.current().text.push('$');
                Ok(())
            }
        }
    }

    /// Counts one level in. Everything that recurses goes through here, so no
    /// input can use up the stack.
    fn deeper(&mut self) -> Scan {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(Stop::Unreadable("command nests too deeply"));
        }
        Ok(())
    }

    /// The rest of `$(..)`, `<(..)` or `>(..)`, as a list of its own.
    fn substitution(&mut self) -> Scan {
        self.not_in_delimiter()?;
        if !self.list.heredocs.is_empty() {
            return Err(HEREDOC);
        }
        self.deeper()?;
        let outer = std::mem::take(&mut self.list);
        let here = std::mem::take(&mut self.here);
        self.list.nested = true;
        self.commands(true)?;
        let inner = std::mem::replace(&mut self.list, outer);
        self.here = here;
        self.lists.push(inner.commands);
        self.depth -= 1;
        Ok(())
    }

    /// The rest of `((..))`.
    fn arithmetic(&mut self) -> Scan {
        self.deeper()?;
        let word = self.list.word.take();
        let mut depth = 0usize;
        let mut text = String::new();
        loop {
            let c = self.inner()?;
            match c {
                '(' => depth += 1,
                ')' if depth > 0 => depth -= 1,
                ')' if self.take(|c| c == ')').is_some() => break,
                '\\' if self.rest.next_if_eq(&'\n').is_some() => continue,
                // `((a) | b)` is two subshells.
                ')' | '\'' | '"' | '\\' => {
                    return Err(Stop::Unreadable("arithmetic the scan does not read"));
                }
                '$' => self.dollar(true)?,
                '`' => self.backtick(true)?,
                _ => {}
            }
            text.push(c);
        }
        self.depth -= 1;
        self.texts.push(text);
        self.list.word = word;
        Ok(())
    }

    /// The rest of `${..}`: its first unquoted `}` closes it.
    fn braced(&mut self, quoted: bool) -> Scan {
        let unread = || Stop::Unreadable("an expansion the scan does not read");
        // `${ command; }` runs it.
        if self.peek().is_none_or(|c| c.is_whitespace() || c == '|') {
            return Err(unread());
        }
        self.deeper()?;
        let known = self.current().text.len();
        let mut list = false;
        loop {
            match self.inner()? {
                '}' => break,
                '\\' => {
                    self.inner()?;
                }
                '{' => return Err(unread()),
                // A quote inside a quoted expansion means different things
                // after different operators.
                '\'' if quoted => return Err(unread()),
                '\'' => self.single()?,
                '"' if self.here => return Err(unread()),
                '"' => self.double()?,
                '`' => self.backtick(quoted)?,
                '$' => self.dollar(quoted)?,
                '<' | '>' if self.peek() == Some('(') => {
                    if quoted {
                        return Err(unread());
                    }
                    self.rest.next();
                    self.substitution()?;
                }
                c => list |= c == '@',
            }
        }
        self.depth -= 1;
        self.current().text.truncate(known);
        self.expanded(!quoted || list);
        Ok(())
    }

    /// The rest of `$'...'`, decoded.
    fn ansi_c(&mut self) -> Scan {
        self.quoted();
        loop {
            let c = match self.inner()? {
                '\'' => return Ok(()),
                '\\' => match self.inner()? {
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    'x' => self.code(16, 2, 0)?,
                    'u' => self.code(16, 4, 0)?,
                    'U' => self.code(16, 8, 0)?,
                    c @ '0'..='7' => self.code(8, 2, c.to_digit(8).unwrap_or_default())?,
                    c @ ('\\' | '"' | '?') => c,
                    // A plain POSIX shell has no `$'..'` and ends it here.
                    _ => return Err(Stop::Unreadable("an escape the scan does not read")),
                },
                c => c,
            };
            self.current().text.push(c);
        }
    }

    fn code(&mut self, radix: u32, most: usize, first: u32) -> Result<char, Stop> {
        let mut value = first;
        for _ in 0..most {
            let Some(digit) = self.rest.next_if(|c| c.is_digit(radix)) else {
                break;
            };
            value = value.wrapping_mul(radix) + digit.to_digit(radix).unwrap_or_default();
        }
        char::from_u32(value)
            .filter(|c| !c.is_control() || matches!(c, '\t' | '\n' | '\r'))
            .ok_or(Stop::Unreadable("an escape the scan does not read"))
    }
}
