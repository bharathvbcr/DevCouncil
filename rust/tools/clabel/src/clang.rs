//! Clang AST driver for `clabel`.
//!
//! Reads `compile_commands.json` when present (or discovers header include
//! directories under `root`), runs `clang -Xclang -ast-dump=json -fsyntax-only`
//! per `.c` translation unit, and resolves every in-repo call and function
//! reference to its target definition.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::Value;

use crate::run::{build_labels, FileRecord, Outcome, SiteRecord, TargetRecord};

#[derive(Debug, Clone)]
pub struct ClangConfig {
    pub clang: PathBuf,
    pub compile_commands: Option<PathBuf>,
    pub include_dirs: Vec<PathBuf>,
    pub max_sites: usize,
    pub overall_budget: Duration,
    pub trace: bool,
}

impl Default for ClangConfig {
    fn default() -> Self {
        Self {
            clang: PathBuf::from("clang"),
            compile_commands: None,
            include_dirs: Vec::new(),
            max_sites: 2_000_000,
            overall_budget: Duration::from_secs(2 * 60 * 60),
            trace: false,
        }
    }
}

#[derive(Debug, Deserialize)]
struct CompileCommandEntry {
    directory: String,
    file: String,
    #[serde(default)]
    arguments: Vec<String>,
    #[serde(default)]
    command: Option<String>,
}

