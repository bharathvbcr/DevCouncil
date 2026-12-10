//! The first piece of the deterministic verifier, ported to the analysis plane.
//!
//! Two jobs, both pure CPU work over text, both needing to be exactly right:
//!
//! 1. Parse a unified diff into changed files and the *new-file* line numbers
//!    of added lines. Every downstream gate — orphan-diff detection, the
//!    diff↔coverage intersection, stub and effort heuristics — reads its input
//!    from here, so an error at this layer is invisible everywhere above it.
//!
//! 2. Classify those files against a task's planned scope.
//!
//! The governing rule, inherited from DevCouncil and from the Rust port's own
//! hard-won ledger: **a parse that could not run must never look like a parse
//! that ran and found nothing.** A malformed diff returns `Err`, never an empty
//! vector — an empty vector means "this diff genuinely changed no files", and
//! an orphan check reading a silently-empty parse would report a clean scope
//! for a diff that touched the whole repository.

pub mod bounded;
pub mod coverage;
pub mod json_stdout;
pub mod rigor;
pub mod stub_ast;
pub mod substance;

/// Wire schema version spoken by the `dcverify` CLI.
///
/// Additive fields and gates remain under schema version 1 and are advertised
/// via [`CAPABILITIES`] in `dcverify health` so existing v1 hosts and tooling
/// keep working without a breaking rollout.
pub const SCHEMA_VERSION: u32 = 1;

/// Active additive v1 capabilities advertised by `dcverify health`.
///
/// Hosts that require a specific v1 capability check this list (when present)
/// and fail with an explicit upgrade error instead of silently dropping fields
/// or misinterpreting zero values.
pub const CAPABILITIES: &[&str] = &[
    "strength",
    "substance",
    "stub_ast_degraded",
    "binary_scan_skipped",
    "runner_hijack",
    "lean_tcb",
    "coverage_skipped_by_type",
    "evidence_check",
];

use std::fmt;

/// How a file was changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
}

/// One file's changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    /// Repo-relative path after the change. For a deletion this is the path
    /// that was removed.
    pub path: String,
    /// Previous path, set for renames.
    pub old_path: Option<String>,
    pub status: ChangeStatus,
    /// Added lines as (line number in the new file, content without the '+').
    pub added_lines: Vec<(u32, String)>,
    /// Removed lines, content without the '-'.
    ///
    /// This was a bare count until the substance gate needed the text. The
    /// count could say a diff removed forty lines; only the content can say
    /// whether the forty lines it *added* are those same forty lines moved,
    /// which is the difference between a rewrite and a relocation and is the
    /// single largest class of change that passes every other gate here while
    /// containing no new work.
    ///
    /// No line numbers: the old file's numbering is not a question any gate
    /// asks, and carrying it would mean maintaining a second numbering that
    /// nothing checks.
    pub removed_lines: Vec<String>,
}

impl FileDiff {
    /// Line numbers of added lines, which is what the coverage intersection
    /// needs.
    pub fn added_line_numbers(&self) -> Vec<u32> {
        self.added_lines.iter().map(|(n, _)| *n).collect()
    }

    /// How many lines the change removed.
    ///
    /// Derived rather than stored beside the content: a count and the list it
    /// counts are two representations of one fact, and the pair drifts the
    /// first time a caller appends to one of them.
    pub fn removed_count(&self) -> u32 {
        // A diff with more than u32::MAX removed lines is not reachable — the
        // parser would have to be handed four billion lines — but saturating
        // is still the right answer over a silent wrap to a small number.
        u32::try_from(self.removed_lines.len()).unwrap_or(u32::MAX)
    }
}

/// A diff that could not be parsed. It names the line number and the reason.
///
/// `line` is the offending line itself, kept for a caller that needs to look at
/// it. It is diff content, and a diff can hold a credential: [`fmt::Display`]
/// never prints it, and no caller may put it in a message, a log or a reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub line_number: usize,
    pub line: String,
    pub reason: &'static str,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unified diff parse failed at line {}: {}",
            self.line_number, self.reason
        )
    }
}

impl std::error::Error for ParseError {}

