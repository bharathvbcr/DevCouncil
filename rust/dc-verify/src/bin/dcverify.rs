//! `dcverify` — the analysis plane's verifier, over a JSON-on-stdio boundary.
//!
//! Same contract as `dcstore`, for the same reason: the Go execution plane
//! crosses to Rust by process rather than by cgo, so `CGO_ENABLED=0`, simple
//! cross-compilation, and the single static binary all survive.
//!
//! It reads a unified diff on stdin and prints one JSON object on stdout.
//! Crucially, a diff it cannot parse is exit 2 with an error, never an empty
//! result: an empty finding list means "these gates ran and found nothing", and
//! a caller cannot be allowed to read "could not run" as that.

use std::path::Path;
use std::process::ExitCode;

use dc_proc::cli::{collect_args, version_object, wants_version};
use dc_verify::bounded::{MAX_CHECK_BYTES, decode_lossy, read_bounded};
use dc_verify::rigor::{
    Finding, Severity, Strength, detect_lean_tcb_report_with_root, detect_runner_hijack_with,
    detect_stubs_report, intersect_coverage_strict, scan_secrets,
};
use dc_verify::wire_gen::{
    BinaryScanDegradedEntry, COMPONENT_ID, CheckResponse, ErrorResponse, HealthResponse, IDENTITY,
    SCHEMA_VERSION, WireCoverageGap, WireFileSubstance, WireFinding, WireSubstance,
};
use dc_verify::{classify_scope, parse_unified};

#[path = "../evidence_cli.rs"]
mod evidence_cli;

/// Replaces the default panic hook, which prints the panic message.
///
/// A message can carry data from the diff: a string-slicing panic prints up to
/// 256 bytes of the string it sliced, and the Go host copies this process's
/// stderr into its errors. So the hook prints where the panic happened and
/// nothing it carried. Writing is best effort: a closed stderr must not turn a
/// panic into a second one.
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        use std::io::Write as _;
        let place = match info.location() {
            Some(at) => format!("{}:{}", at.file(), at.line()),
            None => "an unknown location".to_string(),
        };
        let _ = writeln!(std::io::stderr(), "dcverify panicked at {place}");
    }));
}

/// Debug builds only: panics with the value of `DCVERIFY_TEST_PANIC_WITH` in
/// the message, so a test can plant a secret in a panic and look for it on
/// stderr. Compiled out of release builds, which have no such surface.
#[cfg(debug_assertions)]
fn test_panic() {
    if let Ok(planted) = std::env::var("DCVERIFY_TEST_PANIC_WITH") {
        panic!("planted payload: {planted}");
    }
}

#[cfg(not(debug_assertions))]
fn test_panic() {}

