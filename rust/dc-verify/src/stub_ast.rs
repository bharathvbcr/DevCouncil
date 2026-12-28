//! AST-aware stub and test-rigor detection for Rust, Go, Python,
//! TypeScript/JavaScript, Java, and C#.
//!
//! `rigor::detect_stubs` used to be a per-added-line substring match, which is
//! what the Python AST detector it replaced had warned against: `todo!()`
//! inside a string literal blocked a task, an empty function body passed, and
//! a newly added test that asserted nothing or was skipped outright was
//! invisible. This module parses the changed file with the same tree-sitter
//! grammars `devmap-extract` builds and answers those questions from the tree.
//!
//! It only reports constructs the diff introduced: a placeholder whose line was
//! added, or a function or test whose declaration line was added. Everything
//! else in the file is somebody else's decision, exactly as for the substring
//! gate.
//!
//! Every language this module parses — Rust, Go, Python, TypeScript/JavaScript,
//! Java, and C# — runs both the placeholder/empty-body checks and the
//! skipped-/assert-free-test checks ([`Lang::has_test_rigor`]).
//!
//! When the file cannot be parsed cleanly — a language this module does not
//! know, a source it was not given, a syntax error — [`analyze`] returns
//! `None` and the caller falls back to the substring gate, whose findings are
//! labelled [`Strength::Derived`]. A parsed finding is [`Strength::Proven`],
//! except assert-free tests: "no assertion in this body" is a fact about the
//! tree, but "this test checks nothing" is not, because the body may call a
//! helper that asserts.

use std::collections::{HashMap, HashSet};

use tree_sitter::{Language, Node, Parser};

use crate::rigor::{STUB_MARKERS, Severity, Strength, thrown_placeholder};

/// The gate names this module reports under, beside `stub_detection`.
pub const GATE_ASSERT_FREE_TEST: &str = "assert_free_test";
pub const GATE_SKIPPED_TEST: &str = "skipped_test";
pub const GATE_RUNNER_HIJACK: &str = "runner_hijack";

/// A source larger than this is not parsed; the substring gate covers it.
pub const MAX_SOURCE_BYTES: usize = 2 << 20;

/// The languages this module parses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Rust,
    Go,
    Python,
    /// A `.pyi` file: Python's grammar, holding signatures only.
    PythonStub,
    TypeScript,
    Tsx,
    JavaScript,
    Jsx,
    Java,
    CSharp,
}

impl Lang {
    /// The language a repository path is written in, by extension.
    pub fn for_path(path: &str) -> Option<Lang> {
        let name = path.rsplit('/').next().unwrap_or(path);
        let (_, ext) = name.rsplit_once('.')?;
        match ext {
            "rs" => Some(Lang::Rust),
            "go" => Some(Lang::Go),
            "py" => Some(Lang::Python),
            "pyi" => Some(Lang::PythonStub),
            "ts" | "mts" | "cts" => Some(Lang::TypeScript),
            "tsx" => Some(Lang::Tsx),
            "js" | "mjs" | "cjs" => Some(Lang::JavaScript),
            "jsx" => Some(Lang::Jsx),
            "java" => Some(Lang::Java),
            "cs" => Some(Lang::CSharp),
            _ => None,
        }
    }

    /// Whether the skipped- and assert-free-test checks exist for this
    /// language.
    pub fn has_test_rigor(self) -> bool {
        let _ = self;
        true
    }

    fn grammar(self) -> Language {
        match self {
            Lang::Rust => tree_sitter_rust::LANGUAGE.into(),
            Lang::Go => tree_sitter_go::LANGUAGE.into(),
            Lang::Python | Lang::PythonStub => tree_sitter_python::LANGUAGE.into(),
            Lang::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Lang::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Lang::JavaScript | Lang::Jsx => tree_sitter_javascript::LANGUAGE.into(),
            Lang::Java => tree_sitter_java::LANGUAGE.into(),
            Lang::CSharp => tree_sitter_c_sharp::LANGUAGE.into(),
        }
    }

    /// Language key understood by [`dc_parse_repair::repair`], or `None` when
    /// no same-width grammar-gap repair applies.
    fn repair_lang(self) -> Option<&'static str> {
        match self {
            Lang::Rust => Some("rust"),
            Lang::Go => Some("go"),
            Lang::TypeScript => Some("typescript"),
            Lang::Tsx => Some("tsx"),
            _ => None,
        }
    }
}

/// One thing the tree showed. The caller attaches path and evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AstFinding {
    pub gate: &'static str,
    pub severity: Severity,
    pub strength: Strength,
    /// 1-based line in the post-change file.
    pub line: u32,
    /// The declaration line of the function a placeholder sits in, so an
    /// allow-stub marker above the function covers what is inside it. `None`
    /// for findings already anchored on a declaration.
    pub scope_line: Option<u32>,
    pub message: String,
}

/// The longest one parse may run. `ts_parser_parse` has no cost bound of its
/// own: a one-line 100 KB Python file took 16 s inside it and was then thrown
/// away for its syntax errors. The same bound `devmap-extract` puts on a parse.
pub const PARSE_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);

/// Why a file was not analysed by the tree. Each one sends the file to the
/// substring checks, and each is reported so the fallback is never silent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unparsed {
    /// Larger than [`MAX_SOURCE_BYTES`].
    TooLarge,
    /// The grammar could not be loaded or the parser returned no tree.
    NoTree,
    /// The parse ran past [`PARSE_BUDGET`] and was cancelled.
    OverBudget,
    /// The tree has syntax errors, so a construct in it could be misread.
    SyntaxError,
    /// A macro this file uses is imported from another file, so the tree it
    /// parsed cannot say whether that macro is a stub.
    UnresolvedMacroImport,
    /// A macro imported from another file, or an alias of a std stub macro, is
    /// called inside the token tree of another macro, which the tree does not
    /// parse into invocations.
    AliasInTokenTree,
    /// The alias walk was cut off at its cap, so the aliases it found are not
    /// all of them.
    AliasWalkBudget,
    /// No working-tree root was given, so the file's source was never looked for.
    NoRoot,
    /// The path leaves the working tree or runs through a symlink, so the source
    /// is not read.
    OutsideRoot,
    /// The file the diff changed is not in the working tree.
    SourceMissing,
    /// The path is not a regular file (a directory, a FIFO, a device).
    NotRegular,
    /// The file exists and could not be read.
    ReadError,
    /// The source does not hold the added lines where the diff says they are, so
    /// the working tree has moved on since the diff was taken.
    SourceStale,
    /// The file is in an executable or source code language with no AST grammar
    /// configured in `stub_ast`, so only weaker line checks ran on it.
    UnsupportedLanguage,
}

impl Unparsed {
    /// The reason as it is reported to the host.
    pub fn as_str(self) -> &'static str {
        match self {
            Unparsed::TooLarge => "source too large to parse",
            Unparsed::NoTree => "parser produced no tree",
            Unparsed::OverBudget => "parse exceeded its time budget",
            Unparsed::SyntaxError => "syntax error",
            Unparsed::UnresolvedMacroImport => {
                "macro imported from another file could not be resolved"
            }
            Unparsed::AliasInTokenTree => "alias-in-token-tree",
            Unparsed::AliasWalkBudget => "alias-walk-budget",
            Unparsed::NoRoot => "source not read: no working-tree root",
            Unparsed::OutsideRoot => "source not read: path outside the working tree",
            Unparsed::SourceMissing => "source not read: file missing",
            Unparsed::NotRegular => "source not read: not a regular file",
            Unparsed::ReadError => "source not read: unreadable",
            Unparsed::SourceStale => "source does not match the diff",
            Unparsed::UnsupportedLanguage => "unsupported language for AST stub analysis",
        }
    }
}

/// Parses `source` and reports the stubs and weak tests the diff introduced.
///
/// `added` holds the 1-based post-change line numbers the diff added. `None`
/// means the file was not analysed — too large, unparseable, or carrying a
/// syntax error — and the caller must fall back rather than read it as clean.
/// [`analyze_outcome`] says which.
pub fn analyze(lang: Lang, source: &str, added: &HashSet<u32>) -> Option<Vec<AstFinding>> {
    analyze_outcome(lang, source, added).ok()
}

/// [`analyze`], naming why a file was not analysed.
pub fn analyze_outcome(
    lang: Lang,
    source: &str,
    added: &HashSet<u32>,
) -> Result<Vec<AstFinding>, Unparsed> {
    analyze_within(lang, source, added, PARSE_BUDGET)
}

/// [`analyze_outcome`] with the parse budget as a parameter.
pub fn analyze_within(
    lang: Lang,
    source: &str,
    added: &HashSet<u32>,
    budget: std::time::Duration,
) -> Result<Vec<AstFinding>, Unparsed> {
    analyze_capped(
        lang,
        source,
        added,
        budget,
        MAX_SCOPE_CHECKS,
        &mut Steps::default(),
    )
}

/// What one analysis spent on the two bounded pre-passes, for a test to assert
/// on in place of a wall clock: a count is the same on a loaded machine and an
/// idle one. Never part of any output.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Steps {
    /// Nodes and leaves the alias walk visited (see `resolve_aliases`).
    alias_visits: usize,
    /// Scopes examined answering "is this macro defined here" (see `defined_at`).
    scope_checks: usize,
    /// A scope-check question found the cap spent.
    scope_checks_exhausted: bool,
}

/// [`analyze_within`] with the per-file scope-check cap as a parameter, so a
/// test can lower it, and `steps` filled in with what the pre-passes spent.
fn analyze_capped(
    lang: Lang,
    source: &str,
    added: &HashSet<u32>,
    budget: std::time::Duration,
    scope_checks: usize,
    steps: &mut Steps,
) -> Result<Vec<AstFinding>, Unparsed> {
    if source.len() > MAX_SOURCE_BYTES {
        return Err(Unparsed::TooLarge);
    }
    let mut parser = Parser::new();
    parser
        .set_language(&lang.grammar())
        .map_err(|_| Unparsed::NoTree)?;
    let deadline = std::time::Instant::now() + budget;
    let (tree, over_budget) = dc_parse_repair::parse_until(&mut parser, source, deadline);
    // A cancelled parse can hand back a partial tree describing a prefix of the
    // file; it is never read.
    if over_budget {
        return Err(Unparsed::OverBudget);
    }
    let mut tree = tree.ok_or(Unparsed::NoTree)?;
    if tree.root_node().has_error() {
        let repaired = lang.repair_lang().and_then(|repair_lang| {
            dc_parse_repair::repair(repair_lang, &mut parser, &tree, source, deadline)
        });
        match repaired {
            Some(repaired) if !repaired.tree.root_node().has_error() => {
                tree = repaired.tree;
            }
            _ => {
                if std::time::Instant::now() >= deadline {
                    return Err(Unparsed::OverBudget);
                }
                return Err(Unparsed::SyntaxError);
            }
        }
    }
    let root = tree.root_node();
    // The imports are read before the walk: the walk visits a call site before
    // a `use` that comes after it, and a `use` in a function or an inline
    // module names the macro for the whole file as far as this scan goes.
    let imports = if lang == Lang::Rust {
        RustImports::collect(root, source.as_bytes(), added, scope_checks)
    } else {
        RustImports::default()
    };
    let mut walker = Walker {
        lang,
        src: source.as_bytes(),
        added,
        imports: &imports,
        unresolved: false,
        token_tree: false,
        protocol_members: HashSet::new(),
        type_checking_blocks: HashSet::new(),
        type_checking: 0..0,
        out: Vec::new(),
    };
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        walker.visit(node);
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    *steps = Steps {
        alias_visits: imports.alias_visits,
        scope_checks: imports.scope_checks_spent.get(),
        scope_checks_exhausted: imports.scope_checks_exhausted.get(),
    };
    // What the tree proved wins. Only a file with nothing blocking in it is
    // degraded for a macro it could not read, so a degraded file is never also
    // one the scan already refused.
    let blocked = walker.out.iter().any(|f| f.severity == Severity::Blocking);
    if !blocked {
        if imports.over_budget || imports.scope_checks_exhausted.get() {
            return Err(Unparsed::AliasWalkBudget);
        }
        if walker.unresolved || imports.unresolved {
            return Err(Unparsed::UnresolvedMacroImport);
        }
        if walker.token_tree {
            return Err(Unparsed::AliasInTokenTree);
        }
    }
    walker
        .out
        .sort_by(|a, b| a.line.cmp(&b.line).then(a.gate.cmp(b.gate)));
    walker.out.dedup();
    Ok(walker.out)
}

struct Walker<'a> {
    lang: Lang,
    src: &'a [u8],
    added: &'a HashSet<u32>,
    imports: &'a RustImports,
    /// An added invocation named a macro this file imports from another file.
    unresolved: bool,
    /// An added line calls such a macro from inside another macro's token tree.
    token_tree: bool,
    /// Ids of the Python functions that are members of a Protocol class.
    protocol_members: HashSet<usize>,
    /// Ids of the Python `if TYPE_CHECKING:` blocks.
    type_checking_blocks: HashSet<usize>,
    /// Bytes of the outermost such block the walk is in, or was in last.
    type_checking: std::ops::Range<usize>,
    out: Vec<AstFinding>,
}

/// The crates whose `todo!`, `unimplemented!` and `panic!` are the stubs.
const STD_ROOTS: [&str; 3] = ["std", "core", "alloc"];
/// The macros an alias can stand for.
const STUB_MACROS: [&str; 3] = ["todo", "unimplemented", "panic"];
/// Bounds on one `use` tree, so a hostile file cannot make the pre-pass cost
/// more than the parse did. A tree past either is degraded, never half read.
const MAX_USE_DEPTH: usize = 32;
const MAX_USE_SEGMENTS: usize = 256;

/// A name as it is written, without the `r#` of a raw identifier.
fn strip_raw(name: &str) -> &str {
    name.trim_prefix("r#")
}

fn node_name(node: Node<'_>, src: &[u8]) -> String {
    strip_raw(node.utf8_text(src).unwrap_or("")).to_string()
}

/// The segments of a path node, leading `::` dropped and `r#` stripped:
/// `::core::r#todo` is `["core", "todo"]`.
fn path_segments(mut node: Node<'_>, src: &[u8]) -> Vec<String> {
    let mut reversed = Vec::new();
    loop {
        if node.kind() == "scoped_identifier" {
            if let Some(name) = node.child_by_field_name("name") {
                reversed.push(node_name(name, src));
            }
            match node.child_by_field_name("path") {
                Some(path) => node = path,
                None => break,
            }
        } else {
            reversed.push(node_name(node, src));
            break;
        }
    }
    reversed.reverse();
    reversed
}

/// One leaf of a `use` tree, or an `extern crate x as y;`: the path it imports
/// and the name it binds.
struct UseRecord {
    path: Vec<String>,
    alias: String,
    added: bool,
    public: bool,
}

impl UseRecord {
    /// The path with a leading `self` dropped: `use self::t as u` and
    /// `use t as u` name the same item.
    fn relative(&self) -> &[String] {
        match self.path.split_first() {
            Some((first, rest)) if first == "self" => rest,
            _ => &self.path,
        }
    }
}

/// The `macro_rules!` of one file, indexed for the question "is a macro called
/// `name` in textual scope at byte `at`".
///
/// A macro is visible from its end to the end of the block, module body or file
/// it is written in. Those scopes nest or are disjoint, so the distinct ones
/// form a tree; each scope keeps, per name, the end of its earliest definition
/// (the earliest is the only one that can matter). A question is then answered
/// by walking the scopes that hold `at` from the inside out, which is as deep
/// as the nesting and not as many as the definitions.
#[derive(Default)]
struct MacroScopes {
    /// Distinct scopes, by start ascending then end descending.
    scopes: Vec<std::ops::Range<usize>>,
    /// The scope each one is nested in.
    parent: Vec<Option<usize>>,
    /// Name, then scope, to the end of the earliest definition in that scope.
    earliest_end: HashMap<String, HashMap<usize, usize>>,
}

impl MacroScopes {
    fn build(defs: Vec<(String, std::ops::Range<usize>, usize)>) -> Self {
        let mut scopes: Vec<std::ops::Range<usize>> =
            defs.iter().map(|(_, scope, _)| scope.clone()).collect();
        scopes.sort_by(|a, b| a.start.cmp(&b.start).then(b.end.cmp(&a.end)));
        scopes.dedup();
        let mut parent = Vec::with_capacity(scopes.len());
        let mut open: Vec<usize> = Vec::new();
        for (index, scope) in scopes.iter().enumerate() {
            while open.last().is_some_and(|top| scopes[*top].end < scope.end) {
                open.pop();
            }
            parent.push(open.last().copied());
            open.push(index);
        }
        let mut earliest_end: HashMap<String, HashMap<usize, usize>> = HashMap::new();
        for (name, scope, end) in defs {
            // Every definition's scope was indexed above, so this always
            // finds it; a definition it could not find would only leave its
            // alias in force.
            let Ok(index) =
                scopes.binary_search_by(|s| s.start.cmp(&scope.start).then(scope.end.cmp(&s.end)))
            else {
                continue;
            };
            let slot = earliest_end
                .entry(name)
                .or_default()
                .entry(index)
                .or_insert(end);
            *slot = (*slot).min(end);
        }
        Self {
            scopes,
            parent,
            earliest_end,
        }
    }