/// Parses a unified (git) diff.
///
/// Returns `Err` on a malformed hunk header or a hunk body line that is not a
/// recognised marker. Both are conditions under which the added-line numbering
/// would be wrong, and wrong line numbers are worse than no line numbers: the
/// coverage gate would intersect against lines that do not exist and report a
/// diff as unexercised when it was tested.
pub fn parse_unified(diff: &str) -> Result<Vec<FileDiff>, ParseError> {
    let mut files: Vec<FileDiff> = Vec::new();
    let mut current: Option<FileDiff> = None;
    let mut new_line: u32 = 0;
    // Per-side remainders rather than one lumped counter: a hunk that declares
    // -1,5 +1,5 but supplies two body lines used to parse as success because a
    // shared counter could not tell which side came up short, and a partial
    // `added_lines` set reported as clean is a false gap factory downstream.
    let mut new_remaining: u32 = 0;
    let mut old_remaining: u32 = 0;
    // Distinguishing "between hunks" from "a hunk whose counts ran out" is
    // what makes extra body lines an error rather than a silent skip: both
    // states have zeroed counters, but only one of them may legally see a
    // '+' line.
    let mut in_hunk = false;
    let mut pending_rename_from: Option<String> = None;
    // Where the previous hunk of the current file ended in the new file. Git
    // emits a file's hunks in order and apart; a header that starts before the
    // last one ended is not something git produces.
    let mut prev_hunk_end: u64 = 0;
    let mut saw_content_before_any_file = false;
    let total_lines = diff.lines().count();

    macro_rules! finish_hunk {
        ($lineno:expr, $raw:expr) => {
            if new_remaining != 0 || old_remaining != 0 {
                return Err(ParseError {
                    line_number: $lineno,
                    line: $raw,
                    reason: "hunk ended before its declared line count",
                });
            }
        };
    }

    for (idx, raw) in diff.lines().enumerate() {
        let lineno = idx + 1;

        if let Some(rest) = raw.strip_prefix("diff --git ") {
            finish_hunk!(lineno.saturating_sub(1), String::new());
            in_hunk = false;
            if let Some(done) = current.take() {
                files.push(done);
            }
            pending_rename_from = None;
            prev_hunk_end = 0;
            let path = git_header_path(rest).ok_or_else(|| ParseError {
                line_number: lineno,
                line: raw.to_string(),
                reason: "unreadable `diff --git` header",
            })?;
            current = Some(FileDiff {
                path,
                old_path: None,
                status: ChangeStatus::Modified,
                added_lines: Vec::new(),
                removed_lines: Vec::new(),
            });
            continue;
        }

        let Some(file) = current.as_mut() else {
            // Preamble before the first `diff --git` (commit message, etc.).
            // Tracked rather than skipped, so input that is not a diff at all
            // can be told from a diff that legitimately changed nothing — see
            // the check after the loop.
            if !raw.trim().is_empty() {
                saw_content_before_any_file = true;
            }
            continue;
        };

        if !in_hunk {
            if let Some(rest) = raw.strip_prefix("rename from ") {
                pending_rename_from = Some(unquote_path(rest));
                continue;
            }
            if let Some(rest) = raw.strip_prefix("rename to ") {
                file.status = ChangeStatus::Renamed;
                file.old_path = pending_rename_from.take();
                file.path = unquote_path(rest);
                continue;
            }
            if raw.starts_with("copy from ") {
                continue;
            }
            if let Some(rest) = raw.strip_prefix("copy to ") {
                // The copy is the path that changed; its source is unchanged.
                file.path = unquote_path(rest);
                continue;
            }
            if raw.starts_with("new file mode") {
                file.status = ChangeStatus::Added;
                continue;
            }
            if raw.starts_with("deleted file mode") {
                file.status = ChangeStatus::Deleted;
                continue;
            }
            if let Some(rest) = raw.strip_prefix("--- ") {
                if rest == "/dev/null" {
                    file.status = ChangeStatus::Added;
                }
                continue;
            }
            if let Some(rest) = raw.strip_prefix("+++ ") {
                if rest == "/dev/null" {
                    file.status = ChangeStatus::Deleted;
                } else {
                    // The +++ path is authoritative for the post-change name.
                    file.path = strip_prefix_marker(rest);
                }
                continue;
            }
        }

        if raw.starts_with("@@") {
            finish_hunk!(lineno.saturating_sub(1), String::new());
            let hunk = parse_hunk_header(raw).ok_or_else(|| ParseError {
                line_number: lineno,
                line: raw.to_string(),
                reason: "malformed hunk header",
            })?;
            if u64::from(hunk.new_start) < prev_hunk_end {
                return Err(ParseError {
                    line_number: lineno,
                    line: raw.to_string(),
                    reason: "hunk overlaps the previous hunk of the same file",
                });
            }
            prev_hunk_end = u64::from(hunk.new_start) + u64::from(hunk.new_count);
            new_line = hunk.new_start;
            new_remaining = hunk.new_count;
            old_remaining = hunk.old_count;
            in_hunk = true;
            continue;
        }

        if !in_hunk {
            // Outside a hunk: index lines, mode lines, binary markers.
            continue;
        }

        match raw.chars().next() {
            Some('+') => {
                if new_remaining == 0 {
                    return Err(ParseError {
                        line_number: lineno,
                        line: raw.to_string(),
                        reason: "body line beyond the count the hunk header declared",
                    });
                }
                let bumped = bump_line(new_line, lineno, raw)?;
                file.added_lines.push((new_line, raw[1..].to_string()));
                new_line = bumped;
                new_remaining -= 1;
            }
            Some('-') => {
                if old_remaining == 0 {
                    return Err(ParseError {
                        line_number: lineno,
                        line: raw.to_string(),
                        reason: "body line beyond the count the hunk header declared",
                    });
                }
                file.removed_lines.push(raw[1..].to_string());
                old_remaining -= 1;
            }
            Some(' ') => {
                if new_remaining == 0 || old_remaining == 0 {
                    return Err(ParseError {
                        line_number: lineno,
                        line: raw.to_string(),
                        reason: "context line beyond the counts the hunk header declared",
                    });
                }
                new_line = bump_line(new_line, lineno, raw)?;
                new_remaining -= 1;
                old_remaining -= 1;
            }
            Some('\\') => {
                // "\ No newline at end of file" belongs to the preceding line.
            }
            None => {
                // A context line that is entirely empty; git emits these bare.
                if new_remaining == 0 || old_remaining == 0 {
                    return Err(ParseError {
                        line_number: lineno,
                        line: raw.to_string(),
                        reason: "context line beyond the counts the hunk header declared",
                    });
                }
                new_line = bump_line(new_line, lineno, raw)?;
                new_remaining -= 1;
                old_remaining -= 1;
            }
            Some(_) => {
                return Err(ParseError {
                    line_number: lineno,
                    line: raw.to_string(),
                    reason: "unrecognised line inside a hunk",
                });
            }
        }
    }

    // A diff that ends inside a hunk is truncated, not complete: whatever
    // wrote it stopped early, and the missing lines are exactly the ones the
    // gates would have read. Parsing the fragment as success reports on less
    // of the change than the header claims.
    finish_hunk!(total_lines, String::new());

    if let Some(done) = current.take() {
        files.push(done);
    }
    // Input that carries content but never announced a file is not an empty
    // diff — it is something that is not a diff. Returning Ok(vec![]) for it
    // would tell the orphan check that nothing changed, which is a clean scope
    // report over content nobody parsed. This is the same rule as the
    // malformed-hunk case, applied to the one path that previously escaped it.
    reject_impossible(&files)?;

    if files.is_empty() && saw_content_before_any_file {
        return Err(ParseError {
            line_number: 1,
            line: diff.lines().next().unwrap_or_default().to_string(),
            reason: "input contains content but no `diff --git` header; this is not a unified diff",
        });
    }

    Ok(files)
}

