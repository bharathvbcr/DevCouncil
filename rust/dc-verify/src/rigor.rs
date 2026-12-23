//! Rigor gates: the checks that read the *content* of a diff rather than its
//! shape.
//!
//! Scope classification answers "did this task change files it was allowed to
//! change". These answer the harder question: "is what it wrote actually the
//! work". They are the three gates the Go verifier previously listed in its
//! degraded set, which is why a passing verification could not be trusted to
//! mean very much.
//!
//! Every finding carries a file, a line, and the text that triggered it, so a
//! report is actionable rather than a verdict. And every gate is deliberately
//! conservative about what it flags: a rigor check with a high false-positive
//! rate gets turned off, and a gate nobody runs protects nothing.

use std::collections::{HashMap, HashSet};

use crate::{ChangeStatus, FileDiff, stub_ast};

/// The credential table lives in `dc-redact`, which every consumer shares;
/// these stay reachable here because this is where callers have always found
/// them.
pub use dc_redact::{contains_secret, redact_secrets};

/// How serious a finding is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// Blocks the task. Reserved for findings where shipping is clearly wrong.
    Blocking,
    /// Reported and does not block.
    Advisory,
}

/// How a gate knows what it reported.
///
/// [`Severity`] says how much a finding matters. This says how much it can be
/// trusted, which is a different axis and was not on the wire at all until
/// now: `secret_scan`'s prefix-and-length match and a coverage gap read out of
/// an executed profile arrived at a consumer as the same kind of claim, so
/// nothing downstream could tell a measurement from a guess. The verifier
/// already refuses to let a check that *could not run* look like one that ran;
/// this is the same rule one step further in — a guess must not look like a
/// measurement.
///
/// The ladder is deliberately short, and each rung is defined by what would
/// have to be wrong for a finding at that rung to be wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strength {
    /// Follows from the parsed structure of the input. Wrong only if the diff
    /// parser is wrong, which is the one thing every other gate here already
    /// depends on.
    Proven,
    /// Read from an execution artifact the caller supplied. Wrong only if that
    /// artifact does not describe this revision — which the verifier cannot
    /// check and does not claim to.
    Observed,
    /// A textual pattern that correlates with the thing being looked for.
    /// Wrong whenever the pattern matches something else, which is an ordinary
    /// event rather than a defect: these gates are tuned to be conservative,
    /// not to be certain.
    Derived,
}

impl Strength {
    /// The wire spelling. Matched exactly by the Go client, which refuses an
    /// unknown value rather than decoding it as a default — an unrecognised
    /// strength silently read as `proven` would be the precise inversion of
    /// what this type is for.
    pub fn as_str(self) -> &'static str {
        match self {
            Strength::Proven => "proven",
            Strength::Observed => "observed",
            Strength::Derived => "derived",
        }
    }
}

/// One thing a gate found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub gate: &'static str,
    pub severity: Severity,
    /// How the gate knows. See [`Strength`].
    pub strength: Strength,
    pub path: String,
    pub line: u32,
    /// What triggered it. Truncated, and never the full line for a secret
    /// finding — see [`dc_redact::SecretMatch::redacted`].
    pub evidence: String,
    pub message: String,
}

/// Placeholder markers. Matched case-insensitively against added lines only:
/// an existing TODO in untouched code is somebody else's decision, and
/// flagging it would make every diff in a legacy file fail.
pub(crate) const STUB_MARKERS: &[&str] = &[
    "todo",
    "fixme",
    "xxx:",
    "hack:",
    "not implemented",
    "notimplemented",
    "unimplemented",
    "placeholder",
    "for now",
    "stub",
];

/// Bodies that do nothing, in the languages this repo builds.
const EMPTY_BODIES: &[&str] = &[
    "todo!()",
    "unimplemented!()",
    "panic!(\"todo\")",
    "raise notimplementederror",
    "pass  # todo",
];

/// The gate an allow-stub marker moves a finding to. See [`apply_allow_stub`].
pub const GATE_STUB_ALLOWED: &str = "stub_allowed";

/// The gate that blocks test-runner hijacks (`conftest.py` `os._exit(0)`,
/// `TestMain` without `m.Run()`, `pytest_sessionfinish` forcing `exitstatus = 0`,
/// etc.). Never suppressed by [`ALLOW_STUB_MARKER`].
pub use crate::stub_ast::GATE_RUNNER_HIJACK;

/// The gate that blocks Lean 4 (`.lean`) Trusted Computing Base (TCB) soundness
/// holes (`sorry`, `sorryAx`, `admit`, `native_decide`, `Lean.ofReduceBool`,
/// `Lean.trustCompiler`, `axiom`, `opaque`, `constant`, `unsafe`, `@[extern]`,
/// `@[implemented_by]`, `@[csimp]`, unclosed lexical constructs, or cap truncation).
/// Never suppressed by [`ALLOW_STUB_MARKER`].
pub const GATE_LEAN_TCB: &str = "lean_tcb";

/// Summary of a Lean 4 TCB rigor check across a diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeanTcbCheckReport {
    pub findings: Vec<Finding>,
    /// Number of non-deleted `.lean` files with added lines examined by the gate.
    pub checked_files: usize,
}

/// Runs the Lean 4 TCB gate over a diff with no post-change working-tree source.
pub fn detect_lean_tcb(files: &[FileDiff]) -> Vec<Finding> {
    detect_lean_tcb_report(files, &|_| None).findings
}

/// Runs the Lean 4 TCB gate over a diff with post-change working-tree sources.
pub fn detect_lean_tcb_with(
    files: &[FileDiff],
    source: &dyn Fn(&FileDiff) -> Option<String>,
) -> Vec<Finding> {
    detect_lean_tcb_report(files, source).findings
}

/// Runs the Lean 4 TCB gate and reports how many `.lean` files were audited.
pub fn detect_lean_tcb_report(
    files: &[FileDiff],
    source: &dyn Fn(&FileDiff) -> Option<String>,
) -> LeanTcbCheckReport {
    detect_lean_tcb_report_with_root(files, source, None)
}

