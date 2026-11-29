//! Symbol ids in exactly the form the scorer joins on: `<file>::<qualified
//! name>`, and the file path itself for a site outside every function.
//!
//! The names come from DevMap's own extractor (`devmap_extract::extract_file`),
//! the one owner of how a Rust symbol is spelled (`Type.method` for an impl or a
//! trait, `outer.inner` for a nested function, no module segment for an inline
//! module). Re-deriving them here would be a second naming scheme that drifts.
//! What the extractor does NOT decide is which symbol a call binds to: that is
//! rust-analyzer's, and [`Namer`] only names the answer. So a naming defect in
//! the extractor appears on both sides of a label and is not caught by it; a
//! binding defect is.

use std::collections::BTreeMap;

use devmap_extract::model::SymbolKind;

/// A function or method the oracle bound a site to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub id: String,
    /// A method (of an impl or a trait) rather than a free function.
    pub is_method: bool,
}

#[derive(Debug)]
struct Callable {
    start: usize,
    end: usize,
    id: String,
    /// The bare name the extractor read from the declaration.
    name: String,
    is_method: bool,
}

/// Every callable of every file read, by file, and every class.
#[derive(Debug, Default)]
pub struct Namer {
    by_file: BTreeMap<String, Vec<Callable>>,
    /// Classes, for a language whose calls can target one (`new C()`, a JSX
    /// class component in TypeScript). Never a caller.
    classes: BTreeMap<String, Vec<Callable>>,
}

impl Namer {
    /// Extract every `(path, source)` pair and index its functions, methods
    /// and classes.
    pub fn new(files: &[(String, String)]) -> Self {
        let mut by_file = BTreeMap::new();
        let mut classes = BTreeMap::new();
        let entry = |s: &devmap_extract::model::ExtractedSymbol| Callable {
            start: s.span.start_byte,
            end: s.span.end_byte,
            id: s.qualified_name.clone(),
            name: s.name.clone(),
            is_method: s.kind == SymbolKind::Method,
        };
        for (path, source) in files {
            let extraction = devmap_extract::extract_file(path, source);
            let callables = extraction
                .symbols
                .iter()
                .filter(|s| matches!(s.kind, SymbolKind::Function | SymbolKind::Method))
                .map(entry)
                .collect();
            by_file.insert(path.clone(), callables);
            let declared: Vec<Callable> = extraction
                .symbols
                .iter()
                .filter(|s| s.kind == SymbolKind::Class)
                .map(entry)
                .collect();
            if !declared.is_empty() {
                classes.insert(path.clone(), declared);
            }
        }
        Self { by_file, classes }
    }

    /// The class declared with `name` at `byte`, the start of its name token:
    /// the innermost class whose span holds it, when its name is `name`.
    pub fn class_at(&self, file: &str, byte: usize, name: &str) -> Option<String> {
        self.classes
            .get(file)?
            .iter()
            .filter(|c| c.start <= byte && byte < c.end)
            .min_by_key(|c| c.end - c.start)
            .filter(|c| c.name == name)
            .map(|c| c.id.clone())
    }

    fn innermost(&self, file: &str, byte: usize) -> Option<&Callable> {
        self.by_file
            .get(file)?
            .iter()
            .filter(|c| c.start <= byte && byte < c.end)
            .min_by_key(|c| c.end - c.start)
    }

    /// The id of the function a site at `byte` is written in, or the file's
    /// own path when none contains it (a `static` initializer, a macro item).
    pub fn caller_at(&self, file: &str, byte: usize) -> String {
        self.innermost(file, byte)
            .map_or_else(|| file.to_string(), |c| c.id.clone())
    }

    /// The function declared with `name` at `byte`, the start of a declaration's
    /// name token.
    ///
    /// The innermost function whose span holds `byte` is that declaration only
    /// if the extractor produced a symbol for it. If the extractor missed it,
    /// the innermost span is the function *around* it. That function has a
    /// different name, and naming it would label the call with the wrong
    /// callee. So a name that differs is `None` (an unnamed target, which the
    /// run counts as unknown), never the enclosing function.
    pub fn target_at(&self, file: &str, byte: usize, name: &str) -> Option<Target> {
        self.innermost(file, byte)
            .filter(|c| c.name == name)
            .map(|c| Target {
                id: c.id.clone(),
                is_method: c.is_method,
            })
    }

    /// Every id a covered-caller list can name: each file and each callable.
    pub fn callers(&self) -> impl Iterator<Item = &str> {
        self.by_file.iter().flat_map(|(file, callables)| {
            std::iter::once(file.as_str()).chain(callables.iter().map(|c| c.id.as_str()))
        })
    }

    /// The callers a site at `byte` of `file` belongs to: its function and the
    /// file, for every callable the file holds. Used to uncover a whole file.
    pub fn callers_in(&self, file: &str) -> Vec<&str> {
        self.by_file.get(file).map_or_else(Vec::new, |callables| {
            callables.iter().map(|c| c.id.as_str()).collect()
        })
    }
}
