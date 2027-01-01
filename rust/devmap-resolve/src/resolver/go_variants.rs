use super::*;

/// The files that declare one Go package-level name, and whether they are build
/// variants of it.
///
/// The one owner of the rule: the resolver decides with it which calls name a
/// set, and `devmap-analyze` which symbols and files such a call keeps alive.
/// Each caller gathers the declarations its own question is about.
#[derive(Debug, Default)]
pub struct GoVariantDeclarations<'a> {
    files: BTreeSet<&'a str>,
    unconstrained: bool,
    repeated: bool,
}

impl<'a> GoVariantDeclarations<'a> {
    /// Add one declaration of the name, in `file`.
    pub fn declare(&mut self, file: &'a str, build_constrained: bool) {
        self.repeated |= !self.files.insert(file);
        self.unconstrained |= !build_constrained;
    }

    /// Go forbids two declarations of one name in a package, so two or more
    /// files that all carry a constraint can only coexist because the
    /// constraints exclude one another. One unconstrained file, or one file
    /// declaring the name twice, is no evidence of that.
    pub fn are_variants(&self) -> bool {
        self.files.len() >= 2 && !self.unconstrained && !self.repeated
    }
}

impl Resolver {
    /// The build-constraint variants of the Go package-level function `name` in
    /// package `package` of `dir`, as one [`Resolution::Dispatch`] naming every
    /// variant, or `None` when the name is not such a set.
    ///
    /// `proc.ConfigureGroup` is declared under `//go:build unix` and again under
    /// `//go:build !unix`. Exactly one is compiled into any build, and a call
    /// reaches whichever one was, so the call names the set. Without this the
    /// ladder saw two declarations, could not choose, and ledgered the call as
    /// `AmbiguousGlobal` or `uninferred_receiver` — about 74 of the 84 Go calls
    /// a `go/types` oracle found that DevMap missed.
    ///
    /// A set needs **two or more declaring files, and every one of them
    /// build-constrained**. Go forbids two declarations of one name in a
    /// package, so constrained twins can only coexist in a package that
    /// compiles because the constraints exclude one another; the constraint
    /// expressions themselves are not evaluated. A constrained file beside an
    /// unconstrained one, or two unconstrained twins, is a package that does
    /// not compile or an extraction fault, and is no evidence of variants.
    /// [`GoVariantDeclarations`] is that rule, and `devmap-analyze` asks it too,
    /// so a variant the resolver gives edges to is one liveness exempts.
    ///
    /// Keyed on `(directory, package clause)`, so it never reaches another
    /// package or the external `package x_test`. Functions only: a method is
    /// decided by its receiver's type, which a call of the bare name does not
    /// carry. `from_test` says the caller is a `_test.go` file, which sees the
    /// package's test declarations; any other caller does not.
    ///
    /// One edge per variant, emitted by the dispatch arm at the dispatch tier's
    /// confidence (0.4). The provenance is the edge detail, `via build variants
    /// of <name>`; no new resolution kind exists, so no stored reader changes.
    pub(super) fn go_build_variants(
        &self,
        dir: &str,
        package: Option<&String>,
        name: &str,
        from_test: bool,
    ) -> Option<Arc<Resolution>> {
        let package = package?;
        let key = (dir.to_string(), package.clone(), name.to_string());
        let hits = deps::opt_map_get(
            self.go.as_deref(),
            TableId::GoPackageSymbols,
            |g| &g.go_package_symbols,
            &key,
        )?;
        let mut declared = GoVariantDeclarations::default();
        let mut candidates: Vec<(String, String)> = Vec::new();
        for (path, qualified, kind) in hits {
            if *kind != SymbolKind::Function || (!from_test && path.ends_with("_test.go")) {
                continue;
            }
            declared.declare(
                path,
                deps::opt_set_contains(
                    self.go.as_deref(),
                    TableId::GoConstrainedFiles,
                    |g| &g.go_constrained_files,
                    path,
                ),
            );
            candidates.push((path.clone(), qualified.clone()));
        }
        if !declared.are_variants() {
            return None;
        }
        candidates.sort();
        Some(Arc::new(Resolution::Dispatch {
            via_file: candidates[0].0.clone(),
            via_symbol: format!("build variants of {name}"),
            candidates: candidates.into(),
        }))
    }
}