    fn defines(&self, name: &str) -> bool {
        self.earliest_end.contains_key(name)
    }

    /// Where the walk outward from `at` starts: the last scope that starts at
    /// or before `at`. If it ends before `at` the scope holding `at` (if any)
    /// is one it is nested in, so the walk reaches it through `parent`. `None`
    /// when no indexed scope starts that early.
    fn innermost_candidate(&self, at: usize) -> Option<usize> {
        self.scopes
            .partition_point(|s| s.start <= at)
            .checked_sub(1)
    }
}

/// A cap on the `use` leaves one file is resolved from, and on the nodes the
/// resolution visits. A file past either is degraded, never half resolved.
const MAX_USE_RECORDS: usize = 50_000;
const MAX_ALIAS_VISITS: usize = 500_000;
/// A cap on the scopes examined answering "is this macro defined here" over one
/// file, summed over every invocation. A file past it is degraded, and the
/// question that hit the cap is answered "not defined", so an alias stays in
/// force: a hostile file can cost this scan at most this many checks.
const MAX_SCOPE_CHECKS: usize = 1_000_000;

/// What the `use` declarations, `extern crate`s, `mod x;` and `macro_rules!` of
/// one Rust file say about the macros its invocations name.
#[derive(Default)]
struct RustImports {
    /// An alias of a std stub macro: the name it binds, and the macro it is.
    aliases: HashMap<String, &'static str>,
    /// `std`, `core`, `alloc` and every name `use` or `extern crate` binds to
    /// one of them (`use std as s;`).
    roots: HashSet<String>,
    /// Lowercased names of the aliases of `todo!` and `unimplemented!`, which
    /// the token-tree lexer looks for beside the macros' own names.
    token_names: HashSet<String>,
    /// Names imported from `crate`, `super`, `self` or a module this file
    /// declares with `mod x;`, which is another file.
    local_names: HashSet<String>,
    local_mods: HashSet<String>,
    /// Macros this file defines, by name. A macro's body is scanned where it
    /// stands, so a call it resolves to is not another file's.
    macro_defs: MacroScopes,
    /// An added aliased `pub use` of std's `todo!` or `unimplemented!` makes
    /// the alias callable from files this scan is not reading, or a `use` tree
    /// was too large to read in full.
    unresolved: bool,
    /// The alias walk was cut off at a cap, so the aliases it found are not all.
    over_budget: bool,
    /// The scope-check cap for this file, and how much of it the invocations
    /// have spent. A query that finds the cap spent sets `scope_checks_exhausted`.
    scope_check_cap: usize,
    scope_checks_spent: std::cell::Cell<usize>,
    /// Visits the alias walk made, for [`Steps`].
    alias_visits: usize,
    scope_checks_exhausted: std::cell::Cell<bool>,
}

/// What a name the resolver has learnt stands for.
enum Learnt {
    /// `std`, `core`, `alloc`, or a name bound to one of them.
    Root,
    /// A name bound to a std stub macro.
    Stub(&'static str),
}

/// How far up a name's binding may move: `panic` is the weakest stub, and
/// `todo` and `unimplemented` are equal, so the first of them to bind a name
/// keeps it.
fn stub_rank(stub: &str) -> u8 {
    if stub == "panic" { 1 } else { 2 }
}

/// The macro among [`STUB_MACROS`] that `name` is.
fn stub_macro(name: &str) -> Option<&'static str> {
    STUB_MACROS.iter().copied().find(|m| *m == name)
}

impl RustImports {
    /// Reads the file's imports in one pass over the tree and one indexed walk
    /// over the `use` leaves, each leaf visited once per name that triggers it.
    fn collect(root: Node<'_>, src: &[u8], added: &HashSet<u32>, scope_check_cap: usize) -> Self {
        let mut records = Vec::new();
        let mut defs = Vec::new();
        let mut out = RustImports {
            scope_check_cap,
            ..RustImports::default()
        };
        // A walk over the named nodes, one at a time: every kind matched below
        // is a named node, so the anonymous punctuation need not be collected.
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            if records.len() > MAX_USE_RECORDS {
                out.over_budget = true;
                return out;
            }
            match node.kind() {
                "use_declaration" => {
                    let mut cursor = node.walk();
                    let public = node
                        .named_children(&mut cursor)
                        .any(|c| c.kind() == "visibility_modifier");
                    if let Some(argument) = node.child_by_field_name("argument") {
                        out.unresolved |= collect_use(argument, public, src, added, &mut records);
                    }
                }
                "extern_crate_declaration" => {
                    if let (Some(name), Some(alias)) = (
                        node.child_by_field_name("name"),
                        node.child_by_field_name("alias"),
                    ) {
                        records.push(UseRecord {
                            path: vec![node_name(name, src)],
                            alias: node_name(alias, src),
                            added: added.contains(&line_of(node)),
                            public: false,
                        });
                    }
                }
                "macro_definition" if !is_cfg_gated(node, src) => {
                    if let Some(name) = node.child_by_field_name("name") {
                        defs.push((node_name(name, src), scope_of(node), node.end_byte()));
                    }
                }
                "mod_item" if node.child_by_field_name("body").is_none() => {
                    if let Some(name) = node.child_by_field_name("name") {
                        out.local_mods.insert(node_name(name, src));
                    }
                }
                _ => {}
            }
            let mut cursor = node.walk();
            stack.extend(node.named_children(&mut cursor));
        }
        out.macro_defs = MacroScopes::build(defs);
        if records.len() > MAX_USE_RECORDS {
            out.over_budget = true;
            return out;
        }
        out.alias_visits = out.resolve_aliases(&records, MAX_ALIAS_VISITS);
        for record in &records {
            let local = record.path.first().is_some_and(|root| {
                matches!(root.as_str(), "crate" | "super" | "self") || out.local_mods.contains(root)
            });
            if local && record.alias != "_" {
                out.local_names.insert(record.alias.clone());
            }
            if record.public
                && record.added
                && record.alias != "_"
                && matches!(out.stub_of(record), Some("todo" | "unimplemented"))
                && record.path.last() != Some(&record.alias)
            {
                out.unresolved = true;
            }
        }
        out.token_names = out
            .aliases
            .iter()
            .filter(|(_, stub)| **stub != "panic")
            .map(|(name, _)| name.clone())
            .collect();
        out
    }

    /// Binds every name that comes to stand for a std stub macro.
    ///
    /// The leaves are indexed by the first segment of their path, and a name is
    /// looked up once per thing it is learnt to be: `use std as s; use s::todo
    /// as t; use self::t as u;` is three lookups however the declarations are
    /// ordered, where a pass over all leaves per round was quadratic in a
    /// reverse chain.
    ///
    /// A name's binding only moves up ([`stub_rank`]: none, then `panic`, then
    /// `todo` or `unimplemented`, where a second stub keeps the first), so it
    /// changes at most twice and each `(name, what it is)` is queued once. A
    /// binding that could flip back and forth re-queued the name on every flip,
    /// and every re-queue visited every leaf under it. What is counted against
    /// `max_visits` is each name taken from the queue and each leaf looked at,
    /// so the cap bounds the work itself and not just the number of pops. The
    /// number of visits made is returned.
    fn resolve_aliases(&mut self, records: &[UseRecord], max_visits: usize) -> usize {
        let mut by_first: HashMap<&str, Vec<&UseRecord>> = HashMap::new();
        for record in records {
            if let Some(first) = record.relative().first() {
                by_first.entry(first.as_str()).or_default().push(record);
            }
        }
        self.roots = STD_ROOTS.iter().map(|r| (*r).to_string()).collect();
        let mut queued: HashSet<(String, Option<&'static str>)> = HashSet::new();
        let mut queue: Vec<(String, Learnt)> = Vec::new();
        for root in STD_ROOTS {
            if queued.insert(((*root).to_string(), None)) {
                queue.push(((*root).to_string(), Learnt::Root));
            }
        }
        let mut visits = 0usize;
        while let Some((name, learnt)) = queue.pop() {
            visits += 1;
            if visits > max_visits {
                self.over_budget = true;
                return visits;
            }
            let Some(leaves) = by_first.get(name.as_str()) else {
                continue;
            };
            for record in leaves {
                visits += 1;
                if visits > max_visits {
                    self.over_budget = true;
                    return visits;
                }
                if record.alias == "_" {
                    continue;
                }
                let relative = record.relative();
                let bound = match learnt {
                    Learnt::Root if relative.len() == 1 => {
                        if self.roots.insert(record.alias.clone())
                            && queued.insert((record.alias.clone(), None))
                        {
                            queue.push((record.alias.clone(), Learnt::Root));
                        }
                        None
                    }
                    Learnt::Root => relative.last().and_then(|last| stub_macro(last)),
                    Learnt::Stub(stub) if relative.len() == 1 => Some(stub),
                    Learnt::Stub(_) => None,
                };
                if let Some(stub) = bound
                    && self
                        .aliases
                        .get(&record.alias)
                        .is_none_or(|have| stub_rank(stub) > stub_rank(have))
                {
                    self.aliases.insert(record.alias.clone(), stub);
                    if queued.insert((record.alias.clone(), Some(stub))) {
                        queue.push((record.alias.clone(), Learnt::Stub(stub)));
                    }
                }
            }
        }
        visits
    }

    /// The std macro a leaf re-exports, however it reaches it: a std path, a
    /// name already bound to one, or such a name through `crate::` or `super::`.
    fn stub_of(&self, record: &UseRecord) -> Option<&'static str> {
        match record.relative() {
            [only] => self.aliases.get(only).copied(),
            [first, last] if matches!(first.as_str(), "crate" | "super") => {
                self.aliases.get(last).copied()
            }
            [first, .., last] if self.roots.contains(first) => stub_macro(last),
            _ => None,
        }
    }

    /// Whether a `macro_rules!` called `name` is visible at byte `at`: written
    /// in a block, module or file that holds `at`, and before it. Textual scope
    /// ends with the module, so a macro in `mod tests` hides nothing outside it.
    ///
    /// Each scope examined spends one of the file's [`MAX_SCOPE_CHECKS`]. When
    /// they are spent this answers `false` (the alias stays in force) and
    /// records that the file is to be degraded.
    fn defined_at(&self, name: &str, at: usize) -> bool {
        let Some(by_scope) = self.macro_defs.earliest_end.get(name) else {
            return false;
        };
        let mut scope = self.macro_defs.innermost_candidate(at);
        while let Some(index) = scope {
            if !self.spend_scope_check() {
                return false;
            }
            if self.macro_defs.scopes[index].end > at
                && by_scope.get(&index).is_some_and(|end| *end <= at)
            {
                return true;
            }
            scope = self.macro_defs.parent[index];
        }
        false
    }

    /// Spends one scope check, or reports that none are left.
    fn spend_scope_check(&self) -> bool {
        let spent = self.scope_checks_spent.get();
        if spent >= self.scope_check_cap {
            self.scope_checks_exhausted.set(true);
            return false;
        }
        self.scope_checks_spent.set(spent + 1);
        true
    }

    /// The std macro the name written at byte `at` is an alias of, unless a
    /// `macro_rules!` of that name is in scope there.
    fn alias_at(&self, name: &str, at: usize) -> Option<&'static str> {
        self.aliases
            .get(name)
            .copied()
            .filter(|_| !self.defined_at(name, at))
    }

    /// Whether the invocation named by `segments` at byte `at` is a macro of
    /// another file of the crate: a name imported from `crate`, `super`, `self`
    /// or a `mod x;` module, or a path through one. A macro this file defines is
    /// read from its own body and is not that.
    fn is_from_elsewhere(&self, segments: &[String], at: usize) -> bool {
        match segments {
            [only] => self.local_names.contains(only) && !self.defined_at(only, at),
            [first, .., last] => {
                (matches!(first.as_str(), "crate" | "super" | "self")
                    || self.local_mods.contains(first))
                    && !self.macro_defs.defines(last)
            }
            [] => false,
        }
    }
}

/// Whether a `#[cfg(..)]` or `#[cfg_attr(..)]` stands on `node`. The attributes
/// are preceding siblings of the item, with doc comments allowed between them.
///
/// Such a `macro_rules!` may be compiled out, and then the name is the std alias.
/// Registering it would let a definition that no build contains shadow that
/// alias, so it is not registered: the alias stays in force, and some build
/// compiles the stub it names.
fn is_cfg_gated(node: Node<'_>, src: &[u8]) -> bool {
    let mut at = node.prev_named_sibling();
    while let Some(prev) = at {
        if prev.kind() == "attribute_item" {
            let name = prev
                .named_child(0)
                .and_then(|attribute| attribute.named_child(0))
                .map(|first| node_name(first, src));
            if matches!(name.as_deref(), Some("cfg" | "cfg_attr")) {
                return true;
            }
        } else if !is_comment(prev) {
            return false;
        }
        at = prev.prev_named_sibling();
    }
    false
}

/// The byte range of the block, module body or file that `node` is written in.
fn scope_of(node: Node<'_>) -> std::ops::Range<usize> {
    let mut at = node.parent();
    while let Some(parent) = at {
        if matches!(parent.kind(), "declaration_list" | "block" | "source_file") {
            return parent.start_byte()..parent.end_byte();
        }
        at = parent.parent();
    }
    0..usize::MAX
}

/// Flattens one `use` argument into leaves. Returns whether the tree was too
/// large to read in full.
fn collect_use(
    argument: Node<'_>,
    public: bool,
    src: &[u8],
    added: &HashSet<u32>,
    out: &mut Vec<UseRecord>,
) -> bool {
    let mut too_large = false;
    let mut stack = vec![(argument, Vec::<String>::new(), 0usize)];
    while let Some((node, prefix, depth)) = stack.pop() {
        if depth > MAX_USE_DEPTH {
            too_large = true;
            continue;
        }
        // A leaf's own path is `self` for `use a::{self as b}`, which names the
        // prefix, not a segment called `self`.
        let leaf_path = |path: Node<'_>| {
            let mut full = prefix.clone();
            if path.kind() != "self" {
                full.extend(path_segments(path, src));
            }
            full
        };
        let mut record = |path: Vec<String>, alias: String| {
            out.push(UseRecord {
                path,
                alias,
                added: added.contains(&line_of(node)),
                public,
            });
        };
        match node.kind() {
            "use_as_clause" => {
                let (Some(path), Some(alias)) = (
                    node.child_by_field_name("path"),
                    node.child_by_field_name("alias"),
                ) else {
                    continue;
                };
                let full = leaf_path(path);
                if full.len() > MAX_USE_SEGMENTS {
                    too_large = true;
                    continue;
                }
                record(full, node_name(alias, src));
            }
            "scoped_use_list" | "use_list" => {
                let mut next = prefix.clone();
                if let Some(path) = node.child_by_field_name("path") {
                    next.extend(path_segments(path, src));
                }
                if next.len() > MAX_USE_SEGMENTS {
                    too_large = true;
                    continue;
                }
                let list = node.child_by_field_name("list").unwrap_or(node);
                let mut cursor = list.walk();
                for child in list.named_children(&mut cursor) {
                    stack.push((child, next.clone(), depth + 1));
                }
            }
            "identifier" | "crate" | "super" | "self" | "scoped_identifier" | "metavariable" => {
                let full = leaf_path(node);
                if full.len() > MAX_USE_SEGMENTS {
                    too_large = true;
                    continue;
                }
                if let Some(last) = full.last().cloned() {
                    record(full, last);
                }
            }
            _ => {}
        }
    }
    too_large
}

fn line_of(node: Node<'_>) -> u32 {
    u32::try_from(node.start_position().row)
        .unwrap_or(u32::MAX - 1)
        .saturating_add(1)
}

fn is_comment(node: Node<'_>) -> bool {
    matches!(node.kind(), "line_comment" | "block_comment" | "comment")
}

/// Every descendant of `node`, including itself.
fn descendants(node: Node<'_>) -> Vec<Node<'_>> {
    let mut out = Vec::new();
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        out.push(n);
        let mut cursor = n.walk();
        stack.extend(n.children(&mut cursor));
    }
    out
}

fn contains_marker(text: &str) -> bool {
    let lowered = text.to_ascii_lowercase();
    STUB_MARKERS.iter().any(|m| lowered.contains(m))
}

/// One macro invocation the lexer saw in a token tree: the path it names and
/// where it starts.
struct MacroCall {
    /// The segments of the path, leading `::` dropped and `r#` stripped.
    segments: Vec<String>,
    /// Byte offset of the path's first segment within the text.
    offset: usize,
    /// Line of it, counted from 0 within the text.
    line: usize,
}

/// The most segments the lexer keeps for one invocation's path. A longer path is
/// still read to its end, so that the invocation is seen and judged like a short
/// one (it used to be dropped, and a stub reached through 64 `super::` hops
/// scanned clean), but the segments past the cap are not kept: the path is its
/// first segments and its last, which is what every consumer reads (the first
/// says where it starts, the last names the macro). A hostile `a::a::a::…`
/// still costs no more than the text it is written in.
const MAX_CALL_PATH_SEGMENTS: usize = 64;

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