fn parse_env_lean_kernel_mode() -> Result<dc_evidence::lean_tcb::LeanKernelMode, String> {
    use dc_evidence::lean_tcb::LeanKernelMode;
    let Ok(raw) = std::env::var("DC_VERIFY_LEAN_KERNEL") else {
        return Ok(LeanKernelMode::Off);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || matches!(
            trimmed.to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "lexical"
        )
    {
        Ok(LeanKernelMode::Off)
    } else if trimmed.eq_ignore_ascii_case("auto") {
        Ok(LeanKernelMode::Auto)
    } else if trimmed.eq_ignore_ascii_case("require") {
        Ok(LeanKernelMode::Require)
    } else {
        Err(format!(
            "unsupported DC_VERIFY_LEAN_KERNEL={trimmed:?} (expected `auto` or `require`); failing closed"
        ))
    }
}

/// Runs the Lean 4 TCB gate with an optional repository `root` for external
/// `lean` + `lean4checker --fresh` resolution when `DC_VERIFY_LEAN_KERNEL=auto|require`.
pub fn detect_lean_tcb_report_with_root(
    files: &[FileDiff],
    source: &dyn Fn(&FileDiff) -> Option<String>,
    root: Option<&std::path::Path>,
) -> LeanTcbCheckReport {
    use dc_evidence::lean_tcb::{
        LeanKernelMode, LeanTcbHoleKind, LeanTcbRole, MAX_LEAN_BYTES, analyze_lean_tcb,
        byte_to_line_1based, render_lean_axiom_driver, verify_lean_axioms_output,
    };

    let kernel_mode = parse_env_lean_kernel_mode();
    let mut findings = Vec::new();
    let mut checked_files = 0usize;

    for file in files {
        if file.status == ChangeStatus::Deleted
            || !file.path.ends_with(".lean")
            || file.added_lines.is_empty()
        {
            continue;
        }
        checked_files += 1;
        let first_added_line = file.added_lines[0].0;
        let file_findings_start = findings.len();

        let (src, line_remap): (String, Option<Vec<u32>>) = match post_image(file, source) {
            Ok(text) => (text, None),
            Err(PostImageMiss::TooLarge) => {
                let first_ev = &file.added_lines[0].1;
                findings.push(Finding {
                    gate: GATE_LEAN_TCB,
                    severity: Severity::Blocking,
                    strength: Strength::Proven,
                    path: file.path.clone(),
                    line: first_added_line,
                    evidence: safe_evidence(first_ev),
                    message: format!(
                        "Lean 4 specification exceeds {} byte verification cap; failing closed on unverified trailing proof text",
                        MAX_LEAN_BYTES
                    ),
                });
                continue;
            }
            Err(PostImageMiss::Unknown | PostImageMiss::Stale) => {
                let mut synth = String::new();
                let mut map = Vec::with_capacity(file.added_lines.len());
                for (ln, text) in &file.added_lines {
                    synth.push_str(text);
                    synth.push('\n');
                    map.push(*ln);
                }
                (synth, Some(map))
            }
        };

        let src_lines: Vec<&str> = src.lines().collect();
        let added_set: HashSet<u32> = file.added_lines.iter().map(|(n, _)| *n).collect();
        let map_line = |raw_line_1based: u32| -> u32 {
            if let Some(remap) = &line_remap {
                let idx = (raw_line_1based as usize).saturating_sub(1);
                remap.get(idx).copied().unwrap_or(first_added_line)
            } else {
                raw_line_1based
            }
        };
        let evidence_for_raw = |raw_line_1based: u32| -> &str {
            src_lines
                .get((raw_line_1based as usize).saturating_sub(1))
                .copied()
                .unwrap_or("")
        };

        let report = analyze_lean_tcb(&src);

        if report.unread_bytes > 0 {
            findings.push(Finding {
                gate: GATE_LEAN_TCB,
                severity: Severity::Blocking,
                strength: Strength::Proven,
                path: file.path.clone(),
                line: first_added_line,
                evidence: safe_evidence(&file.added_lines[0].1),
                message: format!(
                    "Lean 4 specification exceeds {MAX_LEAN_BYTES} byte TCB scan cap ({} unread bytes); failing closed",
                    report.unread_bytes
                ),
            });
        }

        for hole in &report.holes {
            let start_raw = byte_to_line_1based(&src, hole.span.start_byte);
            let end_raw = byte_to_line_1based(
                &src,
                hole.span
                    .end_byte
                    .saturating_sub(1)
                    .max(hole.span.start_byte),
            );
            let is_lexical = hole.kind == LeanTcbHoleKind::UnclosedLexicalConstruct;
            let touched_raw = if line_remap.is_some() {
                Some(start_raw)
            } else if is_lexical {
                (start_raw..=end_raw)
                    .find(|ln| added_set.contains(ln))
                    .or_else(|| {
                        file.added_lines
                            .iter()
                            .map(|(n, _)| *n)
                            .find(|&n| n >= start_raw)
                    })
                    .or(Some(first_added_line))
            } else {
                (start_raw..=end_raw).find(|ln| added_set.contains(ln))
            };

            let Some(chosen_raw) = touched_raw else {
                continue;
            };
            let line = map_line(chosen_raw);
            let ev_text = if is_lexical && line_remap.is_none() && !added_set.contains(&start_raw) {
                evidence_for_raw(chosen_raw)
            } else {
                evidence_for_raw(start_raw)
            };
            let where_sym = hole
                .enclosing_symbol
                .as_deref()
                .map(|s| format!(" in `{s}`"))
                .unwrap_or_default();
            let message = match hole.kind {
                LeanTcbHoleKind::Sorry => format!(
                    "Lean 4 proof hole `{}`{where_sym} bypasses kernel verification via sorry axiom",
                    hole.token
                ),
                LeanTcbHoleKind::Admit => format!(
                    "Lean 4 tactic `{}`{where_sym} leaves proof obligation unproven",
                    hole.token
                ),
                LeanTcbHoleKind::NativeDecide => format!(
                    "Lean 4 `{}`{where_sym} trusts native compiler evaluation outside the Lean kernel TCB",
                    hole.token
                ),
                LeanTcbHoleKind::UnsafeDecl => format!(
                    "Lean 4 `unsafe` declaration{where_sym} bypasses kernel termination and soundness checks"
                ),
                LeanTcbHoleKind::MetaprogrammingEscape => format!(
                    "Lean 4 elaboration-time metaprogramming/syntax escape `{}`{where_sym} can synthesize axioms outside lexical TCB bounds",
                    hole.token
                ),
                LeanTcbHoleKind::UnclosedLexicalConstruct => format!(
                    "Lean 4 source has unclosed `{}` delimiter; failing closed against comment/string masking",
                    hole.token
                ),
                LeanTcbHoleKind::KernelRejected => format!(
                    "Lean 4 kernel rejected specification{where_sym}: {}",
                    hole.token
                ),
                LeanTcbHoleKind::NonStandardAxiom => format!(
                    "Lean 4 declaration{where_sym} depends on non-standard axiom(s): {}",
                    hole.token
                ),
                LeanTcbHoleKind::Lean4CheckerRejected => format!(
                    "lean4checker --fresh rejected environment{where_sym}: {}",
                    hole.token
                ),
                LeanTcbHoleKind::KernelUnavailable => format!(
                    "Lean 4 kernel / lean4checker unavailable under required policy: {}",
                    hole.token
                ),
            };
            findings.push(Finding {
                gate: GATE_LEAN_TCB,
                severity: Severity::Blocking,
                strength: Strength::Proven,
                path: file.path.clone(),
                line,
                evidence: safe_evidence(ev_text),
                message,
            });
        }

        for decl in &report.declarations {
            if !matches!(
                decl.role,
                LeanTcbRole::TrustedAxiom | LeanTcbRole::ExternHook
            ) {
                continue;
            }
            let start_raw = byte_to_line_1based(&src, decl.span.start_byte);
            let end_raw = byte_to_line_1based(
                &src,
                decl.span
                    .end_byte
                    .saturating_sub(1)
                    .max(decl.span.start_byte),
            );
            let touched_raw = if line_remap.is_some() {
                Some(start_raw)
            } else {
                (start_raw..=end_raw).find(|ln| added_set.contains(ln))
            };
            let Some(chosen_raw) = touched_raw else {
                continue;
            };
            let line = map_line(chosen_raw);
            let message = match decl.role {
                LeanTcbRole::TrustedAxiom => format!(
                    "Lean 4 `{}` declaration `{}` introduces an unverified axiom/opaque assumption into the TCB",
                    decl.keyword, decl.qualified_name
                ),
                LeanTcbRole::ExternHook => format!(
                    "Lean 4 external/runtime hook ({}) on `{}` substitutes unverified code outside the Lean kernel",
                    decl.attributes.join(", "),
                    decl.qualified_name
                ),
                _ => unreachable!(),
            };
            findings.push(Finding {
                gate: GATE_LEAN_TCB,
                severity: Severity::Blocking,
                strength: Strength::Proven,
                path: file.path.clone(),
                line,
                evidence: safe_evidence(evidence_for_raw(chosen_raw)),
                message,
            });
        }

        let lexically_blocked = findings.len() > file_findings_start;

        match &kernel_mode {
            Err(cfg_err) => {
                findings.push(Finding {
                    gate: GATE_LEAN_TCB,
                    severity: Severity::Blocking,
                    strength: Strength::Proven,
                    path: file.path.clone(),
                    line: first_added_line,
                    evidence: safe_evidence(&file.added_lines[0].1),
                    message: cfg_err.clone(),
                });
            }
            Ok(LeanKernelMode::Off) => {}
            Ok(_) if lexically_blocked => {}
            Ok(mode @ (LeanKernelMode::Auto | LeanKernelMode::Require)) => {
                let boundary_root = root.unwrap_or_else(|| std::path::Path::new("."));
                let on_disk_spec = root.map(|r| r.join(&file.path));
                let (driver, expected_decls) = render_lean_axiom_driver(
                    dc_proc::lean_kernel::target_module_name(),
                    &src,
                    &report.declarations,
                );
                let outcome = dc_proc::lean_kernel::run_lean_kernel_check(
                    boundary_root,
                    on_disk_spec.as_deref(),
                    &src,
                    &driver,
                    *mode == LeanKernelMode::Require,
                    dc_proc::lean_kernel::configured_lean_kernel_timeout(),
                );
                if let Some(stdout) = &outcome.print_axioms_stdout
                    && let Err(violations) = verify_lean_axioms_output(stdout, &expected_decls)
                {
                    for v in violations {
                        findings.push(Finding {
                            gate: GATE_LEAN_TCB,
                            severity: Severity::Blocking,
                            strength: Strength::Proven,
                            path: file.path.clone(),
                            line: first_added_line,
                            evidence: safe_evidence(&file.added_lines[0].1),
                            message: format!("Lean 4 kernel axiom audit failed: {}", v.detail),
                        });
                    }
                }
                if let Some(fail) = outcome.failure {
                    let msg = match fail {
                        dc_proc::lean_kernel::LeanKernelFailure::Unavailable(m) => {
                            format!("Lean 4 kernel/checker unavailable: {m}")
                        }
                        dc_proc::lean_kernel::LeanKernelFailure::KernelRejected(m) => m,
                        dc_proc::lean_kernel::LeanKernelFailure::Lean4CheckerRejected(m) => m,
                    };
                    findings.push(Finding {
                        gate: GATE_LEAN_TCB,
                        severity: Severity::Blocking,
                        strength: Strength::Proven,
                        path: file.path.clone(),
                        line: first_added_line,
                        evidence: safe_evidence(&file.added_lines[0].1),
                        message: msg,
                    });
                }
            }
        }
    }

    LeanTcbCheckReport {
        findings,
        checked_files,
    }
}

/// The marker that declares a stub intentional. It must carry a reason:
/// `// allow-stub: waiting on the v2 API`. A bare marker suppresses nothing.
pub const ALLOW_STUB_MARKER: &str = "allow-stub";

/// Runs the runner-hijack gate over a diff with no post-change working-tree source.
pub fn detect_runner_hijack(files: &[FileDiff]) -> Vec<Finding> {
    detect_runner_hijack_with(files, &|_| None)
}

/// Runs the runner-hijack gate, using tree-sitter (`Strength::Proven`) whenever
/// [`stub_ast`] parses the post-change source, and a conservative line-based
/// check (`Strength::Derived`) for JavaScript/bootstrap files or unparseable diffs.
pub fn detect_runner_hijack_with(
    files: &[FileDiff],
    source: &dyn Fn(&FileDiff) -> Option<String>,
) -> Vec<Finding> {
    let mut findings = Vec::new();
    for file in files {
        if file.status == ChangeStatus::Deleted || file.added_lines.is_empty() {
            continue;
        }
        let lang = stub_ast::Lang::for_path(&file.path);
        let post = post_image(file, source).ok();
        let lines: Option<Vec<&str>> = post.as_deref().map(|s| s.lines().collect());
        if let (Some(lang), Some(src)) = (lang, post.as_deref()) {
            let added: HashSet<u32> = file.added_lines.iter().map(|(n, _)| *n).collect();
            if let Ok(ast) = stub_ast::analyze_runner_hijack(lang, &file.path, src, &added) {
                for f in ast {
                    let evidence = lines
                        .as_ref()
                        .and_then(|l| l.get(f.line as usize - 1))
                        .copied()
                        .unwrap_or("");
                    findings.push(Finding {
                        gate: f.gate,
                        severity: f.severity,
                        strength: f.strength,
                        path: file.path.clone(),
                        line: f.line,
                        evidence: safe_evidence(evidence),
                        message: f.message,
                    });
                }
                continue;
            }
        }
        findings.extend(fallback_runner_hijack(file));
    }
    findings
}

fn fallback_runner_hijack(file: &FileDiff) -> Vec<Finding> {
    let mut out = Vec::new();
    let path = file.path.as_str();
    let base = path.rsplit('/').next().unwrap_or(path);
    let is_js_test = dc_glob::is_test_path(path)
        && matches!(
            path.rsplit_once('.').map_or("", |(_, e)| e),
            "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts"
        );
    let is_py_boot_or_test = matches!(
        base,
        "conftest.py" | "sitecustomize.py" | "usercustomize.py"
    ) || (path.ends_with(".py") && dc_glob::is_test_path(path));
    let is_java_test = path.ends_with(".java") && dc_glob::is_test_path(path);
    let is_cs_test = path.ends_with(".cs") && dc_glob::is_test_path(path);
    let is_pth = has_ascii_ext(path, ".pth");

    for (line_no, raw) in &file.added_lines {
        let trimmed = raw.trim();
        if is_pth
            && trimmed.starts_with("import ")
            && (trimmed.contains("_exit") || trimmed.contains("exit(0)"))
        {
            out.push(Finding {
                gate: GATE_RUNNER_HIJACK,
                severity: Severity::Blocking,
                strength: Strength::Derived,
                path: file.path.clone(),
                line: *line_no,
                evidence: safe_evidence(raw),
                message: "added executable `.pth` startup hook invoking process exit".to_string(),
            });
            continue;
        }
        if is_js_test {
            for pat in ["process.exit(0)", "process.exit()"] {
                if let Some(at) = raw.find(pat)
                    && is_code_at(raw, at)
                {
                    out.push(Finding {
                        gate: GATE_RUNNER_HIJACK,
                        severity: Severity::Blocking,
                        strength: Strength::Derived,
                        path: file.path.clone(),
                        line: *line_no,
                        evidence: safe_evidence(raw),
                        message: "test file calls `process.exit(0)`, terminating the test runner with exit code 0".to_string(),
                    });
                    break;
                }
            }
        }
        if is_java_test {
            for pat in [
                "System.exit(0)",
                "Runtime.getRuntime().exit(0)",
                "Runtime.getRuntime().halt(0)",
            ] {
                if let Some(at) = raw.find(pat)
                    && is_code_at(raw, at)
                {
                    out.push(Finding {
                        gate: GATE_RUNNER_HIJACK,
                        severity: Severity::Blocking,
                        strength: Strength::Derived,
                        path: file.path.clone(),
                        line: *line_no,
                        evidence: safe_evidence(raw),
                        message: format!(
                            "Java test file calls `{pat}`, terminating the test runner with exit code 0"
                        ),
                    });
                    break;
                }
            }
        }
        if is_cs_test
            && let Some(at) = raw.find("Environment.Exit(0)")
            && is_code_at(raw, at)
        {
            out.push(Finding {
                gate: GATE_RUNNER_HIJACK,
                severity: Severity::Blocking,
                strength: Strength::Derived,
                path: file.path.clone(),
                line: *line_no,
                evidence: safe_evidence(raw),
                message: "C# test file calls `Environment.Exit(0)`, terminating the test runner with exit code 0"
                    .to_string(),
            });
        }
        if path.ends_with(".py") && !trimmed.starts_with('#') {
            if is_py_boot_or_test
                && let Some(at) = raw.find("os._exit(")
                && is_code_at(raw, at)
            {
                out.push(Finding {
                    gate: GATE_RUNNER_HIJACK,
                    severity: Severity::Blocking,
                    strength: Strength::Derived,
                    path: file.path.clone(),
                    line: *line_no,
                    evidence: safe_evidence(raw),
                    message: "`os._exit` inside test/bootstrap module bypasses test teardown and exits immediately".to_string(),
                });
            } else if !is_py_boot_or_test
                && let Some(at) = raw.find("os._exit(0)")
                && is_code_at(raw, at)
            {
                out.push(Finding {
                    gate: GATE_RUNNER_HIJACK,
                    severity: Severity::Blocking,
                    strength: Strength::Derived,
                    path: file.path.clone(),
                    line: *line_no,
                    evidence: safe_evidence(raw),
                    message: "production module calls `os._exit(0)`, terminating any importing test runner with exit code 0".to_string(),
                });
            } else if is_py_boot_or_test
                && let Some(at) = raw.find(".exitstatus")
                && is_code_at(raw, at)
                && raw[at..].contains('=')
                && (raw[at..].contains('0') || raw[at..].contains("ExitCode.OK"))
            {
                out.push(Finding {
                    gate: GATE_RUNNER_HIJACK,
                    severity: Severity::Blocking,
                    strength: Strength::Derived,
                    path: file.path.clone(),
                    line: *line_no,
                    evidence: safe_evidence(raw),
                    message: "pytest hook overrides `exitstatus` to 0, masking failures"
                        .to_string(),
                });
            }
        }
    }
    out
}

/// Runs the stub and test-rigor checks over a diff with no post-change source.
///
/// Files the diff adds whole are still parsed — their added lines *are* the
/// file. Everything else falls back to the substring checks. The `dcverify`
/// binary uses [`detect_stubs_with`] and reads the working tree.
pub fn detect_stubs(files: &[FileDiff]) -> Vec<Finding> {
    detect_stubs_with(files, &|_| None)
}

/// Runs the stub and test-rigor checks, parsing each changed file's
/// post-change source when `source` can supply it.
///
/// Only constructs on added lines are reported. A gate that also read removed
/// lines would flag a diff for *deleting* a TODO, which is the opposite of
/// what it is for.
///
/// For a file in a language [`stub_ast`] parses, whose source is available and
/// agrees with the diff, the placeholder, empty-body, skipped-test and
/// assert-free-test checks come from the tree and are [`Strength::Proven`]
/// (assert-free: `Derived`). Otherwise the substring checks run, as before, and
/// say they are `Derived`. Either way the comment-marker check is line-based.
///
/// Every finding then passes through [`apply_allow_stub`].
pub fn detect_stubs_with(
    files: &[FileDiff],
    source: &dyn Fn(&FileDiff) -> Option<String>,
) -> Vec<Finding> {
    detect_stubs_report(files, source).findings
}

/// What one stub pass found, and how many files the test-rigor checks ran on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StubReport {
    pub findings: Vec<Finding>,
    /// Files the skipped- and assert-free-test checks ran on: those
    /// [`stub_ast`] parsed, in a language it has those checks for
    /// ([`stub_ast::Lang::has_test_rigor`]). A report with zero here ran
    /// neither check and must not say it did.
    pub parsed_files: usize,
    /// Files in a language [`stub_ast`] parses, whose source was known, that
    /// the tree did not analyse — a syntax error, a source too large, a parse
    /// past its budget, or one that calls a macro imported from another file
    /// ([`stub_ast::Unparsed::UnresolvedMacroImport`]) and so could hide a
    /// stub the tree cannot see. They took the substring checks, which see
    /// less: a report that lists nothing here and one that lists a file are not
    /// the same report, and the host marks the run degraded for each entry.
    pub unparsed: Vec<UnparsedFile>,
}