fn serialize_error(message: &str) -> String {
    serde_json::to_string(&ErrorResponse {
        ok: false,
        error: message.to_string(),
    })
    .unwrap_or_else(|_| r#"{"ok":false,"error":"failed to serialize error response"}"#.to_string())
}

fn main() -> ExitCode {
    install_panic_hook();
    test_panic();
    let args = match collect_args() {
        Ok(args) => args,
        Err(message) => {
            let json = serialize_error(&message);
            dc_proc::respond!("{json}");
            return ExitCode::from(2);
        }
    };
    if args.first().is_some_and(|arg| arg == "serve") {
        if args.len() > 1 {
            let json = serialize_error("serve takes no arguments");
            dc_proc::respond!("{json}");
            return ExitCode::from(2);
        }
        return match serve_stdio() {
            Ok(()) => ExitCode::SUCCESS,
            Err(message) => {
                let json = serialize_error(&message);
                dc_proc::respond!("{json}");
                ExitCode::from(2)
            }
        };
    }
    match run(&args) {
        Ok(json) => {
            dc_proc::respond!("{json}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            let json = serialize_error(&message);
            dc_proc::respond!("{json}");
            ExitCode::from(2)
        }
    }
}

const KNOWN_FLAGS: &[&str] = &["planned", "coverage", "root", "strict-coverage"];

fn run(args: &[String]) -> Result<String, String> {
    if wants_version(args) {
        let schema_version = SCHEMA_VERSION.to_string();
        return Ok(version_object(
            COMPONENT_ID,
            IDENTITY,
            env!("CARGO_PKG_VERSION"),
            &[("schema_version", &schema_version)],
        ));
    }
    if args.first().is_some_and(|arg| arg == "evidence-check") {
        return evidence_cli::run(&args[1..]);
    }
    let mut planned: Vec<String> = Vec::new();
    let mut coverage_path: Option<String> = None;
    let mut strict_coverage = false;
    let mut root: Option<String> = None;
    let mut positional: Vec<&str> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if let Some(name) = arg.strip_prefix("--") {
            if !KNOWN_FLAGS.contains(&name) {
                return Err(format!(
                    "unknown flag --{name} (known: {})",
                    KNOWN_FLAGS.join(", ")
                ));
            }
            if name == "strict-coverage" {
                strict_coverage = true;
                i += 1;
                continue;
            }
            let value = args
                .get(i + 1)
                .ok_or_else(|| format!("flag --{name} needs a value"))?;
            // Planned paths arrive newline-separated so a path containing a
            // comma or a space survives the boundary intact.
            if name == "coverage" {
                coverage_path = Some(value.clone());
            } else if name == "root" {
                // Absolute LCOV paths reduce against this; without it the
                // working directory is used, which a host driving the binary
                // from elsewhere cannot rely on.
                root = Some(value.clone());
            } else {
                planned = value
                    .lines()
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(str::to_string)
                    .collect();
            }
            i += 2;
        } else {
            positional.push(arg);
            i += 1;
        }
    }

    match positional.first().copied() {
        Some("health") => serde_json::to_string(&HealthResponse {
            ok: true,
            id: COMPONENT_ID.to_string(),
            component: IDENTITY.to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            verifier: IDENTITY.to_string(),
            schema_version: SCHEMA_VERSION,
            evidence_schema_versions: vec![dc_evidence::SCHEMA_VERSION],
        })
        .map_err(|e| format!("serializing health response: {e}")),
        Some("check") | None => check(
            &planned,
            coverage_path.as_deref(),
            strict_coverage,
            root.as_deref().map(std::path::Path::new),
        ),
        Some(other) => Err(format!(
            "unknown command {other:?} (check, health, serve, evidence-check, --version, -V, -v, version)"
        )),
    }
}

fn check(
    planned: &[String],
    coverage_path: Option<&str>,
    strict_coverage: bool,
    root: Option<&std::path::Path>,
) -> Result<String, String> {
    let raw = read_bounded(std::io::stdin(), "the diff")?;
    check_bytes(&raw, planned, coverage_path, strict_coverage, root)
}

fn check_bytes(
    raw: &[u8],
    planned: &[String],
    coverage_path: Option<&str>,
    strict_coverage: bool,
    root: Option<&std::path::Path>,
) -> Result<String, String> {
    // Read as bytes and decode lossily, rather than requiring UTF-8.
    //
    // `read_to_string` refuses a stream that is not valid UTF-8, and git will
    // hand this one raw bytes whenever a changed file is text by git's rule —
    // no NUL in the first 8000 bytes — but not Unicode, which is every latin-1
    // source file and every file carrying one stray byte. The refusal
    // propagated as "the rigor gates did not run", the caller recorded that as
    // a degradation, and a degradation produces no blocking finding: the
    // secret scanner, the stub detector and the coverage gate were all skipped
    // for the whole change while the report still said passed.
    //
    // That made a single byte a way to switch the credential scanner off, which
    // is the opposite of what a scanner is for. Decoding lossily keeps the
    // check running. Nothing it looks for is lost in the substitution: the
    // secrets it matches are ASCII, and U+FFFD replaces the offending bytes
    // in place without adding or removing a line, so both the patterns and the
    // line numbers survive.
    //
    // The read stops at MAX_CHECK_BYTES (32 MiB, the host's git diff cap).
    // One byte over is `exceeds N bytes` and is not parsed. Valid UTF-8 is
    // borrowed; only a lossy decode allocates a second copy.
    if raw.len() > MAX_CHECK_BYTES {
        return Err(format!("the diff exceeds {MAX_CHECK_BYTES} bytes"));
    }
    let diff = decode_lossy(raw);

    let files = parse_unified(&diff).map_err(|e| {
        format!(
            // Never the line: it is diff content, and a diff can hold a
            // credential. The number and the reason are what is actionable.
            "the diff could not be parsed at line {}: {}",
            e.line_number, e.reason
        )
    })?;

    let scope = classify_scope(&files, planned);
    let mut findings = scan_secrets(&files);
    // Why each changed source was not available, which the closure cannot say
    // through `Option`: a modified source is read from disk here, and `None`
    // alone would leave a file the tree never saw looking like one with nothing
    // to check. One list and one loop below route every cause the same way.
    let misses = std::cell::RefCell::new(Vec::<(String, dc_verify::stub_ast::Unparsed)>::new());
    let mut stubs = detect_stubs_report(&files, &|file| match read_post_image(root, &file.path) {
        Ok(text) => Some(text),
        Err(why) => {
            // A deleted file has no source to read, a file with no added lines
            // has nothing the tree could have found in it, and a path that is
            // not in a language the tree parses never had one: none of them is
            // a degradation. (A deletion is asked for here all the same, by the
            // library's own post-image step.)
            if file.status != dc_verify::ChangeStatus::Deleted
                && !file.added_lines.is_empty()
                && dc_verify::stub_ast::Lang::for_path(&file.path).is_some()
            {
                misses.borrow_mut().push((file.path.clone(), why));
            }
            None
        }
    });
    for (path, why) in misses.into_inner() {
        if !stubs.unparsed.iter().any(|u| u.path == path) {
            stubs.unparsed.push(dc_verify::rigor::UnparsedFile {
                path,
                reason: why.as_str(),
            });
        }
    }
    findings.extend(stubs.findings);
    findings.extend(detect_runner_hijack_with(&files, &|file| {
        read_post_image(root, &file.path).ok()
    }));
    let lean_tcb = detect_lean_tcb_report_with_root(
        &files,
        &|file| read_post_image(root, &file.path).ok(),
        root,
    );
    findings.extend(lean_tcb.findings);
    let mut lean_checked_files = lean_tcb.checked_files;
    // A binary marker with no hunk carries none of the file's bytes. A text
    // hunk elsewhere in the same diff does not make that path scanned.
    let mut stub_degraded: Vec<String> = stubs
        .unparsed
        .iter()
        .map(|u| format!("{}: {}", u.path, u.reason))
        .collect();
    let mut binary_degraded: Vec<BinaryScanDegradedEntry> = Vec::new();
    scan_binary_paths(
        &diff,
        &files,
        root,
        &mut findings,
        &mut stub_degraded,
        &mut binary_degraded,
        &mut lean_checked_files,
    );

    // Coverage measurements, when the caller supplied them. A missing file is
    // fatal rather than silently treated as "no coverage": a caller that asked
    // for coverage and got "everything unmeasured" because of a typo'd path
    // would read the same report as one whose tests genuinely ran nothing.
    //
    // Read as bytes under MAX_CHECK_BYTES and decoded lossily. A non-UTF-8
    // `SF:` path must not drop findings already computed; the path that no
    // longer matches lands in coverage_unmeasured. Past the cap is an error,
    // and that error is named before the file is parsed — a parse error would
    // quote the body.
    let parsed_coverage = match coverage_path {
        None => dc_verify::coverage::ParsedCoverage::default(),
        Some(path) => {
            let raw = read_capped_file(path)?;
            let text = decode_lossy(&raw);
            dc_verify::coverage::parse_with_root_report(&text, root)
                .map_err(|e| format!("parsing the coverage file {path}: {e}"))?
        }
    };
    let mut coverage = intersect_coverage_strict(
        &files,
        &parsed_coverage.files,
        strict_coverage && coverage_path.is_some(),
    );
    coverage.warnings = parsed_coverage.warnings;
    // Unconditional, and never skipped: the measurement needs nothing but the
    // diff every other gate already read, so there is no state in which it
    // could not run and therefore no `substance_skipped_reason` to invent.
    let substance = dc_verify::substance::measure(&files);

    let response = CheckResponse {
        ok: true,
        schema_version: SCHEMA_VERSION,
        // Changed paths, not diff entries: a rename is two, and scope
        // classification judged both.
        files: dc_verify::changed_paths(&files).count(),
        // The skipped- and assert-free-test checks run only on parsed files;
        // the host names them as applied only when this is above zero.
        stub_ast_parsed_files: stubs.parsed_files,
        runner_hijack_checked: true,
        lean_tcb_checked: lean_checked_files > 0,
        in_scope: scope.in_scope,
        orphans: scope.orphans,
        untouched_planned: scope.untouched_planned,
        findings: to_wire_findings(&findings),
        coverage_unmeasured: coverage.unmeasured,
        coverage_gaps: to_wire_coverage_gaps(&coverage.gaps),
        // Reported even though nothing blocks on it. A file the gate did not
        // ask about used to leave the reply with no trace, which reads exactly
        // like a file that was measured and clean.
        coverage_skipped_by_type: coverage.skipped_by_type,
        coverage_warnings: coverage.warnings,
        substance: to_wire_substance(&substance),
        // Files the tree could not analyse, which took the weaker substring
        // checks.
        stub_ast_degraded: stub_degraded,
        // Binary files the secret scan could not read from the working tree.
        binary_scan_degraded: binary_degraded,
    };
    serde_json::to_string(&response).map_err(|e| format!("serializing check response: {e}"))
}

/// Coverage file, bounded by [`MAX_CHECK_BYTES`]. The length of a regular
/// file is taken from symlink metadata before any read, so a sparse file past
/// the cap is not allocated. A symlink is refused and not opened: following
/// one would report the target's measurements as if they were this path.
/// A character device or fifo has no trustworthy length, so the bounded read
/// is the cap.
fn read_capped_file(path: &str) -> Result<Vec<u8>, String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("reading the coverage file {path}: {e}"))?;
    if meta.file_type().is_symlink() {
        return Err(format!("refusing to follow a symlink: {path}"));
    }
    let kind = meta.file_type();
    if kind.is_file() {
        if meta.len() > MAX_CHECK_BYTES as u64 {
            return Err(format!("the coverage file exceeds {MAX_CHECK_BYTES} bytes"));
        }
    } else if !unbounded_device(&kind) {
        return Err(format!("the coverage file {path} is not a regular file"));
    }
    let file =
        std::fs::File::open(path).map_err(|e| format!("reading the coverage file {path}: {e}"))?;
    let again = std::fs::symlink_metadata(path)
        .map_err(|e| format!("reading the coverage file {path}: {e}"))?;
    if again.file_type().is_symlink() {
        return Err(format!("refusing to follow a symlink: {path}"));
    }
    read_bounded(file, "the coverage file")
}