struct Hunk {
    new_start: u32,
    new_count: u32,
    old_count: u32,
}

/// Any single range value beyond this is not a real hunk. A crafted header
/// like `@@ -4294967295,1 +4294967295,1 @@` parses as a valid u32 and then
/// walks line arithmetic off the end of it — panic in debug, silent wrap to
/// wrong line numbers in release, which is worse.
const MAX_HUNK_VALUE: u32 = 1_000_000_000;

/// Parses `@@ -a,b +c,d @@`. Counts default to 1 when omitted, per the format.
fn parse_hunk_header(line: &str) -> Option<Hunk> {
    let body = line.strip_prefix("@@")?;
    let end = body.find("@@")?;
    let mut parts = body[..end].split_whitespace();

    let old = parts.next()?.strip_prefix('-')?;
    let new = parts.next()?.strip_prefix('+')?;

    let (_, old_count) = split_range(old)?;
    let (new_start, new_count) = split_range(new)?;

    Some(Hunk {
        new_start,
        new_count,
        old_count,
    })
}

fn split_range(spec: &str) -> Option<(u32, u32)> {
    let (start, count) = match spec.split_once(',') {
        Some((start, count)) => (start.parse().ok()?, count.parse().ok()?),
        None => (spec.parse().ok()?, 1),
    };
    if start > MAX_HUNK_VALUE || count > MAX_HUNK_VALUE {
        return None;
    }
    Some((start, count))
}

