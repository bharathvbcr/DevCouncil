//! Coverage ingestion tests.
//!
//! The governing rule: a coverage file that could not be read is an error, and
//! never an empty measurement. An empty measurement is the strongest finding
//! the gate can make — "these lines ran nothing" — and manufacturing it from a
//! broken pipeline turns an infrastructure fault into a wall of false gaps
//! against the author's code.

use dc_verify::coverage::parse;
use dc_verify::rigor::{FileCoverage, intersect_coverage};
use dc_verify::{ChangeStatus, FileDiff};

const GO_PROFILE: &str = "mode: set\n\
manvi/gate/gate.go:10.20,14.2 3 1\n\
manvi/gate/gate.go:16.30,18.2 2 0\n\
manvi/policy/file.go:5.10,6.2 1 1\n";

const LCOV: &str = "TN:\n\
SF:crates/dc-verify/src/lib.rs\n\
DA:10,4\n\
DA:11,0\n\
DA:12,1\n\
end_of_record\n";

#[test]
fn a_go_profile_expands_blocks_into_covered_lines() {
    let files = parse(GO_PROFILE).expect("the profile must parse");
    let gate = files
        .iter()
        .find(|f| f.path == "gate/gate.go")
        .unwrap_or_else(|| panic!("module prefix not stripped: {:?}", files));
    // The executed block spans 10..=14; the zero-count block 16..=18 does not.
    assert_eq!(gate.covered_lines, vec![10, 11, 12, 13, 14]);
    assert!(files.iter().any(|f| f.path == "policy/file.go"));
}

#[test]
fn lcov_reads_only_executed_lines() {
    let files = parse(LCOV).expect("LCOV must parse");
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, "crates/dc-verify/src/lib.rs");
    assert_eq!(files[0].covered_lines, vec![10, 12]);
}

#[test]
fn an_lcov_checksum_field_does_not_break_the_hit_count() {
    let files = parse("SF:a.rs\nDA:3,7,abc123\nend_of_record\n").expect("must parse");
    assert_eq!(files[0].covered_lines, vec![3]);
}

#[test]
fn a_broken_coverage_file_is_an_error_not_an_empty_measurement() {
    // Each of these would otherwise yield "no lines covered", which reads as
    // the strongest possible finding about the code under test.
    let cases: &[(&str, &str)] = &[
        ("empty", ""),
        ("whitespace only", "   \n\n"),
        ("unknown format", "{\"coverage\": 91.2}\n"),
        ("go header with no blocks", "mode: set\n"),
        ("go block with no count", "mode: set\ngate.go:10.20,14.2\n"),
        (
            "go block with a bad number",
            "mode: set\ngate.go:10.20,14.2 3 many\n",
        ),
        (
            "go block ending before it starts",
            "mode: set\ngate.go:14.2,10.20 3 1\n",
        ),
        ("lcov with no DA records", "TN:\nSF:a.rs\nend_of_record\n"),
        ("lcov DA before SF", "TN:\nDA:3,1\n"),
        ("lcov with an empty SF", "SF:\nDA:3,1\n"),
        ("lcov with a bad hit count", "SF:a.rs\nDA:3,lots\n"),
    ];
    for (name, raw) in cases {
        assert!(
            parse(raw).is_err(),
            "{name}: parsed into a measurement instead of erroring"
        );
    }
}

#[test]
fn a_parse_error_names_the_line_so_it_is_actionable() {
    let err = parse("mode: set\ngate.go:10.20,14.2 3 many\n").unwrap_err();
    assert_eq!(err.line_number, 2);
    assert!(err.line.contains("many"));
    assert!(!err.reason.is_empty());
    // The message that reaches the agent names the line, never its content.
    let shown = err.to_string();
    assert!(shown.contains("line 2"), "{shown}");
    assert!(
        !shown.contains("many"),
        "the error message quotes the line: {shown}"
    );
}