/// A character device or fifo has no trustworthy length, so the bounded read
/// is the cap. Other targets have no such files in this check.
fn unbounded_device(kind: &std::fs::FileType) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        kind.is_char_device() || kind.is_fifo()
    }
    #[cfg(not(unix))]
    {
        let _ = kind;
        false
    }
}

/// Non-deleted paths whose diff section is a binary marker and no hunk.
///
/// Their bytes are not in the diff. Read the working-tree file under the
/// same cap, without following a symlink, and scan it whether or not the path
/// is in scope. A path that cannot be read degrades the verdict instead of
/// scanning clean. A path the diff deletes has no working-tree file, so there
/// is nothing to read and it is not asked for.
///
/// A file in a language the stub checks parse is also stub-, runner-hijack-,
/// and Lean-TCB-scanned from the bytes just read. git marks a source file
/// binary when it holds a NUL byte or when `.gitattributes` says `-diff`, and
/// then prints no hunk, so the diff-fed scans would otherwise never see it.
/// The file's lines are all treated as added: the diff does not say which
/// changed. A file the tree could not analyse, or too large for it, is
/// reported degraded like any other.
#[allow(clippy::too_many_arguments)]
fn scan_binary_paths(
    diff: &str,
    files: &[dc_verify::FileDiff],
    root: Option<&std::path::Path>,
    findings: &mut Vec<Finding>,
    stub_degraded: &mut Vec<String>,
    binary_degraded: &mut Vec<BinaryScanDegradedEntry>,
    lean_checked_files: &mut usize,
) {
    for section in binary_sections_without_hunks(diff) {
        // The diff parser makes one entry per `diff --git` line, in order, and
        // has already named the file (rename and copy lines included), so the
        // path comes from there and not from re-reading the header.
        let Some(parsed) = files.get(section) else {
            binary_degraded.push(BinaryScanDegradedEntry {
                path: "a binary section".to_string(),
                reason: "the diff parser did not name it".to_string(),
            });
            continue;
        };
        // Keep the diff's own spelling for the open and on findings: on Unix
        // `assets\blob.bin` is a different file from `assets/blob.bin`, and
        // normalizing before the open scanned the slash file and reported it
        // clean.
        let spelled = &parsed.path;
        if !parsed.added_lines.is_empty() {
            continue;
        }
        match read_binary_post_image(root, spelled) {
            Ok(text) => {
                if dc_verify::rigor::is_code_or_pth(spelled) {
                    binary_degraded.push(BinaryScanDegradedEntry {
                        path: spelled.clone(),
                        reason: "binary-marked code or .pth file requires manual review"
                            .to_string(),
                    });
                }
                scan_binary_text(
                    root,
                    spelled,
                    &text,
                    findings,
                    stub_degraded,
                    lean_checked_files,
                );
            }
            Err(reason) => binary_degraded.push(BinaryScanDegradedEntry {
                path: spelled.clone(),
                reason,
            }),
        }
    }
}