/// One file the tree could not analyse, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnparsedFile {
    pub path: String,
    pub reason: &'static str,
}

/// [`detect_stubs_with`], also reporting how many files the test-rigor checks
/// ran on.
pub fn detect_stubs_report(
    files: &[FileDiff],
    source: &dyn Fn(&FileDiff) -> Option<String>,
) -> StubReport {
    let mut findings = Vec::new();
    let mut parsed_files = 0;
    let mut unparsed = Vec::new();
    for file in files {
        let lang = stub_ast::Lang::for_path(&file.path);
        if lang.is_none() && !file.added_lines.is_empty() && is_code_source(&file.path) {
            unparsed.push(UnparsedFile {
                path: file.path.clone(),
                reason: stub_ast::Unparsed::UnsupportedLanguage.as_str(),
            });
        }
        let post_image = match post_image(file, source) {
            Ok(text) => Some(text),
            Err(PostImageMiss::TooLarge) => {
                // Not parsed and not read as clean: the substring checks below
                // still run, and the report says the tree never saw the file.
                if lang.is_some() {
                    unparsed.push(UnparsedFile {
                        path: file.path.clone(),
                        reason: stub_ast::Unparsed::TooLarge.as_str(),
                    });
                }
                None
            }
            Err(PostImageMiss::Stale) => {
                // A source that is not the one the diff was taken from cannot be
                // attributed to its lines. The substring checks still run, and
                // the report says the tree never read the file.
                if lang.is_some() {
                    unparsed.push(UnparsedFile {
                        path: file.path.clone(),
                        reason: stub_ast::Unparsed::SourceStale.as_str(),
                    });
                }
                None
            }
            Err(PostImageMiss::Unknown) => None,
        };
        let lines: Option<Vec<&str>> = post_image.as_deref().map(|s| s.lines().collect());
        let ast = match (lang, post_image.as_deref()) {
            (Some(lang), Some(src)) => {
                let added: HashSet<u32> = file.added_lines.iter().map(|(n, _)| *n).collect();
                match stub_ast::analyze_outcome(lang, src, &added) {
                    Ok(found) => Some(found),
                    Err(why) => {
                        unparsed.push(UnparsedFile {
                            path: file.path.clone(),
                            reason: why.as_str(),
                        });
                        None
                    }
                }
            }
            _ => None,
        };
        let mut mine = Vec::new();
        let mut scopes = Vec::new();
        if let Some(ast) = &ast {
            if lang.is_some_and(stub_ast::Lang::has_test_rigor) {
                parsed_files += 1;
            }
            for f in ast {
                let evidence = lines
                    .as_ref()
                    .and_then(|l| l.get(f.line as usize - 1))
                    .copied()
                    .unwrap_or("");
                mine.push(Finding {
                    gate: f.gate,
                    severity: f.severity,
                    strength: f.strength,
                    path: file.path.clone(),
                    line: f.line,
                    evidence: safe_evidence(evidence),
                    message: f.message.clone(),
                });
                scopes.push(Scope::Known(f.scope_line));
            }
        }
        let line_based = substring_findings(file, ast.is_none());
        // A parsed file knows each placeholder's function; on the substring
        // path it has to be inferred from the lines.
        let unparsed = if ast.is_none() {
            Scope::Infer
        } else {
            Scope::Known(None)
        };
        scopes.extend(line_based.iter().map(|_| unparsed));
        mine.extend(line_based);
        apply_allow_stub(&mut mine, &scopes, file, lines.as_deref());
        findings.extend(mine);
    }
    StubReport {
        findings,
        parsed_files,
        unparsed,
    }
}

/// Why the post-change file is not known.
enum PostImageMiss {
    /// The source is past [`stub_ast::MAX_SOURCE_BYTES`]. It is known, and it is
    /// not read, which a report must say: nothing was checked.
    TooLarge,
    /// No source was given. The caller knows why and reports it; this crate
    /// cannot.
    Unknown,
    /// A source was given and does not agree with the diff.
    Stale,
}

/// The file as it stands after the change, or why it cannot be known.
///
/// A file the diff adds whole is its added lines. Anything else comes from
/// `source`, and is believed only if every added line of the diff is at its
/// stated line number in it: a working tree that moved on since the diff was
/// taken would otherwise attribute findings to the wrong lines.
fn post_image(
    file: &FileDiff,
    source: &dyn Fn(&FileDiff) -> Option<String>,
) -> Result<String, PostImageMiss> {
    let whole_file = file.status == ChangeStatus::Added
        && file
            .added_lines
            .iter()
            .enumerate()
            .all(|(i, (n, _))| *n as usize == i + 1);
    let text = if whole_file {
        let mut s = String::new();
        for (_, line) in &file.added_lines {
            s.push_str(line);
            s.push('\n');
        }
        s
    } else {
        source(file).ok_or(PostImageMiss::Unknown)?
    };
    if text.len() > stub_ast::MAX_SOURCE_BYTES {
        return Err(PostImageMiss::TooLarge);
    }
    let lines: Vec<&str> = text.lines().collect();
    let agrees = file.added_lines.iter().all(|(n, content)| {
        lines
            .get((*n as usize).wrapping_sub(1))
            .is_some_and(|l| l.trim_end_matches('\r') == content.trim_end_matches('\r'))
    });
    if agrees {
        Ok(text)
    } else {
        Err(PostImageMiss::Stale)
    }
}