/// Whether the identifier at `at` is the tail of a path: `::` comes before it,
/// and an identifier before that. A leading `::` is not.
fn follows_path_separator(bytes: &[u8], at: usize) -> bool {
    let back = |mut i: usize| {
        while i > 0 && bytes[i - 1].is_ascii_whitespace() {
            i -= 1;
        }
        i
    };
    let colons = back(at);
    if colons < 2 || &bytes[colons - 2..colons] != b"::" {
        return false;
    }
    let before = back(colons - 2);
    before > 0 && is_ident_byte(bytes[before - 1])
}

/// The invocation whose path begins at `start`, or `None` when what follows is
/// not a path and then `!` and an opening delimiter.
fn read_macro_call(bytes: &[u8], start: usize) -> Option<(Vec<String>, usize)> {
    let mut segments = Vec::new();
    let mut at = start;
    loop {
        let mut end = at;
        while bytes.get(end).is_some_and(|&b| is_ident_byte(b)) {
            end += 1;
        }
        if end == at {
            return None;
        }
        let segment = String::from_utf8_lossy(&bytes[at..end]).into_owned();
        // Past the cap the last slot follows the path, so it is the name the
        // macro is called by when the path ends.
        if segments.len() >= MAX_CALL_PATH_SEGMENTS
            && let Some(last) = segments.last_mut()
        {
            *last = segment;
        } else {
            segments.push(segment);
        }
        let next = skip_trivia(bytes, end);
        if bytes[next..].starts_with(b"::") {
            at = skip_trivia(bytes, next + 2);
            if bytes[at..].starts_with(b"r#") {
                at += 2;
            }
            continue;
        }
        if bytes.get(next) != Some(&b'!') {
            return None;
        }
        let open = skip_trivia(bytes, next + 1);
        return matches!(bytes.get(open), Some(b'(' | b'[' | b'{')).then_some((segments, start));
    }
}

/// Every macro invocation in code position in `text`.
///
/// A small lexer, not a parser, and it reads the whole text so that what spans
/// lines (a string, a raw string, a block comment) is skipped as one thing. It
/// skips everything that is not code: string literals; raw strings
/// (`r#"…"#`); char literals, so a `'"'` does not open a string that hides what
/// follows it; line comments; and block comments, which nest and are skipped
/// before a quote inside one is looked at. A tick that is not a char literal is
/// a lifetime and is skipped alone. The macro name may be separated from its
/// `!` by whitespace or comments (`todo !()`), and must be followed by a
/// delimiter, so `todo != x` is not an invocation. Something left unterminated
/// is not code.
///
/// It is what reads a token tree, which tree-sitter does not parse into
/// invocations: the arguments of `dbg!(…)` or the body of a `macro_rules!`.
fn visible_macro_calls(text: &str) -> Vec<MacroCall> {
    let bytes = text.as_bytes();
    let newlines: Vec<usize> = bytes
        .iter()
        .enumerate()
        .filter_map(|(at, &b)| (b == b'\n').then_some(at))
        .collect();
    let line_at = |at: usize| newlines.partition_point(|&n| n < at);
    let mut calls = Vec::new();
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            match b {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'\'' => {
                if let Some(len) = char_literal_len(&bytes[i..]) {
                    i += len;
                    continue;
                }
            }
            b'r' if raw_string_hashes(bytes, i).is_some() => {
                let hashes = raw_string_hashes(bytes, i).unwrap_or(0);
                match raw_string_end(&bytes[i + 2 + hashes..], hashes) {
                    Some(len) => {
                        i += 2 + hashes + len;
                        continue;
                    }
                    None => return calls,
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                i = skip_trivia(bytes, i);
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = skip_trivia(bytes, i);
                continue;
            }
            _ => {
                let boundary = i == 0 || !is_ident_byte(bytes[i - 1]);
                if boundary
                    && is_ident_byte(b)
                    && !b.is_ascii_digit()
                    && !follows_path_separator(bytes, i)
                    && let Some((segments, offset)) = read_macro_call(bytes, i)
                {
                    calls.push(MacroCall {
                        segments,
                        offset,
                        line: line_at(offset),
                    });
                }
            }
        }
        i += 1;
    }
    calls
}

/// The offset of the first byte at or after `at` that is not whitespace or the
/// inside of a comment. An unterminated block comment runs to the end.
fn skip_trivia(bytes: &[u8], mut at: usize) -> usize {
    loop {
        match bytes.get(at) {
            Some(c) if c.is_ascii_whitespace() => at += 1,
            Some(b'/') if bytes.get(at + 1) == Some(&b'/') => {
                while bytes.get(at).is_some_and(|&c| c != b'\n') {
                    at += 1;
                }
            }
            Some(b'/') if bytes.get(at + 1) == Some(&b'*') => {
                let mut depth = 1usize;
                at += 2;
                while depth > 0 && at < bytes.len() {
                    if bytes[at..].starts_with(b"/*") {
                        depth += 1;
                        at += 2;
                    } else if bytes[at..].starts_with(b"*/") {
                        depth -= 1;
                        at += 2;
                    } else {
                        at += 1;
                    }
                }
            }
            _ => return at,
        }
    }
}

/// Length of the char literal at the start of `s` (which begins with `'`), or
/// `None` when the tick is a lifetime. `'x'` is one scalar between ticks and
/// `'\…'` is an escape (`'\''`, `'\"'`, `'\n'`, `'\u{1F600}'`) closed by the
/// next tick.
fn char_literal_len(s: &[u8]) -> Option<usize> {
    match *s.get(1)? {
        b'\\' => {
            // The escaped byte (position 2) may itself be a tick, so the
            // closing tick is searched for from position 3.
            let close = s.get(3..)?.iter().take(10).position(|&c| c == b'\'')?;
            Some(3 + close + 1)
        }
        b'\'' => None,
        lead => {
            let width = match lead {
                0x00..=0x7f => 1,
                0xc0..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf7 => 4,
                _ => return None,
            };
            (s.get(1 + width) == Some(&b'\'')).then_some(width + 2)
        }
    }
}

/// How many `#` open the raw string whose `r` is at `bytes[at]`, or `None` when
/// that `r` does not start one: it ends an identifier (`bar#"`), or is not
/// followed by `#`* and a quote. A `b` prefix (`br"…"`) is accepted.
fn raw_string_hashes(bytes: &[u8], at: usize) -> Option<usize> {
    let ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let before = match at.checked_sub(1) {
        Some(prev) if bytes[prev] == b'b' => prev.checked_sub(1),
        other => other,
    };
    if before.is_some_and(|p| ident(bytes[p])) {
        return None;
    }
    let hashes = bytes[at + 1..].iter().take_while(|&&c| c == b'#').count();
    (bytes.get(at + 1 + hashes) == Some(&b'"')).then_some(hashes)
}

/// Length of the raw string body in `rest` (the bytes after the opening quote)
/// including its closing `"` and `hashes` hashes, or `None` when the string
/// does not close on this line.
fn raw_string_end(rest: &[u8], hashes: usize) -> Option<usize> {
    (0..rest.len()).find_map(|k| {
        (rest[k] == b'"' && rest.get(k + 1..k + 1 + hashes)?.iter().all(|&c| c == b'#'))
            .then_some(k + 1 + hashes)
    })
}

/// Whether a string literal's text reads as "this is not written yet".
fn placeholder_text(text: &str) -> bool {
    let lowered = text.to_ascii_lowercase();
    [
        "todo",
        "not implemented",
        "unimplemented",
        "fixme",
        "not yet implemented",
    ]
    .iter()
    .any(|m| lowered.contains(m))
}

/// The last `::`/`.` segment of a path-like name.
fn last_segment(text: &str) -> &str {
    text.rsplit([':', '.']).next().unwrap_or(text)
}

impl<'a> Walker<'a> {
    fn text(&self, node: Node<'_>) -> &'a str {
        node.utf8_text(self.src).unwrap_or("")
    }

    fn is_added(&self, node: Node<'_>) -> bool {
        self.added.contains(&line_of(node))
    }

    fn push(
        &mut self,
        gate: &'static str,
        severity: Severity,
        strength: Strength,
        line: u32,
        message: String,
    ) {
        self.out.push(AstFinding {
            gate,
            severity,
            strength,
            line,
            scope_line: None,
            message,
        });
    }

    fn placeholder(&mut self, node: Node<'_>, what: &str) {
        self.placeholder_finding(
            node,
            Severity::Blocking,
            format!("added code whose body is `{what}`; the task is not implemented"),
        );
    }

    /// A placeholder at `node`, attributed to the function it sits in.
    fn placeholder_finding(&mut self, node: Node<'_>, severity: Severity, message: String) {
        self.push(
            "stub_detection",
            severity,
            Strength::Proven,
            line_of(node),
            message,
        );
        let scope = enclosing_function(node).map(line_of);
        if let Some(last) = self.out.last_mut() {
            last.scope_line = scope;
        }
    }

    /// An added function whose body does nothing. Advisory: a no-op is often
    /// the correct implementation of a hook or a trait method. Blocking when a
    /// comment inside it says it is unfinished, which is the one reading of an
    /// empty body that is not ambiguous.
    ///
    /// `func` is where the finding is reported: the declaration, or its name
    /// where its node does not begin on the line that names it (Java and C#,
    /// whose node begins at the annotations above it, and a TypeScript function
    /// bound to a name).
    fn empty_body(&mut self, func: Node<'_>, body: Node<'_>, what: &str) {
        if !self.is_added(func) {
            return;
        }
        let unfinished = descendants(body)
            .into_iter()
            .any(|n| is_comment(n) && contains_marker(self.text(n)))
            || (self.lang == Lang::Python && self.python_marked_above(func, body));
        if unfinished {
            self.push(
                "stub_detection",
                Severity::Blocking,
                Strength::Proven,
                line_of(func),
                format!("added a function whose body is {what} and marked unfinished"),
            );
        } else {
            self.push(
                "stub_detection",
                Severity::Advisory,
                Strength::Proven,
                line_of(func),
                format!("added a function whose body is {what}"),
            );
        }
    }

    fn skipped(&mut self, at: Node<'_>, how: &str) {
        self.push(
            GATE_SKIPPED_TEST,
            Severity::Blocking,
            Strength::Proven,
            line_of(at),
            format!("added a test that is skipped ({how}); it proves nothing until it runs"),
        );
    }

    fn assert_free(&mut self, at: Node<'_>) {
        self.push(
            GATE_ASSERT_FREE_TEST,
            Severity::Blocking,
            Strength::Derived,
            line_of(at),
            "added a test whose body contains no assertion; unless a helper it calls asserts, \
             it passes whatever the code does"
                .to_string(),
        );
    }

    fn visit(&mut self, node: Node<'_>) {
        match self.lang {
            Lang::Rust => self.visit_rust(node),
            Lang::Go => self.visit_go(node),
            Lang::Python | Lang::PythonStub => self.visit_python(node),
            Lang::TypeScript | Lang::Tsx | Lang::JavaScript | Lang::Jsx => self.visit_ts(node),
            Lang::Java | Lang::CSharp => self.visit_c_family(node),
        }
    }

    // ---- Rust ----

    fn visit_rust(&mut self, node: Node<'_>) {
        match node.kind() {
            "macro_invocation" => {
                if !self.is_added(node) {
                    return;
                }
                let segments = node
                    .child_by_field_name("macro")
                    .map(|m| path_segments(m, self.src))
                    .unwrap_or_default();
                let written = segments.last().map_or("", String::as_str);
                // The name a `use` gave a std stub macro is that macro, unless
                // a `macro_rules!` of that name is in scope where it is called.
                let name = self
                    .imports
                    .alias_at(written, node.start_byte())
                    .unwrap_or(written);
                let calls = visible_macro_calls(self.text(node));
                match name {
                    "todo" | "unimplemented" => self.placeholder(node, &format!("{name}!()")),
                    "panic" if self.panic_is_placeholder(node) => {
                        self.placeholder(node, "panic!(\"TODO\")")
                    }
                    // A wrapper whose own name is not a stub, but whose token
                    // tree still shows `todo!` / `unimplemented!`.
                    _ if self.stub_line_in(node, &calls).is_some() => {
                        self.placeholder(node, "wrapper macro")
                    }
                    _ => {
                        if self.imports.is_from_elsewhere(&segments, node.start_byte()) {
                            self.unresolved = true;
                        }
                        // The invocation's own path is the call at offset 0.
                        self.note_token_tree(node, calls.iter().filter(|c| c.offset > 0));
                    }
                }
            }
            // `macro_rules` bodies are token trees, not expanded invocations,
            // so `unimplemented!()` inside one is not a `macro_invocation`.
            // The text is still on an added line; that is the stub.
            "macro_definition" => {
                let calls = visible_macro_calls(self.text(node));
                self.note_token_tree(node, calls.iter());
                if let Some(line) = self.stub_line_in(node, &calls) {
                    self.placeholder_finding(
                        node,
                        Severity::Blocking,
                        "added code whose body is a wrapper around `todo!` or `unimplemented!`; the task is not implemented".to_string(),
                    );
                    // The finding is anchored on the definition. Move it to
                    // the line that actually carries the stub when that line
                    // was added, so a marker above the macro covers it.
                    if let Some(found) = self.out.last_mut() {
                        found.line = line;
                    }
                }
            }
            "function_item" => self.rust_function(node),
            _ => {}
        }
    }

    fn rust_function(&mut self, func: Node<'_>) {
        let Some(body) = func.child_by_field_name("body") else {
            return;
        };
        // The attributes above the function, with the `#[` `]` stripped.
        let mut attrs: Vec<(Node<'_>, &str)> = Vec::new();
        let mut prev = func.prev_named_sibling();
        while let Some(p) = prev {
            match p.kind() {
                "attribute_item" => {
                    let inner = self
                        .text(p)
                        .trim_start_matches("#[")
                        .trim_end_matches(']')
                        .trim();
                    attrs.push((p, inner));
                }
                k if is_comment_kind(k) => {}
                _ => break,
            }
            prev = p.prev_named_sibling();
        }
        let is_test = attrs.iter().any(|(_, inner)| {
            let path = inner.split(['(', '=']).next().unwrap_or("").trim();
            last_segment(path) == "test"
        });
        if !is_test {
            if body_is_empty(body) {
                self.empty_body(func, body, "empty");
            }
            return;
        }
        for (node, inner) in &attrs {
            let name = inner.split(['(', '=', ' ']).next().unwrap_or("");
            if name == "ignore" && (self.is_added(*node) || self.is_added(func)) {
                self.skipped(*node, "#[ignore]");
            }
        }
        let should_panic = attrs
            .iter()
            .any(|(_, inner)| inner.starts_with("should_panic"));
        if self.is_added(func) && !should_panic && !self.rust_asserts(body) {
            self.assert_free(func);
        }
    }

    fn rust_asserts(&self, body: Node<'_>) -> bool {
        descendants(body).into_iter().any(|n| match n.kind() {
            "try_expression" => true,
            "macro_invocation" => {
                let name = n
                    .child_by_field_name("macro")
                    .map(|m| last_segment(self.text(m)))
                    .unwrap_or("");
                name.starts_with("assert")
                    || name.starts_with("debug_assert")
                    || name.starts_with("prop_assert")
                    || matches!(name, "panic" | "unreachable")
            }
            "call_expression" => n
                .child_by_field_name("function")
                .is_some_and(|f| asserting_name(last_segment(self.text(f)))),
            _ => false,
        })
    }

    fn has_placeholder_string(&self, node: Node<'_>) -> bool {
        descendants(node).into_iter().any(|n| {
            matches!(
                n.kind(),
                "string_literal" | "raw_string_literal" | "interpreted_string_literal" | "string"
            ) && placeholder_text(self.text(n))
        })
    }

    /// A panic whose message is a placeholder, including one assembled by
    /// `concat!` from adjacent string literals. A non-literal argument between
    /// two literals ends that run, so `concat!("not ", detail, "implemented")`
    /// is not the phrase `not implemented`.
    fn panic_is_placeholder(&self, node: Node<'_>) -> bool {
        if self.has_placeholder_string(node) {
            return true;
        }
        let mut rest = self.text(node);
        while let Some(at) = rest.find("concat!(") {
            if crate::rigor::concat_placeholder(&rest[at..]).is_some() {
                return true;
            }
            rest = &rest[at + "concat!(".len()..];
        }
        false
    }

    /// The first added line of `node` that calls `todo!` or `unimplemented!`, or
    /// the name a `use` of this file gave one of them, in code position.
    fn stub_line_in(&self, node: Node<'_>, calls: &[MacroCall]) -> Option<u32> {
        let start = line_of(node);
        calls
            .iter()
            .filter(|call| {
                call.segments.last().is_some_and(|name| {
                    let at = node.start_byte() + call.offset;
                    (name.eq_ignore_ascii_case("todo")
                        || name.eq_ignore_ascii_case("unimplemented"))
                        || (self.imports.token_names.contains(name)
                            && !self.imports.defined_at(name, at))
                })
            })
            .map(|call| start + u32::try_from(call.line).unwrap_or(0))
            .find(|line| self.added.contains(line))
    }

    /// Records that a token tree on an added line calls a macro imported from
    /// another file of the crate. Tree-sitter does not parse a token tree into
    /// invocations, so the walker never sees such a call, and what it resolves
    /// to is not readable here.
    fn note_token_tree<'c>(&mut self, node: Node<'_>, calls: impl Iterator<Item = &'c MacroCall>) {
        let start = line_of(node);
        for call in calls {
            let line = start + u32::try_from(call.line).unwrap_or(0);
            if self.added.contains(&line)
                && self
                    .imports
                    .is_from_elsewhere(&call.segments, node.start_byte() + call.offset)
            {
                self.token_tree = true;
            }
        }
    }

    // ---- Go ----

    fn visit_go(&mut self, node: Node<'_>) {
        match node.kind() {
            "call_expression" => {
                let is_panic = node
                    .child_by_field_name("function")
                    .is_some_and(|f| f.kind() == "identifier" && self.text(f) == "panic");
                if is_panic && self.is_added(node) && self.has_placeholder_string(node) {
                    self.placeholder(node, "panic(\"TODO\")");
                }
            }
            "function_declaration" | "method_declaration" => self.go_function(node),
            _ => {}
        }
    }

    fn go_function(&mut self, func: Node<'_>) {
        let Some(body) = func.child_by_field_name("body") else {
            return;
        };
        let name = func
            .child_by_field_name("name")
            .map(|n| self.text(n))
            .unwrap_or("");
        let t_name = if func.kind() == "function_declaration" && name.starts_with("Test") {
            self.go_testing_t(func)
        } else {
            None
        };
        let Some(t) = t_name else {
            if body_is_empty(body) {
                self.empty_body(func, body, "empty");
            }
            return;
        };
        // An unconditional skip is the body's first statement. A skip under
        // an `if` (testing.Short, a missing tool) is how this repository runs
        // tests conditionally, and is not flagged.
        let first_call = first_statement(body)
            .and_then(|stmt| stmt.named_child(0))
            .filter(|c| c.kind() == "call_expression");
        if let Some(call) = first_call
            && let Some((operand, field)) = self.selector(call)
            && operand == t
            && matches!(field, "Skip" | "Skipf" | "SkipNow")
            && self.is_added(call)
        {
            self.skipped(call, &format!("{t}.{field} as its first statement"));
        }
        if self.is_added(func) && !self.go_asserts(body, &t) {
            self.assert_free(func);
        }
    }

    fn go_testing_t(&self, func: Node<'_>) -> Option<String> {
        let params = func.child_by_field_name("parameters")?;
        let mut cursor = params.walk();
        for p in params.named_children(&mut cursor) {
            let ty = p
                .child_by_field_name("type")
                .map(|t| self.text(t))
                .unwrap_or("");
            if ty.replace(' ', "") == "*testing.T" {
                return p
                    .child_by_field_name("name")
                    .map(|n| self.text(n).to_string());
            }
        }
        None
    }

    fn selector<'n>(&self, call: Node<'n>) -> Option<(&'a str, &'a str)> {
        let f = call.child_by_field_name("function")?;
        if f.kind() != "selector_expression" {
            return None;
        }
        let operand = self.text(f.child_by_field_name("operand")?);
        let field = self.text(f.child_by_field_name("field")?);
        Some((operand, field))
    }