/// Secret-scans, and for a source or `.pth` file stub- and hijack-scans, the bytes of one binary-marked path.
fn scan_binary_text(
    root: Option<&Path>,
    path: &str,
    text: &str,
    findings: &mut Vec<Finding>,
    degraded: &mut Vec<String>,
    lean_checked_files: &mut usize,
) {
    let secret_options = dc_verify::rigor::secret_scan_options_for_path(path);
    let mut line_no = 0u32;
    for line in text.split_inclusive('\n') {
        line_no = line_no.saturating_add(1);
        let line = line.trim_end_matches(['\n', '\r']);
        if let Some(secret) = dc_redact::find_secret_with_options(line, secret_options) {
            findings.push(Finding {
                gate: "secret_scan",
                severity: Severity::Blocking,
                strength: Strength::Derived,
                path: path.to_string(),
                line: line_no.max(1),
                evidence: secret.redacted,
                message: format!(
                    "added line contains what looks like a {}; a credential in a commit is \
                     compromised even after it is deleted, because the object stays in history",
                    secret.name
                ),
            });
        }
    }
    let is_lean = path.ends_with(".lean");
    if !dc_verify::rigor::is_code_or_pth(path) && !is_lean {
        return;
    }
    if text.len() > dc_verify::stub_ast::MAX_SOURCE_BYTES {
        degraded.push(format!(
            "{path}: {}",
            dc_verify::stub_ast::Unparsed::TooLarge.as_str()
        ));
        return;
    }
    let whole = dc_verify::FileDiff {
        path: path.to_string(),
        old_path: None,
        status: dc_verify::ChangeStatus::Added,
        added_lines: text
            .lines()
            .enumerate()
            .map(|(i, line)| (u32::try_from(i + 1).unwrap_or(u32::MAX), line.to_string()))
            .collect(),
        removed_lines: Vec::new(),
    };
    if is_lean {
        let lean_rep =
            detect_lean_tcb_report_with_root(std::slice::from_ref(&whole), &|_| None, root);
        *lean_checked_files += lean_rep.checked_files;
        findings.extend(lean_rep.findings);
        return;
    }
    let report = detect_stubs_report(std::slice::from_ref(&whole), &|_| None);
    findings.extend(report.findings);
    findings.extend(detect_runner_hijack_with(
        std::slice::from_ref(&whole),
        &|_| None,
    ));
    degraded.extend(
        report
            .unparsed
            .iter()
            .map(|u| format!("{}: {}", u.path, u.reason)),
    );
}

/// Indexes, among a diff's `diff --git` sections, of those that hold a binary
/// marker and no hunk and do not delete the file.
fn binary_sections_without_hunks(diff: &str) -> Vec<usize> {
    let mut out = Vec::new();
    let mut index: Option<usize> = None;
    let mut saw_hunk = false;
    let mut saw_binary = false;
    let mut saw_deleted = false;
    let flush = |index: Option<usize>,
                 saw_hunk: bool,
                 saw_binary: bool,
                 saw_deleted: bool,
                 out: &mut Vec<usize>| {
        if let Some(i) = index
            && saw_binary
            && !saw_hunk
            && !saw_deleted
        {
            out.push(i);
        }
    };
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            flush(index, saw_hunk, saw_binary, saw_deleted, &mut out);
            index = Some(index.map_or(0, |i| i + 1));
            saw_hunk = false;
            saw_binary = false;
            saw_deleted = false;
            continue;
        }
        if index.is_none() {
            continue;
        }
        if line.starts_with("@@") {
            saw_hunk = true;
        }
        // Before the binary marker only: a `GIT binary patch` body is base85
        // and cannot spell these words, but the order is what makes it certain.
        if !saw_binary && line.starts_with("deleted file mode") {
            saw_deleted = true;
        }
        if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
            saw_binary = true;
            if line.ends_with(" and /dev/null differ") {
                saw_deleted = true;
            }
        }
    }
    flush(index, saw_hunk, saw_binary, saw_deleted, &mut out);
    out
}