#[test]
fn real_coverage_closes_the_unmeasured_gap() {
    // The end-to-end claim: before coverage was fed in, every changed source
    // file came back unmeasured and `passed` could not mean the change was
    // exercised. With it, an executed line is covered and an unexecuted one is
    // a gap — two different findings where there used to be one.
    let files = vec![FileDiff {
        path: "gate/gate.go".into(),
        old_path: None,
        status: ChangeStatus::Modified,
        added_lines: vec![
            (10, "a := 1".into()),
            (11, "b := 2".into()),
            (17, "unreached()".into()),
        ],
        removed_lines: Vec::new(),
    }];

    let blind = intersect_coverage(&files, &[]);
    assert_eq!(blind.unmeasured, vec!["gate/gate.go".to_string()]);
    assert!(!blind.is_clean());

    let measured = intersect_coverage(&files, &parse(GO_PROFILE).unwrap());
    assert!(
        measured.unmeasured.is_empty(),
        "the file was measured: {measured:#?}"
    );
    assert_eq!(measured.gaps.len(), 1);
    assert_eq!(measured.gaps[0].uncovered_lines, vec![17]);
    assert!(!measured.is_clean());
}

#[test]
fn a_fully_covered_diff_is_clean() {
    let files = vec![FileDiff {
        path: "gate/gate.go".into(),
        old_path: None,
        status: ChangeStatus::Modified,
        added_lines: vec![(10, "a := 1".into()), (12, "c := 3".into())],
        removed_lines: Vec::new(),
    }];
    let report = intersect_coverage(&files, &parse(GO_PROFILE).unwrap());
    assert!(report.is_clean(), "{report:#?}");
}

#[test]
fn coverage_for_a_file_the_diff_never_touched_is_ignored() {
    let files = vec![FileDiff {
        path: "gate/gate.go".into(),
        old_path: None,
        status: ChangeStatus::Modified,
        added_lines: vec![(10, "a := 1".into())],
        removed_lines: Vec::new(),
    }];
    let mut measurements = parse(GO_PROFILE).unwrap();
    measurements.push(FileCoverage {
        path: "somewhere/else.go".into(),
        covered_lines: vec![1, 2, 3],
    });
    assert!(intersect_coverage(&files, &measurements).is_clean());
}

#[test]
fn an_absurd_span_is_malformed_not_materialised() {
    // One profile line used to allocate its full span line by line: a corrupt
    // or hostile profile could push ~4.3 billion u32s before the intersection
    // ever ran.
    let profile = "mode: set\nmod/file.go:1.1,4294967295.1 1 1\n";
    let err = dc_verify::coverage::parse(profile).expect_err("an absurd span must be refused");
    assert!(
        err.reason.contains("more lines than any real source file"),
        "unexpected reason: {}",
        err.reason
    );
}