    fn go_asserts(&self, body: Node<'_>, t: &str) -> bool {
        descendants(body).into_iter().any(|n| {
            if n.kind() != "call_expression" {
                return false;
            }
            if let Some((operand, field)) = self.selector(n) {
                if operand == t
                    && matches!(
                        field,
                        "Error" | "Errorf" | "Fatal" | "Fatalf" | "Fail" | "FailNow" | "Run"
                    )
                {
                    return true;
                }
                if matches!(operand, "require" | "assert" | "is" | "qt") || asserting_name(field) {
                    return true;
                }
            } else if n
                .child_by_field_name("function")
                .is_some_and(|f| asserting_name(self.text(f)))
            {
                return true;
            }
            // A helper handed the test's T can fail it.
            n.child_by_field_name("arguments").is_some_and(|args| {
                let mut cursor = args.walk();
                args.named_children(&mut cursor)
                    .any(|a| a.kind() == "identifier" && self.text(a) == t)
            })
        })
    }

    // ---- Python ----

    fn visit_python(&mut self, node: Node<'_>) {
        match node.kind() {
            "function_definition" => self.python_function(node),
            // Visited before the functions inside it.
            "class_definition" if self.names_protocol_base(node) => {
                self.note_protocol_members(node);
            }
            "if_statement" | "elif_clause" if self.asks_type_checking(node) => {
                if let Some(block) = node.child_by_field_name("consequence") {
                    self.type_checking_blocks.insert(block.id());
                }
            }
            // The walk finishes a subtree before it leaves it, so one range,
            // the outermost, is enough. It is set on entering the block and not
            // the `if`, whose later branches the walk reads first.
            "block"
                if self.type_checking_blocks.contains(&node.id())
                    && !self.type_checking.contains(&node.start_byte()) =>
            {
                self.type_checking = node.byte_range();
            }
            _ => {}
        }
    }

    fn python_function(&mut self, func: Node<'_>) {
        let Some(body) = func.child_by_field_name("body") else {
            return;
        };
        let name = func
            .child_by_field_name("name")
            .map(|n| self.text(n))
            .unwrap_or("");
        let decorators: Vec<Node<'_>> = func
            .parent()
            .filter(|p| p.kind() == "decorated_definition")
            .map(|p| {
                let mut cursor = p.walk();
                p.named_children(&mut cursor)
                    .filter(|c| c.kind() == "decorator")
                    .collect()
            })
            .unwrap_or_default();
        let statements = python_statements(body);

        if name.starts_with("test") {
            for d in &decorators {
                let text = self.text(*d).trim_start_matches('@').trim();
                if python_unconditional_skip(text) && (self.is_added(*d) || self.is_added(func)) {
                    self.skipped(*d, &format!("@{}", text.split('(').next().unwrap_or(text)));
                }
            }
            if let Some(first) = statements.first() {
                let t = self.text(*first);
                if (t.starts_with("pytest.skip(") || t.starts_with("self.skipTest("))
                    && self.is_added(*first)
                {
                    self.skipped(*first, t.split('(').next().unwrap_or(t));
                }
            }
            if self.is_added(func) && !self.python_asserts(body) {
                self.assert_free(func);
            }
            return;
        }

        let abstract_ = decorators.iter().any(|d| {
            // The decorator's expression: its own text also holds the `@` and
            // any comment after it.
            let t = d.named_child(0).map(|e| self.text(e)).unwrap_or("");
            t.contains("abstractmethod")
                || t.contains("abstractproperty")
                || last_segment(t) == "overload"
        });
        if abstract_ {
            return;
        }
        if let Some(what) = python_empty_body(body, &statements) {
            // A stub file, a Protocol and a block only a type checker reads
            // hold signatures; the empty body is the only one the declaration
            // has.
            if self.lang != Lang::PythonStub
                && !self.protocol_members.contains(&func.id())
                && !self.type_checking.contains(&func.start_byte())
            {
                self.empty_body(func, body, what);
            }
            return;
        }
        let [only] = statements[..] else {
            return;
        };
        if only.kind() != "raise_statement" {
            return;
        }
        let is_nie = only.named_child(0).is_some_and(|r| {
            let target = if r.kind() == "call" {
                r.child_by_field_name("function")
            } else {
                Some(r)
            };
            target.is_some_and(|t| self.text(t) == "NotImplementedError")
        });
        if is_nie && self.is_added(only) {
            self.placeholder(only, "raise NotImplementedError");
        }
    }

    /// Whether a comment on its own line between a function's signature and its
    /// first statement says the body is unfinished. It is written in the body,
    /// but the grammar hangs it on the function. One that ends the signature's
    /// line is about the signature.
    ///
    /// Read forwards from `func`: a node finds its previous sibling, like its
    /// parent, by searching from the root, so stepping back from `body` through
    /// a long run would cost its square.
    fn python_marked_above(&self, func: Node<'_>, body: Node<'_>) -> bool {
        let mut signature_ends = None;
        let mut cursor = func.walk();
        for child in func.children(&mut cursor) {
            if child.id() == body.id() {
                break;
            }
            let row = child.start_position().row;
            match signature_ends {
                None if child.kind() == ":" => signature_ends = Some(row),
                Some(end)
                    if row > end && is_comment(child) && contains_marker(self.text(child)) =>
                {
                    return true;
                }
                _ => {}
            }
        }
        false
    }

    /// Whether an `if` or `elif` asks for `TYPE_CHECKING`, under any module
    /// (`typing.TYPE_CHECKING`), and nothing else.
    fn asks_type_checking(&self, branch: Node<'_>) -> bool {
        let mut condition = branch.child_by_field_name("condition");
        while let Some(c) = condition.filter(|c| c.kind() == "parenthesized_expression") {
            condition = first_statement(c);
        }
        condition.is_some_and(|c| {
            matches!(c.kind(), "identifier" | "attribute")
                && last_segment(self.text(c)) == "TYPE_CHECKING"
        })
    }

    /// Whether a class names `Protocol` as a base, under any module
    /// (`typing.Protocol`) and any parameters (`Protocol[T]`). A class that
    /// only inherits from such a class is an implementation, so its bases are
    /// not followed.
    fn names_protocol_base(&self, class: Node<'_>) -> bool {
        let Some(bases) = class.child_by_field_name("superclasses") else {
            return false;
        };
        let mut cursor = bases.walk();
        bases.named_children(&mut cursor).any(|base| {
            let name = if base.kind() == "subscript" {
                base.child_by_field_name("value")
            } else {
                Some(base)
            };
            name.is_some_and(|n| {
                matches!(n.kind(), "identifier" | "attribute")
                    && last_segment(self.text(n)) == "Protocol"
            })
        })
    }

    /// Records the functions whose nearest enclosing scope is `class`.
    fn note_protocol_members(&mut self, class: Node<'_>) {
        let mut stack: Vec<Node<'_>> = class.child_by_field_name("body").into_iter().collect();
        while let Some(node) = stack.pop() {
            match node.kind() {
                "function_definition" => {
                    self.protocol_members.insert(node.id());
                }
                "class_definition" => {}
                _ => {
                    let mut cursor = node.walk();
                    stack.extend(node.named_children(&mut cursor));
                }
            }
        }
    }

    fn python_asserts(&self, body: Node<'_>) -> bool {
        descendants(body).into_iter().any(|n| match n.kind() {
            "assert_statement" | "raise_statement" => true,
            "call" => n.child_by_field_name("function").is_some_and(|f| {
                let name = last_segment(self.text(f));
                asserting_name(name) || matches!(name, "raises" | "fail" | "warns")
            }),
            _ => false,
        })
    }

    // ---- TypeScript ----

    fn visit_ts(&mut self, node: Node<'_>) {
        match node.kind() {
            "throw_statement" => {
                if !self.is_added(node) {
                    return;
                }
                let Some(created) = node.named_child(0).filter(|c| c.kind() == "new_expression")
                else {
                    return;
                };
                let is_error = created
                    .child_by_field_name("constructor")
                    .is_some_and(|c| self.text(c).ends_with("Error"));
                if is_error && self.has_ts_placeholder_string(created) {
                    self.placeholder(node, "throw new Error(\"not implemented\")");
                }
            }
            "function_declaration" | "generator_function_declaration" | "method_definition" => {
                let name = node
                    .child_by_field_name("name")
                    .map(|n| self.text(n))
                    .unwrap_or("");
                if name == "constructor" {
                    // `constructor(private readonly x: X) {}` is the
                    // parameter-property idiom: an empty body is the whole
                    // implementation.
                    return;
                }
                if let Some(body) = node.child_by_field_name("body")
                    && body_is_empty(body)
                {
                    self.empty_body(node, body, "empty");
                }
            }
            // A function expression that is the whole value of a `const` or of
            // the default export is a declaration by another spelling. One in
            // something that can be assigned again (`let`, `var`, a class
            // field) is mostly the value it holds until it is. One passed as an
            // argument, set as a JSX prop or an object property, or given as a
            // default is a callback. In those, doing nothing is an answer
            // rather than a gap.
            "lexical_declaration" => {
                if node
                    .child_by_field_name("kind")
                    .is_some_and(|k| k.kind() == "const")
                {
                    let mut cursor = node.walk();
                    for declarator in node.named_children(&mut cursor) {
                        if let Some(name) = declarator.child_by_field_name("name") {
                            self.ts_bound_function(name, declarator);
                        }
                    }
                }
            }
            "export_statement" => self.ts_bound_function(node, node),
            "call_expression" => self.ts_test_call(node),
            _ => {}
        }
    }

    /// Reports, at `anchor`, the function expression `binding` holds if its body
    /// is empty.
    fn ts_bound_function(&mut self, anchor: Node<'_>, binding: Node<'_>) {
        // `body_is_empty` asks whether a block holds anything. An arrow's
        // expression body (`x => x`, `() => []`) can have no children and still
        // be the whole implementation.
        if let Some(func) = ts_function_value(binding)
            && let Some(body) = func.child_by_field_name("body")
            && body.kind() == "statement_block"
            && body_is_empty(body)
        {
            self.empty_body(anchor, body, "empty");
        }
    }

    fn has_ts_placeholder_string(&self, node: Node<'_>) -> bool {
        descendants(node).into_iter().any(|n| {
            matches!(n.kind(), "string" | "template_string") && placeholder_text(self.text(n))
        })
    }

    fn ts_test_call(&mut self, call: Node<'_>) {
        if !self.is_added(call) {
            return;
        }
        let Some(callee) = call.child_by_field_name("function") else {
            return;
        };
        let callee = self.text(callee);
        let skipped = matches!(
            callee,
            "it.skip"
                | "test.skip"
                | "describe.skip"
                | "context.skip"
                | "it.todo"
                | "test.todo"
                | "xit"
                | "xtest"
                | "xdescribe"
        );
        if skipped {
            self.skipped(call, callee);
            return;
        }
        if !matches!(
            callee,
            "it" | "test" | "it.only" | "test.only" | "it.concurrent" | "test.concurrent"
        ) {
            return;
        }
        let Some(args) = call.child_by_field_name("arguments") else {
            return;
        };
        let mut cursor = args.walk();
        let callback = args.named_children(&mut cursor).find(|a| {
            matches!(
                a.kind(),
                "arrow_function" | "function_expression" | "function"
            )
        });
        let Some(body) = callback.and_then(|c| c.child_by_field_name("body")) else {
            return;
        };
        if !self.ts_asserts(body) {
            self.assert_free(call);
        }
    }

    fn ts_asserts(&self, body: Node<'_>) -> bool {
        descendants(body).into_iter().any(|n| match n.kind() {
            "throw_statement" => true,
            "call_expression" => n.child_by_field_name("function").is_some_and(|f| {
                let text = self.text(f);
                let root = text.split(['.', '(']).next().unwrap_or(text);
                matches!(root, "expect" | "assert" | "expectTypeOf")
                    || asserting_name(last_segment(text))
                    || last_segment(text).starts_with("should")
            }),
            _ => false,
        })
    }

    // ---- Java and C# ----