/// Metadata of `rel` under `root`, reached without following a symlink at any
/// component: every prefix is `lstat`ed, a symlink anywhere on the way is
/// refused, and every parent must be a directory. Checking only the last
/// component let `d -> /elsewhere` carry a read of `d/f` out of the repository.
///
/// `root` itself is the caller's choice and is not examined. Only a relative
/// path of plain names (and `.`) is accepted.
///
/// This narrows the window, it does not close it: the open that follows is by
/// path, and a descriptor-relative walk (`openat` with `O_NOFOLLOW` per
/// component) needs a dependency this crate does not carry. Callers repeat the
/// walk after reading, so a path swapped for a link during the read is refused
/// rather than believed.
fn lstat_within(
    root: &std::path::Path,
    rel: &std::path::Path,
) -> Result<(std::path::PathBuf, std::fs::Metadata), LstatError> {
    use std::path::Component;
    let mut current = root.to_path_buf();
    let mut last: Option<std::fs::Metadata> = None;
    let mut components = rel.components().peekable();
    while let Some(component) = components.next() {
        match component {
            Component::CurDir => continue,
            Component::Normal(part) => current.push(part),
            _ => return Err(LstatError::Escapes),
        }
        let meta = std::fs::symlink_metadata(&current).map_err(LstatError::Io)?;
        if meta.file_type().is_symlink() {
            return Err(LstatError::Symlink);
        }
        if components.peek().is_some() && !meta.is_dir() {
            return Err(LstatError::ParentNotDirectory);
        }
        last = Some(meta);
    }
    last.map(|meta| (current, meta)).ok_or(LstatError::Escapes)
}

/// Why [`lstat_within`] refused a path. Typed so a caller can say which, and so
/// the messages the binary-path reader has always printed stay in one place.
#[derive(Debug)]
enum LstatError {
    /// The path is empty, absolute, or climbs out of the root.
    Escapes,
    /// A component is a symlink, which is never followed.
    Symlink,
    /// A component before the last is not a directory.
    ParentNotDirectory,
    /// The metadata read failed: the file is not there, or cannot be seen.
    Io(std::io::Error),
}

impl std::fmt::Display for LstatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LstatError::Escapes => f.write_str("path escapes the working tree"),
            LstatError::Symlink => f.write_str("refusing to follow a symlink"),
            LstatError::ParentNotDirectory => {
                f.write_str("a parent of the path is not a directory")
            }
            LstatError::Io(e) => write!(f, "cannot read: {e}"),
        }
    }
}

impl LstatError {
    /// The reason a changed source could not be read, for the report.
    fn unparsed(&self) -> dc_verify::stub_ast::Unparsed {
        use dc_verify::stub_ast::Unparsed;
        match self {
            LstatError::Escapes | LstatError::Symlink => Unparsed::OutsideRoot,
            LstatError::ParentNotDirectory => Unparsed::SourceMissing,
            LstatError::Io(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Unparsed::SourceMissing
            }
            LstatError::Io(_) => Unparsed::ReadError,
        }
    }
}

/// Working-tree bytes of a binary path, or why they could not be scanned.
///
/// A symlink, at the last component or any parent, is refused and not opened.
/// The read is bounded by [`MAX_CHECK_BYTES`] before the file is pulled in:
/// metadata length first, then `take`. The result is lossy-decoded so a NUL
/// does not hide a credential that sits in the same file.
fn read_binary_post_image(root: Option<&std::path::Path>, path: &str) -> Result<String, String> {
    use std::io::Read as _;
    let root = root.ok_or_else(|| "no working tree root".to_string())?;
    if path.is_empty() {
        return Err("path escapes the working tree".to_string());
    }
    let rel = std::path::Path::new(path);
    let (full, meta) = lstat_within(root, rel).map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("not a regular file".to_string());
    }
    if meta.len() > MAX_CHECK_BYTES as u64 {
        return Err(format!("exceeds {MAX_CHECK_BYTES} bytes"));
    }
    let mut bytes = Vec::new();
    let read = std::fs::File::open(&full)
        .map_err(|e| format!("cannot read: {e}"))?
        .take(MAX_CHECK_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read: {e}"))?;
    if read > MAX_CHECK_BYTES {
        return Err(format!("exceeds {MAX_CHECK_BYTES} bytes"));
    }
    // The walk above is the open we refused to follow a link through. Repeat it
    // before believing the bytes, in case a component was replaced with a link.
    let (_, again) = lstat_within(root, rel).map_err(|e| e.to_string())?;
    if !again.is_file() {
        return Err("refusing to follow a symlink".to_string());
    }
    Ok(decode_lossy(&bytes).into_owned())
}