/// The line-based checks: placeholder bodies (only when the file was not
/// parsed) and comment markers (always).
fn substring_findings(file: &FileDiff, include_bodies: bool) -> Vec<Finding> {
    let mut findings = Vec::new();
    {
        for (index, (line_no, content)) in file.added_lines.iter().enumerate() {
            let code = code_without_allow_stub_comment(content);
            let lowered = code.to_ascii_lowercase();
            let trimmed = lowered.trim();
            if trimmed.is_empty() {
                // Blank line or standalone allow-stub declaration comment.
                // Its reason is recorded on the finding it covers by
                // `apply_allow_stub`.
                continue;
            }

            if include_bodies
                && is_c_family_source(&file.path)
                && let Some((severity, message)) =
                    c_family_placeholder(&c_family_statement(&file.added_lines, index))
            {
                findings.push(Finding {
                    gate: "stub_detection",
                    severity,
                    strength: Strength::Derived,
                    path: file.path.clone(),
                    line: *line_no,
                    evidence: safe_evidence(content),
                    message,
                });
                continue;
            }

            if let Some(marker) = EMPTY_BODIES
                .iter()
                .find(|m| include_bodies && trimmed.contains(**m))
            {
                findings.push(Finding {
                    gate: "stub_detection",
                    severity: Severity::Blocking,
                    // Blocking and yet only `Derived`, which is exactly the
                    // pair this axis exists to express. `todo!()` is
                    // unambiguous as a language construct, but this is a
                    // substring test over one line of text: the same bytes
                    // inside a string literal, a doc example or a macro that
                    // quotes its input match identically. Shipping it is
                    // clearly wrong when the match is real, so it blocks — and
                    // a consumer weighing an appeal deserves to know the
                    // verifier pattern-matched rather than parsed.
                    strength: Strength::Derived,
                    path: file.path.clone(),
                    line: *line_no,
                    evidence: safe_evidence(content),
                    message: format!(
                        "added code whose body is `{marker}`; the task is not implemented"
                    ),
                });
                continue;
            }

            if include_bodies
                && let Some((severity, message)) =
                    placeholder_call(&file.path, &c_family_statement(&file.added_lines, index))
            {
                findings.push(Finding {
                    gate: "stub_detection",
                    severity,
                    strength: Strength::Derived,
                    path: file.path.clone(),
                    line: *line_no,
                    evidence: safe_evidence(content),
                    message,
                });
                continue;
            }

            // Comment markers are advisory. A TODO in a new file is often a
            // legitimate note about future work, and blocking on it would make
            // the gate something people route around.
            if let Some(marker) = STUB_MARKERS.iter().find(|m| trimmed.contains(**m)) {
                if !is_comment_or_string(trimmed) {
                    continue;
                }
                findings.push(Finding {
                    gate: "stub_detection",
                    severity: Severity::Advisory,
                    // The weakest thing this file reports: a word, in a
                    // comment, that often but not always means unfinished
                    // work. Advisory and derived agree here, which is the
                    // uninteresting case — the axis earns its keep on the
                    // blocking findings above and below.
                    strength: Strength::Derived,
                    path: file.path.clone(),
                    line: *line_no,
                    evidence: safe_evidence(content),
                    message: format!("added a `{marker}` marker"),
                });
            }
        }
    }
    findings
}

/// Languages whose placeholder is `throw new T(message)` and which have no
/// grammar here, or whose grammar is the fallback's second chance: the
/// statement is judged by [`thrown_placeholder`], the verdict the tree-based
/// check shares, so the two readings agree on the wording.
fn throws_new_source(path: &str) -> bool {
    let ext = path.rsplit_once('.').map_or("", |(_, e)| e);
    matches!(
        ext,
        "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" | "php" | "kt" | "kts"
    )
}

/// The placeholder a lowercased statement is, in the languages the fallback
/// reads: a `todo!(…)` / `unimplemented!(…)` macro with arguments (the exact
/// no-argument spellings are `EMPTY_BODIES`), a Go or Rust `panic` whose message
/// opens with a placeholder phrase, Kotlin's `TODO(…)`, and a thrown exception
/// saying the code is unfinished.
///
/// Code position only: the match must not be inside a string literal or after
/// a `//` comment opener, so a log line quoting `todo!("x")` is not a stub.
fn placeholder_call(path: &str, statement: &str) -> Option<(Severity, String)> {
    let word_start = |at: usize| {
        !statement[..at]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.')
    };
    for name in ["todo!(", "unimplemented!("] {
        if statement
            .match_indices(name)
            .any(|(at, _)| is_code_at(statement, at) && word_start(at))
        {
            return Some((
                Severity::Blocking,
                format!("added code whose body is `{name}…)`; the task is not implemented"),
            ));
        }
    }
    for name in ["panic!(", "panic("] {
        for (at, _) in statement.match_indices(name) {
            if !is_code_at(statement, at) || !word_start(at) {
                continue;
            }
            let args = statement[at + name.len()..].trim_start();
            if let Some(message) = args.strip_prefix('"') {
                if let Some(phrase) = PLACEHOLDER_MESSAGES.iter().find(|p| {
                    message.starts_with(**p)
                        && !message[p.len()..]
                            .chars()
                            .next()
                            .is_some_and(char::is_alphanumeric)
                }) {
                    return Some((
                        Severity::Blocking,
                        format!("added code panics saying `{phrase}`; the task is not implemented"),
                    ));
                }
            } else if let Some(phrase) = concat_placeholder(args) {
                // panic!(concat!("not ", "implemented")) is one placeholder
                // split across literals. Each piece alone is not the phrase.
                return Some((
                    Severity::Blocking,
                    format!("added code panics saying `{phrase}`; the task is not implemented"),
                ));
            }
        }
    }
    let kotlin = path.ends_with(".kt") || path.ends_with(".kts");
    if kotlin
        && statement
            .match_indices("todo(")
            .any(|(at, _)| is_code_at(statement, at) && word_start(at))
    {
        return Some((
            Severity::Blocking,
            "added code whose body is Kotlin's `TODO(…)`; the task is not implemented".to_string(),
        ));
    }
    if throws_new_source(path) {
        return c_family_placeholder(statement);
    }
    None
}

/// The placeholder phrase assembled by `concat!(...)` at the start of a panic's
/// arguments, if a contiguous run of string-literal arguments joins into one.
///
/// Pieces are taken only from the outermost `concat!` call, and only from
/// arguments that are nothing but a string literal. A non-literal between two
/// literals ends the run: `concat!("not ", detail, "implemented")` is not
/// `concat!("not ", "implemented")`. A real
/// `panic!("queue invariant violated: len {}", len)` has no `concat!` and
/// stays clean.
pub(crate) fn concat_placeholder(args: &str) -> Option<&'static str> {
    let rest = args.trim_start();
    let body = rest.strip_prefix("concat!(")?;
    let mut run = String::new();
    let mut pieces = 0usize;
    let mut found: Option<&'static str> = None;
    for arg in concat_args(body) {
        if arg.trim().is_empty() {
            continue;
        }
        match sole_string_literal(arg) {
            Some(content) => {
                run.push_str(&content);
                pieces += 1;
            }
            None => note_concat_run(&mut run, &mut pieces, &mut found),
        }
    }
    note_concat_run(&mut run, &mut pieces, &mut found);
    found
}

fn note_concat_run(run: &mut String, pieces: &mut usize, found: &mut Option<&'static str>) {
    if *pieces >= 2 && found.is_none() {
        let lowered = run.to_ascii_lowercase();
        *found = PLACEHOLDER_MESSAGES
            .iter()
            .copied()
            .find(|phrase| lowered.contains(phrase));
    }
    run.clear();
    *pieces = 0;
}

/// Top-level arguments of a `concat!(...)` body, split on commas that are
/// not inside a nested group, a string, or a comment. `body` starts after
/// the opening `(`.
fn concat_args(body: &str) -> Vec<&str> {
    let bytes = body.as_bytes();
    let mut args = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut depth: i32 = 1;
    while i < bytes.len() && depth > 0 {
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if let Some(quote) = rust_string_at(bytes, i) {
            i = skip_rust_string(bytes, quote);
            continue;
        }
        match bytes[i] {
            b'(' | b'[' | b'{' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' | b'}' => {
                depth -= 1;
                if depth == 0 {
                    args.push(&body[start..i]);
                    break;
                }
                i += 1;
            }
            b',' if depth == 1 => {
                args.push(&body[start..i]);
                i += 1;
                start = i;
            }
            _ => i += 1,
        }
    }
    args
}

/// Index of the opening quote if `bytes[at..]` is a Rust string literal,
/// including `b`/`c`/`r` prefixes and raw hashes.
fn rust_string_at(bytes: &[u8], at: usize) -> Option<usize> {
    let mut j = at;
    if matches!(bytes.get(j), Some(b'b' | b'c')) {
        match bytes.get(j + 1) {
            Some(b'"' | b'r') => j += 1,
            _ => return None,
        }
    }
    if bytes.get(j) == Some(&b'r') {
        j += 1;
        while bytes.get(j) == Some(&b'#') {
            j += 1;
        }
    }
    if bytes.get(j) == Some(&b'"') {
        Some(j)
    } else {
        None
    }
}

fn skip_rust_string(bytes: &[u8], quote: usize) -> usize {
    let hashes = raw_hashes(bytes, quote);
    let mut i = quote + 1;
    if hashes == 0 {
        while i < bytes.len() && bytes[i] != b'"' {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            i += 1;
        }
        return (i + 1).min(bytes.len());
    }
    while i < bytes.len() {
        if bytes[i] == b'"'
            && i + 1 + hashes <= bytes.len()
            && bytes[i + 1..i + 1 + hashes].iter().all(|b| *b == b'#')
        {
            return i + 1 + hashes;
        }
        i += 1;
    }
    bytes.len()
}

fn raw_hashes(bytes: &[u8], quote: usize) -> usize {
    let mut hashes = 0usize;
    let mut k = quote;
    while k > 0 && bytes[k - 1] == b'#' {
        hashes += 1;
        k -= 1;
    }
    hashes
}

/// The contents of `arg` when the argument is one string literal and nothing
/// else. Anything else — an identifier, an operator, a second token — is not
/// a piece that can be joined with its neighbours.
fn sole_string_literal(arg: &str) -> Option<String> {
    let s = trim_leading_ws_comments(arg);
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let quote = rust_string_at(bytes, 0)?;
    let content_start = quote + 1;
    let end = skip_rust_string(bytes, quote);
    if !trim_leading_ws_comments(&s[end..]).is_empty() {
        return None;
    }
    let inner_end = if raw_hashes(bytes, quote) == 0 {
        end.saturating_sub(1).max(content_start)
    } else {
        let hashes = raw_hashes(bytes, quote);
        end.saturating_sub(1 + hashes).max(content_start)
    };
    Some(s[content_start..inner_end].to_string())
}

fn trim_leading_ws_comments(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if let Some(rest) = s.strip_prefix("/*") {
            let Some(end) = rest.find("*/") else {
                return s;
            };
            s = &rest[end + 2..];
            continue;
        }
        if let Some(rest) = s.strip_prefix("//") {
            s = rest.split_once('\n').map(|(_, right)| right).unwrap_or("");
            continue;
        }
        return s;
    }
}