/// Advances the post-change line counter, refusing to wrap. With the header
/// ceiling this is unreachable, and that is the point: the failure mode it
/// guards against is numbers that look right and are not.
fn bump_line(line: u32, lineno: usize, raw: &str) -> Result<u32, ParseError> {
    line.checked_add(1).ok_or_else(|| ParseError {
        line_number: lineno,
        line: raw.to_string(),
        reason: "line number overflowed while walking the hunk",
    })
}

/// Refuses structure git never produces, so a hand-made diff cannot be scored
/// as if it were one: a deleted file that gains lines, and one path appearing
/// twice (a file listed in two sections, or a rename onto a path the diff also
/// changes). Each is a parse error, which every caller reports as a check that
/// could not run rather than as a verdict on the change.
fn reject_impossible(files: &[FileDiff]) -> Result<(), ParseError> {
    let mut seen = std::collections::HashSet::new();
    for file in files {
        if file.status == ChangeStatus::Deleted && !file.added_lines.is_empty() {
            return Err(ParseError {
                line_number: 0,
                line: file.path.clone(),
                reason: "a deleted file carries added lines",
            });
        }
    }
    for path in changed_paths(files) {
        if !seen.insert(path) {
            return Err(ParseError {
                line_number: 0,
                line: path.to_string(),
                reason: "one path appears more than once in the diff",
            });
        }
    }
    Ok(())
}