/// Verify that `clang` is runnable and return its first version line.
pub fn check_prerequisites(config: &ClangConfig) -> Result<String, String> {
    let out = Command::new(&config.clang)
        .arg("--version")
        .output()
        .map_err(|e| format!("failed to run {}: {e}", config.clang.display()))?;
    if !out.status.success() {
        return Err(format!(
            "{} --version exited with {}",
            config.clang.display(),
            out.status
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(text.lines().next().unwrap_or("clang").trim().to_string())
}

fn normalize_rel(root: &Path, path: &Path) -> Option<String> {
    let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let rel = canon.strip_prefix(root).ok()?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        if let std::path::Component::Normal(s) = comp {
            parts.push(s.to_string_lossy().into_owned());
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn extract_compiler_flags(entry: &CompileCommandEntry) -> Vec<String> {
    let tokens: Vec<String> = if !entry.arguments.is_empty() {
        entry.arguments.clone()
    } else if let Some(cmd) = &entry.command {
        cmd.split_whitespace().map(String::from).collect()
    } else {
        Vec::new()
    };
    let dir = Path::new(&entry.directory);
    let mut flags = Vec::new();
    let mut i = 1; // skip compiler binary
    while i < tokens.len() {
        let tok = &tokens[i];
        if matches!(tok.as_str(), "-I" | "-isystem" | "-iquote" | "-include") {
            if let Some(next) = tokens.get(i + 1) {
                let p = Path::new(next);
                let resolved = if p.is_absolute() {
                    next.clone()
                } else {
                    dir.join(p).to_string_lossy().into_owned()
                };
                flags.push(tok.clone());
                flags.push(resolved);
                i += 2;
                continue;
            }
        } else if let Some(rest) = tok.strip_prefix("-I") {
            if !rest.is_empty() {
                let p = Path::new(rest);
                let resolved = if p.is_absolute() {
                    rest.to_string()
                } else {
                    dir.join(p).to_string_lossy().into_owned()
                };
                flags.push(format!("-I{resolved}"));
            }
        } else if tok.starts_with("-D")
            || tok.starts_with("-U")
            || tok.starts_with("-std=")
            || tok.starts_with("-f")
        {
            flags.push(tok.clone());
        } else if matches!(tok.as_str(), "-D" | "-U") {
            if let Some(next) = tokens.get(i + 1) {
                flags.push(tok.clone());
                flags.push(next.clone());
                i += 2;
                continue;
            }
        }
        i += 1;
    }
    flags
}

type CompileFlagsMap = HashMap<String, Vec<String>>;

fn load_compile_commands(
    root: &Path,
    explicit: Option<&Path>,
) -> Result<(Option<String>, CompileFlagsMap), String> {
    let candidate = if let Some(p) = explicit {
        Some(p.to_path_buf())
    } else {
        let top = root.join("compile_commands.json");
        let build = root.join("build/compile_commands.json");
        if top.is_file() {
            Some(top)
        } else if build.is_file() {
            Some(build)
        } else {
            None
        }
    };
    let Some(path) = candidate else {
        return Ok((None, HashMap::new()));
    };
    let raw = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let entries: Vec<CompileCommandEntry> =
        serde_json::from_str(&raw).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut map = HashMap::new();
    for entry in entries {
        let file_path = Path::new(&entry.file);
        let full = if file_path.is_absolute() {
            file_path.to_path_buf()
        } else {
            Path::new(&entry.directory).join(file_path)
        };
        if let Some(rel) = normalize_rel(root, &full) {
            map.entry(rel)
                .or_insert_with(|| extract_compiler_flags(&entry));
        }
    }
    Ok((Some(path.to_string_lossy().into_owned()), map))
}

#[derive(Debug, Clone)]
struct FuncDeclInfo {
    name: String,
    file: Option<String>,
    offset: Option<usize>,
    is_static: bool,
    is_definition: bool,
    is_in_repo: bool,
}

#[derive(Debug, Clone)]
struct RawSite {
    file: String,
    at: usize,
    span: Option<[usize; 2]>,
    name: String,
    construct: String,
    ref_id: String,
    is_macro_expanded: bool,
}

#[derive(Debug, Default)]
struct ParsedTu {
    decls: HashMap<String, FuncDeclInfo>,
    /// Definitions in this TU: name -> list of (file, offset, is_static).
    defs: HashMap<String, Vec<(String, usize, bool)>>,
    sites: Vec<RawSite>,
    /// In-repo files that had AST nodes in this TU (the .c file + included .h files).
    touched_files: BTreeSet<String>,
    non_func_calls: Vec<(String, usize, String)>,
}

struct AstWalker<'a> {
    root: &'a Path,
    current_file: Option<String>,
    /// Cache canonical path -> Option<rel_path>
    path_cache: HashMap<String, Option<String>>,
    tu: ParsedTu,
    handled_decl_refs: HashSet<String>,
}

impl<'a> AstWalker<'a> {
    fn new(root: &'a Path) -> Self {
        Self {
            root,
            current_file: None,
            path_cache: HashMap::new(),
            tu: ParsedTu::default(),
            handled_decl_refs: HashSet::new(),
        }
    }

    fn rel_path(&mut self, raw: &str) -> Option<String> {
        if let Some(cached) = self.path_cache.get(raw) {
            return cached.clone();
        }
        let rel = normalize_rel(self.root, Path::new(raw));
        self.path_cache.insert(raw.to_string(), rel.clone());
        rel
    }

    /// Update `current_file` from a Clang `loc` or `range` endpoint object,
    /// returning `(raw_file, offset, is_macro)`.
    /// Clang's JSONNodeDumper emits `spellingLoc` before `expansionLoc`, so we
    /// read them in that exact order to keep `current_file` synchronized.
    fn read_loc(&mut self, loc: &Value) -> (Option<String>, Option<usize>, bool) {
        let Some(obj) = loc.as_object() else {
            return (self.current_file.clone(), None, false);
        };
        if obj.contains_key("spellingLoc") || obj.contains_key("expansionLoc") {
            let (sp_file, sp_off, _) = obj
                .get("spellingLoc")
                .map(|s| self.read_loc(s))
                .unwrap_or((None, None, false));
            let (exp_file, exp_off, _) = obj
                .get("expansionLoc")
                .map(|e| self.read_loc(e))
                .unwrap_or((None, None, false));
            // If spellingLoc is in the same file as expansionLoc, it's a macro
            // argument written directly in source (not inside a macro body).
            if sp_file.is_some() && sp_file == exp_file {
                return (sp_file, sp_off, false);
            }
            return (exp_file.or(sp_file), exp_off.or(sp_off), true);
        }
        if let Some(file) = obj.get("file").and_then(Value::as_str) {
            self.current_file = Some(file.to_string());
        }
        let offset = obj
            .get("offset")
            .and_then(Value::as_u64)
            .map(|o| o as usize);
        (self.current_file.clone(), offset, false)
    }

    fn read_range(&mut self, range: &Value) -> Option<(String, usize, usize, bool)> {
        let obj = range.as_object()?;
        let (f1, start, m1) = obj
            .get("begin")
            .map(|b| self.read_loc(b))
            .unwrap_or((None, None, false));
        let (f2, end_tok_start, m2) = obj
            .get("end")
            .map(|e| self.read_loc(e))
            .unwrap_or((None, None, false));
        let end_tok_len = obj
            .get("end")
            .and_then(|e| e.get("tokLen"))
            .and_then(Value::as_u64)
            .unwrap_or(1) as usize;
        let file = f1.or(f2)?;
        let start = start?;
        let end = end_tok_start.map(|e| e + end_tok_len).unwrap_or(start + 1);
        Some((file, start, end.max(start + 1), m1 || m2))
    }

    /// Unwrap `ImplicitCastExpr`/`ParenExpr` to find a direct `DeclRefExpr`
    /// referencing a `FunctionDecl`.
    fn find_callee_decl_ref(node: &Value) -> Option<&Value> {
        match node.get("kind").and_then(Value::as_str)? {
            "DeclRefExpr" => {
                let ref_decl = node.get("referencedDecl")?;
                if ref_decl.get("kind").and_then(Value::as_str) == Some("FunctionDecl") {
                    Some(node)
                } else {
                    None
                }
            }
            "ImplicitCastExpr" | "ParenExpr" | "CStyleCastExpr" => {
                let inner = node.get("inner").and_then(Value::as_array)?;
                inner.first().and_then(|c| Self::find_callee_decl_ref(c))
            }
            _ => None,
        }
    }

    fn walk(&mut self, node: &Value) {
        let kind = node.get("kind").and_then(Value::as_str).unwrap_or("");
        // Clang's JSONNodeDumper always emits `range` before `loc`. Reading
        // them in that exact order keeps `self.current_file` synchronized.
        let range_info = node.get("range").and_then(|r| self.read_range(r));
        let (loc_file, loc_off, loc_macro) = node.get("loc").map(|l| self.read_loc(l)).unwrap_or((
            self.current_file.clone(),
            None,
            false,
        ));

        match kind {
            "FunctionDecl" => {
                let id = node
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = node
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let is_static = node
                    .get("storageClass")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s == "static");
                let prev_static = node
                    .get("previousDecl")
                    .and_then(Value::as_str)
                    .and_then(|pid| self.tu.decls.get(pid))
                    .is_some_and(|d| d.is_static);
                let is_static = is_static || prev_static;
                let is_definition =
                    node.get("inner")
                        .and_then(Value::as_array)
                        .is_some_and(|arr| {
                            arr.iter().any(|c| {
                                c.get("kind").and_then(Value::as_str) == Some("CompoundStmt")
                            })
                        });
                let rel = loc_file.as_deref().and_then(|f| self.rel_path(f));
                let is_in_repo = rel.is_some();
                if let Some(ref rel_path) = rel {
                    self.tu.touched_files.insert(rel_path.clone());
                    if is_definition {
                        if let Some(off) = loc_off {
                            self.tu.defs.entry(name.clone()).or_default().push((
                                rel_path.clone(),
                                off,
                                is_static,
                            ));
                        }
                    }
                }
                if !id.is_empty() {
                    self.tu.decls.insert(
                        id,
                        FuncDeclInfo {
                            name,
                            file: rel,
                            offset: loc_off,
                            is_static,
                            is_definition,
                            is_in_repo,
                        },
                    );
                }
            }
            "CallExpr" => {
                if let Some(inner) = node.get("inner").and_then(Value::as_array) {
                    if let Some(callee_expr) = inner.first() {
                        if let Some(decl_ref) = Self::find_callee_decl_ref(callee_expr) {
                            if let Some(ref_node_id) = decl_ref.get("id").and_then(Value::as_str) {
                                self.handled_decl_refs.insert(ref_node_id.to_string());
                            }
                            if let Some(ref_decl) = decl_ref.get("referencedDecl") {
                                let ref_id = ref_decl
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string();
                                let ref_name = ref_decl
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string();
                                // Use the CallExpr's range (already read in DFS order).
                                let (call_file, call_start, call_end, is_macro) =
                                    range_info.clone().unwrap_or((
                                        loc_file.clone().unwrap_or_default(),
                                        loc_off.unwrap_or(0),
                                        loc_off.unwrap_or(0) + ref_name.len(),
                                        loc_macro,
                                    ));
                                if let Some(rel) = self.rel_path(&call_file) {
                                    self.tu.sites.push(RawSite {
                                        file: rel,
                                        at: call_start,
                                        span: Some([call_start, call_end]),
                                        name: ref_name,
                                        construct: "direct".to_string(),
                                        ref_id,
                                        is_macro_expanded: is_macro,
                                    });
                                }
                            }
                        } else if let Some((call_file, call_start, _, is_macro)) =
                            range_info.clone()
                        {
                            if !is_macro {
                                if let Some(rel) = self.rel_path(&call_file) {
                                    self.tu.non_func_calls.push((
                                        rel,
                                        call_start,
                                        "<indirect>".to_string(),
                                    ));
                                }
                            }
                        }
                    }
                }
            }
            "DeclRefExpr" => {
                let node_id = node.get("id").and_then(Value::as_str).unwrap_or("");
                if !self.handled_decl_refs.contains(node_id) {
                    if let Some(ref_decl) = node.get("referencedDecl") {
                        if ref_decl.get("kind").and_then(Value::as_str) == Some("FunctionDecl") {
                            let ref_id = ref_decl
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let ref_name = ref_decl
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let (f, start, is_macro) = if let Some((rf, rs, _, rm)) = &range_info {
                                (Some(rf.clone()), Some(*rs), *rm)
                            } else {
                                (loc_file.clone(), loc_off, loc_macro)
                            };
                            if let (Some(raw_f), Some(at)) = (f, start) {
                                if let Some(rel) = self.rel_path(&raw_f) {
                                    self.tu.sites.push(RawSite {
                                        file: rel,
                                        at,
                                        span: None,
                                        name: ref_name,
                                        construct: "value".to_string(),
                                        ref_id,
                                        is_macro_expanded: is_macro,
                                    });
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }

        if let Some(inner) = node.get("inner").and_then(Value::as_array) {
            for child in inner {
                self.walk(child);
            }
        }
    }
}

fn run_clang_tu(
    clang: &Path,
    tu_abs: &Path,
    flags: &[String],
    root: &Path,
) -> Result<ParsedTu, String> {
    let mut cmd = Command::new(clang);
    cmd.arg("-Xclang")
        .arg("-ast-dump=json")
        .arg("-fsyntax-only")
        .arg("-Wno-everything");
    for f in flags {
        cmd.arg(f);
    }
    cmd.arg(tu_abs);
    let out = cmd
        .output()
        .map_err(|e| format!("failed to spawn {}: {e}", clang.display()))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let first = stderr
            .lines()
            .find(|l| l.contains("error:"))
            .or_else(|| stderr.lines().next())
            .unwrap_or("clang failed");
        return Err(first.trim().to_string());
    }
    let ast: Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("clang AST JSON parse error: {e}"))?;
    let mut walker = AstWalker::new(root);
    walker.walk(&ast);
    Ok(walker.tu)
}

/// Label every C file in `root` using Clang's JSON AST.
pub fn label_checkout(root: &Path, config: &ClangConfig) -> Result<Outcome, String> {
    let clang_version = check_prerequisites(config)?;
    let canon_root = std::fs::canonicalize(root).map_err(|e| format!("{}: {e}", root.display()))?;

    let (discovered, _) = devmap_extract::collect_sources_with_report(&canon_root)
        .map_err(|e| format!("discover sources in {}: {e}", canon_root.display()))?;
    let mut sources: Vec<(String, String)> = Vec::new();
    let mut c_tus: Vec<String> = Vec::new();
    let mut header_dirs: BTreeSet<PathBuf> = BTreeSet::new();

    for (rel, src) in discovered {
        let lang = devmap_extract::detect_language(Path::new(&rel));
        if lang != "c" {
            continue;
        }
        if rel.ends_with(".c") {
            c_tus.push(rel.clone());
        } else if rel.ends_with(".h") {
            if let Some(parent) = canon_root.join(&rel).parent() {
                header_dirs.insert(parent.to_path_buf());
            }
        }
        sources.push((rel, src));
    }
    sources.sort_by(|a, b| a.0.cmp(&b.0));
    c_tus.sort();

    let (cc_path, cc_flags) =
        load_compile_commands(&canon_root, config.compile_commands.as_deref())?;

    let mut default_flags: Vec<String> = Vec::new();
    for dir in &config.include_dirs {
        default_flags.push("-I".to_string());
        default_flags.push(dir.to_string_lossy().into_owned());
    }
    for dir in &header_dirs {
        default_flags.push("-idirafter".to_string());
        default_flags.push(dir.to_string_lossy().into_owned());
    }

    let start = Instant::now();
    let mut parsed_tus: Vec<(String, Result<ParsedTu, String>)> = Vec::new();
    let mut global_extern_defs: BTreeMap<String, BTreeSet<(String, usize)>> = BTreeMap::new();
    let mut cut_files: Vec<String> = Vec::new();

    for tu_rel in &c_tus {
        if start.elapsed() >= config.overall_budget {
            cut_files.push(tu_rel.clone());
            continue;
        }
        let tu_abs = canon_root.join(tu_rel);
        let flags = cc_flags.get(tu_rel).unwrap_or(&default_flags);
        let res = run_clang_tu(&config.clang, &tu_abs, flags, &canon_root);
        if let Ok(ref tu) = res {
            for (name, defs) in &tu.defs {
                for (f, off, is_static) in defs {
                    if !is_static {
                        global_extern_defs
                            .entry(name.clone())
                            .or_default()
                            .insert((f.clone(), *off));
                    }
                }
            }
        }
        parsed_tus.push((tu_rel.clone(), res));
    }

    let mut file_records: Vec<FileRecord> = Vec::new();
    let mut total_sites = 0usize;
    let mut header_records: BTreeMap<String, FileRecord> = BTreeMap::new();
    let mut seen_header_sites: BTreeSet<(String, usize, String)> = BTreeSet::new();

    for (tu_rel, res) in parsed_tus {
        match res {
            Err(err) => {
                file_records.push(FileRecord {
                    file: tu_rel,
                    cut: None,
                    clang_failed: Some(err),
                    sites: Vec::new(),
                });
            }
            Ok(tu) => {
                let mut tu_record = FileRecord {
                    file: tu_rel.clone(),
                    cut: None,
                    clang_failed: None,
                    sites: Vec::new(),
                };
                for touched in &tu.touched_files {
                    if touched != &tu_rel {
                        header_records
                            .entry(touched.clone())
                            .or_insert_with(|| FileRecord {
                                file: touched.clone(),
                                ..FileRecord::default()
                            });
                    }
                }

                for raw in &tu.sites {
                    // Deduplicate sites coming from headers included by multiple TUs.
                    if raw.file != tu_rel
                        && !seen_header_sites.insert((raw.file.clone(), raw.at, raw.name.clone()))
                    {
                        continue;
                    }
                    let target_rec = if raw.file == tu_rel {
                        &mut tu_record
                    } else {
                        header_records
                            .entry(raw.file.clone())
                            .or_insert_with(|| FileRecord {
                                file: raw.file.clone(),
                                ..FileRecord::default()
                            })
                    };

                    if total_sites >= config.max_sites {
                        target_rec.sites.push(SiteRecord {
                            file: raw.file.clone(),
                            at: raw.at,
                            span: raw.span,
                            name: raw.name.clone(),
                            construct: raw.construct.clone(),
                            outcome: "skip".to_string(),
                            reason: Some("over_cap".to_string()),
                            target: None,
                        });
                        continue;
                    }
                    total_sites += 1;

                    if raw.is_macro_expanded {
                        target_rec.sites.push(SiteRecord {
                            file: raw.file.clone(),
                            at: raw.at,
                            span: raw.span,
                            name: raw.name.clone(),
                            construct: raw.construct.clone(),
                            outcome: "skip".to_string(),
                            reason: Some("macro_expansion".to_string()),
                            target: None,
                        });
                        continue;
                    }

                    let resolved = resolve_c_site(raw, &tu, &global_extern_defs);
                    target_rec.sites.push(resolved);
                }

                for (file, at, name) in tu.non_func_calls {
                    if file != tu_rel && !seen_header_sites.insert((file.clone(), at, name.clone()))
                    {
                        continue;
                    }
                    let target_rec = if file == tu_rel {
                        &mut tu_record
                    } else {
                        header_records
                            .entry(file.clone())
                            .or_insert_with(|| FileRecord {
                                file: file.clone(),
                                ..FileRecord::default()
                            })
                    };
                    target_rec.sites.push(SiteRecord {
                        file,
                        at,
                        span: None,
                        name,
                        construct: "direct".to_string(),
                        outcome: "skip".to_string(),
                        reason: Some("non_function_target".to_string()),
                        target: None,
                    });
                }

                file_records.push(tu_record);
            }
        }
    }

    for (_, hrec) in header_records {
        file_records.push(hrec);
    }
    for cut in cut_files {
        file_records.push(FileRecord {
            file: cut,
            cut: Some("deadline".to_string()),
            clang_failed: None,
            sites: Vec::new(),
        });
    }

    Ok(build_labels(
        &sources,
        &file_records,
        Some(clang_version),
        cc_path,
        config.trace,
    ))
}

fn resolve_c_site(
    raw: &RawSite,
    tu: &ParsedTu,
    global_extern_defs: &BTreeMap<String, BTreeSet<(String, usize)>>,
) -> SiteRecord {
    let make = |outcome: &str, reason: Option<&str>, target: Option<TargetRecord>| SiteRecord {
        file: raw.file.clone(),
        at: raw.at,
        span: raw.span,
        name: raw.name.clone(),
        construct: raw.construct.clone(),
        outcome: outcome.to_string(),
        reason: reason.map(String::from),
        target,
    };

    if raw.name.starts_with("__builtin_") {
        return make("external", None, None);
    }

    let Some(decl) = tu.decls.get(&raw.ref_id) else {
        // Builtin or implicit system declaration not emitted as a FunctionDecl.
        return make("external", None, None);
    };

    if decl.is_static {
        // Static linkage: must be defined in this translation unit.
        if let Some(defs) = tu.defs.get(&decl.name) {
            // Prefer definition in the same file as the declaration or site.
            let best = defs
                .iter()
                .find(|(f, _, _)| decl.file.as_deref() == Some(f.as_str()))
                .or_else(|| defs.iter().find(|(f, _, _)| f == &raw.file))
                .or_else(|| defs.first());
            if let Some((f, off, _)) = best {
                return make(
                    "bound",
                    None,
                    Some(TargetRecord {
                        file: f.clone(),
                        at: *off,
                        name: decl.name.clone(),
                    }),
                );
            }
        }
        if !decl.is_in_repo {
            return make("external", None, None);
        }
        return make("unknown", Some("no_definition"), None);
    }

    // External linkage: check global definitions across all TUs.
    if let Some(defs) = global_extern_defs.get(&decl.name) {
        if defs.len() == 1 {
            let (f, off) = defs.iter().next().unwrap();
            return make(
                "bound",
                None,
                Some(TargetRecord {
                    file: f.clone(),
                    at: *off,
                    name: decl.name.clone(),
                }),
            );
        }
        // Multiple external definitions (e.g., separate executables in tests/).
        // If one is in the same file as the caller, bind to it.
        if let Some((f, off)) = defs.iter().find(|(f, _)| f == &raw.file) {
            return make(
                "bound",
                None,
                Some(TargetRecord {
                    file: f.clone(),
                    at: *off,
                    name: decl.name.clone(),
                }),
            );
        }
        return make("unknown", Some("ambiguous_definition"), None);
    }

    // Inline/header definition in this TU if any.
    if decl.is_definition && decl.is_in_repo {
        if let (Some(f), Some(off)) = (&decl.file, decl.offset) {
            return make(
                "bound",
                None,
                Some(TargetRecord {
                    file: f.clone(),
                    at: off,
                    name: decl.name.clone(),
                }),
            );
        }
    }

    if !decl.is_in_repo {
        return make("external", None, None);
    }

    make("unknown", Some("no_definition"), None)
}