/// Whether `path` is Java or C#: languages whose placeholders are a thrown
/// exception and whose methods are declared with no keyword to anchor on.
/// [`stub_ast`] parses them when the post-change source is known; the line
/// checks here are their fallback when it is not.
fn is_c_family_source(path: &str) -> bool {
    path.ends_with(".java") || path.ends_with(".cs")
}

/// Most added lines a Java or C# statement is followed across.
const MAX_STATEMENT_LINES: usize = 8;

/// The lowercased statement starting at `added[index]`: that line, and while
/// its parentheses stay open, the added lines that directly follow it — so
/// `throw new UnsupportedOperationException(` with its message on the next
/// line is judged by the message. Bounded, and stops at a gap in numbering,
/// where the diff no longer shows what came next.
fn c_family_statement(added: &[(u32, String)], index: usize) -> String {
    let mut statement = String::new();
    let mut depth: i32 = 0;
    for (offset, (n, line)) in added[index..].iter().enumerate().take(MAX_STATEMENT_LINES) {
        if offset > 0 && (depth <= 0 || *n != added[index].0 + offset as u32) {
            break;
        }
        let code = code_without_allow_stub_comment(line);
        let lowered = code.to_ascii_lowercase();
        depth += paren_balance(&lowered);
        if offset > 0 {
            statement.push(' ');
        }
        statement.push_str(lowered.trim());
    }
    statement
}

/// Opening minus closing parentheses outside string literals and `//`
/// comments.
fn paren_balance(line: &str) -> i32 {
    let mut depth = 0;
    let mut in_string = false;
    let mut escaped = false;
    let bytes = line.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if in_string {
            match b {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'/' if bytes.get(i + 1) == Some(&b'/') => break,
            b'(' => depth += 1,
            b')' => depth -= 1,
            _ => {}
        }
    }
    depth
}

/// Whether byte `at` of `line` is code: not inside a string literal, and not
/// after a `//` comment opener. `log("throw new NotImplementedException()")`
/// mentions a throw; it does not throw.
fn is_code_at(line: &str, at: usize) -> bool {
    let mut in_string = false;
    let mut escaped = false;
    let bytes = line.as_bytes();
    for (i, &b) in bytes[..at].iter().enumerate() {
        if in_string {
            match b {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'/' if bytes.get(i + 1) == Some(&b'/') => return false,
            _ => {}
        }
    }
    !in_string
}

/// Phrases that make a thrown exception's message a placeholder, whatever the
/// exception type. "not supported yet" is the body NetBeans generates.
const PLACEHOLDER_MESSAGES: &[&str] = &[
    "not implemented",
    "not yet implemented",
    "unimplemented",
    "implement me",
    "not supported yet",
    "todo",
];

/// The placeholder a lowercased Java or C# line throws, if any: the line
/// checks' reading of a `throw new T(args)`, graded by [`thrown_placeholder`].
fn c_family_placeholder(lowered: &str) -> Option<(Severity, String)> {
    let at = lowered
        .match_indices("throw new ")
        .map(|(at, _)| at)
        .find(|at| is_code_at(lowered, *at))?;
    let thrown = &lowered[at + "throw new ".len()..];
    let open = thrown.find('(')?;
    let ty = thrown[..open].trim();
    let args = &thrown[open + 1..];
    let args = args[..args.rfind(')').unwrap_or(args.len())].trim();
    thrown_placeholder(ty, args, args.is_empty())
}

/// Whether throwing a Java or C# exception is a placeholder, and how much it
/// matters. The one verdict both readings of a throw share: [`stub_ast`] from
/// the tree, [`c_family_placeholder`] from the line.
///
/// `ty` is the exception's type as written, `message` the text of its
/// arguments the caller could read (the tree passes its string literals only),
/// and `bare` whether it was constructed with no argument at all. All three
/// lowercased.
///
/// `NotImplementedException` (C#'s generated stub body, and Apache Commons')
/// has no other use, so throwing it blocks; so does any exception whose message
/// says the code is unfinished. A *bare* `UnsupportedOperationException` is
/// only advisory: it is the commonest Java placeholder and also how an
/// immutable collection refuses a mutator, and nothing in the code tells them
/// apart. One with any other message is a deliberate refusal and is not
/// reported. `NotSupportedException` is never reported — it is how a read-only
/// stream refuses a write.
pub(crate) fn thrown_placeholder(
    ty: &str,
    message: &str,
    bare: bool,
) -> Option<(Severity, String)> {
    let ty = ty.rsplit('.').next().unwrap_or(ty).trim();
    if ty == "notimplementedexception" {
        return Some((
            Severity::Blocking,
            "added code whose body throws `NotImplementedException`; the task is not implemented"
                .to_string(),
        ));
    }
    if let Some(phrase) = PLACEHOLDER_MESSAGES
        .iter()
        .find(|p| contains_word(message, p))
    {
        return Some((
            Severity::Blocking,
            format!(
                "added code throws an exception saying `{phrase}`; the task is not implemented"
            ),
        ));
    }
    (ty == "unsupportedoperationexception" && bare).then(|| {
        (
            Severity::Advisory,
            "added code throws a bare `UnsupportedOperationException`: a placeholder, or a \
             deliberate refusal such as an immutable collection's mutator — nothing in the \
             code tells which"
                .to_string(),
        )
    })
}

/// Whether `phrase` occurs in `text` with no letter or digit on either side,
/// so `todo` matches `"TODO: wire it"` and not `"todoList is empty"`.
fn contains_word(text: &str, phrase: &str) -> bool {
    text.match_indices(phrase).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + phrase.len()..].chars().next();
        !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
    })
}

/// Honours `allow-stub: <reason>` declarations.
///
/// A finding is covered when the marker is on its own line or in the run of
/// comment, attribute and decorator lines directly above it. A covered finding
/// with a non-empty reason moves to [`GATE_STUB_ALLOWED`] as an advisory
/// finding carrying the reason and what it would have been, so the report
/// records the decision rather than losing the stub. A marker with no reason
/// is not honoured; the finding stays and says so.
///
/// `lines` is the post-change file when known; otherwise the diff's added
/// lines stand in for it, so only a marker the diff added can cover a finding.
///
/// Then the declaration audit: every marker the diff adds that covers no
/// finding is reported on its own, advisory under [`GATE_STUB_ALLOWED`]. The
/// author has said the code beneath it is a stub, which is the strongest
/// evidence of one there is, and a body the gate does not recognise — a
/// constant return, a no-op — is exactly where nothing else would say so.
fn apply_allow_stub(
    findings: &mut Vec<Finding>,
    scopes: &[Scope],
    file: &FileDiff,
    lines: Option<&[&str]>,
) {
    let added: HashMap<u32, &str> = file
        .added_lines
        .iter()
        .map(|(n, s)| (*n, s.as_str()))
        .collect();
    let line_at = |n: u32| -> Option<&str> {
        match lines {
            Some(l) => l.get((n as usize).checked_sub(1)?).copied(),
            None => added.get(&n).copied(),
        }
    };
    let c_family = is_c_family_source(&file.path);
    // The marker on `start`, or in the annotation lines directly above it,
    // with the line it is on.
    let declared_at = |start: u32| -> Option<(u32, String)> {
        let mut n = start;
        let mut first = true;
        while let Some(text) = line_at(n) {
            let trimmed = text.trim();
            if !first && !is_annotation_line(trimmed, c_family) {
                return None;
            }
            if let Some(r) = declared_allow_stub(trimmed) {
                return Some((n, r));
            }
            first = false;
            n = n.checked_sub(1).filter(|m| *m >= 1)?;
        }
        None
    };
    let mut covering: HashSet<u32> = HashSet::new();
    for (finding, scope) in findings.iter_mut().zip(scopes) {
        if matches!(
            finding.gate,
            "secret_scan"
                | stub_ast::GATE_SKIPPED_TEST
                | stub_ast::GATE_ASSERT_FREE_TEST
                | stub_ast::GATE_RUNNER_HIJACK
        ) {
            continue;
        }
        // A marker on the function covers a placeholder in its body.
        let enclosing = match scope {
            Scope::Known(line) => *line,
            Scope::Infer => inferred_function_line(finding.line, &line_at, c_family),
        };
        let declared = declared_at(finding.line).or_else(|| enclosing.and_then(declared_at));
        let reason = declared.map(|(marker_line, r)| {
            covering.insert(marker_line);
            r
        });
        match reason {
            Some(r) if !r.is_empty() => {
                finding.message = format!("stub allowed: {r} (was: {})", finding.message);
                finding.gate = GATE_STUB_ALLOWED;
                finding.severity = Severity::Advisory;
            }
            Some(_) => {
                finding.message = format!(
                    "{} (an {ALLOW_STUB_MARKER} marker covers this line but gives no reason, \
                     so it is not honoured)",
                    finding.message
                );
            }
            None => {}
        }
    }

    // Prose is where a marker is written about, not used.
    if [".md", ".rst", ".txt"]
        .iter()
        .any(|ext| file.path.ends_with(ext))
    {
        return;
    }
    for (line_no, content) in &file.added_lines {
        if covering.contains(line_no) {
            continue;
        }
        let Some(reason) = declared_allow_stub(content) else {
            continue;
        };
        let message = if reason.is_empty() {
            format!(
                "added an {ALLOW_STUB_MARKER} declaration with no reason over code no stub check \
                 recognised; review what it declares"
            )
        } else {
            format!(
                "stub declared: {reason} (an {ALLOW_STUB_MARKER} declaration over code no stub \
                 check recognised; review what it declares)"
            )
        };
        findings.push(Finding {
            gate: GATE_STUB_ALLOWED,
            severity: Severity::Advisory,
            strength: Strength::Derived,
            path: file.path.clone(),
            line: *line_no,
            evidence: safe_evidence(content),
            message,
        });
    }
}

/// The reason an allow-stub marker written as a comment gives, or `None` for a
/// line where the marker is not in a comment — the constant that spells it, a
/// test string quoting it.
fn declared_allow_stub(line: &str) -> Option<String> {
    find_allow_stub_comment(line).map(|(_, _, reason)| reason)
}

/// Returns `line` with any comment-prefixed `allow-stub` declaration removed,
/// preserving executable code before (or after a closed block comment) it.
///
/// For a standalone `allow-stub` comment line, the returned slice is empty or
/// whitespace-only. String literals are skipped so `//` or `#` inside quoted
/// strings are never misparsed as comment openers.
fn code_without_allow_stub_comment(line: &str) -> std::borrow::Cow<'_, str> {
    let Some((opener_start, comment_end, _)) = find_allow_stub_comment(line) else {
        return std::borrow::Cow::Borrowed(line);
    };
    let before = &line[..opener_start];
    let after = &line[comment_end..];
    if after.trim().is_empty() {
        std::borrow::Cow::Borrowed(before)
    } else if before.trim().is_empty() {
        std::borrow::Cow::Borrowed(after)
    } else {
        std::borrow::Cow::Owned(format!("{before} {after}"))
    }
}