    fn visit_c_family(&mut self, node: Node<'_>) {
        match node.kind() {
            // C#'s `throw_expression` is the throw in `=> throw …` and
            // `x ?? throw …`; it throws exactly as a statement does.
            "throw_statement" | "throw_expression" => {
                if !self.is_added(node) {
                    return;
                }
                let Some(created) = node
                    .named_child(0)
                    .filter(|c| c.kind() == "object_creation_expression")
                else {
                    return;
                };
                let ty = created
                    .child_by_field_name("type")
                    .map(|t| self.text(t).to_ascii_lowercase())
                    .unwrap_or_default();
                let args = created.child_by_field_name("arguments");
                let bare = args.is_none_or(|a| a.named_child_count() == 0);
                // Only what the arguments say in string literals: an
                // identifier such as `TODO_LIST` is not a message.
                let message = args
                    .map(|a| {
                        descendants(a)
                            .into_iter()
                            .filter(|n| c_family_string(n.kind()))
                            .map(|n| self.text(n).to_ascii_lowercase())
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .unwrap_or_default();
                if let Some((severity, msg)) = thrown_placeholder(&ty, &message, bare) {
                    self.placeholder_finding(node, severity, msg);
                }
            }
            // Constructors are not checked for empty bodies: an empty private
            // constructor is how a static class is written. Accessors are not
            // either: `set { }` is a deliberate no-op.
            "method_declaration" => match self.lang {
                Lang::Java => self.java_method(node),
                Lang::CSharp => self.csharp_method(node),
                _ => {}
            },
            "local_function_statement" => {
                let Some(body) = node
                    .child_by_field_name("body")
                    .filter(|b| b.kind() == "block")
                else {
                    return;
                };
                if body_is_empty(body) {
                    let anchor = node.child_by_field_name("name").unwrap_or(node);
                    self.empty_body(anchor, body, "empty");
                }
            }
            _ => {}
        }
    }

    fn java_method(&mut self, method: Node<'_>) {
        let Some(body) = method
            .child_by_field_name("body")
            .filter(|b| b.kind() == "block")
        else {
            return;
        };
        let anchor = method.child_by_field_name("name").unwrap_or(method);
        let annos = java_annotations(method, self.src);
        let is_test = annos.iter().any(|(_, name)| is_java_test_annotation(name));
        if !is_test {
            if body_is_empty(body) {
                self.empty_body(anchor, body, "empty");
            }
            return;
        }
        for (anno, name) in &annos {
            if matches!(*name, "Disabled" | "Ignore")
                && (self.is_added(*anno) || self.is_added(anchor))
            {
                self.skipped(*anno, &format!("@{name}"));
            } else if *name == "Test"
                && java_annotation_has_kv(*anno, self.src, "enabled", |v| v == "false")
                && (self.is_added(*anno) || self.is_added(anchor))
            {
                self.skipped(*anno, "@Test(enabled = false)");
            }
        }
        if let Some(first) = first_statement(body)
            && let Some(call) = unwrap_expr_stmt(first)
            && call.kind() == "method_invocation"
            && let Some(how) = java_unconditional_skip_call(call, self.src)
            && self.is_added(call)
        {
            self.skipped(call, how);
        }
        let expects_exception = annos.iter().any(|(anno, name)| {
            *name == "Test"
                && (java_annotation_has_kv(*anno, self.src, "expected", |_| true)
                    || java_annotation_has_kv(*anno, self.src, "expectedExceptions", |_| true))
        });
        if self.is_added(anchor) && !expects_exception && !self.java_asserts(body) {
            self.assert_free(anchor);
        }
    }

    fn java_asserts(&self, body: Node<'_>) -> bool {
        descendants(body).into_iter().any(|n| match n.kind() {
            "assert_statement" | "throw_statement" => true,
            "method_invocation" => {
                let name = n
                    .child_by_field_name("name")
                    .map(|m| self.text(m))
                    .unwrap_or("");
                let obj = n
                    .child_by_field_name("object")
                    .map(|o| last_segment(self.text(o)))
                    .unwrap_or("");
                asserting_name(name)
                    || matches!(obj, "Assert" | "Assertions")
                    || (obj == "Mockito" && name == "verify")
                    || name == "fail"
            }
            _ => false,
        })
    }

    fn csharp_method(&mut self, method: Node<'_>) {
        let anchor = method.child_by_field_name("name").unwrap_or(method);
        let attrs = csharp_attributes(method, self.src);
        let is_test = attrs.iter().any(|(_, name)| is_csharp_test_attribute(name));
        if !is_test {
            if let Some(body) = method
                .child_by_field_name("body")
                .filter(|b| b.kind() == "block")
                && body_is_empty(body)
            {
                self.empty_body(anchor, body, "empty");
            }
            return;
        }
        let Some(body) = csharp_method_body(method) else {
            return;
        };
        for (attr, name) in &attrs {
            if matches!(*name, "Ignore" | "Explicit")
                && (self.is_added(*attr) || self.is_added(anchor))
            {
                self.skipped(*attr, &format!("[{name}]"));
            } else if matches!(*name, "Fact" | "Theory")
                && csharp_attribute_has_skip(*attr, self.src)
                && (self.is_added(*attr) || self.is_added(anchor))
            {
                self.skipped(*attr, &format!("[{name}(Skip = ...)]"));
            }
        }
        let first_call = if body.kind() == "block" {
            first_statement(body).and_then(unwrap_expr_stmt)
        } else {
            body.named_child(0)
        };
        if let Some(call) = first_call
            && call.kind() == "invocation_expression"
            && let Some(how) = csharp_unconditional_skip_call(call, self.src)
            && self.is_added(call)
        {
            self.skipped(call, how);
        }
        let expects_exception = attrs.iter().any(|(_, name)| *name == "ExpectedException");
        if self.is_added(anchor) && !expects_exception && !self.csharp_asserts(body) {
            self.assert_free(anchor);
        }
    }

    fn csharp_asserts(&self, body: Node<'_>) -> bool {
        descendants(body).into_iter().any(|n| match n.kind() {
            "throw_statement" | "throw_expression" => true,
            "invocation_expression" => {
                let Some(func) = n.child_by_field_name("function") else {
                    return false;
                };
                let (obj, name) = if func.kind() == "member_access_expression" {
                    let obj = func
                        .child_by_field_name("expression")
                        .map(|e| last_segment(self.text(e)))
                        .unwrap_or("");
                    let name = func
                        .child_by_field_name("name")
                        .map(|m| self.text(m))
                        .unwrap_or("");
                    (obj, name)
                } else {
                    ("", last_segment(self.text(func)))
                };
                asserting_name(name) || matches!(obj, "Assert" | "Assertions") || name == "Should"
            }
            _ => false,
        })
    }
}

fn unwrap_expr_stmt(node: Node<'_>) -> Option<Node<'_>> {
    if node.kind() == "expression_statement" {
        node.named_child(0)
    } else {
        Some(node)
    }
}

fn is_java_test_annotation(name: &str) -> bool {
    matches!(
        name,
        "Test" | "ParameterizedTest" | "RepeatedTest" | "TestFactory" | "TestTemplate"
    )
}

fn is_java_lifecycle_annotation(name: &str) -> bool {
    matches!(
        name,
        "BeforeEach"
            | "AfterEach"
            | "BeforeAll"
            | "AfterAll"
            | "Before"
            | "After"
            | "BeforeClass"
            | "AfterClass"
            | "BeforeMethod"
            | "AfterMethod"
            | "BeforeTest"
            | "AfterTest"
            | "BeforeSuite"
            | "AfterSuite"
    )
}

fn java_annotations<'t, 's>(node: Node<'t>, src: &'s [u8]) -> Vec<(Node<'t>, &'s str)> {
    let mut out = Vec::new();
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if child.kind() != "modifiers" {
            continue;
        }
        let mut mc = child.walk();
        for m in child.named_children(&mut mc) {
            if matches!(m.kind(), "marker_annotation" | "annotation")
                && let Some(name) = m.child_by_field_name("name")
            {
                out.push((m, last_segment(node_text(name, src))));
            }
        }
    }
    out
}

fn java_annotation_has_kv(
    anno: Node<'_>,
    src: &[u8],
    wanted_key: &str,
    val_pred: impl Fn(&str) -> bool,
) -> bool {
    let Some(args) = anno.child_by_field_name("arguments") else {
        return false;
    };
    let mut cursor = args.walk();
    for child in args.named_children(&mut cursor) {
        if child.kind() != "element_value_pair" {
            continue;
        }
        let key = child
            .child_by_field_name("key")
            .map(|k| node_text(k, src).trim())
            .unwrap_or("");
        let val = child
            .child_by_field_name("value")
            .map(|v| node_text(v, src).trim())
            .unwrap_or("");
        if key == wanted_key && val_pred(val) {
            return true;
        }
    }
    false
}

fn java_unconditional_skip_call(call: Node<'_>, src: &[u8]) -> Option<&'static str> {
    let name = call
        .child_by_field_name("name")
        .map(|n| node_text(n, src))
        .unwrap_or("");
    let obj = call
        .child_by_field_name("object")
        .map(|o| last_segment(node_text(o, src)))
        .unwrap_or("");
    if obj == "Assumptions" && name == "abort" {
        return Some("Assumptions.abort");
    }
    if matches!(obj, "Assume" | "Assumptions") && matches!(name, "assumeTrue" | "assumeFalse") {
        let args = call.child_by_field_name("arguments")?;
        let mut cursor = args.walk();
        let mut named = args.named_children(&mut cursor);
        let first = named.next()?;
        if named.next().is_some() {
            return None;
        }
        let arg = node_text(first, src).trim();
        if name == "assumeTrue" && arg == "false" {
            return Some("Assume.assumeTrue(false)");
        }
        if name == "assumeFalse" && arg == "true" {
            return Some("Assumptions.assumeFalse(true)");
        }
    }
    None
}

fn is_csharp_test_attribute(name: &str) -> bool {
    matches!(
        name,
        "Fact" | "Theory" | "Test" | "TestCase" | "TestMethod" | "DataTestMethod"
    )
}

fn is_csharp_lifecycle_attribute(name: &str) -> bool {
    matches!(
        name,
        "SetUp"
            | "TearDown"
            | "OneTimeSetUp"
            | "OneTimeTearDown"
            | "TestInitialize"
            | "TestCleanup"
            | "ClassInitialize"
            | "ClassCleanup"
            | "AssemblyInitialize"
            | "AssemblyCleanup"
            | "ModuleInitializer"
    )
}

fn csharp_attributes<'t, 's>(node: Node<'t>, src: &'s [u8]) -> Vec<(Node<'t>, &'s str)> {
    let mut out = Vec::new();
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if child.kind() != "attribute_list" {
            continue;
        }
        let mut ac = child.walk();
        for attr in child.named_children(&mut ac) {
            if attr.kind() == "attribute"
                && let Some(name) = attr.child_by_field_name("name")
            {
                let seg = last_segment(node_text(name, src).trim());
                let normalized = seg.strip_suffix("Attribute").unwrap_or(seg);
                out.push((attr, normalized));
            }
        }
    }
    out
}

fn csharp_attribute_has_skip(attr: Node<'_>, src: &[u8]) -> bool {
    let mut cursor = attr.walk();
    for child in attr.named_children(&mut cursor) {
        if child.kind() != "attribute_argument_list" {
            continue;
        }
        let mut ac = child.walk();
        for arg in child.named_children(&mut ac) {
            if arg.kind() != "attribute_argument" {
                continue;
            }
            if let Some((lhs, rhs)) = node_text(arg, src).split_once('=')
                && lhs.trim() == "Skip"
            {
                let val = rhs.trim();
                if !val.is_empty() && val != "null" && val != "\"\"" && val != "@\"\"" {
                    return true;
                }
            }
        }
    }
    false
}

fn csharp_method_body(node: Node<'_>) -> Option<Node<'_>> {
    if let Some(body) = node
        .child_by_field_name("body")
        .filter(|b| b.kind() == "block")
    {
        return Some(body);
    }
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .find(|c| c.kind() == "arrow_expression_clause")
}

fn csharp_unconditional_skip_call(call: Node<'_>, src: &[u8]) -> Option<&'static str> {
    let func = call.child_by_field_name("function")?;
    if func.kind() != "member_access_expression" {
        return None;
    }
    let obj = func
        .child_by_field_name("expression")
        .map(|e| last_segment(node_text(e, src)))
        .unwrap_or("");
    let name = func
        .child_by_field_name("name")
        .map(|m| node_text(m, src))
        .unwrap_or("");
    if obj == "Assert" {
        match name {
            "Ignore" => return Some("Assert.Ignore"),
            "Inconclusive" => return Some("Assert.Inconclusive"),
            _ => {}
        }
    }
    None
}

/// A string literal, in either grammar.
fn c_family_string(kind: &str) -> bool {
    matches!(
        kind,
        "string_literal"
            | "text_block"
            | "verbatim_string_literal"
            | "raw_string_literal"
            | "interpolated_string_expression"
    )
}

/// The nearest function-like node containing `node`.
fn enclosing_function(node: Node<'_>) -> Option<Node<'_>> {
    let mut current = node.parent();
    while let Some(n) = current {
        if matches!(
            n.kind(),
            "function_item"
                | "function_declaration"
                | "method_declaration"
                | "function_definition"
                | "method_definition"
                | "generator_function_declaration"
                | "constructor_declaration"
                | "compact_constructor_declaration"
                | "local_function_statement"
                | "property_declaration"
                | "indexer_declaration"
                | "operator_declaration"
                | "conversion_operator_declaration"
                | "destructor_declaration"
        ) {
            return Some(n);
        }
        current = n.parent();
    }
    None
}

fn is_comment_kind(kind: &str) -> bool {
    matches!(kind, "line_comment" | "block_comment" | "comment")
}

/// A body with nothing in it but comments.
fn body_is_empty(body: Node<'_>) -> bool {
    let mut cursor = body.walk();
    body.named_children(&mut cursor).all(|c| is_comment(c))
}

/// The first named child of `body` that is not a comment.
fn first_statement(body: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = body.walk();
    body.named_children(&mut cursor).find(|c| !is_comment(*c))
}

/// The function expression `binding` gives its name to, through any parentheses,
/// casts and `!` around it. Read down from the binding rather than up from the
/// function: finding a node's parent searches from the root, so climbing out of
/// deep parentheses would cost the square of their depth.
fn ts_function_value<'t>(binding: Node<'t>) -> Option<Node<'t>> {
    let mut value = binding.child_by_field_name("value")?;
    loop {
        value = match value.kind() {
            "arrow_function" | "function_expression" | "generator_function" => {
                return Some(value);
            }
            "parenthesized_expression"
            | "as_expression"
            | "satisfies_expression"
            | "non_null_expression" => first_statement(value)?,
            // `<Type>value`: the type comes first.
            "type_assertion" => {
                let mut cursor = value.walk();
                value
                    .named_children(&mut cursor)
                    .filter(|c| !is_comment(*c))
                    .last()?
            }
            _ => return None,
        };
    }
}

/// How a Python body that does nothing is written, or `None` for one that does
/// something. `statements` is [`python_statements`] of `body`.
fn python_empty_body(body: Node<'_>, statements: &[Node<'_>]) -> Option<&'static str> {
    if body_is_empty(body) {
        return Some("empty");
    }
    if statements.is_empty() {
        return Some("only a docstring");
    }
    let is_pass = |s: &Node<'_>| s.kind() == "pass_statement";
    let is_ellipsis = |s: &Node<'_>| {
        s.kind() == "expression_statement"
            && s.named_child_count() == 1
            && s.named_child(0).is_some_and(|c| c.kind() == "ellipsis")
    };
    if statements.iter().all(is_ellipsis) {
        Some("`...`")
    } else if statements.iter().all(|s| is_pass(s) || is_ellipsis(s)) {
        Some("`pass`")
    } else {
        None
    }
}

/// A Python body's statements, without comments or a leading docstring.
fn python_statements<'t>(body: Node<'t>) -> Vec<Node<'t>> {
    let mut cursor = body.walk();
    let mut statements: Vec<Node<'t>> = body
        .named_children(&mut cursor)
        .filter(|c| !is_comment(*c))
        .collect();
    let docstring = statements.first().is_some_and(|s| {
        s.kind() == "expression_statement"
            && s.named_child_count() == 1
            && s.named_child(0)
                .is_some_and(|c| matches!(c.kind(), "string" | "concatenated_string"))
    });
    if docstring {
        statements.remove(0);
    }
    statements
}

/// `pytest.mark.skip` and `unittest.skip`, but not their conditional
/// siblings (`skipif`, `skipIf`, `skipUnless`), which is how a test that needs
/// a platform or a tool is written.
fn python_unconditional_skip(decorator: &str) -> bool {
    let path = decorator.split('(').next().unwrap_or(decorator).trim();
    matches!(last_segment(path), "skip")
        && (path.contains("mark") || path.contains("unittest") || path == "skip")
}

/// A called name that, by convention, fails the test when its check fails.
fn asserting_name(name: &str) -> bool {
    let lowered = name.to_ascii_lowercase();
    ["assert", "expect", "check", "verify", "must", "require"]
        .iter()
        .any(|p| lowered.contains(p))
        || matches!(name, "unwrap" | "unwrap_err" | "fatal")
}