/// Reads a changed file as it stands in the working tree under `root`, for
/// the AST stub checks.
///
/// An error sends the file to the substring checks and names why the tree never
/// saw it; it is never a clean answer. The path comes from a diff, so it is
/// refused unless it is relative, stays inside `root` and passes through no
/// symlink, and the read is bounded. `detect_stubs_with` then believes the
/// content only if the diff's added lines are where the diff says they are.
fn read_post_image(
    root: Option<&std::path::Path>,
    path: &str,
) -> Result<String, dc_verify::stub_ast::Unparsed> {
    use dc_verify::stub_ast::{MAX_SOURCE_BYTES, Unparsed};
    use std::io::Read as _;
    let root = root.ok_or(Unparsed::NoRoot)?;
    let (full, meta) = lstat_within(root, std::path::Path::new(path)).map_err(|e| e.unparsed())?;
    if !meta.is_file() {
        return Err(Unparsed::NotRegular);
    }
    if meta.len() > MAX_SOURCE_BYTES as u64 {
        return Err(Unparsed::TooLarge);
    }
    let mut bytes = Vec::new();
    std::fs::File::open(&full)
        .map_err(|_| Unparsed::ReadError)?
        .take(MAX_SOURCE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Unparsed::ReadError)?;
    if bytes.len() > MAX_SOURCE_BYTES {
        return Err(Unparsed::TooLarge);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Converts the substance measurement into its typed v2 wire representation.
///
/// `judged` is on the wire beside the counts rather than left for the caller to
/// re-derive from `added_lines`. The threshold that decides it is this crate's
/// to own — a second copy in the Go host would be a second policy, and the two
/// would answer differently the first time either moved.
///
/// No ratio: see `SubstanceReport`. The five class counts sum to `added_lines`,
/// which is what lets a reader check the arithmetic rather than trust it.
fn to_wire_substance(report: &dc_verify::substance::SubstanceReport) -> WireSubstance {
    WireSubstance {
        added_lines: report.added_lines,
        substantive_lines: report.substantive_lines,
        trivial: report.trivial,
        moved: report.moved,
        repeated: report.repeated,
        generated: report.generated,
        judged: report.judged(),
        low: report.is_low(),
        files: report
            .files
            .iter()
            .map(|f| WireFileSubstance {
                path: f.path.clone(),
                added_lines: f.added_lines,
                substantive_lines: f.substantive_lines,
            })
            .collect(),
    }
}

/// Converts findings into their typed v2 wire representation, carrying both
/// severity and evidence strength.
fn to_wire_findings(findings: &[Finding]) -> Vec<WireFinding> {
    findings
        .iter()
        .map(|f| WireFinding {
            gate: f.gate.to_string(),
            severity: match f.severity {
                Severity::Blocking => "blocking",
                Severity::Advisory => "advisory",
            }
            .to_string(),
            strength: f.strength.as_str().to_string(),
            path: f.path.clone(),
            line: f.line,
            evidence: f.evidence.clone(),
            message: f.message.clone(),
        })
        .collect()
}

fn to_wire_coverage_gaps(gaps: &[dc_verify::rigor::CoverageGap]) -> Vec<WireCoverageGap> {
    gaps.iter()
        .map(|g| WireCoverageGap {
            path: g.path.clone(),
            added_lines: g.added_lines,
            uncovered_lines: g.uncovered_lines.clone(),
        })
        .collect()
}

/// Maximum line size accepted by `dcverify serve`: `MAX_CHECK_BYTES` (32 MiB)
/// plus 2 MiB for JSON-RPC framing and escaped diff characters.
const MAX_SERVE_FRAME_BYTES: usize = MAX_CHECK_BYTES + (2 << 20);

/// Maximum concurrent `check` requests served simultaneously in `dcverify serve`.
const MAX_CONCURRENT_SERVE_CHECKS: usize = 8;

#[derive(serde::Deserialize)]
struct RpcRequest {
    #[serde(default)]
    jsonrpc: String,
    #[serde(default)]
    id: Option<serde_json::Value>,
    method: String,
    #[serde(default)]
    params: serde_json::Value,
}

#[derive(serde::Deserialize, Default)]
struct ServeCheckParams {
    #[serde(default)]
    diff: String,
    #[serde(default)]
    planned: Vec<String>,
    #[serde(default)]
    coverage_path: Option<String>,
    #[serde(default)]
    strict_coverage: bool,
    #[serde(default)]
    root: Option<String>,
}

struct InFlightSlot {
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

struct ConcurrencyGate {
    state: std::sync::Mutex<usize>,
    cv: std::sync::Condvar,
    limit: usize,
}

impl ConcurrencyGate {
    fn new(limit: usize) -> Self {
        Self {
            state: std::sync::Mutex::new(0),
            cv: std::sync::Condvar::new(),
            limit,
        }
    }

    fn acquire(&self) {
        let mut active = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while *active >= self.limit {
            active = self
                .cv
                .wait(active)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        *active += 1;
    }

    fn release(&self) {
        let mut active = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *active = active.saturating_sub(1);
        self.cv.notify_one();
    }
}

enum BoundedLine {
    Eof,
    Line(Vec<u8>),
    TooLarge,
}

fn read_bounded_line<R: std::io::BufRead>(
    reader: &mut R,
    limit: usize,
) -> std::io::Result<BoundedLine> {
    let mut out = Vec::new();
    let mut oversized = false;
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            if out.is_empty() && !oversized {
                return Ok(BoundedLine::Eof);
            }
            return Ok(if oversized {
                BoundedLine::TooLarge
            } else {
                BoundedLine::Line(out)
            });
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            if !oversized {
                if out.len().saturating_add(pos) > limit {
                    oversized = true;
                } else {
                    out.extend_from_slice(&buf[..pos]);
                }
            }
            reader.consume(pos + 1);
            return Ok(if oversized {
                BoundedLine::TooLarge
            } else {
                BoundedLine::Line(out)
            });
        }
        let n = buf.len();
        if !oversized {
            if out.len().saturating_add(n) > limit {
                oversized = true;
                out.clear();
            } else {
                out.extend_from_slice(buf);
            }
        }
        reader.consume(n);
    }
}

fn write_rpc_line<W: std::io::Write>(
    writer: &std::sync::Arc<std::sync::Mutex<W>>,
    value: &serde_json::Value,
) -> Result<(), String> {
    let mut encoded =
        serde_json::to_vec(value).map_err(|e| format!("serializing rpc response: {e}"))?;
    encoded.push(b'\n');
    let mut guard = writer
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard
        .write_all(&encoded)
        .map_err(|e| format!("writing rpc response: {e}"))?;
    guard
        .flush()
        .map_err(|e| format!("flushing rpc response: {e}"))
}

fn rpc_error_value(id: Option<serde_json::Value>, code: i32, message: &str) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id.unwrap_or(serde_json::Value::Null),
        "error": {
            "code": code,
            "message": message,
        }
    })
}

