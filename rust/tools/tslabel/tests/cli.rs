//! The command line: what parses, what is a usage error.

use std::path::PathBuf;
use std::time::Duration;

use tslabel::cli::parse;

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

#[test]
fn root_is_required() {
    assert!(parse(&args(&["-o", "x.json"]))
        .unwrap_err()
        .contains("-root"));
}

#[test]
fn every_flag_parses_with_one_or_two_dashes() {
    let o = parse(&args(&[
        "-root",
        "/c",
        "--o",
        "l.json",
        "-report",
        "r.json",
        "-trace",
        "t.txt",
        "-max-sites",
        "7",
        "--deadline-secs",
        "9",
        "-node",
        "/n",
        "-shim",
        "/s.mjs",
        "-modules",
        "/m",
        "-dead",
        "d.json",
    ]))
    .unwrap();
    assert_eq!(o.root, PathBuf::from("/c"));
    assert_eq!(o.out, Some(PathBuf::from("l.json")));
    assert_eq!(o.report, Some(PathBuf::from("r.json")));
    assert_eq!(o.dead, Some(PathBuf::from("d.json")));
    assert!(o.config.trace);
    assert_eq!(o.config.max_sites, 7);
    assert_eq!(o.config.overall_budget, Duration::from_secs(9));
    assert_eq!(o.config.node, PathBuf::from("/n"));
    assert_eq!(o.config.script, PathBuf::from("/s.mjs"));
    assert_eq!(o.config.node_modules, Some(PathBuf::from("/m")));
}

#[test]
fn a_bound_must_be_a_positive_integer() {
    for bad in ["0", "-1", "x", ""] {
        let err = parse(&args(&["-root", "/c", "-max-sites", bad])).unwrap_err();
        assert!(err.contains("positive integer"), "{bad}: {err}");
    }
    assert!(parse(&args(&["-root", "/c", "-deadline-secs"]))
        .unwrap_err()
        .contains("needs a value"));
}

#[test]
fn unknown_flags_and_bare_words_are_usage_errors() {
    assert!(parse(&args(&["-root", "/c", "-nope"]))
        .unwrap_err()
        .contains("unknown flag"));
    assert!(parse(&args(&["-root", "/c", "stray"]))
        .unwrap_err()
        .contains("unexpected argument"));
    assert!(parse(&args(&["---root", "/c"]))
        .unwrap_err()
        .contains("unexpected argument"));
    assert!(parse(&args(&["-root"]))
        .unwrap_err()
        .contains("needs a value"));
}