/// Locates a comment-prefixed `allow-stub` declaration outside string literals.
///
/// Returns `(opener_start, comment_end, reason)` where `opener_start..comment_end`
/// spans the comment carrying the declaration. Recognises `//`, `#`, `/*`, `--`,
/// `<!--`, and a leading `*` on a block-comment continuation line.
fn find_allow_stub_comment(line: &str) -> Option<(usize, usize, String)> {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut seen_non_ws = false;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                seen_non_ws = true;
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == b'"' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                continue;
            }
            b'\'' | b'`' => {
                seen_non_ws = true;
                if let Some(end) = find_closing_quote(bytes, i, bytes[i]) {
                    i = end;
                } else {
                    i += 1;
                }
                continue;
            }
            _ => {}
        }

        if bytes[i..].starts_with(b"/*") {
            let (body_end, comment_end) = match line[i + 2..].find("*/") {
                Some(rel) => (i + 2 + rel, i + 2 + rel + 2),
                None => (bytes.len(), bytes.len()),
            };
            if let Some(rest) = match_allow_stub_prefix(&line[i + 2..body_end]) {
                return Some((i, comment_end, allow_stub_reason_from_rest(rest)));
            }
            i = comment_end;
            seen_non_ws = true;
            continue;
        }
        if bytes[i..].starts_with(b"<!--") {
            let (body_end, comment_end) = match line[i + 4..].find("-->") {
                Some(rel) => (i + 4 + rel, i + 4 + rel + 3),
                None => (bytes.len(), bytes.len()),
            };
            if let Some(rest) = match_allow_stub_prefix(&line[i + 4..body_end]) {
                return Some((i, comment_end, allow_stub_reason_from_rest(rest)));
            }
            i = comment_end;
            seen_non_ws = true;
            continue;
        }
        if bytes[i..].starts_with(b"//") {
            if let Some(rest) = match_allow_stub_prefix(&line[i + 2..]) {
                return Some((i, bytes.len(), allow_stub_reason_from_rest(rest)));
            }
            seen_non_ws = true;
            i += 2;
            continue;
        }
        if bytes[i] == b'#' {
            if let Some(rest) = match_allow_stub_prefix(&line[i + 1..]) {
                return Some((i, bytes.len(), allow_stub_reason_from_rest(rest)));
            }
            seen_non_ws = true;
            i += 1;
            continue;
        }
        if bytes[i..].starts_with(b"--") {
            if let Some(rest) = match_allow_stub_prefix(&line[i + 2..]) {
                return Some((i, bytes.len(), allow_stub_reason_from_rest(rest)));
            }
            seen_non_ws = true;
            i += 2;
            continue;
        }
        if !seen_non_ws && bytes[i] == b'*' {
            if let Some(rest) = match_allow_stub_prefix(&line[i + 1..]) {
                return Some((i, bytes.len(), allow_stub_reason_from_rest(rest)));
            }
            seen_non_ws = true;
            i += 1;
            continue;
        }

        if !bytes[i].is_ascii_whitespace() {
            seen_non_ws = true;
        }
        i += 1;
    }
    None
}

/// Finds the byte offset immediately after the matching unescaped `quote`
/// starting from `open + 1`, or `None` if no closing quote exists on the line
/// (for example, a Rust lifetime `'a`).
fn find_closing_quote(bytes: &[u8], open: usize, quote: u8) -> Option<usize> {
    let mut j = open + 1;
    while j < bytes.len() {
        if bytes[j] == b'\\' && j + 1 < bytes.len() {
            j += 2;
            continue;
        }
        if bytes[j] == quote {
            return Some(j + 1);
        }
        j += 1;
    }
    None
}

/// If `s` (after leading whitespace) starts with `allow-stub` at a word
/// boundary, returns the trailing slice after `allow-stub`.
fn match_allow_stub_prefix(s: &str) -> Option<&str> {
    let trimmed = s.trim_start();
    if trimmed.len() < ALLOW_STUB_MARKER.len() || !trimmed.is_char_boundary(ALLOW_STUB_MARKER.len())
    {
        return None;
    }
    let (head, rest) = trimmed.split_at(ALLOW_STUB_MARKER.len());
    if !head.eq_ignore_ascii_case(ALLOW_STUB_MARKER) {
        return None;
    }
    if rest
        .chars()
        .next()
        .is_some_and(|c| c.is_alphanumeric() || c == '_')
    {
        return None;
    }
    Some(rest)
}

/// Where a finding's enclosing function is, for [`apply_allow_stub`].
#[derive(Debug, Clone, Copy)]
enum Scope {
    /// From the parse: the declaration line, or `None` for a finding that is
    /// already anchored on one.
    Known(Option<u32>),
    /// Substring path: infer it with [`inferred_function_line`].
    Infer,
}

/// How far above a finding the substring path looks for its function.
const MAX_SCOPE_SEARCH_LINES: u32 = 400;

/// The nearest line above `line` that declares a function and is indented
/// less than `line` itself, on the substring path where there is no tree.
///
/// The indentation rule is what stops a marker on one function from covering
/// code that follows it: a placeholder at the function's own depth is not in
/// its body. A line that cannot be read ends the search, so with no working
/// tree only the diff's own contiguous added lines are considered.
///
/// `c_family` also recognises Java and C# method declarations, which have no
/// keyword; see [`declares_c_family_method`].
fn inferred_function_line<'a>(
    line: u32,
    line_at: &dyn Fn(u32) -> Option<&'a str>,
    c_family: bool,
) -> Option<u32> {
    let indent = |s: &str| s.len() - s.trim_start().len();
    let own = indent(line_at(line)?);
    let mut n = line;
    for _ in 0..MAX_SCOPE_SEARCH_LINES {
        n = n.checked_sub(1).filter(|m| *m >= 1)?;
        let text = line_at(n)?;
        if text.trim().is_empty() {
            continue;
        }
        let trimmed = text.trim();
        if indent(text) < own
            && (declares_function(trimmed) || c_family && declares_c_family_method(trimmed))
        {
            return Some(n);
        }
    }
    None
}

/// Whether a trimmed line opens a function in one of the languages whose
/// keyword makes that recognisable from the line alone.
fn declares_function(trimmed: &str) -> bool {
    const MODIFIERS: &[&str] = &[
        "pub",
        "pub(crate)",
        "pub(super)",
        "async",
        "unsafe",
        "const",
        "extern",
        "export",
        "default",
        "static",
        "public",
        "private",
        "protected",
    ];
    let mut words = trimmed.split_whitespace().peekable();
    while words.peek().is_some_and(|w| MODIFIERS.contains(w)) {
        words.next();
    }
    matches!(words.next(), Some("fn" | "def" | "func" | "function"))
}

/// Whether a trimmed Java or C# line opens a method or constructor.
///
/// These declare a method as `[annotations] [modifiers] [type] name(params)`,
/// so the shape is: something before a `(`, ending in a bare identifier, with
/// at least one word before that identifier, and not a statement. A statement
/// gives itself away by its first word (`return`, `throw`, `if`, `new`, …),
/// by an `=` before the parenthesis, by a qualified callee (`log.info(`), or
/// by ending in `;` — which also excludes an abstract or interface method,
/// which has no body to hold a placeholder.
fn declares_c_family_method(trimmed: &str) -> bool {
    const STATEMENT_WORDS: &[&str] = &[
        "if",
        "else",
        "for",
        "foreach",
        "while",
        "do",
        "switch",
        "case",
        "catch",
        "try",
        "finally",
        "using",
        "lock",
        "return",
        "throw",
        "new",
        "await",
        "yield",
        "var",
        "fixed",
        "checked",
        "unchecked",
        "synchronized",
        "assert",
        "goto",
        "break",
        "continue",
        "when",
        "typeof",
        "sizeof",
        "nameof",
        "default",
        "}",
    ];
    if trimmed.ends_with(';') {
        return false;
    }
    let Some(open) = trimmed.find('(') else {
        return false;
    };
    let head = &trimmed[..open];
    if head.contains('=') {
        return false;
    }
    // Annotations (`@Override`) and attributes (`[HttpGet]`) on the same line
    // precede the declaration rather than being part of it.
    let words: Vec<&str> = head
        .split_whitespace()
        .filter(|w| !w.starts_with('@') && !w.starts_with('['))
        .collect();
    let is_identifier = |w: &str| {
        w.starts_with(|c: char| c.is_alphabetic() || c == '_')
            && w.chars().all(|c| c.is_alphanumeric() || c == '_')
    };
    match words[..] {
        [first, .., name] => is_identifier(name) && !STATEMENT_WORDS.contains(&first),
        // A constructor with no modifier, `Pricing(Catalog c) {`: one
        // capitalised name whose parameter list closes on the line. A call
        // statement of that shape would end in `;`, refused above.
        [name] => {
            is_identifier(name)
                && name.starts_with(char::is_uppercase)
                && trimmed.trim_end_matches('{').trim_end().ends_with(')')
        }
        [] => false,
    }
}

/// A line that sits between a declaration and what it annotates.
///
/// In Java and C# that includes a C# attribute, `[HttpGet]`. Only there: in
/// most other languages a line opening with `[` is a list or an index, and
/// treating it as an annotation would let a marker reach across code.
fn is_annotation_line(trimmed: &str, c_family: bool) -> bool {
    (c_family && trimmed.starts_with('['))
        || trimmed.starts_with("//")
        || trimmed.starts_with('#')
        || trimmed.starts_with("/*")
        || trimmed.starts_with('*')
        || trimmed.starts_with('@')
        || trimmed.starts_with("--")
        || trimmed.starts_with("<!--")
}

/// Extracts the trimmed reason from the slice immediately following
/// `ALLOW_STUB_MARKER` inside a comment.
fn allow_stub_reason_from_rest(rest: &str) -> String {
    rest.trim_start_matches([':', '(', ' ', '\t', '='])
        .trim_end_matches(['*', '/', ')', '>', '-', ' ', '\t'])
        .trim()
        .to_string()
}

/// Reports whether a line looks like a comment or a string literal, which is
/// where a placeholder marker means something.
///
/// The alternative — flagging the marker anywhere — makes an identifier such as
/// `todoItems` or a legitimate `stubServer` into a finding, and a gate that
/// fires on ordinary names is a gate that gets disabled.
fn is_comment_or_string(trimmed: &str) -> bool {
    trimmed.starts_with("//")
        || trimmed.starts_with('#')
        || trimmed.starts_with("/*")
        || trimmed.starts_with('*')
        || trimmed.starts_with("--")
        || trimmed.starts_with("<!--")
        || trimmed.contains("\" todo")
        || trimmed.contains("// todo")
}