fn health_value() -> Result<serde_json::Value, String> {
    serde_json::to_value(HealthResponse {
        ok: true,
        id: COMPONENT_ID.to_string(),
        component: IDENTITY.to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        verifier: IDENTITY.to_string(),
        schema_version: SCHEMA_VERSION,
        evidence_schema_versions: vec![dc_evidence::SCHEMA_VERSION],
    })
    .map_err(|e| format!("serializing health response: {e}"))
}

fn serve_stdio() -> Result<(), String> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let _ = serve_streams(
        std::io::BufReader::new(stdin.lock()),
        std::io::BufWriter::new(stdout),
    )?;
    Ok(())
}

fn serve_streams<R, W>(mut reader: R, writer: W) -> Result<W, String>
where
    R: std::io::BufRead,
    W: std::io::Write + Send + 'static,
{
    let writer = std::sync::Arc::new(std::sync::Mutex::new(writer));
    let gate = std::sync::Arc::new(ConcurrencyGate::new(MAX_CONCURRENT_SERVE_CHECKS));
    let inflight: std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<String, InFlightSlot>>,
    > = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut handles: Vec<std::thread::JoinHandle<()>> = Vec::new();

    loop {
        handles.retain(|h| !h.is_finished());
        let line = match read_bounded_line(&mut reader, MAX_SERVE_FRAME_BYTES) {
            Ok(BoundedLine::Eof) => break,
            Ok(BoundedLine::TooLarge) => {
                let err = rpc_error_value(
                    None,
                    -32600,
                    &format!("request frame exceeded {MAX_SERVE_FRAME_BYTES} bytes"),
                );
                write_rpc_line(&writer, &err)?;
                continue;
            }
            Ok(BoundedLine::Line(bytes)) => bytes,
            Err(e) => return Err(format!("reading rpc request: {e}")),
        };

        let trimmed = line
            .iter()
            .copied()
            .skip_while(u8::is_ascii_whitespace)
            .collect::<Vec<u8>>();
        if trimmed.is_empty() {
            continue;
        }

        let req: RpcRequest = match serde_json::from_slice(&trimmed) {
            Ok(req) => req,
            Err(e) => {
                let err = rpc_error_value(None, -32700, &format!("invalid JSON-RPC frame: {e}"));
                write_rpc_line(&writer, &err)?;
                continue;
            }
        };

        if req.jsonrpc != "2.0" {
            if let Some(id) = req.id {
                let err = rpc_error_value(Some(id), -32600, "jsonrpc must be \"2.0\"");
                write_rpc_line(&writer, &err)?;
            }
            continue;
        }

        match req.method.as_str() {
            "notifications/cancelled" => {
                if let Some(target_id) =
                    req.params.get("id").or_else(|| req.params.get("requestId"))
                {
                    let key = target_id.to_string();
                    let guard = inflight
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(slot) = guard.get(&key) {
                        slot.cancelled
                            .store(true, std::sync::atomic::Ordering::Release);
                    }
                }
            }
            "notifications/initialized" => {}
            "initialize" => {
                let Some(id) = req.id else { continue };
                let reply = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "ok": true,
                        "id": COMPONENT_ID,
                        "component": IDENTITY,
                        "version": env!("CARGO_PKG_VERSION"),
                        "verifier": IDENTITY,
                        "schema_version": SCHEMA_VERSION,
                        "evidence_schema_versions": [dc_evidence::SCHEMA_VERSION],
                        "capabilities": {
                            "serve": true,
                            "cancel": true,
                            "concurrent": true,
                        }
                    }
                });
                write_rpc_line(&writer, &reply)?;
            }
            "health" => {
                let Some(id) = req.id else { continue };
                let reply = match health_value() {
                    Ok(val) => serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": val,
                    }),
                    Err(msg) => rpc_error_value(Some(id), -32603, &msg),
                };
                write_rpc_line(&writer, &reply)?;
            }
            "check" => {
                let Some(id) = req.id else { continue };
                let params: ServeCheckParams = match serde_json::from_value(req.params) {
                    Ok(p) => p,
                    Err(e) => {
                        let err = rpc_error_value(
                            Some(id),
                            -32602,
                            &format!("invalid check params: {e}"),
                        );
                        write_rpc_line(&writer, &err)?;
                        continue;
                    }
                };

                gate.acquire();
                let key = id.to_string();
                let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                {
                    let mut guard = inflight
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.insert(
                        key.clone(),
                        InFlightSlot {
                            cancelled: std::sync::Arc::clone(&cancelled),
                        },
                    );
                }

                let writer_clone = std::sync::Arc::clone(&writer);
                let gate_clone = std::sync::Arc::clone(&gate);
                let inflight_clone = std::sync::Arc::clone(&inflight);
                let handle = std::thread::spawn(move || {
                    let reply = if cancelled.load(std::sync::atomic::Ordering::Acquire) {
                        rpc_error_value(Some(id), -32800, "request cancelled")
                    } else {
                        match check_bytes(
                            params.diff.as_bytes(),
                            &params.planned,
                            params.coverage_path.as_deref(),
                            params.strict_coverage,
                            params.root.as_deref().map(std::path::Path::new),
                        ) {
                            Ok(raw_json) => {
                                if cancelled.load(std::sync::atomic::Ordering::Acquire) {
                                    rpc_error_value(Some(id), -32800, "request cancelled")
                                } else {
                                    match serde_json::from_str::<serde_json::Value>(&raw_json) {
                                        Ok(val) => serde_json::json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": val,
                                        }),
                                        Err(e) => rpc_error_value(
                                            Some(id),
                                            -32603,
                                            &format!("internal check serialization error: {e}"),
                                        ),
                                    }
                                }
                            }
                            Err(msg) => rpc_error_value(Some(id), -32000, &msg),
                        }
                    };
                    let _ = write_rpc_line(&writer_clone, &reply);
                    {
                        let mut guard = inflight_clone
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        guard.remove(&key);
                    }
                    gate_clone.release();
                });
                handles.push(handle);
            }
            other => {
                if let Some(id) = req.id {
                    let err =
                        rpc_error_value(Some(id), -32601, &format!("unknown method {other:?}"));
                    write_rpc_line(&writer, &err)?;
                }
            }
        }
    }

    for handle in handles {
        let _ = handle.join();
    }
    let writer = std::sync::Arc::try_unwrap(writer)
        .map_err(|_| "active writer reference remained after joining workers".to_string())?
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Ok(writer)
}