/// Decodes a git C-quoted path (`"caf\303\251.go"`, `"tab\tname"`), which git
/// writes whenever a name holds a control character, a quote, a backslash or —
/// unless `core.quotePath=false` — a non-ASCII byte. A path that is not quoted
/// is returned unchanged. Escapes are `\a \b \f \n \r \t \v \\ \"` and one to
/// three octal digits for a raw byte; the bytes are read as UTF-8, lossily.
fn unquote_path(raw: &str) -> String {
    let raw = raw.trim_end_matches(['\r']);
    let Some(body) = raw.strip_prefix('"') else {
        // Git ends a name that holds a space with a TAB; a name is otherwise
        // exact, and a space at either end of it is part of it.
        return raw.split('\t').next().unwrap_or(raw).to_string();
    };
    let bytes = body.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => break,
            b'\\' if i + 1 < bytes.len() => {
                i += 1;
                match bytes[i] {
                    b'a' => out.push(7),
                    b'b' => out.push(8),
                    b'f' => out.push(12),
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'v' => out.push(11),
                    d @ b'0'..=b'7' => {
                        let mut value = u32::from(d - b'0');
                        let mut digits = 1;
                        while digits < 3
                            && i + 1 < bytes.len()
                            && (b'0'..=b'7').contains(&bytes[i + 1])
                        {
                            i += 1;
                            value = value * 8 + u32::from(bytes[i] - b'0');
                            digits += 1;
                        }
                        out.push((value & 0xff) as u8);
                    }
                    other => out.push(other),
                }
                i += 1;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Where the quoted token starting at `s[0]` ends, as the index one past its
/// closing quote. `None` when `s` does not start with a quote or never closes.
fn quoted_token_end(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'"') {
        return None;
    }
    let mut i = 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

/// Extracts the post-change path from the `a/x b/y` part of a `diff --git`
/// header.
///
/// Quote-aware: a quoted token is read to its closing quote, so a name holding
/// ` b/` or a space cannot be split in the middle. Unquoted, the two names are
/// equal for anything that is not a rename (`a/P b/P`), which fixes where the
/// split is even when `P` itself contains ` b/`; renames, whose two names can
/// differ, are corrected by the `rename to` line that follows.
///
/// Public so a caller that walks a diff's sections itself (the binary-path
/// scan in `dcverify`) names a file exactly as the parser does, rather than
/// re-lexing the header with a second, weaker rule.
pub fn git_header_path(rest: &str) -> Option<String> {
    if let Some(end) = quoted_token_end(rest) {
        // `"a/..." <b>`: the second name is everything after the separator.
        let second = rest[end..].strip_prefix(' ')?;
        return Some(strip_marker(&unquote_path(second)));
    }
    if rest.ends_with('"') {
        // `a/P "b/..."`: the last token is quoted; find where it opens.
        let mut from = 0;
        while let Some(at) = rest[from..].find(" \"") {
            let open = from + at + 1;
            if quoted_token_end(&rest[open..]) == Some(rest.len() - open) {
                return Some(strip_marker(&unquote_path(&rest[open..])));
            }
            from = open;
        }
        return None;
    }
    // Both unquoted. `a/P b/P` is 5 bytes of markers around two copies of P.
    if let Some(inner) = rest.len().checked_sub(5)
        && inner % 2 == 0
    {
        let half = inner / 2;
        if let Some(name) = rest.get(2..2 + half)
            && rest.starts_with("a/")
            && rest.get(2 + half..) == Some(&format!(" b/{name}")[..])
        {
            return Some(name.to_string());
        }
    }
    if let Some(pos) = rest.rfind(" b/") {
        return Some(rest[pos + 3..].to_string());
    }
    let mut parts = rest.split_whitespace();
    let _a = parts.next()?;
    let b = parts.next()?;
    Some(strip_marker(b))
}

/// Drops git's a/ or b/ prefix.
fn strip_marker(path: &str) -> String {
    for marker in ["a/", "b/"] {
        if let Some(rest) = path.strip_prefix(marker) {
            return rest.to_string();
        }
    }
    path.to_string()
}

/// Strips git's a/ or b/ prefix and any C-quoting from a `---` / `+++` path,
/// and drops a trailing tab-separated timestamp that plain `diff -u` appends.
fn strip_prefix_marker(path: &str) -> String {
    strip_marker(&unquote_path(path))
}

/// The result of checking changed files against a task's declared scope.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ScopeReport {
    /// Files covered by a planned entry.
    pub in_scope: Vec<String>,
    /// Files the diff touched that the plan never named. These are the orphan
    /// diffs the verifier blocks on.
    pub orphans: Vec<String>,
    /// Planned files the diff never touched. Not an error on its own, but the
    /// effort heuristics read it.
    pub untouched_planned: Vec<String>,
}

impl ScopeReport {
    pub fn is_clean(&self) -> bool {
        self.orphans.is_empty()
    }
}

/// Every path a diff changes: each file's path, and a rename's source as well,
/// because its content left it.
///
/// The one definition of what scope classification judges. [`classify_scope`]
/// classifies exactly these, and the `dcverify` binary reports their count as
/// `files`, so the host's check that each changed path landed in exactly one
/// of `in_scope` and `orphans` compares two numbers drawn from the same list.
pub fn changed_paths(files: &[FileDiff]) -> impl Iterator<Item = &str> {
    files.iter().flat_map(|file| {
        let source = match (file.status, &file.old_path) {
            (ChangeStatus::Renamed, Some(old)) if *old != file.path => Some(old.as_str()),
            _ => None,
        };
        std::iter::once(file.path.as_str()).chain(source)
    })
}

/// Classifies changed files against planned-file globs.
///
/// `planned` entries are fnmatch patterns in the Python dialect, matched with
/// `dc_glob` so this agrees with the Go write gate exactly — which normalises
/// the entry as well as the path, so `./a` and `a` in a plan name one file.
///
/// A rename changes two paths. The one it renames away from is judged too:
/// its content left it, and a plan naming only the destination did not
/// authorise moving a file out of somewhere it never mentioned.
pub fn classify_scope(files: &[FileDiff], planned: &[String]) -> ScopeReport {
    let mut report = ScopeReport::default();
    let mut matched_planned = vec![false; planned.len()];
    let patterns: Vec<String> = planned.iter().map(|p| normalize_candidate(p)).collect();

    for path in changed_paths(files) {
        let candidate = normalize_candidate(path);
        let mut hit = false;
        for (i, pattern) in patterns.iter().enumerate() {
            if candidate == *pattern || dc_glob::matches(pattern, &candidate) {
                matched_planned[i] = true;
                hit = true;
            }
        }
        if hit {
            report.in_scope.push(candidate);
        } else {
            report.orphans.push(candidate);
        }
    }

    for (i, pattern) in planned.iter().enumerate() {
        if !matched_planned[i] {
            report.untouched_planned.push(pattern.clone());
        }
    }

    report.in_scope.sort();
    report.orphans.sort();
    report.untouched_planned.sort();
    report
}

/// Strips the leading `./` the way the write gate does, so both surfaces judge
/// the same string.
pub fn normalize_candidate(path: &str) -> String {
    let mut p = path.replace('\\', "/");
    while let Some(rest) = p.strip_prefix("./") {
        p = rest.to_string();
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
diff --git a/src/calc.go b/src/calc.go
index 1234567..89abcde 100644
--- a/src/calc.go
+++ b/src/calc.go
@@ -10,5 +10,8 @@ func Add(a, b int) int {
 	return a + b
 }

+func Sub(a, b int) int {
+	return a - b
+}

 func unchanged() {}
diff --git a/README.md b/README.md
new file mode 100644
--- /dev/null
+++ b/README.md
@@ -0,0 +1,2 @@
+# Title
+body
";

    #[test]
    fn parses_files_statuses_and_added_line_numbers() {
        let files = parse_unified(SAMPLE).expect("parse");
        assert_eq!(files.len(), 2);

        assert_eq!(files[0].path, "src/calc.go");
        assert_eq!(files[0].status, ChangeStatus::Modified);
        // The three added lines start after two context lines from line 10.
        assert_eq!(files[0].added_line_numbers(), vec![13, 14, 15]);
        assert_eq!(files[0].added_lines[0].1, "func Sub(a, b int) int {");

        assert_eq!(files[1].path, "README.md");
        assert_eq!(files[1].status, ChangeStatus::Added);
        assert_eq!(files[1].added_line_numbers(), vec![1, 2]);
    }

    #[test]
    fn deletion_is_recognised() {
        let diff = "\
diff --git a/gone.txt b/gone.txt
deleted file mode 100644
--- a/gone.txt
+++ /dev/null
@@ -1,2 +0,0 @@
-one
-two
";
        let files = parse_unified(diff).expect("parse");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].status, ChangeStatus::Deleted);
        assert_eq!(files[0].removed_count(), 2);
        // The content, not only the count: the substance gate compares added
        // text against removed text, so a parser that counted correctly while
        // storing the wrong strings would satisfy a count assertion and make
        // every relocation look like new work.
        assert_eq!(files[0].removed_lines, vec!["one", "two"]);
        assert!(files[0].added_lines.is_empty());
    }

    #[test]
    fn rename_keeps_both_paths() {
        let diff = "\
diff --git a/old/name.rs b/new/name.rs
similarity index 96%
rename from old/name.rs
rename to new/name.rs
";
        let files = parse_unified(diff).expect("parse");
        assert_eq!(files[0].status, ChangeStatus::Renamed);
        assert_eq!(files[0].path, "new/name.rs");
        assert_eq!(files[0].old_path.as_deref(), Some("old/name.rs"));
    }

    #[test]
    fn hunk_without_counts_defaults_to_one() {
        let diff = "\
diff --git a/x.txt b/x.txt
--- a/x.txt
+++ b/x.txt
@@ -3 +3 @@
-old
+new
";
        let files = parse_unified(diff).expect("parse");
        assert_eq!(files[0].added_line_numbers(), vec![3]);
        assert_eq!(files[0].removed_count(), 1);
        assert_eq!(files[0].removed_lines, vec!["old"]);
    }

    /// The rule the module exists to hold: a diff that cannot be parsed is an
    /// error, not an empty result that reads as "nothing changed".
    #[test]
    fn malformed_hunk_header_is_an_error_not_an_empty_parse() {
        let diff = "\
diff --git a/x.txt b/x.txt
--- a/x.txt
+++ b/x.txt
@@ this is not a hunk header @@
+something
";
        let err = parse_unified(diff).expect_err("must not parse");
        assert_eq!(err.reason, "malformed hunk header");
        assert_eq!(err.line_number, 4);
    }

    #[test]
    fn garbage_inside_a_hunk_is_an_error() {
        let diff = "\
diff --git a/x.txt b/x.txt
--- a/x.txt
+++ b/x.txt
@@ -1,1 +1,2 @@
 context
!corrupt
";
        let err = parse_unified(diff).expect_err("must not parse");
        assert_eq!(err.reason, "unrecognised line inside a hunk");
    }

    #[test]
    fn an_empty_diff_is_genuinely_empty() {
        assert_eq!(parse_unified("").expect("parse"), vec![]);
    }

    #[test]
    fn a_rename_out_of_an_unplanned_path_is_an_orphan() {
        // The plan named only the destination. The source left the tree,
        // which is a change to a path the plan never named.
        let diff = "\
diff --git a/legacy/old.go b/src/new.go
similarity index 90%
rename from legacy/old.go
rename to src/new.go
--- a/legacy/old.go
+++ b/src/new.go
@@ -1,2 +1,2 @@
 package calc
-func old() {}
+func renamed() {}
";
        let files = parse_unified(diff).expect("parse");
        let report = classify_scope(&files, &["src/new.go".to_string()]);
        assert_eq!(report.orphans, vec!["legacy/old.go"]);
        assert_eq!(report.in_scope, vec!["src/new.go"]);
        // The binary reports this count as `files`; the host refuses a reply
        // whose two lists do not add up to it.
        assert_eq!(
            changed_paths(&files).count(),
            report.in_scope.len() + report.orphans.len()
        );

        let both = ["legacy/old.go".to_string(), "src/new.go".to_string()];
        let report = classify_scope(&files, &both);
        assert!(report.is_clean(), "{report:?}");
        assert!(report.untouched_planned.is_empty(), "{report:?}");
    }

    #[test]
    fn a_planned_entry_is_normalised_like_the_changed_path() {
        // The Go write gate normalises both sides; a `./` or `\\` in the
        // plan names the same file.
        let files = parse_unified(SAMPLE).expect("parse");
        for entry in ["./src/calc.go", "src\\calc.go", "././src/*.go"] {
            let report = classify_scope(&files, &[entry.to_string()]);
            assert_eq!(report.in_scope, vec!["src/calc.go"], "{entry}");
            assert!(report.untouched_planned.is_empty(), "{entry}");
        }
    }

    #[test]
    fn scope_classification_finds_orphans() {
        let files = parse_unified(SAMPLE).expect("parse");
        let planned = vec!["src/calc.go".to_string()];
        let report = classify_scope(&files, &planned);

        assert_eq!(report.in_scope, vec!["src/calc.go"]);
        assert_eq!(report.orphans, vec!["README.md"]);
        assert!(report.untouched_planned.is_empty());
        assert!(!report.is_clean());
    }

    #[test]
    fn scope_globs_use_python_semantics() {
        let files = parse_unified(SAMPLE).expect("parse");
        // "src/*" must cover "src/calc.go" — and under shell globbing it would
        // also have to cover nested paths, which is the behaviour dc-glob keeps.
        let planned = vec!["src/*".to_string(), "*.md".to_string()];
        let report = classify_scope(&files, &planned);
        assert!(
            report.is_clean(),
            "unexpected orphans: {:?}",
            report.orphans
        );
    }

    #[test]
    fn untouched_planned_files_are_reported() {
        let files = parse_unified(SAMPLE).expect("parse");
        let planned = vec![
            "src/calc.go".to_string(),
            "README.md".to_string(),
            "src/never_touched.go".to_string(),
        ];
        let report = classify_scope(&files, &planned);
        assert!(report.is_clean());
        assert_eq!(report.untouched_planned, vec!["src/never_touched.go"]);
    }

    /// Ground truth from DevCouncil's own `normalize_planned_candidate`, which
    /// strips "./" in a loop. The third case is the one worth pinning: a
    /// doubled slash leaves a leading "/" behind rather than being cleaned
    /// away, and both ports must reproduce that rather than "improving" it —
    /// a path that normalises differently here than in the write gate is a
    /// path the two surfaces disagree about.
    #[test]
    fn leading_dot_slash_matches_the_python_original() {
        assert_eq!(normalize_candidate("./src/a.go"), "src/a.go");
        assert_eq!(normalize_candidate("././x"), "x");
        assert_eq!(normalize_candidate(".//src/a.go"), "/src/a.go");
        assert_eq!(normalize_candidate("src/a.go"), "src/a.go");
    }
}