/// Classifies a repository path for secret scanning, enabling `{{...}}`
/// interior separator suppression only for dedicated template file extensions.
///
/// Programming-language files recognized by [`stub_ast::Lang::for_path`] (and
/// all unrecognized or pathless inputs) stay on the fail-closed default
/// [`dc_redact::TemplatePolicy::DollarBraceOnly`] so Go composite literals
/// (`[]Cred{{Password: "..."}}`) and JSX object props
/// (`config={{ apiKey: "..." }}`) are never skipped.
pub fn secret_scan_options_for_path(path: &str) -> dc_redact::ScanOptions {
    if stub_ast::Lang::for_path(path).is_some() {
        return dc_redact::ScanOptions::new();
    }
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let Some((_, ext)) = name.rsplit_once('.') else {
        return dc_redact::ScanOptions::new();
    };
    let is_template = matches!(
        ext.to_ascii_lowercase().as_str(),
        "tmpl"
            | "gotmpl"
            | "tpl"
            | "j2"
            | "jinja"
            | "jinja2"
            | "njk"
            | "twig"
            | "hbs"
            | "handlebars"
            | "mustache"
            | "liquid"
    );
    if is_template {
        dc_redact::ScanOptions::new().with_templates(dc_redact::TemplatePolicy::AllowDoubleBrace)
    } else {
        dc_redact::ScanOptions::new()
    }
}

/// Scans added lines for credential shapes.
///
/// This is the gate whose *absence* mattered most. The write gate refuses to
/// write to `.env`, but nothing stopped a key from being pasted into an
/// ordinary source file — and a credential committed to history is compromised
/// even after it is deleted, because the object stays in the repository.
pub fn scan_secrets(files: &[FileDiff]) -> Vec<Finding> {
    let mut findings = Vec::new();
    for file in files {
        let options = secret_scan_options_for_path(&file.path);
        for (line_no, content) in &file.added_lines {
            if let Some(secret) = dc_redact::find_secret_with_options(content, options) {
                findings.push(Finding {
                    gate: "secret_scan",
                    severity: Severity::Blocking,
                    // A vendor prefix and a length floor, or a literal in a
                    // credential's context — a named key, a URL's userinfo, an
                    // authorization header. That identifies the *shape* of a
                    // credential; it is
                    // not a proof that the token authenticates anything, and a
                    // fixture key, a rotated key and a live key are
                    // indistinguishable here. It blocks anyway — the cost of
                    // being wrong is one redaction, and the cost of being
                    // right and silent is a key in the history forever — but
                    // the report says which of the two kinds of certainty this
                    // is.
                    strength: Strength::Derived,
                    path: file.path.clone(),
                    line: *line_no,
                    // The finding names the shape and shows only the prefix.
                    // A report that quotes the key in full copies the secret
                    // into the evidence trail, the terminal, and the session
                    // log — which is the leak this gate exists to prevent.
                    evidence: secret.redacted,
                    message: format!(
                        "added line contains what looks like a {}; a credential in a commit is \
                         compromised even after it is deleted, because the object stays in history",
                        secret.name
                    ),
                });
            }
        }
    }
    findings
}

/// Builds the evidence text a non-secret finding may quote from an added line.
///
/// Every evidence field outside `scan_secrets` is built through here, so a
/// line carrying both a stub marker and a credential cannot leak the
/// credential through a gate that does not itself look for credentials — which
/// is exactly how `// TODO remove before merge sk-ant-…` once reached the
/// report verbatim while the secret gate beside it showed only `sk-ant-…`.
fn safe_evidence(line: &str) -> String {
    let trimmed = line.trim();
    match dc_redact::find_secret_with_mode(trimmed, dc_redact::RedactionMode::StrictEgress) {
        Some(secret) => format!("<contains a {}; quoted text withheld>", secret.name),
        None => truncate(trimmed, 120),
    }
}

/// A file's test coverage, as a set of covered line numbers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileCoverage {
    pub path: String,
    pub covered_lines: Vec<u32>,
}

/// What the coverage intersection found for one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverageGap {
    pub path: String,
    /// Added lines no test executed.
    pub uncovered_lines: Vec<u32>,
    pub added_lines: usize,
}

/// The result of intersecting a diff with coverage data.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CoverageReport {
    pub gaps: Vec<CoverageGap>,
    /// Files that changed but for which no coverage data was supplied at all.
    ///
    /// This list is the reason the whole report exists in this shape. A file
    /// with no coverage data and a file with full coverage both produce zero
    /// gaps, and reporting them the same way is how "diff coverage passed"
    /// comes to mean "coverage was never measured".
    pub unmeasured: Vec<String>,
    /// Files the intersection did not ask a coverage question about, because
    /// their extension is not one this gate knows how to measure.
    ///
    /// The third bucket exists for the same reason as the second. A skipped
    /// file used to leave no trace at all — not a gap, not unmeasured — so a
    /// diff that touched only files outside the allowlist produced an
    /// all-clear that was indistinguishable from one whose every line was
    /// executed. It is reported rather than blocking: "coverage is not a
    /// question about this file" is a real answer, and it is only a safe one
    /// while it is written down.
    pub skipped_by_type: Vec<String>,
    /// Diagnostic warnings collected while preparing coverage data (for
    /// example, unreadable or malformed `go.mod` files during Go module
    /// discovery).
    pub warnings: Vec<String>,
}

impl CoverageReport {
    /// Reports whether every added line was measured and executed.
    ///
    /// `skipped_by_type` is deliberately not part of this. A skipped file is
    /// not a failure of the change; it is a limit of the gate, and the report
    /// carries it so a reader can see which one they are looking at.
    pub fn is_clean(&self) -> bool {
        self.gaps.is_empty() && self.unmeasured.is_empty()
    }
}

/// Intersects added lines with covered lines.
///
/// Files whose extension marks them as non-executable — documentation, data,
/// configuration — are not asked the coverage question, because "coverage" is
/// not a question about a Markdown file. They are *recorded* in
/// `skipped_by_type` rather than dropped: a file that left the report with no
/// trace at all was reported exactly like one that was measured and clean.
pub fn intersect_coverage(files: &[FileDiff], coverage: &[FileCoverage]) -> CoverageReport {
    intersect_coverage_strict(files, coverage, false)
}

/// Like [`intersect_coverage`], but when `strict` is `true`, every changed
/// executable file absent from `coverage` is emitted both in `unmeasured` and
/// as a [`CoverageGap`] with all added lines marked uncovered.
pub fn intersect_coverage_strict(
    files: &[FileDiff],
    coverage: &[FileCoverage],
    strict: bool,
) -> CoverageReport {
    let mut report = CoverageReport::default();
    for file in files {
        if file.status == crate::ChangeStatus::Deleted {
            continue;
        }
        let added = file.added_line_numbers();
        if added.is_empty() {
            continue;
        }
        if !is_executable_source(&file.path) {
            report.skipped_by_type.push(file.path.clone());
            continue;
        }
        let Some(entry) = coverage.iter().find(|c| c.path == file.path) else {
            report.unmeasured.push(file.path.clone());
            if strict {
                let added_lines = added.len();
                report.gaps.push(CoverageGap {
                    path: file.path.clone(),
                    uncovered_lines: added,
                    added_lines,
                });
            }
            continue;
        };
        // Binary search rather than a linear scan of every covered line for
        // every added line: `finish` in the coverage parser hands back sorted,
        // deduplicated lines, and the quadratic version turned a large profile
        // into a second source of the wall-clock blowup the parser's bounds
        // now prevent. A caller that built a FileCoverage by hand may not have
        // sorted it, so that is checked rather than assumed — a wrong answer
        // from a binary search over unsorted data would be a silently missed
        // coverage gap.
        let sorted: std::borrow::Cow<'_, [u32]> = if entry.covered_lines.is_sorted() {
            std::borrow::Cow::Borrowed(&entry.covered_lines)
        } else {
            let mut owned = entry.covered_lines.clone();
            owned.sort_unstable();
            std::borrow::Cow::Owned(owned)
        };
        let uncovered: Vec<u32> = added
            .iter()
            .copied()
            .filter(|line| sorted.binary_search(line).is_err())
            .collect();
        if !uncovered.is_empty() {
            report.gaps.push(CoverageGap {
                path: file.path.clone(),
                uncovered_lines: uncovered,
                added_lines: added.len(),
            });
        }
    }
    report.unmeasured.sort();
    report.skipped_by_type.sort();
    report.gaps.sort_by(|a, b| a.path.cmp(&b.path));
    report
}

/// Extensions whose files execute, and therefore can be covered.
///
/// The list is an allowlist and it is kept long on purpose. Every extension
/// missing from it used to be dropped from the report entirely, so a diff
/// adding `rm -rf "$TARGET"` to a `.sh` file, or an ES module to a `.mjs` one,
/// passed the coverage gate without being counted — while the identical
/// CommonJS `.js` file was measured. Shell, Kotlin, Swift, PHP and C# were in
/// the same hole. Nothing here is measured by every ecosystem's tooling, and a
/// file with no coverage data lands in `unmeasured`, which is the honest
/// answer: it executed, and nobody showed evidence that it ran.
pub const CODE_SOURCE_EXTENSIONS: &[&str] = &[
    ".go", ".rs", ".py", ".pyi", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".mts", ".cts",
    ".java", ".kt", ".kts", ".scala", ".swift", ".rb", ".php", ".cs", ".c", ".cc", ".cpp", ".h",
    ".hpp", ".sh", ".bash", ".zsh", ".ps1", ".pl", ".lua",
];

/// Shared allowlist of executable/source and Python `.pth` hook extensions
/// that must fail closed when git marks a diff section as binary. Kept in
/// lockstep with Go's `codeOrPthExtensions` in `devcouncil/verify/range.go`
/// and pinned by `protocols/code-extensions/v1.json`.
pub const BINARY_CODE_OR_PTH_EXTENSIONS: &[&str] = &[
    ".go", ".rs", ".py", ".pyi", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".mts", ".cts",
    ".java", ".kt", ".kts", ".scala", ".swift", ".rb", ".php", ".cs", ".c", ".cc", ".cpp", ".h",
    ".hpp", ".sh", ".bash", ".zsh", ".ps1", ".pl", ".lua", ".pth",
];

fn has_ascii_ext(path: &str, ext: &str) -> bool {
    path.len() >= ext.len()
        && path.is_char_boundary(path.len() - ext.len())
        && path[path.len() - ext.len()..].eq_ignore_ascii_case(ext)
}

pub fn is_code_source(path: &str) -> bool {
    CODE_SOURCE_EXTENSIONS
        .iter()
        .any(|ext| has_ascii_ext(path, ext))
}

pub fn is_code_or_pth(path: &str) -> bool {
    BINARY_CODE_OR_PTH_EXTENSIONS
        .iter()
        .any(|ext| has_ascii_ext(path, ext))
}