#[test]
fn absolute_lcov_paths_reduce_against_the_supplied_root() {
    // llvm-cov and grcov emit SF: as an absolute path. Without a root to
    // reduce against, no such path ever matched a repo-relative diff path and
    // every file reported as unmeasured.
    let base = std::env::temp_dir().join(format!("dcv-root-{}", std::process::id()));
    let repo = base.join("repo");
    std::fs::create_dir_all(&repo).unwrap();

    let profile = format!(
        "SF:{}/crates/x/src/lib.rs\nDA:4,1\nend_of_record\n",
        repo.display()
    );
    let parsed = dc_verify::coverage::parse_with_root(&profile, Some(&repo)).expect("must parse");
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].path, "crates/x/src/lib.rs");

    // The producer's own separator reduces too. llvm-cov emits the native one
    // on Windows, and the root it is reduced against need not agree with it.
    let native = repo.join("crates").join("y").join("src").join("lib.rs");
    let profile = format!("SF:{}\nDA:7,1\nend_of_record\n", native.display());
    let parsed = dc_verify::coverage::parse_with_root(&profile, Some(&repo)).expect("must parse");
    assert_eq!(parsed[0].path, "crates/y/src/lib.rs");

    // The symlinked-ancestor spelling reduces too (macOS /tmp → /private/tmp).
    //
    // Joined rather than concatenated with a literal `/`: on Windows
    // `canonicalize` returns a verbatim `\\?\C:\...` path, and a verbatim path
    // suppresses separator translation, so an appended `/src/main.rs` is one
    // literal filename rather than two components and names no file at all.
    // The expectation below is unchanged; only the input is now a path on both
    // platforms instead of just on Unix.
    if let Ok(canonical) = repo.canonicalize() {
        let sf = canonical.join("src").join("main.rs");
        let profile = format!("SF:{}\nDA:2,1\nend_of_record\n", sf.display());
        let parsed =
            dc_verify::coverage::parse_with_root(&profile, Some(&repo)).expect("must parse");
        assert_eq!(parsed[0].path, "src/main.rs");
    }

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn an_sf_line_naming_the_root_itself_does_not_reduce_to_an_empty_path() {
    // Reducing a path that *is* the root leaves nothing behind. An empty path
    // would collect that record's lines under "" and read as coverage for some
    // other file; verbatim reports it unmeasured, which is the safe answer and
    // the same one every other unreducible path gets.
    let repo = std::env::temp_dir().join(format!("dcv-selfroot-{}", std::process::id()));
    std::fs::create_dir_all(&repo).unwrap();

    let profile = format!("SF:{}\nDA:1,1\nend_of_record\n", repo.display());
    let parsed = dc_verify::coverage::parse_with_root(&profile, Some(&repo)).expect("must parse");
    assert_eq!(parsed.len(), 1);
    assert_ne!(
        parsed[0].path, "",
        "an SF: line naming the root must not reduce to an empty path"
    );

    let _ = std::fs::remove_dir_all(&repo);
}

/// MAX_COVERED_SPAN bounds one block; nothing bounded their sum, and the sum is
/// what the allocation follows. Overlapping blocks of a million lines each cost
/// a million entries *apiece*: 601 bytes of profile took 19.7 s and 85 MB, and
/// 12.3 KB took 284 s and 1.6 GB. The consequence was worse than the memory —
/// the Go client bounds the verifier at 30 s, so a crafted profile reliably
/// pushed secret_scan, stub_detection and diff_coverage into "did not run",
/// which is recorded as degradation rather than as a blocking finding.
#[test]
fn blocks_that_are_individually_legal_cannot_add_up_to_an_unbounded_parse() {
    let mut profile = String::from("mode: set\n");
    for _ in 0..10 {
        profile.push_str("manvi/gate/gate.go:1.1,1000000.2 1 1\n");
    }
    assert!(
        profile.len() < 512,
        "the input is small; the cost must not be"
    );

    let start = std::time::Instant::now();
    let err = parse(&profile).expect_err("an aggregate no measurement produces was accepted");
    let elapsed = start.elapsed();

    assert!(
        err.reason.contains("together cover more lines"),
        "unexpected refusal: {err}"
    );
    // Generous, because this asserts "bounded", not "fast". Before the bound
    // this call materialised ten million line numbers and returned Ok.
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "refusing a malformed profile took {elapsed:?}"
    );
}

/// An LCOV report is bounded by the same rule, so neither format has a growth
/// path the other has closed.
#[test]
fn an_lcov_report_is_bounded_by_the_same_rule() {
    let mut report = String::from("TN:\nSF:src/a.rs\n");
    for line in 1..=32 {
        report.push_str(&format!("DA:{line},1\n"));
    }
    report.push_str("end_of_record\n");
    let files = parse(&report).expect("an ordinary report still parses");
    assert_eq!(files[0].covered_lines.len(), 32);
}

/// A profile big enough to be real still parses. The bound is set past any
/// honest measurement, and a bound that refused one would be worse than none.
#[test]
fn a_large_but_honest_profile_still_parses() {
    let mut profile = String::from("mode: set\n");
    for block in 0..2_000 {
        let start = block * 50 + 1;
        profile.push_str(&format!(
            "manvi/gate/gate.go:{start}.1,{}.2 3 1\n",
            start + 40
        ));
    }
    let files = parse(&profile).expect("an honest profile was refused");
    assert_eq!(files.len(), 1);
    assert!(files[0].covered_lines.len() > 80_000);
}