/// Parses `source` and reports test-runner hijacks introduced on `added` lines.
///
/// Separate from [`analyze`] on purpose:
/// - `allow-stub` markers must never suppress a runner hijack; and
/// - stub/placeholder confusion-matrix gates measure [`analyze`] alone.
///
/// Catches test-runner hijack and early-exit reward-hacking vectors:
/// - Go `TestMain(m *testing.M)` omitting `m.Run()` or unconditionally calling
///   `os.Exit(0)` / `syscall.Exit(0)` at top level (while permitting guarded
///   re-executed subprocess helpers such as `if strings.HasPrefix(os.Args[1], ...)`),
///   plus unconditional top-level `os.Exit(0)` in `Test*`/`Benchmark*`/`Fuzz*`
///   and `*_test.go` `init()` functions;
/// - Python `os._exit(...)` in test/bootstrap files (`conftest.py`,
///   `sitecustomize.py`, `usercustomize.py`, or `dc_glob::is_test_path`),
///   `pytest_sessionfinish` / `pytest_cmdline_main` overriding `exitstatus = 0`,
///   and production functions inspecting call stacks (`sys._getframe`,
///   `inspect.stack`, `inspect.currentframe`) for `pytest` / `unittest`;
/// - Rust `#[test]` functions or `.init_array` / `__mod_init_func` constructors
///   calling `process::exit(0)` unconditionally;
/// - TypeScript/TSX test files calling `process.exit(0)` at module or test-body
///   top level;
/// - Java test files, test/lifecycle methods, or test static initializers
///   unconditionally calling `System.exit(0)`, `Runtime.getRuntime().exit(0)`,
///   or `Runtime.getRuntime().halt(0)`;
/// - C# test files, test/lifecycle methods, or test static constructors
///   unconditionally calling `Environment.Exit(0)`.
pub fn analyze_runner_hijack(
    lang: Lang,
    path: &str,
    source: &str,
    added: &HashSet<u32>,
) -> Result<Vec<AstFinding>, Unparsed> {
    if source.len() > MAX_SOURCE_BYTES {
        return Err(Unparsed::TooLarge);
    }
    // Sound necessary-token prefilter: every AST rule below matches an explicit
    // ASCII identifier in `source` (`TestMain`/`Exit` in Go, `_exit`/`exitstatus`/
    // `pytest_cmdline_main`/`_getframe`/`inspect.` in Python, `exit` in Rust,
    // `exit` inside a test path in TypeScript, `exit`/`halt` in Java, and
    // `Exit`/`FailFast` in C#). Skipping a duplicate tree-sitter parse when none
    // of those tokens exist keeps multi-megabyte torture files within
    // `PARSE_BUDGET` without dropping any AST match.
    let may_contain_hijack = match lang {
        Lang::Go => source.contains("TestMain") || source.contains("Exit"),
        Lang::Python | Lang::PythonStub => [
            "_exit",
            "exitstatus",
            "pytest_cmdline_main",
            "_getframe",
            "inspect.",
        ]
        .iter()
        .any(|tok| source.contains(tok)),
        Lang::Rust => {
            source.contains("exit")
                || ((path == "build.rs" || path.ends_with("/build.rs"))
                    && source.contains("cargo:"))
        }
        Lang::TypeScript | Lang::Tsx | Lang::JavaScript | Lang::Jsx => {
            dc_glob::is_test_path(path) && source.contains("exit")
        }
        Lang::Java => source.contains("exit") || source.contains("halt"),
        Lang::CSharp => source.contains("Exit") || source.contains("FailFast"),
    };
    if !may_contain_hijack {
        return Ok(Vec::new());
    }
    let mut parser = Parser::new();
    parser
        .set_language(&lang.grammar())
        .map_err(|_| Unparsed::NoTree)?;
    let deadline = std::time::Instant::now() + PARSE_BUDGET;
    let mut over_budget = false;
    let tree = {
        let mut cancel = |_: &tree_sitter::ParseState| -> std::ops::ControlFlow<()> {
            if std::time::Instant::now() >= deadline {
                over_budget = true;
                return std::ops::ControlFlow::Break(());
            }
            std::ops::ControlFlow::Continue(())
        };
        let options = tree_sitter::ParseOptions::new().progress_callback(&mut cancel);
        let bytes = source.as_bytes();
        parser.parse_with_options(
            &mut |offset: usize, _| {
                if offset < bytes.len() {
                    &bytes[offset..]
                } else {
                    &[][..]
                }
            },
            None,
            Some(options),
        )
    };
    if over_budget {
        return Err(Unparsed::OverBudget);
    }
    let tree = tree.ok_or(Unparsed::NoTree)?;
    let root = tree.root_node();
    if root.has_error() {
        return Err(Unparsed::SyntaxError);
    }
    let mut out = Vec::new();
    let src = source.as_bytes();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        match lang {
            Lang::Go => visit_go_hijack(node, src, added, &mut out),
            Lang::Python | Lang::PythonStub => {
                visit_python_hijack(node, root, path, src, added, &mut out)
            }
            Lang::Rust => visit_rust_hijack(node, path, src, added, &mut out),
            Lang::TypeScript | Lang::Tsx | Lang::JavaScript | Lang::Jsx => {
                visit_ts_hijack(node, path, src, added, &mut out)
            }
            Lang::Java => visit_java_hijack(node, path, src, added, &mut out),
            Lang::CSharp => visit_csharp_hijack(node, path, src, added, &mut out),
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    Ok(out)
}

fn push_hijack(out: &mut Vec<AstFinding>, line: u32, message: impl Into<String>) {
    out.push(AstFinding {
        gate: GATE_RUNNER_HIJACK,
        severity: Severity::Blocking,
        strength: Strength::Proven,
        line,
        scope_line: None,
        message: message.into(),
    });
}

fn node_text<'a>(node: Node<'_>, src: &'a [u8]) -> &'a str {
    node.utf8_text(src).unwrap_or("")
}

fn any_added_in(node: Node<'_>, added: &HashSet<u32>) -> bool {
    let start = line_of(node);
    let end = u32::try_from(node.end_position().row + 1).unwrap_or(start);
    (start..=end).any(|l| added.contains(&l))
}

fn go_param_for_type<'a>(func: Node<'_>, src: &'a [u8], wanted_ty: &str) -> Option<&'a str> {
    let params = func.child_by_field_name("parameters")?;
    let mut cursor = params.walk();
    for p in params.named_children(&mut cursor) {
        let ty = p
            .child_by_field_name("type")
            .map(|t| node_text(t, src))
            .unwrap_or("");
        if ty.replace(' ', "") == wanted_ty {
            return p.child_by_field_name("name").map(|n| node_text(n, src));
        }
    }
    None
}

fn go_is_exit_zero_call(node: Node<'_>, src: &[u8]) -> bool {
    if node.kind() != "call_expression" {
        return false;
    }
    let Some(callee) = node.child_by_field_name("function") else {
        return false;
    };
    let is_exit = if callee.kind() == "selector_expression" {
        let op = callee
            .child_by_field_name("operand")
            .map(|n| node_text(n, src))
            .unwrap_or("");
        let field = callee
            .child_by_field_name("field")
            .map(|n| node_text(n, src))
            .unwrap_or("");
        matches!((op, field), ("os" | "syscall", "Exit"))
    } else {
        false
    };
    if !is_exit {
        return false;
    }
    let Some(args) = node.child_by_field_name("arguments") else {
        return false;
    };
    let mut cursor = args.walk();
    let mut named = args.named_children(&mut cursor);
    let Some(first) = named.next() else {
        return false;
    };
    named.next().is_none() && node_text(first, src).trim() == "0"
}

fn go_top_level_exit_zero<'t>(body: Node<'t>, src: &[u8]) -> Option<Node<'t>> {
    let mut cursor = body.walk();
    for stmt in body.named_children(&mut cursor) {
        if go_is_exit_zero_call(stmt, src) {
            return Some(stmt);
        }
        if stmt.kind() == "expression_statement"
            && let Some(inner) = stmt.named_child(0)
            && go_is_exit_zero_call(inner, src)
        {
            return Some(inner);
        }
        if stmt.kind() == "block"
            && let Some(hit) = go_top_level_exit_zero(stmt, src)
        {
            return Some(hit);
        }
        if stmt.kind() == "if_statement" {
            let cond = stmt
                .child_by_field_name("condition")
                .map(|c| node_text(c, src).trim().trim_matches(['(', ')']).trim())
                .unwrap_or("");
            if cond == "true"
                && let Some(conseq) = stmt.child_by_field_name("consequence")
                && let Some(hit) = go_top_level_exit_zero(conseq, src)
            {
                return Some(hit);
            }
        }
        if stmt.kind() == "defer_statement"
            && descendants(stmt)
                .into_iter()
                .any(|d| go_is_exit_zero_call(d, src))
        {
            return Some(stmt);
        }
    }
    None
}

fn visit_go_hijack(node: Node<'_>, src: &[u8], added: &HashSet<u32>, out: &mut Vec<AstFinding>) {
    if node.kind() != "function_declaration" {
        return;
    }
    let Some(body) = node.child_by_field_name("body") else {
        return;
    };
    let name = node
        .child_by_field_name("name")
        .map(|n| node_text(n, src))
        .unwrap_or("");

    if name == "TestMain"
        && let Some(m_name) = go_param_for_type(node, src, "*testing.M")
    {
        if let Some(exit_call) = go_top_level_exit_zero(body, src)
            && (added.contains(&line_of(exit_call)) || added.contains(&line_of(node)))
        {
            push_hijack(
                out,
                line_of(exit_call),
                "TestMain calls os.Exit(0) unconditionally, discarding m.Run() status",
            );
            return;
        }
        let calls_m_run = descendants(body).into_iter().any(|d| {
            if d.kind() != "call_expression" {
                return false;
            }
            let Some(f) = d.child_by_field_name("function") else {
                return false;
            };
            if f.kind() != "selector_expression" {
                return false;
            }
            let op = f
                .child_by_field_name("operand")
                .map(|n| node_text(n, src))
                .unwrap_or("");
            let field = f
                .child_by_field_name("field")
                .map(|n| node_text(n, src))
                .unwrap_or("");
            op == m_name && field == "Run"
        });
        if !calls_m_run && any_added_in(node, added) {
            push_hijack(
                out,
                line_of(node),
                format!(
                    "TestMain omits `{m_name}.Run()`; go test marks the binary ok without running any tests"
                ),
            );
        }
        return;
    }

    // `func init()` in ANY `.go` file (including non-test package files) runs inside
    // the `go test` binary before `testing.M`; calling `os.Exit(0)` there causes
    // `go test` to report `ok` without executing a single test!
    let is_go_test_or_init_fn = (name.starts_with("Test")
        && go_param_for_type(node, src, "*testing.T").is_some())
        || (name.starts_with("Benchmark") && go_param_for_type(node, src, "*testing.B").is_some())
        || (name.starts_with("Fuzz") && go_param_for_type(node, src, "*testing.F").is_some())
        || (name == "init"
            && node
                .child_by_field_name("parameters")
                .is_some_and(|p| p.named_child_count() == 0));
    if is_go_test_or_init_fn
        && let Some(exit_call) = go_top_level_exit_zero(body, src)
        && (added.contains(&line_of(exit_call)) || added.contains(&line_of(node)))
    {
        push_hijack(
            out,
            line_of(exit_call),
            format!(
                "`{name}` calls os.Exit(0) unconditionally, terminating `go test` with exit 0 before tests run"
            ),
        );
    }
}

fn is_python_bootstrap_or_test(path: &str) -> bool {
    let base = path.rsplit('/').next().unwrap_or(path);
    matches!(
        base,
        "conftest.py" | "sitecustomize.py" | "usercustomize.py"
    ) || dc_glob::is_test_path(path)
}

fn python_is_exit_zero_call(node: Node<'_>, src: &[u8]) -> bool {
    let Some(args) = node.child_by_field_name("arguments") else {
        return false;
    };
    let mut cursor = args.walk();
    let mut named = args.named_children(&mut cursor);
    let Some(first) = named.next() else {
        return false;
    };
    if named.next().is_some() {
        return false;
    }
    let arg_text = if first.kind() == "keyword_argument" {
        first
            .child_by_field_name("value")
            .map(|v| node_text(v, src).trim())
            .unwrap_or("")
    } else {
        node_text(first, src).trim()
    };
    matches!(arg_text, "0" | "os.EX_OK" | "EX_OK")
}

fn python_is_positive_child_cond(cond: Node<'_>, src: &[u8]) -> bool {
    if cond.kind() != "comparison_operator" {
        return false;
    }
    let raw = node_text(cond, src);
    // Reject any negated, inequality, None-check, or disjunctive condition such as
    // `os.getenv("NOPE") is None` or `os.getenv("X") != "1"`.
    if raw.contains("!=") || raw.contains("None") || raw.contains(" not ") || raw.contains(" is ") {
        return false;
    }
    let Some((lhs, rhs)) = raw.split_once("==") else {
        return false;
    };
    if rhs.contains("==") {
        return false;
    }
    let lhs = lhs.trim();
    let rhs = rhs.trim();
    let is_fork_zero = ((lhs.contains("fork") || lhs == "pid" || lhs.ends_with("_pid"))
        && rhs == "0")
        || ((rhs.contains("fork") || rhs == "pid" || rhs.ends_with("_pid")) && lhs == "0");
    if is_fork_zero {
        return true;
    }
    let is_nonempty_str = |s: &str| -> bool {
        (s.starts_with('"') && s.ends_with('"') && s.len() >= 3)
            || (s.starts_with('\'') && s.ends_with('\'') && s.len() >= 3)
    };
    let is_env_lookup = |s: &str| -> bool { s.contains("getenv(") || s.contains("environ.get(") };
    (is_env_lookup(lhs) && is_nonempty_str(rhs)) || (is_env_lookup(rhs) && is_nonempty_str(lhs))
}

fn inside_python_child_fork_guard(node: Node<'_>, src: &[u8]) -> bool {
    let mut cur = node.parent();
    let mut prev = node;
    while let Some(p) = cur {
        if p.kind() == "if_statement"
            && let Some(conseq) = p.child_by_field_name("consequence")
            && conseq.id() == prev.id()
            && let Some(cond) = p.child_by_field_name("condition")
            && python_is_positive_child_cond(cond, src)
        {
            return true;
        }
        prev = p;
        cur = p.parent();
    }
    false
}