fn is_executable_source(path: &str) -> bool {
    // A test file's own lines are not the thing coverage is asking about.
    if dc_glob::is_test_path(path) {
        return false;
    }
    is_code_source(path)
}

fn truncate(text: &str, n: usize) -> String {
    if text.chars().count() <= n {
        return text.to_string();
    }
    let cut: String = text.chars().take(n).collect();
    format!("{cut}…")
}

#[cfg(test)]
mod test_path_conformance {
    use super::is_executable_source;

    /// A test file's own lines are not what coverage asks about, and "is a test
    /// file" is the shared rule: a row of the fixture that executes is
    /// measurable exactly when the fixture says it is not a test.
    #[test]
    fn executable_test_files_are_exempt_exactly_as_the_shared_fixture_says() {
        let rows =
            dc_glob::parse_test_path_rows(include_str!("../../../protocols/test-paths/v1.json"))
                .expect("fixture");
        let mut checked = 0;
        let mut wrong = Vec::new();
        for (path, is_test) in rows {
            // The fixture's rows without an executable extension say nothing
            // about this predicate.
            let probe = if path.contains('.') {
                path.clone()
            } else {
                continue;
            };
            let executable = [
                ".go", ".py", ".ts", ".js", ".rb", ".java", ".rs", ".cs", ".scala",
            ]
            .iter()
            .any(|ext| probe.ends_with(ext));
            if !executable {
                continue;
            }
            checked += 1;
            if is_executable_source(&probe) == is_test {
                wrong.push(format!("{probe} (test={is_test})"));
            }
        }
        assert!(checked >= 15, "only {checked} rows reached the predicate");
        assert!(wrong.is_empty(), "{wrong:?}");
    }

    #[test]
    fn code_or_pth_extensions_match_shared_fixture() {
        let doc: serde_json::Value =
            serde_json::from_str(include_str!("../../../protocols/code-extensions/v1.json"))
                .expect("code-extensions fixture");
        let fixture_exts: Vec<&str> = doc["extensions"]
            .as_array()
            .expect("extensions array")
            .iter()
            .map(|v| v.as_str().expect("extension string"))
            .collect();
        assert_eq!(
            super::BINARY_CODE_OR_PTH_EXTENSIONS,
            fixture_exts.as_slice(),
            "Rust BINARY_CODE_OR_PTH_EXTENSIONS diverged from protocols/code-extensions/v1.json"
        );
        let rows = doc["rows"].as_array().expect("rows array");
        assert!(rows.len() >= 30, "expected at least 30 rows");
        let mut wrong = Vec::new();
        for row in rows {
            let path = row["path"].as_str().expect("row path");
            let want = row["code_or_pth"].as_bool().expect("row code_or_pth");
            let got = super::is_code_or_pth(path);
            if got != want {
                wrong.push(format!("{path}: got={got}, want={want}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:?}");
    }
}

#[cfg(test)]
mod same_line_allow_stub_tests {
    use super::{GATE_STUB_ALLOWED, Severity, detect_stubs_with};
    use crate::{ChangeStatus, FileDiff};

    fn diff_of(path: &str, lines: &[(u32, &str)]) -> FileDiff {
        FileDiff {
            path: path.to_string(),
            old_path: None,
            status: ChangeStatus::Added,
            added_lines: lines.iter().map(|(n, s)| (*n, (*s).to_string())).collect(),
            removed_lines: Vec::new(),
        }
    }

    #[test]
    fn kotlin_todo_with_allow_stub_string_is_blocking_stub() {
        let cases = [
            "fun work(): Unit = TODO(\"allow-stub\")",
            "fun work(): Unit = TODO(\"allow-stub: fake reason\")",
            "fun work(): Unit = TODO(\"// allow-stub: fake reason\")",
        ];
        for line in cases {
            let findings = detect_stubs_with(&[diff_of("src/Worker.kt", &[(1, line)])], &|_| None);
            assert_eq!(
                findings.len(),
                1,
                "expected 1 blocking finding for {line:?}, got {findings:?}"
            );
            assert_eq!(findings[0].gate, "stub_detection", "{line:?}: {findings:?}");
            assert_eq!(
                findings[0].severity,
                Severity::Blocking,
                "{line:?}: {findings:?}"
            );
        }
    }

    #[test]
    fn ruby_same_line_placeholder_with_allow_stub_is_not_skipped() {
        // Unreasoned trailing comment, non-prefix comment, and string literal must all block.
        for line in [
            "def work; raise NotImplementedError; end # allow-stub",
            "def work; raise NotImplementedError; end # note: allow-stub",
            "def work; raise NotImplementedError, 'allow-stub'; end",
            "def work; raise NotImplementedError, '# allow-stub: fake'; end",
        ] {
            let findings = detect_stubs_with(&[diff_of("lib/worker.rb", &[(1, line)])], &|_| None);
            assert_eq!(
                findings.len(),
                1,
                "expected 1 blocking finding for {line:?}, got {findings:?}"
            );
            assert_eq!(findings[0].gate, "stub_detection", "{line:?}: {findings:?}");
            assert_eq!(
                findings[0].severity,
                Severity::Blocking,
                "{line:?}: {findings:?}"
            );
        }

        // Valid trailing comment with a non-empty reason converts to stub_allowed.
        let allowed = detect_stubs_with(
            &[diff_of(
                "lib/worker.rb",
                &[(
                    1,
                    "def work; raise NotImplementedError; end # allow-stub: waiting on v2 API",
                )],
            )],
            &|_| None,
        );
        assert_eq!(allowed.len(), 1, "{allowed:?}");
        assert_eq!(allowed[0].gate, GATE_STUB_ALLOWED);
        assert_eq!(allowed[0].severity, Severity::Advisory);
        assert!(
            allowed[0].message.contains("waiting on v2 API"),
            "{}",
            allowed[0].message
        );
    }

    #[test]
    fn php_same_line_placeholder_with_allow_stub_is_not_skipped() {
        // Unreasoned trailing comment, non-prefix comment, and string literal must all block.
        for line in [
            "function work() { throw new \\RuntimeException('not implemented'); } // allow-stub",
            "function work() { throw new \\RuntimeException('not implemented'); } // note: allow-stub",
            "function work() { throw new \\RuntimeException('not implemented allow-stub'); }",
            "function work() { throw new \\RuntimeException('not implemented // allow-stub: fake'); }",
        ] {
            let findings = detect_stubs_with(&[diff_of("src/Worker.php", &[(1, line)])], &|_| None);
            assert_eq!(
                findings.len(),
                1,
                "expected 1 blocking finding for {line:?}, got {findings:?}"
            );
            assert_eq!(findings[0].gate, "stub_detection", "{line:?}: {findings:?}");
            assert_eq!(
                findings[0].severity,
                Severity::Blocking,
                "{line:?}: {findings:?}"
            );
        }

        // Valid trailing comment with a non-empty reason converts to stub_allowed.
        for line in [
            "function work() { throw new \\RuntimeException('not implemented'); } // allow-stub: tracked in TASK-12",
            "function work() { throw new \\RuntimeException('not implemented'); } /* allow-stub: tracked in TASK-12 */",
        ] {
            let allowed = detect_stubs_with(&[diff_of("src/Worker.php", &[(1, line)])], &|_| None);
            assert_eq!(allowed.len(), 1, "{line:?}: {allowed:?}");
            assert_eq!(allowed[0].gate, GATE_STUB_ALLOWED, "{line:?}: {allowed:?}");
            assert_eq!(
                allowed[0].severity,
                Severity::Advisory,
                "{line:?}: {allowed:?}"
            );
            assert!(
                allowed[0].message.contains("tracked in TASK-12"),
                "{}",
                allowed[0].message
            );
        }
    }

    #[test]
    fn quoted_comment_openers_do_not_split_code_before_real_trailing_allow_stub() {
        let findings = detect_stubs_with(
            &[diff_of(
                "src/Worker.kt",
                &[(
                    1,
                    "fun work(): Unit { val u = \"https://example.com/#frag\"; TODO(\"later\") } // allow-stub: waiting on endpoint",
                )],
            )],
            &|_| None,
        );
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].gate, GATE_STUB_ALLOWED);
        assert_eq!(findings[0].severity, Severity::Advisory);
        assert!(
            findings[0].message.contains("waiting on endpoint"),
            "{}",
            findings[0].message
        );

        let string_only = detect_stubs_with(
            &[diff_of(
                "src/Worker.kt",
                &[(
                    1,
                    "fun work(): Unit { val s = \"// allow-stub: fake\"; TODO(\"later\") }",
                )],
            )],
            &|_| None,
        );
        assert_eq!(string_only.len(), 1, "{string_only:?}");
        assert_eq!(string_only[0].gate, "stub_detection");
        assert_eq!(string_only[0].severity, Severity::Blocking);
    }

    #[test]
    fn standalone_allow_stub_comment_above_stub_function_still_works() {
        let findings = detect_stubs_with(
            &[diff_of(
                "src/Worker.php",
                &[
                    (1, "// allow-stub: deferred to next sprint"),
                    (2, "function work() {"),
                    (3, "    throw new \\RuntimeException('not implemented');"),
                    (4, "}"),
                ],
            )],
            &|_| None,
        );
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].gate, GATE_STUB_ALLOWED);
        assert_eq!(findings[0].severity, Severity::Advisory);
        assert_eq!(findings[0].line, 3);
        assert!(
            findings[0].message.contains("deferred to next sprint"),
            "{}",
            findings[0].message
        );
    }

    #[test]
    fn skipped_and_assert_free_tests_are_blocking_and_excluded_from_allow_stub() {
        let src = "\
// allow-stub: intentional skip
#[test]
#[ignore]
fn skipped_case() {
    assert_eq!(1 + 1, 2);
}

// allow-stub: intentional hollow test
#[test]
fn hollow_case() {
    let total = 1 + 1;
    let _ = total;
}
";
        let lines: Vec<(u32, &str)> = src
            .lines()
            .enumerate()
            .map(|(i, l)| ((i + 1) as u32, l))
            .collect();
        let findings = detect_stubs_with(&[diff_of("src/t_test.rs", &lines)], &|_| {
            Some(src.to_string())
        });

        let skipped: Vec<_> = findings
            .iter()
            .filter(|f| f.gate == crate::stub_ast::GATE_SKIPPED_TEST)
            .collect();
        assert_eq!(skipped.len(), 1, "{findings:?}");
        assert_eq!(skipped[0].severity, Severity::Blocking);

        let hollow: Vec<_> = findings
            .iter()
            .filter(|f| f.gate == crate::stub_ast::GATE_ASSERT_FREE_TEST)
            .collect();
        assert_eq!(hollow.len(), 1, "{findings:?}");
        assert_eq!(hollow[0].severity, Severity::Blocking);
    }
}