#[cfg(test)]
mod serve_tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn serve_handles_initialize_health_and_concurrent_checks() {
        let diff = "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n";
        let input = format!(
            "{}\n{}\n{}\n{}\n",
            serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
            serde_json::json!({"jsonrpc":"2.0","id":2,"method":"health","params":{}}),
            serde_json::json!({"jsonrpc":"2.0","id":3,"method":"check","params":{"diff":diff,"planned":["src/lib.rs"]}}),
            serde_json::json!({"jsonrpc":"2.0","id":4,"method":"check","params":{"diff":diff,"planned":["other.rs"]}}),
        );
        let out =
            serve_streams(Cursor::new(input.into_bytes()), Vec::new()).expect("serve_streams");
        let text = String::from_utf8(out).expect("utf8");
        let replies: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).expect("valid json"))
            .collect();
        assert_eq!(replies.len(), 4);

        let by_id = |id: i64| -> &serde_json::Value {
            replies
                .iter()
                .find(|r| r.get("id").and_then(serde_json::Value::as_i64) == Some(id))
                .expect("reply with id")
        };

        assert_eq!(by_id(1)["result"]["capabilities"]["serve"], true);
        assert_eq!(by_id(2)["result"]["schema_version"], SCHEMA_VERSION);
        assert_eq!(by_id(3)["result"]["ok"], true);
        assert_eq!(
            by_id(3)["result"]["in_scope"],
            serde_json::json!(["src/lib.rs"])
        );
        assert_eq!(
            by_id(4)["result"]["orphans"],
            serde_json::json!(["src/lib.rs"])
        );
    }

    #[test]
    fn serve_rejects_malformed_diff_and_continues_serving() {
        let good_diff = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-a\n+b\n";
        let input = format!(
            "{}\n{}\n",
            serde_json::json!({"jsonrpc":"2.0","id":10,"method":"check","params":{"diff":"not a valid diff\n"}}),
            serde_json::json!({"jsonrpc":"2.0","id":11,"method":"check","params":{"diff":good_diff,"planned":["a.rs"]}}),
        );
        let out =
            serve_streams(Cursor::new(input.into_bytes()), Vec::new()).expect("serve_streams");
        let text = String::from_utf8(out).expect("utf8");
        let replies: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).expect("valid json"))
            .collect();
        assert_eq!(replies.len(), 2);
        let r10 = replies.iter().find(|r| r["id"] == 10).unwrap();
        assert!(r10.get("error").is_some());
        let r11 = replies.iter().find(|r| r["id"] == 11).unwrap();
        assert_eq!(r11["result"]["ok"], true);
    }
}