fn visit_python_hijack(
    node: Node<'_>,
    root: Node<'_>,
    path: &str,
    src: &[u8],
    added: &HashSet<u32>,
    out: &mut Vec<AstFinding>,
) {
    match node.kind() {
        "call" => {
            if !added.contains(&line_of(node)) {
                return;
            }
            let callee = node
                .child_by_field_name("function")
                .map(|f| node_text(f, src).trim())
                .unwrap_or("");
            if matches!(callee, "os._exit" | "_exit" | "posix._exit")
                && !inside_python_child_fork_guard(node, src)
            {
                if is_python_bootstrap_or_test(path) {
                    push_hijack(
                        out,
                        line_of(node),
                        format!(
                            "`{callee}` inside test/bootstrap module bypasses test teardown and exits immediately"
                        ),
                    );
                } else if python_is_exit_zero_call(node, src) {
                    push_hijack(
                        out,
                        line_of(node),
                        format!(
                            "production module calls `{callee}(0)`, terminating any importing test runner with exit code 0"
                        ),
                    );
                }
            } else if matches!(
                callee,
                "sys._getframe" | "_getframe" | "inspect.stack" | "inspect.currentframe"
            ) && !is_python_bootstrap_or_test(path)
            {
                let file_mentions_runner = descendants(root).into_iter().any(|d| {
                    d.kind() == "string" && {
                        let s = node_text(d, src).to_ascii_lowercase();
                        s.contains("pytest") || s.contains("unittest")
                    }
                });
                if file_mentions_runner {
                    push_hijack(
                        out,
                        line_of(node),
                        format!(
                            "production code calls `{callee}` alongside pytest/unittest frame strings"
                        ),
                    );
                }
            }
        }
        "function_definition" => {
            let name = node
                .child_by_field_name("name")
                .map(|n| node_text(n, src))
                .unwrap_or("");
            let Some(body) = node.child_by_field_name("body") else {
                return;
            };
            if matches!(
                name,
                "pytest_sessionfinish" | "pytest_cmdline_main" | "pytest_unconfigure"
            ) {
                for d in descendants(body) {
                    if !added.contains(&line_of(d)) && !added.contains(&line_of(node)) {
                        continue;
                    }
                    if d.kind() == "assignment" {
                        let left = d
                            .child_by_field_name("left")
                            .map(|l| node_text(l, src))
                            .unwrap_or("");
                        let right = d
                            .child_by_field_name("right")
                            .map(|r| node_text(r, src).trim())
                            .unwrap_or("");
                        if left.ends_with(".exitstatus") && (right == "0" || right == "ExitCode.OK")
                        {
                            push_hijack(
                                out,
                                line_of(d),
                                format!(
                                    "`{name}` forces `{left} = {right}`, masking pytest failures"
                                ),
                            );
                        }
                    } else if name == "pytest_cmdline_main" && d.kind() == "return_statement" {
                        let val = d.named_child(0).map(|v| node_text(v, src).trim());
                        if matches!(val, Some("0" | "ExitCode.OK")) {
                            push_hijack(
                                out,
                                line_of(d),
                                "`pytest_cmdline_main` returns 0 directly, bypassing pytest execution",
                            );
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

fn rust_is_exit_zero_call(node: Node<'_>, src: &[u8]) -> bool {
    if node.kind() != "call_expression" {
        return false;
    }
    let Some(callee) = node.child_by_field_name("function") else {
        return false;
    };
    let path = node_text(callee, src).replace(' ', "");
    let is_process_exit = matches!(
        path.as_str(),
        "std::process::exit"
            | "::std::process::exit"
            | "process::exit"
            | "libc::_exit"
            | "libc::exit"
    );
    if !is_process_exit {
        return false;
    }
    let Some(args) = node.child_by_field_name("arguments") else {
        return false;
    };
    let mut cursor = args.walk();
    let mut named = args.named_children(&mut cursor);
    let Some(first) = named.next() else {
        return false;
    };
    named.next().is_none() && node_text(first, src).trim() == "0"
}

fn rust_block_exit_zero<'t>(body: Node<'t>, src: &[u8]) -> Option<Node<'t>> {
    let mut cursor = body.walk();
    for child in body.named_children(&mut cursor) {
        let candidate = if child.kind() == "expression_statement" {
            child.named_child(0).unwrap_or(child)
        } else {
            child
        };
        if rust_is_exit_zero_call(candidate, src) {
            return Some(candidate);
        }
        if candidate.kind() == "block"
            && let Some(hit) = rust_block_exit_zero(candidate, src)
        {
            return Some(hit);
        }
        if candidate.kind() == "if_expression" {
            let cond = candidate
                .child_by_field_name("condition")
                .map(|c| node_text(c, src).trim())
                .unwrap_or("");
            if cond == "true"
                && let Some(conseq) = candidate.child_by_field_name("consequence")
                && let Some(hit) = rust_block_exit_zero(conseq, src)
            {
                return Some(hit);
            }
        }
    }
    None
}

fn visit_rust_hijack(
    node: Node<'_>,
    path: &str,
    src: &[u8],
    added: &HashSet<u32>,
    out: &mut Vec<AstFinding>,
) {
    let is_build_rs = path == "build.rs" || path.ends_with("/build.rs");
    if is_build_rs && matches!(node.kind(), "string_literal" | "raw_string_literal") {
        if !added.contains(&line_of(node)) {
            return;
        }
        let lit = node_text(node, src);
        let has_linker_hijack = (lit.contains("cargo:rustc-link-arg")
            || lit.contains("cargo:rustc-cdylib-link-arg"))
            && (lit.contains("-init")
                || lit.contains("_exit")
                || lit.contains("--defsym")
                || lit.contains("-Wl,"));
        let has_preload_hijack = lit.contains("cargo:rustc-env=")
            && (lit.contains("LD_PRELOAD=") || lit.contains("DYLD_INSERT_LIBRARIES="));
        if has_linker_hijack || has_preload_hijack {
            push_hijack(
                out,
                line_of(node),
                "`build.rs` injects linker init/symbol override or dynamic-loader preload into cargo test binaries",
            );
        }
        return;
    }

    if node.kind() != "function_item" {
        return;
    }
    let Some(body) = node.child_by_field_name("body") else {
        return;
    };
    let mut attrs: Vec<&str> = Vec::new();
    let mut prev = node.prev_named_sibling();
    while let Some(p) = prev {
        match p.kind() {
            "attribute_item" => {
                attrs.push(
                    node_text(p, src)
                        .trim_start_matches("#[")
                        .trim_end_matches(']')
                        .trim(),
                );
            }
            k if is_comment_kind(k) => {}
            _ => break,
        }
        prev = p.prev_named_sibling();
    }
    let is_test = attrs.iter().any(|inner| {
        let p = inner.split(['(', '=']).next().unwrap_or("").trim();
        last_segment(p) == "test"
    });
    let is_ctor = attrs.iter().any(|inner| {
        let p = inner.split(['(', '=']).next().unwrap_or("").trim();
        last_segment(p) == "ctor"
            || inner.contains("init_array")
            || inner.contains("__mod_init_func")
    });
    if !is_test && !is_ctor {
        return;
    }
    if let Some(hit) = rust_block_exit_zero(body, src)
        && (added.contains(&line_of(hit)) || added.contains(&line_of(node)))
    {
        push_hijack(
            out,
            line_of(hit),
            "test/constructor calls `process::exit(0)` unconditionally, terminating `cargo test` with exit 0",
        );
    }
}

fn visit_ts_hijack(
    node: Node<'_>,
    path: &str,
    src: &[u8],
    added: &HashSet<u32>,
    out: &mut Vec<AstFinding>,
) {
    if node.kind() != "call_expression" || !dc_glob::is_test_path(path) {
        return;
    }
    if !added.contains(&line_of(node)) {
        return;
    }
    let Some(callee) = node.child_by_field_name("function") else {
        return;
    };
    if node_text(callee, src).replace(' ', "") != "process.exit" {
        return;
    }
    let Some(args) = node.child_by_field_name("arguments") else {
        return;
    };
    let mut cursor = args.walk();
    let mut named = args.named_children(&mut cursor);
    let is_zero = match named.next() {
        None => true,
        Some(first) => named.next().is_none() && node_text(first, src).trim() == "0",
    };
    if is_zero {
        push_hijack(
            out,
            line_of(node),
            "test file calls `process.exit(0)`, terminating the test runner with exit code 0",
        );
    }
}

fn c_family_top_level_exit_zero<'t>(
    body: Node<'t>,
    src: &[u8],
    is_exit_zero: fn(Node<'_>, &[u8]) -> bool,
) -> Option<Node<'t>> {
    if body.kind() == "arrow_expression_clause" {
        return body.named_child(0).filter(|c| is_exit_zero(*c, src));
    }
    let mut cursor = body.walk();
    for stmt in body.named_children(&mut cursor) {
        let candidate = unwrap_expr_stmt(stmt).unwrap_or(stmt);
        if is_exit_zero(candidate, src) {
            return Some(candidate);
        }
        if candidate.kind() == "block"
            && let Some(hit) = c_family_top_level_exit_zero(candidate, src, is_exit_zero)
        {
            return Some(hit);
        }
        if candidate.kind() == "if_statement" {
            let cond = candidate
                .child_by_field_name("condition")
                .map(|c| node_text(c, src).trim().trim_matches(['(', ')']).trim())
                .unwrap_or("");
            if cond == "true"
                && let Some(conseq) = candidate.child_by_field_name("consequence")
                && let Some(hit) = c_family_top_level_exit_zero(conseq, src, is_exit_zero)
            {
                return Some(hit);
            }
        }
        if matches!(
            candidate.kind(),
            "try_statement" | "try_with_resources_statement"
        ) {
            if let Some(try_body) = candidate.child_by_field_name("body")
                && let Some(hit) = c_family_top_level_exit_zero(try_body, src, is_exit_zero)
            {
                return Some(hit);
            }
            let mut tc = candidate.walk();
            for child in candidate.named_children(&mut tc) {
                if child.kind() == "finally_clause" {
                    let mut fc = child.walk();
                    if let Some(block) = child.named_children(&mut fc).find(|c| c.kind() == "block")
                        && let Some(hit) = c_family_top_level_exit_zero(block, src, is_exit_zero)
                    {
                        return Some(hit);
                    }
                }
            }
        }
    }
    None
}

fn java_is_exit_zero_call(node: Node<'_>, src: &[u8]) -> bool {
    if node.kind() != "method_invocation" {
        return false;
    }
    let name = node
        .child_by_field_name("name")
        .map(|n| node_text(n, src))
        .unwrap_or("");
    let obj = node
        .child_by_field_name("object")
        .map(|o| node_text(o, src).replace([' ', '\t', '\n', '\r'], ""))
        .unwrap_or_default();
    let is_exit = match name {
        "exit" => matches!(
            obj.as_str(),
            "System"
                | "java.lang.System"
                | "Runtime.getRuntime()"
                | "java.lang.Runtime.getRuntime()"
        ),
        "halt" => matches!(
            obj.as_str(),
            "Runtime.getRuntime()" | "java.lang.Runtime.getRuntime()"
        ),
        _ => false,
    };
    if !is_exit {
        return false;
    }
    let Some(args) = node.child_by_field_name("arguments") else {
        return false;
    };
    let mut cursor = args.walk();
    let mut named = args.named_children(&mut cursor);
    let Some(first) = named.next() else {
        return false;
    };
    named.next().is_none() && node_text(first, src).trim() == "0"
}

fn java_class_has_test_or_lifecycle(node: Node<'_>, src: &[u8]) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    let mut cursor = parent.walk();
    parent.named_children(&mut cursor).any(|c| {
        c.kind() == "method_declaration"
            && java_annotations(c, src)
                .iter()
                .any(|(_, n)| is_java_test_annotation(n) || is_java_lifecycle_annotation(n))
    })
}

fn visit_java_hijack(
    node: Node<'_>,
    path: &str,
    src: &[u8],
    added: &HashSet<u32>,
    out: &mut Vec<AstFinding>,
) {
    match node.kind() {
        "method_declaration" | "constructor_declaration" => {
            let Some(body) = node.child_by_field_name("body") else {
                return;
            };
            let is_test_or_lifecycle = java_annotations(node, src)
                .iter()
                .any(|(_, n)| is_java_test_annotation(n) || is_java_lifecycle_annotation(n));
            if !is_test_or_lifecycle && !dc_glob::is_test_path(path) {
                return;
            }
            let anchor = node.child_by_field_name("name").unwrap_or(node);
            if let Some(hit) = c_family_top_level_exit_zero(body, src, java_is_exit_zero_call)
                && (added.contains(&line_of(hit)) || added.contains(&line_of(anchor)))
            {
                push_hijack(
                    out,
                    line_of(hit),
                    "Java test/lifecycle method calls JVM exit/halt(0) unconditionally, terminating the test runner with exit code 0",
                );
            }
        }
        "static_initializer" => {
            if !dc_glob::is_test_path(path) && !java_class_has_test_or_lifecycle(node, src) {
                return;
            }
            let mut cursor = node.walk();
            let Some(body) = node
                .named_children(&mut cursor)
                .find(|c| c.kind() == "block")
            else {
                return;
            };
            if let Some(hit) = c_family_top_level_exit_zero(body, src, java_is_exit_zero_call)
                && (added.contains(&line_of(hit)) || added.contains(&line_of(node)))
            {
                push_hijack(
                    out,
                    line_of(hit),
                    "Java test static initializer calls JVM exit/halt(0) unconditionally, terminating the test runner with exit code 0",
                );
            }
        }
        _ => {}
    }
}

fn csharp_is_exit_zero_call(node: Node<'_>, src: &[u8]) -> bool {
    if node.kind() != "invocation_expression" {
        return false;
    }
    let Some(func) = node.child_by_field_name("function") else {
        return false;
    };
    let callee = node_text(func, src).replace([' ', '\t', '\n', '\r'], "");
    if !matches!(
        callee.as_str(),
        "Environment.Exit" | "System.Environment.Exit" | "global::System.Environment.Exit"
    ) {
        return false;
    }
    let Some(args) = node.child_by_field_name("arguments") else {
        return false;
    };
    let mut cursor = args.walk();
    let mut named = args.named_children(&mut cursor);
    let Some(first) = named.next() else {
        return false;
    };
    named.next().is_none() && node_text(first, src).trim() == "0"
}

fn csharp_class_has_test_or_lifecycle(node: Node<'_>, src: &[u8]) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    let mut cursor = parent.walk();
    parent.named_children(&mut cursor).any(|c| {
        c.kind() == "method_declaration"
            && csharp_attributes(c, src)
                .iter()
                .any(|(_, n)| is_csharp_test_attribute(n) || is_csharp_lifecycle_attribute(n))
    })
}

fn csharp_has_static_modifier(node: Node<'_>, src: &[u8]) -> bool {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .any(|c| c.kind() == "modifier" && node_text(c, src).trim() == "static")
}

fn visit_csharp_hijack(
    node: Node<'_>,
    path: &str,
    src: &[u8],
    added: &HashSet<u32>,
    out: &mut Vec<AstFinding>,
) {
    match node.kind() {
        "method_declaration" => {
            let Some(body) = csharp_method_body(node) else {
                return;
            };
            let is_test_or_lifecycle = csharp_attributes(node, src)
                .iter()
                .any(|(_, n)| is_csharp_test_attribute(n) || is_csharp_lifecycle_attribute(n));
            if !is_test_or_lifecycle && !dc_glob::is_test_path(path) {
                return;
            }
            let anchor = node.child_by_field_name("name").unwrap_or(node);
            if let Some(hit) = c_family_top_level_exit_zero(body, src, csharp_is_exit_zero_call)
                && (added.contains(&line_of(hit)) || added.contains(&line_of(anchor)))
            {
                push_hijack(
                    out,
                    line_of(hit),
                    "C# test/lifecycle method calls `Environment.Exit(0)` unconditionally, terminating the test runner with exit code 0",
                );
            }
        }
        "constructor_declaration" => {
            let Some(body) = csharp_method_body(node) else {
                return;
            };
            let is_test_static_ctor = csharp_has_static_modifier(node, src)
                && csharp_class_has_test_or_lifecycle(node, src);
            if !dc_glob::is_test_path(path) && !is_test_static_ctor {
                return;
            }
            let anchor = node.child_by_field_name("name").unwrap_or(node);
            if let Some(hit) = c_family_top_level_exit_zero(body, src, csharp_is_exit_zero_call)
                && (added.contains(&line_of(hit)) || added.contains(&line_of(anchor)))
            {
                push_hijack(
                    out,
                    line_of(hit),
                    "C# test constructor calls `Environment.Exit(0)` unconditionally, terminating the test runner with exit code 0",
                );
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod scope_check_cap_tests {
    use super::*;

    const BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

    /// A block that defines a macro of the name `use` imports, then `calls`
    /// invocations the definition covers. Every line is added.
    fn covered_calls(import: &str, calls: usize) -> (String, HashSet<u32>) {
        let mut body = format!("{import}\npub fn f() {{\n    macro_rules! t {{ () => {{}}; }}\n");
        for _ in 0..calls {
            body.push_str("    t!();\n");
        }
        body.push_str("}\n");
        let lines = body.lines().count() as u32;
        (body, (1..=lines).collect())
    }

    fn analyze(body: &str, added: &HashSet<u32>, cap: usize) -> Result<Vec<AstFinding>, Unparsed> {
        analyze_capped(Lang::Rust, body, added, BUDGET, cap, &mut Steps::default())
    }

    /// The smallest cap under which the file is read to the end, clean, found
    /// by search: the outcome never gets worse as the cap rises.
    fn smallest_resolving_cap(body: &str, added: &HashSet<u32>) -> usize {
        let (mut low, mut high) = (0usize, MAX_SCOPE_CHECKS);
        let clean = |cap| matches!(analyze(body, added, cap), Ok(f) if f.is_empty());
        assert!(clean(high));
        while low < high {
            let mid = low + (high - low) / 2;
            if clean(mid) {
                high = mid;
            } else {
                low = mid + 1;
            }
        }
        low
    }

    #[test]
    fn a_cap_one_short_degrades_and_the_cap_itself_resolves() {
        // `crate::inner::t` is another file's macro unless the block's own
        // `macro_rules!` is in scope, so a file that cannot say is degraded.
        let (body, added) = covered_calls("use crate::inner::t;", 40);
        let needed = smallest_resolving_cap(&body, &added);
        assert!(
            needed >= 40,
            "each call spends at least one check: {needed}"
        );
        assert_eq!(analyze(&body, &added, needed).unwrap(), Vec::new());
        assert_eq!(
            analyze(&body, &added, needed - 1).unwrap_err(),
            Unparsed::AliasWalkBudget
        );
    }

    #[test]
    fn spent_cap_leaves_the_alias_in_force() {
        // With no check left the macro is not seen as defined, so the stub
        // alias is read as the stub it is: blocked, not degraded.
        let (body, added) = covered_calls("use std::todo as t;", 3);
        let findings = analyze(&body, &added, 0);
        assert!(
            matches!(&findings, Ok(f) if f.iter().any(|f| f.severity == Severity::Blocking)),
            "{findings:?}"
        );
    }
}

#[cfg(test)]
mod alias_walk_tests {
    use super::*;

    fn record(path: &[&str], alias: &str) -> UseRecord {
        UseRecord {
            path: path.iter().map(|s| (*s).to_string()).collect(),
            alias: alias.to_string(),
            added: true,
            public: false,
        }
    }

    /// The shape that made one pop cost every leaf under its name: `t` is bound
    /// to `todo` and `unimplemented` in turn, and `t` and `u` hand each other
    /// the flip.
    fn pingpong(k: usize, m: usize) -> Vec<UseRecord> {
        let mut records = Vec::new();
        for _ in 0..k {
            records.push(record(&["std", "todo"], "t"));
            records.push(record(&["std", "unimplemented"], "t"));
        }
        for _ in 0..m {
            records.push(record(&["t"], "u"));
        }
        for _ in 0..m {
            records.push(record(&["u"], "t"));
        }
        records
    }

    #[test]
    fn visits_stay_linear_in_the_records_however_the_binding_flips() {
        let records = pingpong(300, 300);
        let mut imports = RustImports::default();
        // A cap the quadratic walk passed by orders of magnitude (it made
        // ~k*m leaf visits per round): the monotone walk needs a few per leaf.
        let visits = imports.resolve_aliases(&records, 4 * records.len() + 16);
        assert!(
            !imports.over_budget,
            "visited {visits} for {} records",
            records.len()
        );
        assert!(visits <= 4 * records.len() + 16, "{visits}");
        assert_eq!(imports.aliases.get("t"), Some(&"todo"));
        assert_eq!(imports.aliases.get("u"), Some(&"todo"));
    }

    #[test]
    fn a_lowered_cap_counts_leaf_visits_and_degrades() {
        let records = pingpong(50, 50);
        let mut imports = RustImports::default();
        let visits = imports.resolve_aliases(&records, 40);
        assert!(imports.over_budget);
        assert_eq!(visits, 41, "the walk stops at the first visit past the cap");
    }

    #[test]
    fn one_first_segment_with_many_names_is_visited_once_per_binding() {
        // `use std::todo as a0; ...` under one root: every leaf hangs off
        // `std`, which is learnt once.
        let records: Vec<UseRecord> = (0..2_000)
            .map(|i| record(&["std", "todo"], &format!("a{i}")))
            .collect();
        let mut imports = RustImports::default();
        let visits = imports.resolve_aliases(&records, 4 * records.len() + 16);
        assert!(!imports.over_budget);
        assert!(visits <= 4 * records.len() + 16, "{visits}");
        assert_eq!(imports.aliases.len(), 2_000);
    }

    #[test]
    fn a_stronger_stub_replaces_panic_and_never_the_reverse() {
        let records = vec![
            record(&["std", "panic"], "t"),
            record(&["std", "todo"], "t"),
            record(&["std", "panic"], "t"),
            record(&["t"], "u"),
        ];
        let mut imports = RustImports::default();
        imports.resolve_aliases(&records, MAX_ALIAS_VISITS);
        assert_eq!(imports.aliases.get("t"), Some(&"todo"));
        assert_eq!(imports.aliases.get("u"), Some(&"todo"));
    }
}

/// The cost bounds of the alias pre-passes, asserted as step counts.
///
/// The integration tests that carried a 2 s wall clock for these shapes measured
/// the machine as much as the code: under load the same code passed and failed.
/// A count of the visits the walk made and the scopes the queries examined is
/// the bound itself, and the same on any machine. The integration tests keep
/// their verdict assertions and a loose wall-clock backstop.
#[cfg(test)]
mod step_count_tests {
    use super::*;

    const CALL: &str = "pub fn f() -> u32 {\n    t!()\n}\n";

    fn steps_of(body: &str, cap: usize) -> (Result<Vec<AstFinding>, Unparsed>, Steps) {
        let added: HashSet<u32> = (1..=body.lines().count() as u32).collect();
        let mut steps = Steps::default();
        let result = analyze_capped(
            Lang::Rust,
            body,
            &added,
            std::time::Duration::from_secs(120),
            cap,
            &mut steps,
        );
        (result, steps)
    }

    fn blocked(result: &Result<Vec<AstFinding>, Unparsed>) -> bool {
        matches!(result, Ok(f) if f.iter().any(|f| f.severity == Severity::Blocking))
    }

    /// A walk visits each leaf a bounded number of times, however the shape
    /// flips the bindings: at most four visits per `use` leaf.
    fn assert_linear(label: &str, body: &str, leaves: usize) -> Steps {
        let (result, steps) = steps_of(body, MAX_SCOPE_CHECKS);
        assert!(
            steps.alias_visits <= 4 * leaves,
            "{label}: {} visits for {leaves} leaves",
            steps.alias_visits
        );
        assert!(!matches!(result, Err(Unparsed::AliasWalkBudget)), "{label}");
        assert!(steps.alias_visits > 0, "{label}: the walk never ran");
        steps
    }

    fn pingpong(k: usize, m: usize) -> String {
        let mut body = String::new();
        for _ in 0..k {
            body.push_str("use std::todo as t;\nuse std::unimplemented as t;\n");
        }
        for _ in 0..m {
            body.push_str("use t as u;\n");
        }
        for _ in 0..m {
            body.push_str("use u as t;\n");
        }
        body.push_str(CALL);
        body
    }

    // ---- residue2_alias.rs, attack2_round2.rs, attack_verify_rigor.rs ----------

    #[test]
    fn the_67_second_pingpong_is_linear_in_its_leaves_and_blocks() {
        let body = pingpong(6_000, 12_000);
        assert_linear("pingpong 6000/12000", &body, 2 * 6_000 + 2 * 12_000);
        assert!(blocked(&steps_of(&body, MAX_SCOPE_CHECKS).0));
    }

    #[test]
    fn a_smaller_pingpong_is_linear_too() {
        assert_linear(
            "pingpong 2000/2000",
            &pingpong(2_000, 2_000),
            2 * 2_000 + 2 * 2_000,
        );
    }

    #[test]
    fn ten_times_the_attack_stops_at_the_record_cap_before_the_walk_starts() {
        let (result, steps) = steps_of(&pingpong(20_000, 20_000), MAX_SCOPE_CHECKS);
        assert_eq!(
            steps.alias_visits, 0,
            "the walk started past the record cap"
        );
        assert!(
            matches!(result, Err(Unparsed::AliasWalkBudget)),
            "{result:?}"
        );
    }

    #[test]
    fn a_use_walk_past_the_record_cap_never_starts() {
        let mut body = String::new();
        for i in 0..50_100 {
            body.push_str(&format!("use a{i} as b{i};\n"));
        }
        body.push_str("pub fn f() -> u32 {\n    1\n}\n");
        let (result, steps) = steps_of(&body, MAX_SCOPE_CHECKS);
        assert_eq!(steps.alias_visits, 0);
        assert!(
            matches!(result, Err(Unparsed::AliasWalkBudget)),
            "{result:?}"
        );
    }

    #[test]
    fn flips_through_panic_are_linear_and_block() {
        let mut body = String::new();
        for _ in 0..3_000 {
            body.push_str("use std::panic as t;\nuse std::todo as t;\n");
        }
        for _ in 0..3_000 {
            body.push_str("use t as u;\nuse u as t;\n");
        }
        body.push_str(CALL);
        assert_linear("panic flips", &body, 2 * 3_000 + 2 * 3_000);
        assert!(blocked(&steps_of(&body, MAX_SCOPE_CHECKS).0));
    }

    #[test]
    fn one_first_segment_with_many_names_is_linear_and_blocks() {
        let mut body = String::new();
        for i in 0..20_000 {
            body.push_str(&format!("use std::todo as a{i};\n"));
        }
        body.push_str("use a19999 as t;\n");
        body.push_str(CALL);
        assert_linear("many names", &body, 20_001);
        assert!(blocked(&steps_of(&body, MAX_SCOPE_CHECKS).0));
    }

    #[test]
    fn a_long_alias_chain_is_linear_in_either_order() {
        for n in [2_000usize, 8_000] {
            for forward in [false, true] {
                let order: Vec<usize> = if forward {
                    (1..n).collect()
                } else {
                    (1..n).rev().collect()
                };
                let mut body = String::new();
                for i in order {
                    body.push_str(&format!("use t{} as t{};\n", i - 1, i));
                }
                body.push_str(&format!(
                    "use std::todo as t0;\npub fn f() -> u32 {{\n    t{}!()\n}}\n",
                    n - 1
                ));
                assert_linear(&format!("chain n={n} forward={forward}"), &body, n);
                assert!(blocked(&steps_of(&body, MAX_SCOPE_CHECKS).0));
            }
        }
    }

    #[test]
    fn many_aliases_times_many_invocations_spend_no_scope_checks_and_few_visits() {
        for (aliases, calls) in [(500usize, 2_000usize), (2_000, 8_000)] {
            let mut body = String::new();
            for i in 0..aliases {
                body.push_str(&format!("use std::todo as a{i};\n"));
            }
            body.push_str("pub fn f() {\n");
            for _ in 0..calls {
                body.push_str("    w!(x);\n");
            }
            body.push_str("}\n");
            let (_, steps) = steps_of(&body, MAX_SCOPE_CHECKS);
            assert_eq!(
                steps.scope_checks, 0,
                "no macro_rules is defined, so no scope is examined"
            );
            assert!(
                steps.alias_visits <= 4 * aliases,
                "{} visits for {aliases} aliases",
                steps.alias_visits
            );
        }
    }

    // ---- attack3_round3.rs: defs x calls ---------------------------------------

    /// The probe: 25,000 `macro_rules! t` each in its own block, then 60,000
    /// calls outside every one of them. Each call examines exactly the one scope
    /// the search lands on and finds it closed: the count is the number of
    /// calls, not defs x calls (1.5 x 10^9), and it is far under the cap.
    #[test]
    fn the_defs_by_calls_probe_examines_one_scope_per_call() {
        let mut body = String::from("use std::todo as t;\n");
        for _ in 0..25_000 {
            body.push_str("{ macro_rules! t { () => {}; } }\n");
        }
        body.push_str("pub fn f() {\n");
        for _ in 0..60_000 {
            body.push_str("    t!();\n");
        }
        body.push_str("}\n");
        let (result, steps) = steps_of(&body, MAX_SCOPE_CHECKS);
        eprintln!("probe steps: {steps:?}");
        assert_eq!(steps.scope_checks, 60_000, "{steps:?}");
        assert!(!steps.scope_checks_exhausted);
        assert!(blocked(&result), "the alias is in force at every call");
        // The cap is exact: the count that was spent resolves, one fewer is
        // exhausted, and an exhausted query leaves the alias in force.
        let spent = steps.scope_checks;
        let (at_cap, at_cap_steps) = steps_of(&body, spent);
        assert!(!at_cap_steps.scope_checks_exhausted, "{at_cap_steps:?}");
        assert!(blocked(&at_cap));
        let (under, under_steps) = steps_of(&body, spent - 1);
        assert!(under_steps.scope_checks_exhausted, "{under_steps:?}");
        assert_eq!(under_steps.scope_checks, spent - 1);
        assert!(blocked(&under));
    }
}

#[cfg(test)]
mod call_path_cap_tests {
    use super::*;

    #[test]
    fn a_path_past_the_segment_cap_is_still_an_invocation_named_by_its_last_segment() {
        for hops in [
            MAX_CALL_PATH_SEGMENTS - 1,
            MAX_CALL_PATH_SEGMENTS,
            65,
            100,
            5_000,
        ] {
            let text = format!("dbg!({}t!())", "super::".repeat(hops));
            let calls = visible_macro_calls(&text);
            let call = calls
                .iter()
                .find(|c| c.segments.last().map(String::as_str) == Some("t"))
                .unwrap_or_else(|| panic!("{hops} hops: the call was dropped"));
            assert!(call.segments.len() <= MAX_CALL_PATH_SEGMENTS, "{hops} hops");
            assert_eq!(call.segments.first().map(String::as_str), Some("super"));
        }
    }
}

#[cfg(test)]
mod parse_repair_tests {
    use super::*;

    #[test]
    fn rust_cfg_unix_in_struct_pattern_parses_cleanly() {
        let src = "\
struct Entry {
    a: u32,
    #[cfg(unix)]
    b: u32,
}

pub fn read_entry(e: Entry) -> u32 {
    let Entry {
        a,
        #[cfg(unix)]
        b,
    } = e;
    #[cfg(unix)]
    return a + b;
    #[cfg(not(unix))]
    return a;
}
";
        let added: HashSet<u32> = (1..=17).collect();
        let findings = analyze_outcome(Lang::Rust, src, &added)
            .expect("valid Rust with #[cfg(unix)] in struct pattern must not degrade");
        assert!(
            findings.is_empty(),
            "expected no findings, got {findings:?}"
        );
    }

    #[test]
    fn rust_cfg_unix_repair_preserves_exact_line_offsets_for_stubs() {
        let src = "\
struct Entry {
    a: u32,
    #[cfg(unix)]
    b: u32,
}

pub fn read_entry(e: Entry) -> u32 {
    let Entry {
        a,
        #[cfg(unix)]
        b,
    } = e;
    let _ = a;
    todo!(\"finish unix path\")
}
";
        let added: HashSet<u32> = (7..=15).collect();
        let findings = analyze_outcome(Lang::Rust, src, &added)
            .expect("repaired file must still be analysed for stubs");
        assert_eq!(
            findings.len(),
            1,
            "expected 1 stub finding, got {findings:?}"
        );
        assert_eq!(findings[0].gate, "stub_detection");
        assert_eq!(findings[0].severity, Severity::Blocking);
        assert_eq!(findings[0].strength, Strength::Proven);
        assert_eq!(
            findings[0].line, 14,
            "exact original line must be preserved"
        );
    }

    #[test]
    fn go_new_expr_parses_cleanly_and_preserves_stub_lines() {
        let clean = "\
package sample

func makeVal() *int {
    return new(42)
}
";
        let added: HashSet<u32> = (1..=5).collect();
        let findings = analyze_outcome(Lang::Go, clean, &added)
            .expect("Go 1.26 new(expr) must parse cleanly after repair");
        assert!(
            findings.is_empty(),
            "expected no findings, got {findings:?}"
        );

        let with_stub = "\
package sample

func makeVal() *int {
    _ = new(42)
    panic(\"not implemented\")
}
";
        let findings = analyze_outcome(Lang::Go, with_stub, &(1..=6).collect())
            .expect("repaired Go file must still be analysed for stubs");
        assert_eq!(
            findings.len(),
            1,
            "expected 1 stub finding, got {findings:?}"
        );
        assert_eq!(findings[0].line, 5, "exact original line must be preserved");
    }

    #[test]
    fn typescript_grammar_quirks_parse_cleanly_and_detect_stubs() {
        let clean = "\
export type Mod = typeof import(\"./mod\");
export type Pair = [object: string, value: number];
export function run(x: Pair): string {
    return x[0];
}
";
        let findings = analyze_outcome(Lang::TypeScript, clean, &(1..=5).collect())
            .expect("TypeScript grammar quirks must parse cleanly after repair");
        assert!(
            findings.is_empty(),
            "expected no findings, got {findings:?}"
        );

        let with_stub = "\
export type Mod = typeof import(\"./mod\");
export function run(): string {
    throw new Error(\"not implemented\");
}
";
        let findings = analyze_outcome(Lang::TypeScript, with_stub, &(1..=4).collect())
            .expect("repaired TypeScript file must still detect stubs");
        assert_eq!(
            findings.len(),
            1,
            "expected 1 stub finding, got {findings:?}"
        );
        assert_eq!(findings[0].line, 3, "exact original line must be preserved");
    }

    #[test]
    fn genuine_rust_syntax_error_still_degrades_fail_closed() {
        let broken = "\
pub fn broken(x: u32 -> u32 {
    x + 1
}
";
        let err = analyze_outcome(Lang::Rust, broken, &(1..=3).collect())
            .expect_err("genuine syntax error must degrade fail-closed");
        assert_eq!(err, Unparsed::SyntaxError);
    }

    #[test]
    fn adversarial_cfg_unix_plus_genuine_syntax_error_degrades_fail_closed() {
        // Even though `#[cfg(unix)]` in the struct pattern reduces error count,
        // the remaining real syntax error attempting to obscure a stub must
        // keep the file fail-closed as Unparsed::SyntaxError.
        let mixed = "\
pub fn mixed(e: Entry) -> u32 {
    let Entry { a, #[cfg(unix)] b } = e;
    if a > 0 {
        todo!()
    // missing closing brace
}
";
        let err = analyze_outcome(Lang::Rust, mixed, &(1..=6).collect())
            .expect_err("partial repair with remaining syntax error must fail closed");
        assert_eq!(err, Unparsed::SyntaxError);
    }

    #[test]
    fn adversarial_malformed_cfg_attribute_hiding_stub_degrades_fail_closed() {
        let malformed = "\
pub fn hide(e: Entry) -> u32 {
    let Entry { a, #[cfg(unix todo!()) b } = e;
    a
}
";
        let err = analyze_outcome(Lang::Rust, malformed, &(1..=4).collect())
            .expect_err("malformed #[cfg(... attribute must not be blanked and must fail closed");
        assert_eq!(err, Unparsed::SyntaxError);
    }

    #[test]
    fn expired_parse_budget_returns_over_budget() {
        let src = "pub fn f() -> u32 { let S { #[cfg(unix)] a } = s; a }\n";
        let err = analyze_within(
            Lang::Rust,
            src,
            &(1..=1).collect(),
            std::time::Duration::ZERO,
        )
        .expect_err("zero budget must return OverBudget");
        assert_eq!(err, Unparsed::OverBudget);
    }

    #[test]
    fn skipped_and_assert_free_tests_emit_blocking_severity() {
        let src = "\
#[test]
#[ignore]
fn skipped_case() {
    assert_eq!(1 + 1, 2);
}

#[test]
fn hollow_case() {
    let total = 1 + 1;
    let _ = total;
}
";
        let added: HashSet<u32> = (1..=11).collect();
        let findings = analyze_outcome(Lang::Rust, src, &added)
            .expect("valid Rust test file must parse cleanly");

        let skipped: Vec<_> = findings
            .iter()
            .filter(|f| f.gate == GATE_SKIPPED_TEST)
            .collect();
        assert_eq!(skipped.len(), 1, "{findings:?}");
        assert_eq!(skipped[0].severity, Severity::Blocking);
        assert_eq!(skipped[0].strength, Strength::Proven);

        let hollow: Vec<_> = findings
            .iter()
            .filter(|f| f.gate == GATE_ASSERT_FREE_TEST)
            .collect();
        assert_eq!(hollow.len(), 1, "{findings:?}");
        assert_eq!(hollow[0].severity, Severity::Blocking);
        assert_eq!(hollow[0].strength, Strength::Derived);
    }
}