/// A real module path is several segments (`github.com/x/y`), and a module can
/// live in a subdirectory of the repository. Dropping one leading segment only
/// ever matched a one-segment module name, so every other Go profile landed in
/// `coverage_unmeasured`.
#[test]
fn go_profile_paths_map_through_the_module_root() {
    let base = std::env::temp_dir().join(format!("dcv-gomod-{}", std::process::id()));
    let repo = base.join("repo");
    std::fs::create_dir_all(repo.join("tools/sub/pkg")).unwrap();
    std::fs::write(repo.join("go.mod"), "module github.com/x/y\n\ngo 1.22\n").unwrap();
    std::fs::write(
        repo.join("tools/sub/go.mod"),
        "module github.com/x/y/tools/sub\n",
    )
    .unwrap();

    let profile = "mode: set\n\
github.com/x/y/pkg/a.go:3.1,4.2 1 1\n\
github.com/x/y/tools/sub/pkg/b.go:5.1,6.2 1 1\n\
github.com/other/mod/c.go:1.1,2.2 1 1\n";
    let parsed = dc_verify::coverage::parse_with_root(profile, Some(&repo)).expect("must parse");
    let paths: Vec<&str> = parsed.iter().map(|f| f.path.as_str()).collect();
    assert!(
        paths.contains(&"pkg/a.go"),
        "root module not mapped: {paths:?}"
    );
    assert!(
        paths.contains(&"tools/sub/pkg/b.go"),
        "the subdirectory module (the longer path) must win and map to its directory: {paths:?}"
    );
    assert!(
        paths.contains(&"github.com/other/mod/c.go"),
        "an entry no module claims stays verbatim, so it is reported unmeasured: {paths:?}"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn go_modules_surfaces_warnings_for_malformed_and_unreadable_go_mod() {
    let base = std::env::temp_dir().join(format!("dcv-gomod-warn-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let repo = base.join("repo");
    std::fs::create_dir_all(repo.join("badmod")).unwrap();
    std::fs::create_dir_all(repo.join("dirmod/go.mod")).unwrap();
    std::fs::write(repo.join("go.mod"), "module github.com/x/y\n\ngo 1.22\n").unwrap();
    std::fs::write(
        repo.join("badmod/go.mod"),
        "// missing module line\ngo 1.22\n",
    )
    .unwrap();

    #[cfg(unix)]
    {
        std::fs::create_dir_all(repo.join("symmod")).unwrap();
        std::os::unix::fs::symlink(repo.join("go.mod"), repo.join("symmod/go.mod")).unwrap();
    }

    let profile = "mode: set\ngithub.com/x/y/pkg/a.go:3.1,4.2 1 1\n";
    let parsed =
        dc_verify::coverage::parse_with_root_report(profile, Some(&repo)).expect("must parse");
    assert!(
        parsed.files.iter().any(|f| f.path == "pkg/a.go"),
        "valid root module must still resolve: {:?}",
        parsed.files
    );
    assert!(
        parsed
            .warnings
            .iter()
            .any(|w| w.contains("badmod/go.mod") && w.contains("no valid module directive")),
        "expected malformed go.mod warning, got {:?}",
        parsed.warnings
    );
    assert!(
        parsed
            .warnings
            .iter()
            .any(|w| w.contains("dirmod/go.mod") && w.contains("not a regular file")),
        "expected non-regular go.mod warning, got {:?}",
        parsed.warnings
    );
    #[cfg(unix)]
    assert!(
        parsed
            .warnings
            .iter()
            .any(|w| w.contains("symmod/go.mod") && w.contains("symlink")),
        "expected symlink go.mod warning, got {:?}",
        parsed.warnings
    );
    let _ = std::fs::remove_dir_all(&base);
}
