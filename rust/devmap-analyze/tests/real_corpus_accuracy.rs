//! S1 — the corpus half of the accuracy harness: a committed record of how
//! DevMap does on the owner's real repositories, run locally and never in CI.
//!
//! The corpora are private and CI has no scheduled job, so the measurement is a
//! local `#[ignore]`d run that writes `testdata/accuracy/record.json`:
//!
//! ```text
//! DEVMAP_CORPUS_SCHOLARLM=~/src/scholarlm \
//! DEVMAP_CORPUS_LAPPI_DECISION=~/src/Lappi-decision \
//!   cargo test --release -p devmap-analyze --test real_corpus_accuracy \
//!   -- --ignored --nocapture
//! ```
//!
//! * **Pinned.** `corpora.json` names the one commit each corpus is measured at.
//!   A checkout at any other commit, or with local changes, is refused: a
//!   number measured on a moving target is not a record.
//! * **Label-free numbers always.** Edge counts by resolution kind, HIGH edges,
//!   UniqueGlobal / AmbiguousGlobal counts, unresolved rows by class and the
//!   resolution rate. These are written under `measurements`.
//! * **Labelled numbers when labels exist.** Precision, recall by construct,
//!   honest-miss and dead false positives need a human (or an oracle) to say what
//!   is true. Those labels name private paths and symbols, so they live *beside
//!   the corpus* (`<checkout>/.devmap-accuracy/labels.json`, or
//!   `DEVMAP_CORPUS_<NAME>_LABELS`), never in this repository. A corpus with
//!   labels gets a `corpora` row, the shape `devmap-cli/tests/
//!   dead_tier_eligibility.rs` reads; one without gets none, because a missing
//!   number must not look like a passing one.
//! * **Gated.** [`evaluate_gates`]: confident precision >= 0.95, honest-miss >=
//!   98%, 0.9-tier dead false positives <= 5%, no regression against the
//!   previous row (precision -1 pt, recall -2 pt) and the recall floors in
//!   `corpora.json`. Precision, honest-miss and dead FP are absolute: open
//!   whenever missed, even on a first measurement. The recall floors are a
//!   ratchet: one that held must keep holding, one that did not may only not
//!   get worse, so each language card tightens it. On top of that,
//!   [`claim_gates`] holds the cards' claims absolutely: recall at the card
//!   target (`recall_targets_percent`), UniqueGlobal precision >= 0.95 and zero
//!   AmbiguousGlobal edges. A gate whose number is missing - no labels, no
//!   measurement - is unmeasured and fails; a corpus without labels is gated,
//!   not skipped.
//! * **Fresh.** The runner refuses a DevMap that lacks any commit in
//!   `corpora.json.record_must_include` (S2 and the language lanes). Replaced
//!   rows move to `record.superseded`; `record.open_gates` lists every gate the
//!   committed record does not meet, and CI checks that list against the record.
//!
//! Run it before any DevMap release and after a change to `treesitter.rs`,
//! `langcalls/`, `langdecl/`, `resolver.rs` or `liveness.rs` that touches the
//! language. `the_scorer_*` below run in CI over a synthetic corpus so the
//! scorer itself is never the unmeasured part.

mod common;

include!("../../testsupport/registry_stubs.rs");

use common::Built;
use devmap_analyze::dead_tier::in_confident_branch;
use devmap_analyze::record_identity::{is_evidence_category, is_identity_hash};
use devmap_analyze::{DeadSymbolReport, COVERAGE_LOSS_REASON};
use devmap_extract::model::{EdgeKind, SymbolKind};
use devmap_resolve::UNATTRIBUTED_LABELS;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

const CONFIDENT_PRECISION_FLOOR: f64 = 0.95;
const HONEST_MISS_FLOOR: f64 = 0.98;
const DEAD_FP_CEILING: f64 = 0.05;
/// How many ids (or malformed-label reasons) a `dead_unmeasured` block lists.
const UNMEASURED_SAMPLE_CAP: usize = 5;
const PRECISION_TOLERANCE: f64 = 0.01;
const RECALL_TOLERANCE: f64 = 0.02;
const HIGH_MILLIS: i64 = 900;
/// S2's contract: a UniqueGlobal edge (a bare-name bind with no other
/// evidence) is right at least this often.
const UNIQUE_GLOBAL_PRECISION_FLOOR: f64 = 0.95;

/// The recall keys `corpora.json` must carry, floor and target alike.
const RECALL_KEYS: [&str; 9] = [
    "go",
    "python",
    "typescript",
    "rust_free_self",
    "rust_non_self",
    "swift",
    "kotlin",
    "c",
    "java",
];

/// The lowest each recall *floor* (the E3 baseline: today's measurement minus
/// two points) may ever be. A language card raises its floor in its own
/// change; nothing lowers one. Lowering `corpora.json` below this fails
/// `no_recall_floor_or_card_target_is_ever_lowered`.
const MIN_RECALL_FLOORS_PERCENT: [(&str, f64); 9] = [
    ("go", 95.0),
    ("python", 78.0),
    ("typescript", 67.0),
    ("rust_free_self", 91.0),
    ("rust_non_self", 46.0),
    ("swift", 80.0),
    ("kotlin", 60.0),
    ("c", 60.0),
    ("java", 60.0),
];

/// The recall each language card claims (audit 2026-10-13). These are gated
/// absolutely: below target, or unmeasured, fails.
const MIN_RECALL_TARGETS_PERCENT: [(&str, f64); 9] = [
    ("go", 95.0),
    ("python", 88.0),
    ("typescript", 85.0),
    ("rust_free_self", 95.0),
    ("rust_non_self", 75.0),
    ("swift", 90.0),
    ("kotlin", 85.0),
    ("c", 85.0),
    ("java", 85.0),
];

fn accuracy_root() -> PathBuf {
    common::accuracy_root()
}

fn record_path() -> PathBuf {
    accuracy_root().join("record.json")
}

// ------------------------------------------------------------------- pins

#[derive(Debug, Clone)]
struct Pin {
    name: String,
    commit: String,
    languages: Vec<String>,
}

/// What the record is gated on, from `corpora.json`.
#[derive(Debug, Clone)]
struct Gates {
    /// E3 baseline floors, held as a ratchet against the previous record.
    floors: BTreeMap<String, f64>,
    /// The language cards' recall targets, gated absolutely.
    targets: BTreeMap<String, f64>,
    /// DevMap commits a measurement must be taken on top of (S2 and every
    /// language lane). A row measured before them describes a DevMap that no
    /// longer exists.
    must_include: Vec<String>,
    /// Per corpus, the `parse_failed` baseline exactly as `corpora.json` spells
    /// it: the number of files that fail to parse on an idle machine. Kept raw
    /// so a negative or non-integer entry is refused as malformed by
    /// [`check_build`] rather than panicking the load or being coerced.
    parse_failed: BTreeMap<String, Value>,
}

fn rates(value: &Value, key: &str, path: &Path) -> BTreeMap<String, f64> {
    let table = value[key]
        .as_object()
        .unwrap_or_else(|| panic!("{}: no {key} object", path.display()));
    let out: BTreeMap<String, f64> = table
        .iter()
        .map(|(k, v)| {
            let pct = v
                .as_f64()
                .unwrap_or_else(|| panic!("{}: {key}.{k} is not a number", path.display()));
            (k.clone(), pct / 100.0)
        })
        .collect();
    for k in RECALL_KEYS {
        assert!(
            out.contains_key(k),
            "{}: {key} has no {k}; an ungated language is not a passing one",
            path.display()
        );
    }
    out
}

fn load_pins() -> (Vec<Pin>, Gates) {
    let path = accuracy_root().join("corpora.json");
    let raw = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    parse_pins(&raw, &path)
}

/// [`load_pins`] over the file's text, so a test can hand it any `corpora.json`.
/// Panics, loudly, on a duplicate corpus name: two pins under one name would
/// share a record row and an environment variable, and one would silently win.
fn parse_pins(raw: &str, path: &Path) -> (Vec<Pin>, Gates) {
    let value: Value =
        serde_json::from_str(raw).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let pins: Vec<Pin> = value["corpora"]
        .as_array()
        .expect("corpora is an array")
        .iter()
        .map(|c| Pin {
            name: c["name"].as_str().expect("name").to_string(),
            commit: c["commit"].as_str().expect("commit").to_string(),
            languages: c["languages"]
                .as_array()
                .expect("languages")
                .iter()
                .map(|l| l.as_str().expect("language").to_string())
                .collect(),
        })
        .collect();
    let mut seen = BTreeSet::new();
    for pin in &pins {
        assert!(
            seen.insert(env_name(&pin.name)),
            "{}: duplicate corpus name {:?} (or two names sharing the variable {}); each pin needs its own",
            path.display(),
            pin.name,
            env_name(&pin.name)
        );
    }
    let must_include: Vec<String> = value["record_must_include"]
        .as_array()
        .unwrap_or_else(|| panic!("{}: no record_must_include array", path.display()))
        .iter()
        .map(|c| {
            c["commit"]
                .as_str()
                .unwrap_or_else(|| {
                    panic!(
                        "{}: record_must_include row {c} has no commit",
                        path.display()
                    )
                })
                .to_string()
        })
        .collect();
    assert!(
        !must_include.is_empty(),
        "{}: record_must_include is empty, so a stale record cannot be told from a fresh one",
        path.display()
    );
    let parse_failed = value["corpora"]
        .as_array()
        .expect("corpora is an array")
        .iter()
        .filter_map(|c| {
            let baseline = c.get("parse_failed")?.clone();
            Some((c["name"].as_str()?.to_string(), baseline))
        })
        .collect();
    let gates = Gates {
        floors: rates(&value, "recall_floors_percent", path),
        targets: rates(&value, "recall_targets_percent", path),
        must_include,
        parse_failed,
    };
    (pins, gates)
}

fn env_name(corpus: &str) -> String {
    let upper: String = corpus
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("DEVMAP_CORPUS_{upper}")
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| format!("git {args:?}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Refuses any checkout that is not the pinned commit, clean.
fn verify_pin(dir: &Path, pin: &Pin) -> Result<(), String> {
    let head = git(dir, &["rev-parse", "HEAD"])?;
    if head != pin.commit {
        return Err(format!(
            "{} is at {head}, not the pinned {}: a record measured elsewhere is not the record",
            pin.name, pin.commit
        ));
    }
    let dirty = git(dir, &["status", "--porcelain", "--untracked-files=no"])?;
    if !dirty.is_empty() {
        return Err(format!(
            "{} has uncommitted changes to tracked files; refusing to measure",
            pin.name
        ));
    }
    Ok(())
}

// ----------------------------------------------------------------- labels

#[derive(Debug, Default)]
struct Labels {
    /// A DevMap edge a reader judged: `caller -> callee`, right or wrong.
    edges: Vec<EdgeLabel>,
    /// A call site whose true callee a reader determined.
    recall: Vec<RecallLabel>,
    /// A dead-code row a reader classified.
    dead: Vec<DeadLabel>,
    /// What a type checker bound, per language: judges every confident edge
    /// from a caller it read, with no per-edge label.
    oracle: Vec<OracleLabel>,
}

/// A type checker's account of one language: every use of an in-repo function
/// or method it bound, from every caller it read. Unlike [`EdgeLabel`] it is a
/// function of the corpus alone, so it does not go stale when DevMap's edges
/// move: an edge is judged right when the oracle bound the same pair, wrong
/// when it did not.
#[derive(Debug)]
struct OracleLabel {
    language: String,
    /// What the oracle judges, from [`ORACLE_JUDGES`]. An oracle file written
    /// before the field judges calls only, so its corpora's numbers stay put
    /// when another oracle widens.
    judges: BTreeSet<String>,
    /// Every caller id the oracle read. An edge from any other caller (a
    /// build-tagged file the oracle did not load) is not judged at all.
    covered_callers: BTreeSet<String>,
    /// `(caller, callee)` for every use the oracle bound; an interface method
    /// use also binds the caller to each in-repo implementation.
    uses: BTreeSet<(String, String)>,
    /// Every type whose heritage the oracle states in full. An Extends or
    /// Implements edge is judged only between two of them.
    heritage_types: BTreeSet<String>,
    /// `(type, base, kind)`: `type` embeds `base` (`embeds`, an Extends edge)
    /// or implements it (`implements`, an Implements edge).
    heritage: BTreeSet<(String, String, String)>,
    /// `(registrar, handler)` uses only the `routes` family reads: a function
    /// that passes a function literal as a route's handler uses itself as that
    /// handler, since the literal's body is its code. Never read for `calls`,
    /// where a function binding itself is still a wrong edge.
    route_uses: BTreeSet<(String, String)>,
}

/// The judgements an oracle may declare: `calls` (a Calls/References edge to
/// a function or method from a covered caller), `heritage` (an Extends or
/// Implements edge between two `heritage_types`) and `routes` (a HandlesRoute
/// edge, judged as a use from the function whose span holds the route).
const ORACLE_JUDGES: &[&str] = &["calls", "heritage", "routes"];

/// The heritage fact an edge kind claims, or `None` for an edge that is not
/// heritage.
fn heritage_fact(kind: EdgeKind) -> Option<&'static str> {
    match kind {
        EdgeKind::Extends => Some("embeds"),
        EdgeKind::Implements => Some("implements"),
        _ => None,
    }
}

#[derive(Debug)]
struct EdgeLabel {
    language: String,
    caller: String,
    callee: String,
    correct: bool,
}

#[derive(Debug)]
struct RecallLabel {
    language: String,
    /// Reporting class: a construct name, or `free_self` / `non_self` for Rust.
    construct: String,
    caller: String,
    /// The name written at the call site.
    name: String,
    /// The true in-repo callee symbol id; `a|b` when an edge to any one of
    /// them is the call (an interface method or one of its implementations).
    truth: String,
    /// Where the row is written, `<rel>:<start>-<end>` (0-based bytes, end
    /// exclusive): the whole call expression for a call. `None` for a
    /// labeller that does not emit sites.
    site: Option<LabelSite>,
    /// `call` or `value` (a function or method used as a value), as the
    /// labeller read it from the syntax; `None` when it does not say.
    form: Option<String>,
}

/// A recall row's site: a byte range in one file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LabelSite {
    file: String,
    start: usize,
    end: usize,
}

/// Parses `<rel>:<start>-<end>` with start < end.
fn parse_site(site: &str) -> Result<LabelSite, String> {
    let bad = || format!("recall site {site:?} is not <rel>:<start>-<end> with start < end");
    let (file, range) = site.rsplit_once(':').ok_or_else(bad)?;
    let (start, end) = range.split_once('-').ok_or_else(bad)?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if file.is_empty() || !digits(start) || !digits(end) {
        return Err(bad());
    }
    let (start, end): (usize, usize) = (
        start.parse().map_err(|_| bad())?,
        end.parse().map_err(|_| bad())?,
    );
    if start >= end {
        return Err(bad());
    }
    Ok(LabelSite {
        file: file.to_string(),
        start,
        end,
    })
}

#[derive(Debug)]
struct DeadLabel {
    language: String,
    id: String,
    truly_dead: bool,
    /// A reader could not settle it: listed in the record, scored as neither
    /// right nor wrong.
    unsure: bool,
    /// `h:` plus twelve hex digits of the SHA-256 of `id`, computed beside the
    /// corpus. Required for every corpus but DevCouncil's own.
    symbol_hash: Option<String>,
    /// One of `record_identity::EVIDENCE_CATEGORIES`. Required likewise.
    category: Option<String>,
    /// The labeller's prose; only DevCouncil's own (public) rows carry it on.
    evidence: Option<String>,
}

/// The one corpus whose rows stay readable in the committed record.
const OWN_CORPUS: &str = "DevCouncil";

/// The `labelled_rows[]` entry for a dead label that matched a row at `tier`.
///
/// A private corpus's row carries `symbol_hash` and `category` from the labels
/// and nothing else of the labeller's: a label missing either, or carrying one
/// that fails the shared shape check, is an error and never falls back to the
/// raw id or prose. The error names the corpus, language and label index, not
/// the offending string.
fn labelled_row(
    corpus: &str,
    lang: &str,
    index: usize,
    l: &DeadLabel,
    tier: &str,
) -> Result<Value, String> {
    let at = format!("{corpus} {lang} dead label {index}");
    let verdict = if l.unsure {
        "unsure"
    } else if l.truly_dead {
        "dead_true"
    } else {
        "dead_false"
    };
    let (symbol, evidence) = if corpus == OWN_CORPUS {
        let evidence = l
            .evidence
            .clone()
            .ok_or_else(|| format!("{at}: `evidence` is missing"))?;
        (l.id.clone(), evidence)
    } else {
        let symbol = l
            .symbol_hash
            .as_deref()
            .filter(|h| is_identity_hash(h))
            .ok_or_else(|| {
                format!(
                    "{at}: `symbol_hash` is missing or is not `h:` and twelve lowercase hex digits"
                )
            })?;
        let evidence = l
            .category
            .as_deref()
            .filter(|c| is_evidence_category(c))
            .ok_or_else(|| {
                format!("{at}: `category` is missing or is not an evidence category in the README")
            })?;
        (symbol.to_string(), evidence.to_string())
    };
    Ok(json!({ "symbol": symbol, "evidence": evidence, "verdict": verdict, "published": tier }))
}

fn parse_labels(raw: &str) -> Result<Labels, String> {
    let v: Value = serde_json::from_str(raw).map_err(|e| format!("labels are not JSON: {e}"))?;
    // A typo'd section name or a section that is not an array would otherwise
    // be read as "no labels of that kind" and quietly drop what was written.
    let sections = v
        .as_object()
        .ok_or_else(|| "labels are not a JSON object".to_string())?;
    for (name, section) in sections {
        if !["edges", "recall", "oracle", "dead"].contains(&name.as_str()) {
            return Err(format!(
                "unknown labels section {name:?} (the runner reads edges, recall, oracle, dead)"
            ));
        }
        if !section.is_array() {
            return Err(format!("labels section {name:?} is not an array"));
        }
    }
    let text = |o: &Value, k: &str| -> Result<String, String> {
        o[k].as_str()
            .map(str::to_string)
            .ok_or_else(|| format!("label {o} has no string {k:?}"))
    };
    let mut labels = Labels::default();
    for o in v["edges"].as_array().into_iter().flatten() {
        labels.edges.push(EdgeLabel {
            language: text(o, "language")?,
            caller: text(o, "caller")?,
            callee: text(o, "callee")?,
            correct: o["correct"]
                .as_bool()
                .ok_or_else(|| format!("label {o} has no bool correct"))?,
        });
    }
    for o in v["recall"].as_array().into_iter().flatten() {
        labels.recall.push(RecallLabel {
            language: text(o, "language")?,
            construct: text(o, "construct")?,
            caller: text(o, "caller")?,
            name: text(o, "name")?,
            truth: text(o, "truth")?,
            site: match o.get("site") {
                None => None,
                Some(Value::String(s)) => Some(parse_site(s)?),
                Some(other) => {
                    return Err(format!("recall label {o} has a non-string site {other}"))
                }
            },
            form: match o.get("form") {
                None => None,
                Some(Value::String(f)) if f == "call" || f == "value" => Some(f.clone()),
                Some(other) => {
                    return Err(format!(
                        "recall label {o} has form {other}, not \"call\" or \"value\""
                    ))
                }
            },
        });
    }
    for o in v["dead"].as_array().into_iter().flatten() {
        labels.dead.push(DeadLabel {
            language: text(o, "language")?,
            id: text(o, "id")?,
            truly_dead: o["truly_dead"]
                .as_bool()
                .ok_or_else(|| format!("label {o} has no bool truly_dead"))?,
            unsure: o["unsure"].as_bool().unwrap_or(false),
            symbol_hash: o["symbol_hash"].as_str().map(str::to_string),
            category: o["category"].as_str().map(str::to_string),
            evidence: o["evidence"].as_str().map(str::to_string),
        });
    }
    let strings = |o: &Value, k: &str| -> Result<Vec<String>, String> {
        o[k].as_array()
            .ok_or_else(|| format!("oracle entry has no array {k:?}"))?
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| format!("oracle {k:?} holds a non-string: {v}"))
            })
            .collect()
    };
    for o in v["oracle"].as_array().into_iter().flatten() {
        let language = text(o, "language")?;
        let judges: BTreeSet<String> = if o.get("judges").is_some() {
            strings(o, "judges")?.into_iter().collect()
        } else {
            BTreeSet::from(["calls".to_string()])
        };
        if let Some(bad) = judges.iter().find(|j| !ORACLE_JUDGES.contains(&j.as_str())) {
            return Err(format!(
                "oracle for {language} declares unknown judge {bad:?} (known: {ORACLE_JUDGES:?})"
            ));
        }
        let (heritage_types, mut heritage) = (BTreeSet::new(), BTreeSet::new());
        let heritage_types: BTreeSet<String> = if judges.contains("heritage") {
            strings(o, "heritage_types")?.into_iter().collect()
        } else {
            heritage_types
        };
        if judges.contains("heritage") {
            for h in o["heritage"].as_array().ok_or_else(|| {
                format!("oracle for {language} judges heritage but has no array \"heritage\"")
            })? {
                let (ty, base, kind) = (text(h, "type")?, text(h, "base")?, text(h, "kind")?);
                if !["embeds", "implements"].contains(&kind.as_str()) {
                    return Err(format!(
                        "heritage fact {h} has kind {kind:?}; the kinds are embeds and implements"
                    ));
                }
                if !heritage_types.contains(&ty) || !heritage_types.contains(&base) {
                    return Err(format!(
                        "heritage fact {h} names a type not in heritage_types"
                    ));
                }
                heritage.insert((ty, base, kind));
            }
        }
        let covered_callers: BTreeSet<String> =
            strings(o, "covered_callers")?.into_iter().collect();
        let mut route_uses = BTreeSet::new();
        if let Some(listed) = o.get("route_uses") {
            if !judges.contains("routes") {
                return Err(format!(
                    "oracle for {language} lists route_uses but does not judge routes"
                ));
            }
            for u in listed
                .as_array()
                .ok_or_else(|| format!("oracle for {language}: route_uses is not an array"))?
            {
                let caller = text(u, "caller")?;
                if !covered_callers.contains(&caller) {
                    return Err(format!(
                        "oracle route use {u} is from a caller not in covered_callers"
                    ));
                }
                route_uses.insert((caller, text(u, "callee")?));
            }
        }
        let mut uses = BTreeSet::new();
        for u in o["uses"]
            .as_array()
            .ok_or_else(|| format!("oracle entry for {language} has no array \"uses\""))?
        {
            let caller = text(u, "caller")?;
            if !covered_callers.contains(&caller) {
                return Err(format!(
                    "oracle use {u} is from a caller not in covered_callers"
                ));
            }
            for callee in std::iter::once(text(u, "callee")?).chain(strings(u, "impls")?) {
                uses.insert((caller.clone(), callee));
            }
        }
        labels.oracle.push(OracleLabel {
            language,
            judges,
            covered_callers,
            uses,
            heritage_types,
            heritage,
            route_uses,
        });
    }
    Ok(labels)
}

fn load_labels(corpus_dir: &Path, name: &str) -> Result<Option<Labels>, String> {
    let path = std::env::var_os(format!("{}_LABELS", env_name(name)))
        .map(PathBuf::from)
        .unwrap_or_else(|| corpus_dir.join(".devmap-accuracy/labels.json"));
    match std::fs::read_to_string(&path) {
        Ok(raw) => parse_labels(&raw)
            .map(Some)
            .map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

// ---------------------------------------------------------------- scoring

fn language_of(path: &str) -> String {
    match devmap_extract::languages::detect_language(Path::new(path)) {
        "tsx" | "javascript" | "jsx" => "typescript".to_string(),
        other => other.to_string(),
    }
}

fn is_use(kind: EdgeKind) -> bool {
    !matches!(
        kind,
        EdgeKind::Contains | EdgeKind::MemberOf | EdgeKind::Imports | EdgeKind::Defines
    )
}

#[derive(Default)]
struct Counts {
    correct: usize,
    total: usize,
}

impl Counts {
    fn record(&mut self, ok: bool) {
        self.total += 1;
        self.correct += usize::from(ok);
    }
    fn rate(&self) -> Option<f64> {
        (self.total > 0).then(|| self.correct as f64 / self.total as f64)
    }
    fn json(&self) -> Value {
        json!({ "correct": self.correct, "total": self.total, "rate": self.rate() })
    }
}

/// Last `.`/`:`-separated segment of a symbol or call name.
///
/// A name that ends in a separator (an Objective-C selector `doThing:with:`)
/// has an empty last segment; it stays whole, so it is never equal to every
/// other such name.
fn last_segment(name: &str) -> &str {
    match name.rsplit(['.', ':']).next() {
        Some(segment) if !segment.is_empty() => segment,
        _ => name,
    }
}

/// Recall sites whose truth edge is absent, split by what DevMap did instead.
/// `recorded`: an unattributed ledger row names the call. `silent`: no ledger
/// row and no edge at all. `wrongly_bound`: a HIGH edge for that call name to a
/// non-truth target - precision's defect, reported here but kept out of the
/// rate, which is `recorded / (recorded + silent)`.
#[derive(Default, Debug, PartialEq, Eq)]
struct HonestMiss {
    recorded: usize,
    silent: usize,
    wrongly_bound: usize,
}

impl HonestMiss {
    fn rate(&self) -> Option<f64> {
        let denominator = self.recorded + self.silent;
        (denominator > 0).then(|| self.recorded as f64 / denominator as f64)
    }
    /// `absent` keeps its meaning (every site whose truth edge is missing) so
    /// rows committed before the split stay comparable.
    fn json(&self) -> Value {
        json!({
            "recorded": self.recorded,
            "silent": self.silent,
            "wrongly_bound": self.wrongly_bound,
            "absent": self.recorded + self.silent + self.wrongly_bound,
            "rate": self.rate(),
        })
    }
}

fn tier_label(r: &DeadSymbolReport) -> &'static str {
    if in_confident_branch(f64::from(r.confidence), r.exemption_reason.as_deref()) {
        "0.9"
    } else {
        "0.4"
    }
}

/// Label-free structure per language.
fn structure(built: &Built, languages: &[String]) -> BTreeMap<String, Value> {
    let mut by_kind: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    let mut high: BTreeMap<String, usize> = BTreeMap::new();
    for edge in built
        .resolution
        .edges
        .iter()
        .filter(|e| is_use(e.edge_kind))
    {
        let lang = language_of(&edge.source_file);
        let kind = edge
            .resolution
            .as_ref()
            .map_or("none", |r| r.kind().label())
            .to_string();
        *by_kind
            .entry(lang.clone())
            .or_default()
            .entry(kind)
            .or_default() += 1;
        if edge.confidence.to_millis() >= HIGH_MILLIS {
            *high.entry(lang).or_default() += 1;
        }
    }
    let mut unresolved: BTreeMap<String, BTreeMap<&'static str, usize>> = BTreeMap::new();
    for u in &built.resolution.unresolved {
        *unresolved
            .entry(language_of(&u.source_file))
            .or_default()
            .entry(u.class.label())
            .or_default() += 1;
    }
    let mut dead: BTreeMap<String, BTreeMap<&'static str, usize>> = BTreeMap::new();
    for r in built.analysis.dead_symbols.iter().filter(|r| !r.is_exempt) {
        *dead
            .entry(language_of(&r.file_path))
            .or_default()
            .entry(tier_label(r))
            .or_default() += 1;
    }
    let rate = &built.analysis.resolution_rate.by_language;

    languages
        .iter()
        .map(|lang| {
            let kinds = by_kind.get(lang).cloned().unwrap_or_default();
            let unres = unresolved.get(lang).cloned().unwrap_or_default();
            let attributed: usize = kinds.values().sum();
            let unattributed: usize = unres
                .iter()
                .filter(|(label, _)| UNATTRIBUTED_LABELS.contains(label))
                .map(|(_, n)| n)
                .sum();
            (
                lang.clone(),
                json!({
                    "use_edges": attributed,
                    "use_edges_by_resolution": kinds,
                    "high_confidence_edges": high.get(lang).copied().unwrap_or(0),
                    "ambiguous_global_edges": kinds.get("AmbiguousGlobal").copied().unwrap_or(0),
                    "unresolved_rows_by_class": unres,
                    "unattributed_rows": unattributed,
                    "net_resolution_permille": rate.get(lang).and_then(|r| r.net_permille),
                    "dead_rows_by_tier": dead.get(lang).cloned().unwrap_or_default(),
                }),
            )
        })
        .collect()
}

/// One edge an oracle may judge: its strongest confidence and resolution
/// over duplicates, the caller's language, and its kind.
struct Judgeable {
    millis: i64,
    kind: &'static str,
    lang: String,
    edge_kind: EdgeKind,
}

/// Each route node id, mapped to the function that registers it: the
/// innermost Function or Method whose span holds the route's span, or the file
/// for a route registered outside every function. Read from the build's own
/// extractions, so it judges where DevMap says the route is.
fn route_registrars(built: &Built) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for x in &built.extractions {
        for route in &x.routes {
            let registrar = x
                .symbols
                .iter()
                .filter(|s| {
                    matches!(s.kind, SymbolKind::Function | SymbolKind::Method)
                        && s.span.start_byte <= route.span.start_byte
                        && route.span.end_byte <= s.span.end_byte
                })
                .min_by_key(|s| s.span.end_byte - s.span.start_byte)
                .map_or_else(|| x.file_path.clone(), |s| s.qualified_name.clone());
            out.insert(route.node_id(&x.file_path), registrar);
        }
    }
    out
}

/// What `labels` say about this build, per language. Fails loudly on a label
/// that no longer matches the graph: a stale label scored as a miss would
/// quietly turn a moved symbol into a regression.
fn score_labels(
    corpus: &str,
    built: &Built,
    labels: &Labels,
    languages: &[String],
) -> Result<BTreeMap<String, Value>, String> {
    let mut edge_conf: BTreeMap<(&str, &str), (i64, &'static str)> = BTreeMap::new();
    let mut any_edge: BTreeSet<(&str, &str)> = BTreeSet::new();
    // `(caller, last segment of the target's name)` -> targets, for every HIGH
    // call edge: what a recall site was bound to when its truth edge is absent.
    // Read from the build's edges; labels only say whether one was right.
    let mut high_bound: BTreeMap<(&str, &str), BTreeSet<&str>> = BTreeMap::new();
    for e in built
        .resolution
        .edges
        .iter()
        .filter(|e| is_use(e.edge_kind))
    {
        any_edge.insert((e.source_symbol.as_str(), e.target_symbol.as_str()));
        if matches!(e.edge_kind, EdgeKind::Calls | EdgeKind::References)
            && e.confidence.to_millis() >= HIGH_MILLIS
        {
            high_bound
                .entry((e.source_symbol.as_str(), last_segment(&e.target_symbol)))
                .or_default()
                .insert(e.target_symbol.as_str());
        }
        let kind = e.resolution.as_ref().map_or("none", |r| r.kind().label());
        let entry = edge_conf
            .entry((e.source_symbol.as_str(), e.target_symbol.as_str()))
            .or_insert((e.confidence.to_millis(), kind));
        if e.confidence.to_millis() > entry.0 {
            *entry = (e.confidence.to_millis(), kind);
        }
    }
    // Every extracted call by its exact span, and every ledger row that
    // carries one by its span: what a labelled call site is judged against.
    let call_spans: BTreeSet<(&str, usize, usize)> = built
        .extractions
        .iter()
        .flat_map(|x| {
            x.calls
                .iter()
                .map(move |c| (x.file_path.as_str(), c.span.start_byte, c.span.end_byte))
        })
        .collect();
    let mut ledger_at: BTreeMap<(&str, usize, usize), &'static str> = BTreeMap::new();
    for u in &built.resolution.unresolved {
        if let Some(site) = u.site {
            ledger_at.insert(
                (u.source_file.as_str(), site.start, site.end),
                u.class.label(),
            );
        }
    }
    let mut ledger: BTreeMap<&str, Vec<(&str, &'static str)>> = BTreeMap::new();
    for u in &built.resolution.unresolved {
        ledger
            .entry(u.source_symbol.as_str())
            .or_default()
            .push((u.callee_name.as_str(), u.class.label()));
    }
    // Every dead row by id: its tier, and the language of its file.
    let mut dead_tier: BTreeMap<String, (&'static str, String)> = BTreeMap::new();
    // Per language, the dead rows below the confident tier by the reason they
    // carry: what `dead_empty_tier` reports when no row reached 0.9.
    let mut below_by_reason: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    for r in built.analysis.dead_symbols.iter().filter(|r| !r.is_exempt) {
        let tier = tier_label(r);
        dead_tier.insert(
            format!("{}::{}", r.file_path, r.symbol_name),
            (tier, language_of(&r.file_path)),
        );
        if tier != "0.9" {
            *below_by_reason
                .entry(language_of(&r.file_path))
                .or_default()
                .entry(
                    r.exemption_reason
                        .clone()
                        .unwrap_or_else(|| "none".to_string()),
                )
                .or_default() += 1;
        }
    }
    // What an oracle may judge: the strongest edge per (judgement, source,
    // target). `calls`: a Calls/References edge from a caller in `lang` to a
    // function or method. `heritage`: an Extends/Implements edge, judged as
    // the embeds/implements fact its kind claims. `routes`: a HandlesRoute
    // edge, judged as a use from the route's registrar. Which of them a given
    // oracle judges is what it declares; the structural kinds are judged by
    // none.
    let callable: BTreeSet<&str> = built
        .extractions
        .iter()
        .flat_map(|x| &x.symbols)
        .filter(|s| matches!(s.kind, SymbolKind::Function | SymbolKind::Method))
        .map(|s| s.qualified_name.as_str())
        .collect();
    let registrars = route_registrars(built);
    let mut judgeable: BTreeMap<(&'static str, &str, &str), Judgeable> = BTreeMap::new();
    for e in &built.resolution.edges {
        let family = if matches!(e.edge_kind, EdgeKind::Calls | EdgeKind::References)
            && callable.contains(e.target_symbol.as_str())
        {
            "calls"
        } else if heritage_fact(e.edge_kind).is_some() {
            "heritage"
        } else if e.edge_kind == EdgeKind::HandlesRoute {
            "routes"
        } else {
            continue;
        };
        let kind = e.resolution.as_ref().map_or("none", |r| r.kind().label());
        let millis = e.confidence.to_millis();
        let entry = judgeable
            .entry((family, e.source_symbol.as_str(), e.target_symbol.as_str()))
            .or_insert(Judgeable {
                millis,
                kind,
                lang: language_of(&e.source_file),
                edge_kind: e.edge_kind,
            });
        if millis > entry.millis {
            entry.millis = millis;
            entry.kind = kind;
        }
    }

    let mut out = BTreeMap::new();
    for lang in languages {
        let has_labels = labels.edges.iter().any(|l| &l.language == lang)
            || labels.recall.iter().any(|l| &l.language == lang)
            || labels.dead.iter().any(|l| &l.language == lang)
            || labels.oracle.iter().any(|l| &l.language == lang);
        // Labels that say nothing about a pinned language leave it
        // unmeasured: no row, so `claim_gates` reports it as such. An empty
        // row would read as measured.
        if !has_labels {
            continue;
        }
        let mut confident = Counts::default();
        let mut unique = Counts::default();
        let mut judged: BTreeMap<&str, Counts> = ORACLE_JUDGES
            .iter()
            .map(|j| (*j, Counts::default()))
            .collect();
        let hand_labelled: BTreeSet<(&str, &str)> = labels
            .edges
            .iter()
            .filter(|l| &l.language == lang)
            .map(|l| (l.caller.as_str(), l.callee.as_str()))
            .collect();
        for oracle in labels.oracle.iter().filter(|o| &o.language == lang) {
            for ((family, source, target), j) in &judgeable {
                if &j.lang != lang
                    || !oracle.judges.contains(*family)
                    || hand_labelled.contains(&(*source, *target))
                {
                    continue;
                }
                let correct = match *family {
                    "calls" => {
                        if !oracle.covered_callers.contains(*source) {
                            continue;
                        }
                        oracle
                            .uses
                            .contains(&((*source).to_string(), (*target).to_string()))
                    }
                    "heritage" => {
                        if !oracle.heritage_types.contains(*source)
                            || !oracle.heritage_types.contains(*target)
                        {
                            continue;
                        }
                        let fact = heritage_fact(j.edge_kind).unwrap_or_default();
                        oracle.heritage.contains(&(
                            (*source).to_string(),
                            (*target).to_string(),
                            fact.to_string(),
                        ))
                    }
                    _ => {
                        // A route whose registrar the build cannot place, or
                        // one the oracle did not read, is not judged.
                        let Some(registrar) = registrars.get(*source) else {
                            continue;
                        };
                        if !oracle.covered_callers.contains(registrar.as_str()) {
                            continue;
                        }
                        let pair = (registrar.clone(), (*target).to_string());
                        oracle.uses.contains(&pair) || oracle.route_uses.contains(&pair)
                    }
                };
                judged.entry(*family).or_default().record(correct);
                if j.millis >= HIGH_MILLIS {
                    confident.record(correct);
                }
                if j.kind == "UniqueGlobal" {
                    unique.record(correct);
                }
            }
        }
        for l in labels.edges.iter().filter(|l| &l.language == lang) {
            let Some((millis, kind)) = edge_conf.get(&(l.caller.as_str(), l.callee.as_str()))
            else {
                return Err(format!(
                    "edge label {} -> {} ({lang}) matches no edge in this build; regenerate the labels",
                    l.caller, l.callee
                ));
            };
            if *millis >= HIGH_MILLIS {
                confident.record(l.correct);
            }
            if *kind == "UniqueGlobal" {
                unique.record(l.correct);
            }
        }

        let mut by_construct: BTreeMap<&str, Counts> = BTreeMap::new();
        let mut honest = HonestMiss::default();
        // An edge a hand label says is right, or an oracle that read the
        // caller bound.
        let judged_correct = |caller: &str, callee: &str| {
            labels.edges.iter().any(|e| {
                &e.language == lang && e.correct && e.caller == caller && e.callee == callee
            }) || labels.oracle.iter().any(|o| {
                &o.language == lang
                    && o.covered_callers.contains(caller)
                    && o.uses.contains(&(caller.to_string(), callee.to_string()))
            })
        };
        for l in labels.recall.iter().filter(|l| &l.language == lang) {
            let present = l
                .truth
                .split('|')
                .any(|truth| any_edge.contains(&(l.caller.as_str(), truth)));
            by_construct
                .entry(l.construct.as_str())
                .or_default()
                .record(present);
            if !present {
                let recorded = ledger.get(l.caller.as_str()).is_some_and(|rows| {
                    rows.iter().any(|(name, class)| {
                        UNATTRIBUTED_LABELS.contains(class) && last_segment(name) == l.name
                    })
                });
                // A HIGH edge from this caller for this call name, none of
                // which a label or the oracle judged correct, is a wrong
                // binding: neither an honest nor a silent miss. (Edge labels
                // and the oracle debit precision for it only where they judge
                // that edge.) A (caller, name) pair cannot tell two call sites
                // of one name apart, so a correct same-name edge elsewhere in
                // the caller leaves a missing site silent, never wrongly bound.
                let wrongly_bound = high_bound
                    .get(&(l.caller.as_str(), l.name.as_str()))
                    .is_some_and(|targets| {
                        !targets
                            .iter()
                            .any(|target| judged_correct(&l.caller, target))
                    });
                if wrongly_bound {
                    honest.wrongly_bound += 1;
                } else if recorded {
                    honest.recorded += 1;
                } else {
                    honest.silent += 1;
                }
            }
        }

        let site_recall = score_site_recall(lang, labels, &any_edge, &call_spans, &ledger_at)?;

        // The confident tier is always written, so a row has the shape
        // `dead_tier_eligibility.rs` reads. A confident-branch row nobody
        // labelled, and a label that cannot be written safely, are not scored
        // and are never a pass: both are counted and reported as unmeasured
        // (`dead_unmeasured`), the run goes on, and `dead_fp_rate` then reads
        // the language's dead gate as unmeasured instead of a rate over a
        // subset.
        let mut dead_fp: BTreeMap<&str, (usize, usize)> = BTreeMap::from([("0.9", (0, 0))]);
        let mut labelled_rows = Vec::new();
        let mut unsure = 0;
        let mut malformed: Vec<String> = Vec::new();
        let mut malformed_ids: BTreeSet<&str> = BTreeSet::new();
        let mut well_formed_ids: BTreeSet<&str> = BTreeSet::new();
        for (index, l) in labels
            .dead
            .iter()
            .filter(|l| &l.language == lang)
            .enumerate()
        {
            // Every label is checked, matched or not, so one that could not be
            // written safely is reported rather than waiting for the build to
            // reach it.
            let tier = dead_tier.get(&l.id).map(|(tier, _)| *tier);
            match labelled_row(corpus, lang, index, l, tier.unwrap_or("none")) {
                Err(why) => {
                    malformed.push(why);
                    malformed_ids.insert(l.id.as_str());
                }
                Ok(row) => {
                    well_formed_ids.insert(l.id.as_str());
                    if let Some(tier) = tier {
                        labelled_rows.push(row);
                        if l.unsure {
                            unsure += 1;
                        } else {
                            let entry = dead_fp.entry(tier).or_default();
                            entry.1 += 1;
                            entry.0 += usize::from(!l.truly_dead);
                        }
                    }
                }
            }
        }
        // A row whose label is malformed is counted once, as malformed.
        let unlabelled: Vec<&str> = dead_tier
            .iter()
            .filter(|(id, (tier, of))| {
                *tier == "0.9"
                    && of == lang
                    && !well_formed_ids.contains(id.as_str())
                    && !malformed_ids.contains(id.as_str())
            })
            .map(|(id, _)| id.as_str())
            .collect();
        // A private corpus's raw ids never reach the committed record; its
        // sample goes to the run's output instead.
        let sample: Vec<&str> = unlabelled
            .iter()
            .take(UNMEASURED_SAMPLE_CAP)
            .copied()
            .collect();
        if !unlabelled.is_empty() {
            eprintln!(
                "{corpus} {lang}: {} confident-branch dead row(s) have no dead label and are unmeasured (first {}): {}",
                unlabelled.len(),
                sample.len(),
                sample.join(", ")
            );
        }
        let malformed_sample: Vec<&String> = malformed.iter().take(UNMEASURED_SAMPLE_CAP).collect();
        let dead_unmeasured = json!({
            "unlabelled": unlabelled.len(),
            "unlabelled_sample": if corpus == OWN_CORPUS { json!(sample) } else { json!([]) },
            "malformed": malformed.len(),
            "malformed_sample": malformed_sample,
            "sample_cap": UNMEASURED_SAMPLE_CAP,
        });

        // Why the confident tier is empty, when it is: every dead row of the
        // language sits below it, counted by the reason that kept it there.
        let confident_rows = dead_tier
            .values()
            .filter(|(tier, of)| *tier == "0.9" && of == lang)
            .count();
        let dead_empty_tier = (confident_rows == 0).then(|| {
            let below = below_by_reason.get(lang).cloned().unwrap_or_default();
            json!({
                "why": format!(
                    "no {lang} dead row reached the 0.9 tier: {} row(s) sit below it, by the reason that capped them",
                    below.values().sum::<usize>()
                ),
                "below_by_reason": below,
            })
        });

        let recall_total: usize = by_construct.values().map(|c| c.total).sum();
        let recall_present: usize = by_construct.values().map(|c| c.correct).sum();
        let by_construct_json: Map<String, Value> = by_construct
            .iter()
            .map(|(k, c)| ((*k).to_string(), c.json()))
            .collect();
        out.insert(
            lang.clone(),
            json!({
                "confident_edge_precision": confident.json(),
                "unique_global_precision": unique.json(),
                "oracle_judged": judged
                    .iter()
                    .map(|(family, c)| ((*family).to_string(), c.json()))
                    .collect::<Map<String, Value>>(),
                "recall": {
                    "present": recall_present,
                    "total": recall_total,
                    "rate": (recall_total > 0).then(|| recall_present as f64 / recall_total as f64),
                    "by_construct": by_construct_json,
                },
                "site_recall": site_recall,
                "honest_miss": honest.json(),
                "dead_fp_by_tier": dead_fp
                    .iter()
                    .map(|(tier, (fp, rows))| ((*tier).to_string(), json!({ "false_positive": fp, "rows": rows })))
                    .collect::<Map<String, Value>>(),
                "labelled_rows": labelled_rows,
                "dead_unmeasured": dead_unmeasured,
                "dead_empty_tier": dead_empty_tier,
                "unsure": unsure,
            }),
        );
    }
    Ok(out)
}

/// Per-site recall over `lang`'s labelled call sites (owner ruling
/// 2026-11-29), beside pair recall and never gated.
///
/// A row is a call site the labeller marked `form: call`. It is present when
/// DevMap extracted a call at exactly its span, recorded no ledger row at that
/// span, and has a use edge from the caller to a truth. Edges carry no site, so
/// the last condition is the pair's: a call DevMap dropped with neither edge nor
/// ledger row, in a caller whose same truth is bound at another site, counts
/// present. Missing sites are split by why: no call extracted at the span, a
/// ledger row there (by class), or a call there with no truth edge from the
/// caller. A `form: value` row is excluded and counted. `None` (null) when the
/// language's rows carry no site and form; a part-sited language, or labels
/// whose every call site misses an extracted call, is an error.
fn score_site_recall(
    lang: &str,
    labels: &Labels,
    any_edge: &BTreeSet<(&str, &str)>,
    call_spans: &BTreeSet<(&str, usize, usize)>,
    ledger_at: &BTreeMap<(&str, usize, usize), &'static str>,
) -> Result<Value, String> {
    let rows: Vec<&RecallLabel> = labels
        .recall
        .iter()
        .filter(|l| l.language == lang)
        .collect();
    let sited = rows
        .iter()
        .filter(|l| l.site.is_some() && l.form.is_some())
        .count();
    if sited == 0 {
        return Ok(Value::Null);
    }
    if sited != rows.len() {
        return Err(format!(
            "{lang}: {sited} of {} recall labels carry a site and form; site recall needs all or none",
            rows.len()
        ));
    }
    let (mut total, mut present, mut not_extracted, mut no_truth_edge, mut values) =
        (0, 0, 0, 0, 0);
    let mut ledgered: BTreeMap<&str, usize> = BTreeMap::new();
    for l in rows {
        let site = l.site.as_ref().expect("checked above");
        if l.form.as_deref() == Some("value") {
            values += 1;
            continue;
        }
        let file_of_caller = l
            .caller
            .split_once("::")
            .map_or(l.caller.as_str(), |(f, _)| f);
        if site.file != file_of_caller {
            return Err(format!(
                "{lang}: recall site {}:{}-{} is not in the caller's file ({})",
                site.file, site.start, site.end, l.caller
            ));
        }
        total += 1;
        let at = (site.file.as_str(), site.start, site.end);
        if !call_spans.contains(&at) {
            not_extracted += 1;
        } else if let Some(class) = ledger_at.get(&at) {
            *ledgered.entry(class).or_default() += 1;
        } else if l
            .truth
            .split('|')
            .any(|truth| any_edge.contains(&(l.caller.as_str(), truth)))
        {
            present += 1;
        } else {
            no_truth_edge += 1;
        }
    }
    if total > 0 && not_extracted == total {
        return Err(format!(
            "{lang}: none of {total} labelled call sites is at the span of an extracted call; the labels' sites are not for this build"
        ));
    }
    Ok(json!({
        "present": present,
        "total": total,
        "rate": (total > 0).then(|| present as f64 / total as f64),
        "missing": {
            "not_extracted": not_extracted,
            "ledgered": ledgered,
            "no_truth_edge": no_truth_edge,
        },
        "excluded_value_uses": values,
    }))
}

// ------------------------------------------------------------------ gates

fn rate_of(row: &Value, path: &[&str]) -> Option<f64> {
    path.iter()
        .try_fold(row, |v, k| v.get(*k))
        .and_then(Value::as_f64)
}

/// Rows the dead gate could not score: confident-branch rows with no label plus
/// labels that were malformed.
///
/// `None` when the block is there but is not two non-negative integers: a
/// record that cannot be read is never read as "nothing unmeasured". An absent
/// block is 0, as the CLI reader (`dead_tier_eligibility.rs`) reads it; that
/// reader panics on the malformed forms, the runner turns them into an
/// unmeasured gate instead.
fn dead_unmeasured_count(row: &Value) -> Option<u64> {
    let block = &row["dead_unmeasured"];
    if block.is_null() {
        return Some(0);
    }
    let n = |k: &str| block[k].as_u64();
    n("unlabelled")?.checked_add(n("malformed")?)
}

/// What a row says about the 0.9-tier dead false-positive gate.
#[derive(Debug, PartialEq)]
enum DeadFp {
    /// Every confident row was labelled and there is at least one.
    Measured(f64),
    /// The corpus was labelled and scored, and no row reached the confident
    /// tier. It passes as zero false positives (owner ruling 2026-11-29: the
    /// gate asks whether a published 0.9 row is wrong, and none was
    /// published). It stays its own state, so the record and the gate output
    /// say the tier was empty rather than measured clean, and the row carries
    /// `dead_empty_tier`, which says why.
    EmptyTier,
    /// No labels, an unlabelled or malformed row, or a row that cannot be read.
    Unmeasured,
}

fn dead_fp_state(row: &Value) -> DeadFp {
    if dead_unmeasured_count(row) != Some(0) {
        return DeadFp::Unmeasured;
    }
    // Counts are non-negative integers and a false positive is one of the
    // rows; anything else is an unreadable record, not a rate.
    let tier = &row["dead_fp_by_tier"]["0.9"];
    let (Some(fp), Some(rows)) = (tier["false_positive"].as_u64(), tier["rows"].as_u64()) else {
        return DeadFp::Unmeasured;
    };
    if fp > rows {
        return DeadFp::Unmeasured;
    }
    if rows > 0 {
        DeadFp::Measured(fp as f64 / rows as f64)
    } else {
        DeadFp::EmptyTier
    }
}

/// The measured rate, `None` for both non-measured states.
fn dead_fp_rate(row: &Value) -> Option<f64> {
    match dead_fp_state(row) {
        DeadFp::Measured(rate) => Some(rate),
        DeadFp::EmptyTier | DeadFp::Unmeasured => None,
    }
}

/// The recall to hold against a `table` of floors or targets: Rust is gated on
/// its two classes separately, every other language on the overall rate.
/// `Err` when the table has no entry for the language: an ungated language
/// must be reported, never skipped.
fn recall_checks(
    lang: &str,
    row: &Value,
    table: &BTreeMap<String, f64>,
) -> Result<Vec<(String, Option<f64>, f64)>, String> {
    let keyed: Vec<(String, String, Option<f64>)> = if lang == "rust" {
        ["free_self", "non_self"]
            .iter()
            .map(|class| {
                (
                    format!("rust_{class}"),
                    format!("recall[{class}]"),
                    row["recall"]["by_construct"][*class]["rate"].as_f64(),
                )
            })
            .collect()
    } else {
        vec![(
            lang.to_string(),
            "recall".to_string(),
            rate_of(row, &["recall", "rate"]),
        )]
    };
    keyed
        .into_iter()
        .map(|(key, name, rate)| {
            table
                .get(&key)
                .map(|floor| (name, rate, *floor))
                .ok_or_else(|| {
                    format!("{lang}: corpora.json sets no recall for {key}, so it is ungated")
                })
        })
        .collect()
}

/// Every gate violation for one corpus language: [`regression_gates`] against
/// the previous row, then [`claim_gates`] against the cards' targets.
fn evaluate_gates(
    lang: &str,
    previous: Option<&Value>,
    current: &Value,
    measurement: Option<&Value>,
    gates: &Gates,
) -> Vec<String> {
    // Numbers carried from a row this run could not re-check are not evidence:
    // the unverifiable row fails by itself and its stale rates are not read.
    // Any non-null stamp counts, whatever its type: the CLI reader does the same.
    let stamp = &current["unverifiable"];
    if !stamp.is_null() {
        let reason = stamp
            .as_str()
            .map_or_else(|| stamp.to_string(), str::to_string);
        return vec![unverifiable_gate(lang, &reason)];
    }
    let mut out = regression_gates(lang, previous, current, &gates.floors);
    out.extend(claim_gates(lang, current, measurement, gates));
    out
}

/// The absolute claims the language cards and S2 make, which hold whatever the
/// previous record said: recall at or above the card's target, UniqueGlobal
/// precision >= 0.95, and no AmbiguousGlobal edge at all. Each is unmeasured -
/// and so failing - when the number it needs is missing: `current` is
/// `Value::Null` for a corpus without labels, `measurement` is `None` for a
/// language the label-free pass never measured.
fn claim_gates(
    lang: &str,
    current: &Value,
    measurement: Option<&Value>,
    gates: &Gates,
) -> Vec<String> {
    let mut out = Vec::new();
    match recall_checks(lang, current, &gates.targets) {
        Err(e) => out.push(e),
        Ok(checks) => {
            for (name, now, target) in checks {
                match now {
                    None => out.push(format!(
                        "{lang}: {name} card target {target:.3} is unmeasured (no labels), so it cannot pass"
                    )),
                    Some(v) if v < target => out.push(format!(
                        "{lang}: {name} {v:.3} is below the card target {target:.3}"
                    )),
                    Some(_) => {}
                }
            }
        }
    }

    let unique_edges = measurement
        .and_then(|m| m["use_edges_by_resolution"].as_object())
        .map(|kinds| {
            kinds
                .get("UniqueGlobal")
                .and_then(Value::as_u64)
                .unwrap_or(0)
        });
    match (
        rate_of(current, &["unique_global_precision", "rate"]),
        unique_edges,
    ) {
        // No UniqueGlobal edge exists to be wrong: nothing to judge.
        (None, Some(0)) => {}
        (None, _) => out.push(format!(
            "{lang}: UniqueGlobal precision is unmeasured (no labelled UniqueGlobal edge), so it cannot pass"
        )),
        (Some(v), _) if v < UNIQUE_GLOBAL_PRECISION_FLOOR => out.push(format!(
            "{lang}: UniqueGlobal precision {v:.3} is below {UNIQUE_GLOBAL_PRECISION_FLOOR:.3}"
        )),
        (Some(_), _) => {}
    }

    match measurement.and_then(|m| m["ambiguous_global_edges"].as_u64()) {
        None => out.push(format!(
            "{lang}: AmbiguousGlobal edges are unmeasured (no label-free measurement), so the =0 gate cannot pass"
        )),
        Some(0) => {}
        Some(n) => out.push(format!(
            "{lang}: {n} AmbiguousGlobal edge(s); S2 makes AmbiguousGlobal ledger-only, so the gate is 0"
        )),
    }
    out
}

/// Gate violations for one language row against the previous one.
///
/// Two kinds of gate. An *absolute* one (confident precision, honest-miss,
/// 0.9-tier dead false positives) is open whenever the number misses its
/// threshold, with or without a previous row: a first measurement is not a
/// pass. A *ratchet* one (the recall floors, which are the E3 baseline and not
/// a claim) must keep holding once it held, and otherwise may only stay put
/// within tolerance; each language card is what raises it. Both also may not
/// regress against `previous`. A gate whose number is `None` - no labels, no
/// sample - is reported as unmeasured, never as passed.
fn regression_gates(
    lang: &str,
    previous: Option<&Value>,
    current: &Value,
    floors: &BTreeMap<String, f64>,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut check = |name: &str,
                     now: Option<f64>,
                     before: Option<f64>,
                     floor: f64,
                     higher_is_better: bool,
                     tolerance: f64,
                     absolute: bool| {
        let Some(now) = now else {
            out.push(format!(
                "{lang}: {name} is unmeasured (no labels), so it cannot pass"
            ));
            return;
        };
        let meets = |v: f64| {
            if higher_is_better {
                v >= floor
            } else {
                v <= floor
            }
        };
        let held = before.is_some_and(meets);
        if held && !meets(now) {
            out.push(format!(
                "{lang}: {name} {now:.3} no longer meets {floor:.3}, which the previous record did"
            ));
        } else if absolute && !meets(now) {
            out.push(format!(
                "{lang}: {name} {now:.3} does not meet the absolute floor {floor:.3}"
            ));
        }
        if let Some(before) = before {
            let regressed = if higher_is_better {
                now < before - tolerance
            } else {
                now > before + tolerance
            };
            if regressed {
                out.push(format!(
                    "{lang}: {name} regressed {before:.3} -> {now:.3} (tolerance {tolerance:.3})"
                ));
            }
        }
    };

    check(
        "confident edge precision",
        rate_of(current, &["confident_edge_precision", "rate"]),
        previous.and_then(|p| rate_of(p, &["confident_edge_precision", "rate"])),
        CONFIDENT_PRECISION_FLOOR,
        true,
        PRECISION_TOLERANCE,
        true,
    );
    check(
        "honest-miss rate",
        rate_of(current, &["honest_miss", "rate"]),
        previous.and_then(|p| rate_of(p, &["honest_miss", "rate"])),
        HONEST_MISS_FLOOR,
        true,
        RECALL_TOLERANCE,
        true,
    );
    // An empty tier passes as zero false positives (owner ruling 2026-11-29);
    // an unmeasured one still fails below.
    let empty_tier = dead_fp_state(current) == DeadFp::EmptyTier;
    if !empty_tier {
        check(
            "0.9-tier dead false-positive rate",
            dead_fp_rate(current),
            previous.and_then(dead_fp_rate),
            DEAD_FP_CEILING,
            false,
            0.0,
            true,
        );
    }
    match recall_checks(lang, current, floors) {
        Err(e) => out.push(e),
        Ok(checks) => {
            for (name, now, floor) in checks {
                let before = previous.and_then(|p| {
                    recall_checks(lang, p, floors)
                        .ok()?
                        .into_iter()
                        .find(|(n, _, _)| *n == name)
                        .and_then(|(_, r, _)| r)
                });
                check(&name, now, before, floor, true, RECALL_TOLERANCE, false);
            }
        }
    }
    out
}

/// Maps a key in [`RECALL_KEYS`] to the language name used in `corpora.json`
/// pins (`rust_free_self` and `rust_non_self` are both covered by `"rust"`).
fn recall_key_language(key: &str) -> &str {
    match key {
        "rust_free_self" | "rust_non_self" => "rust",
        other => other,
    }
}

/// Every gate the committed `record` does not meet, over every pinned corpus
/// and language, whether or not this run measured it, plus any key in
/// [`RECALL_KEYS`] not covered by any pinned corpus. A row measured at a
/// DevMap commit that does not include every `gates.must_include` commit is
/// stale, and so is every number in it.
fn open_gates(record: &Value, pins: &[Pin], gates: &Gates) -> Vec<String> {
    let mut out = BTreeSet::new();
    let mut pinned_languages: BTreeSet<&str> = BTreeSet::new();
    let find = |list: &str, pin: &Pin| -> Option<Value> {
        record[list].as_array().and_then(|rows| {
            rows.iter()
                .find(|r| {
                    r["name"] == pin.name.as_str() && r["corpus_commit"] == pin.commit.as_str()
                })
                .cloned()
        })
    };
    for pin in pins {
        let measurement = find("measurements", pin);
        match &measurement {
            None => {
                out.insert(format!(
                    "{}: no label-free measurement at the pinned commit {}",
                    pin.name, pin.commit
                ));
            }
            Some(m) => {
                let included: BTreeSet<&str> = m["includes_commits"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                let missing: Vec<&str> = gates
                    .must_include
                    .iter()
                    .map(String::as_str)
                    .filter(|c| !included.contains(c))
                    .collect();
                if !missing.is_empty() {
                    out.insert(format!(
                        "{}: stale - measured at DevMap {} ({}), not shown to include {} required commit(s) (S2 and the language lanes); re-run the corpus runner",
                        pin.name,
                        m["devmap_commit"].as_str().unwrap_or("unknown"),
                        m["date"].as_str().unwrap_or("undated"),
                        missing.len()
                    ));
                }
            }
        }
        let labelled = find("corpora", pin);
        let previous = record["superseded"].as_array().and_then(|rows| {
            rows.iter()
                .rev()
                .find(|r| r["list"] == "corpora" && r["entry"]["name"] == pin.name.as_str())
                .map(|r| r["entry"].clone())
        });
        for lang in &pin.languages {
            pinned_languages.insert(lang.as_str());
            let current = labelled
                .as_ref()
                .map_or(Value::Null, |l| l["languages"][lang.as_str()].clone());
            let prev_row = previous
                .as_ref()
                .map(|p| &p["languages"][lang.as_str()])
                .filter(|v| !v.is_null());
            let lang_measurement = measurement
                .as_ref()
                .map(|m| &m["languages"][lang.as_str()])
                .filter(|v| !v.is_null());
            for f in evaluate_gates(lang, prev_row, &current, lang_measurement, gates) {
                out.insert(format!("{}: {f}", pin.name));
            }
        }
    }
    for key in RECALL_KEYS {
        let lang = recall_key_language(key);
        if !pinned_languages.contains(lang) {
            let floor = gates.floors.get(key).copied().unwrap_or(0.0);
            let target = gates.targets.get(key).copied().unwrap_or(0.0);
            out.insert(format!(
                "{key}: no pinned corpus in corpora.json covers {lang} (floor {floor:.3}, card target {target:.3} unmeasured), so it cannot pass"
            ));
        }
    }
    out.into_iter().collect()
}

// ---------------------------------------------------------------- the run

fn devmap_commit() -> String {
    git(
        Path::new(env!("CARGO_MANIFEST_DIR")),
        &["rev-parse", "HEAD"],
    )
    .unwrap_or_else(|_| "unknown".into())
}

fn today() -> String {
    Command::new("date")
        .arg("+%Y-%m-%d")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map_or_else(|| "unknown".into(), |s| s.trim().to_string())
}

fn load_record() -> Value {
    std::fs::read_to_string(record_path())
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_else(|| json!({ "schema": 1, "corpora": [], "measurements": [] }))
}

/// Refuses to measure with a DevMap that does not contain every required
/// commit: a record from before S2 or a language lane is not the record.
/// Returns the commits proven included, written into each measurement.
fn verify_devmap_includes(must_include: &[String]) -> Result<Vec<String>, String> {
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    for commit in must_include {
        let out = Command::new("git")
            .arg("-C")
            .arg(here)
            .args(["merge-base", "--is-ancestor", commit, "HEAD"])
            .output()
            .map_err(|e| format!("git merge-base: {e}"))?;
        match out.status.code() {
            Some(0) => {}
            Some(1) => {
                return Err(format!(
                    "this DevMap checkout does not include {commit}, which corpora.json requires of every record row"
                ))
            }
            _ => {
                return Err(format!(
                    "could not tell whether HEAD includes {commit}: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ))
            }
        }
    }
    Ok(must_include.to_vec())
}

/// What measuring one pinned corpus came to.
enum Outcome {
    /// Its `measurements` entry, and its `corpora` entry when it has labels.
    Measured(Value, Option<Value>),
    /// The build's own health refused the row; one line per cause, each ending
    /// in the retry command. Nothing about this corpus may reach the record.
    Refused(Vec<String>),
}

/// Most refused paths a refusal names. The total is carried beside them, the
/// same cap `devmap status` applies to `budget_refused.paths`.
const REFUSED_PATH_SAMPLE: usize = 50;

/// What a build says about its own parse health: the two numbers a row measured
/// on a degraded build must not be recorded without.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BuildStatus {
    /// Files still refused for the wall-clock parse budget after the serial
    /// retry (`budget_refused.total` in `devmap status --json`).
    budget_refused_total: usize,
    /// The first [`REFUSED_PATH_SAMPLE`] of them, sorted; the total is above.
    budget_refused_paths: Vec<String>,
    /// Files that failed to parse, budget refusals included
    /// (`ExtractionCoverage::parse_failed_files`, the count behind the
    /// `analysis_status` the record carries).
    parse_failed: usize,
}

/// Reads the build's status the way `devmap status` derives it: budget refusals
/// by `Extraction::is_budget_refusal` (the store's own test), parse failures by
/// `extraction_coverage`. A budget refusal is a parse failure, so a build that
/// counts more of the first than the second contradicts itself: unverifiable.
fn build_status(built: &Built) -> Result<BuildStatus, String> {
    let mut paths: Vec<&str> = built
        .extractions
        .iter()
        .filter(|ext| ext.is_budget_refusal())
        .map(|ext| ext.file_path.as_str())
        .collect();
    paths.sort_unstable();
    let parse_failed = devmap_analyze::extraction_coverage(&built.extractions).parse_failed_files;
    if parse_failed < paths.len() {
        return Err(format!(
            "the build counts {} budget refusal(s) but only {parse_failed} parse failure(s), \
             and a budget refusal is a parse failure",
            paths.len()
        ));
    }
    Ok(BuildStatus {
        budget_refused_total: paths.len(),
        budget_refused_paths: paths
            .iter()
            .take(REFUSED_PATH_SAMPLE)
            .map(|p| (*p).to_string())
            .collect(),
        parse_failed,
    })
}

/// The expected `parse_failed` count from `corpora.json`, or why it cannot be
/// trusted. Only a non-negative JSON integer is a baseline.
///
/// Every pin carries the key. A corpus whose idle count was never measured
/// spells it [`UNMEASURED_BASELINE`], which refuses at run time; a *missing*
/// key is a corpora.json defect CI catches
/// (`every_pinned_corpus_spells_its_parse_failed_baseline`).
fn parse_baseline(raw: Option<&Value>) -> Result<u64, String> {
    match raw {
        None => Err("corpora.json has no parse_failed baseline for this corpus; add one \
             (its failed-to-parse count on an idle machine)"
            .to_string()),
        Some(Value::String(s)) if s == UNMEASURED_BASELINE => Err(
            "corpora.json marks this corpus's parse_failed baseline unmeasured; measure its \
             failed-to-parse count on an idle machine and add it"
                .to_string(),
        ),
        Some(v) => match v.as_u64() {
            Some(n) if n <= MAX_PARSE_BASELINE => Ok(n),
            Some(n) => Err(format!(
                "corpora.json parse_failed baseline {n} is malformed: it exceeds {MAX_PARSE_BASELINE}, \
                 so the gate could never fire"
            )),
            None => Err(format!(
                "corpora.json parse_failed baseline {} is malformed: it must be a non-negative integer",
                clip(&v.to_string())
            )),
        },
    }
}

/// The `parse_failed` spelling for a corpus whose idle count was never measured.
const UNMEASURED_BASELINE: &str = "unmeasured";

/// The largest `parse_failed` baseline accepted. Above it a gate that counts
/// files could not fire on any corpus this runner measures.
const MAX_PARSE_BASELINE: u64 = 100_000;

/// Longest a single path or message may be in refusal text, in bytes.
const REFUSAL_FIELD_CAP: usize = 512;

/// Text from outside the runner (a path, an error message, an env value) made
/// safe to print in a refusal: control characters and newlines are escaped (a
/// path can otherwise forge a log line), the length is capped at
/// [`REFUSAL_FIELD_CAP`] bytes on a character boundary with a `…[N bytes]`
/// marker, and an empty value reads `(no detail)`.
fn clip(text: &str) -> String {
    if text.is_empty() {
        return "(no detail)".to_string();
    }
    let escaped: String = text.escape_debug().collect();
    if escaped.len() <= REFUSAL_FIELD_CAP {
        return escaped;
    }
    let mut end = REFUSAL_FIELD_CAP;
    while !escaped.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…[{} bytes]", &escaped[..end], escaped.len())
}

/// The guarded re-run every refusal ends with, naming the labels variable when
/// the run used one.
fn retry_command(corpus: &str) -> String {
    let labels = std::env::var_os(format!("{}_LABELS", env_name(corpus)));
    retry_command_with(
        corpus,
        labels.as_deref().map(|l| l.to_string_lossy()).as_deref(),
    )
}

fn retry_command_with(corpus: &str, labels: Option<&str>) -> String {
    let labels = labels.map_or_else(String::new, |path| {
        format!(" {}_LABELS={}", env_name(corpus), clip(path))
    });
    format!(
        "retry on an idle machine: RAYON_NUM_THREADS=4 {}=<checkout>{labels} cargo test --release -j 4 \
         -p devmap-analyze --test real_corpus_accuracy -- --ignored --nocapture",
        env_name(corpus)
    )
}

/// What [`check_build`] decided about one corpus.
#[derive(Debug, Default, PartialEq, Eq)]
struct BuildCheck {
    /// Causes that refuse the row, each naming itself: `budget refusal`,
    /// `parse failure` or `unverifiable`. Empty means the row may be recorded.
    refusals: Vec<String>,
    /// Facts that do not refuse but should reach the operator, e.g. a count
    /// below its baseline, which can then be tightened.
    notes: Vec<String>,
}

/// Whether a row measured on a build with this `status` may be recorded.
///
/// Pure over the status, so a test injects any build. A status that could not
/// be read, a missing or malformed baseline and every count over its limit all
/// refuse; none of them falls through to "clean".
fn check_build(
    corpus: &str,
    baseline: Option<&Value>,
    status: Result<&BuildStatus, &str>,
) -> BuildCheck {
    let mut check = BuildCheck::default();
    let retry = retry_command(corpus);
    let baseline = parse_baseline(baseline);
    if let Err(why) = &baseline {
        check.refusals.push(format!("unverifiable: {why}; {retry}"));
    }
    let status = match status {
        Ok(status) => status,
        Err(why) => {
            check.refusals.push(format!(
                "unverifiable: the build's status could not be read ({}), so its parse health is unknown; {retry}",
                clip(why)
            ));
            return check;
        }
    };
    if status.budget_refused_total > 0 {
        let shown: Vec<String> = status
            .budget_refused_paths
            .iter()
            .take(REFUSED_PATH_SAMPLE)
            .map(|p| clip(p))
            .collect();
        check.refusals.push(format!(
            "budget refusal: {total} file(s) were refused for the parse budget after the serial retry \
             (load-dependent, not a grammar fault); showing {shown_count} of {total}: {paths}; {retry}",
            total = status.budget_refused_total,
            shown_count = shown.len(),
            paths = shown.join(", ")
        ));
    }
    // Budget refusals are already named above; the baseline is the count of
    // files that fail to parse on an idle machine, which has none of them.
    let failed = status
        .parse_failed
        .saturating_sub(status.budget_refused_total) as u64;
    if let Ok(expected) = baseline {
        if failed > expected {
            check.refusals.push(format!(
                "parse failure: {failed} file(s) failed to parse, above the baseline of {expected} in corpora.json; \
                 find what regressed, or raise the baseline in the change that explains it; {retry}"
            ));
        } else if failed < expected && check.refusals.is_empty() {
            // Only on an otherwise clean build: advice to tighten a baseline
            // from a run that was refused for load would be wrong.
            check.notes.push(format!(
                "{}: {failed} file(s) failed to parse, below the baseline of {expected}; tighten parse_failed in corpora.json",
                clip(corpus)
            ));
        }
    }
    check
}

/// Measure one pinned corpus.
fn measure_corpus(
    dir: &Path,
    pin: &Pin,
    includes: &[String],
    gates: &Gates,
) -> Result<Outcome, String> {
    verify_pin(dir, pin)?;
    let built = common::build(dir);
    let status = build_status(&built);
    let check = check_build(
        &pin.name,
        gates.parse_failed.get(&pin.name),
        status.as_ref().map_err(String::as_str),
    );
    for note in &check.notes {
        eprintln!("{note}");
    }
    if !check.refusals.is_empty() {
        return Ok(Outcome::Refused(check.refusals));
    }
    let mut structure = structure(&built, &pin.languages);
    let enriched_run = if std::env::var_os("DEVMAP_ACCURACY_LSP").is_some()
        && pin.languages.iter().any(|lang| lang == "rust")
    {
        let (enriched_built, lsp_report) =
            common::build_with_lsp(dir, &devmap_resolve::lsp::LspEnrichmentConfig::default());
        let enriched_struct = crate::structure(&enriched_built, &["rust".to_string()]);
        if let Some(rust_row) = structure.get_mut("rust").and_then(Value::as_object_mut) {
            rust_row.insert(
                "enriched".into(),
                json!({
                    "structure": enriched_struct.get("rust").cloned().unwrap_or(Value::Null),
                    "lsp_edges_added": lsp_report.edges_added,
                    "lsp_sites_resolved": lsp_report.sites_resolved,
                    "lsp_ran": lsp_report.servers.iter().any(|s| s.binary == "rust-analyzer" && s.ran),
                }),
            );
        }
        Some(enriched_built)
    } else {
        None
    };
    let date = today();
    let commit = devmap_commit();
    let measurement = json!({
        "name": pin.name,
        "date": date,
        "devmap_commit": commit,
        "includes_commits": includes,
        "corpus_commit": pin.commit,
        "analysis_status": format!("{:?}", built.analysis.status),
        "parse_failed_files": status.as_ref().map_or(0, |s| s.parse_failed),
        "dead_rows_total": built.analysis.dead_symbols.len(),
        "dead_rows_exempt": built.analysis.dead_symbols.iter().filter(|r| r.is_exempt).count(),
        "languages": structure,
    });
    let Some(labels) = load_labels(dir, &pin.name)? else {
        return Ok(Outcome::Measured(measurement, None));
    };
    let scored = score_labels(&pin.name, &built, &labels, &pin.languages)?;
    let enriched_scored = enriched_run
        .as_ref()
        .map(|enriched_built| {
            score_labels(&pin.name, enriched_built, &labels, &["rust".to_string()])
        })
        .transpose()?;
    let languages: Map<String, Value> = scored
        .into_iter()
        .map(|(lang, mut row)| {
            row["date"] = json!(date);
            row["devmap_commit"] = json!(commit);
            if lang == "rust" {
                if let Some(enr) = enriched_scored.as_ref().and_then(|m| m.get("rust")) {
                    row["enriched"] = enr.clone();
                }
            }
            (lang, row)
        })
        .collect();
    Ok(Outcome::Measured(
        measurement,
        Some(json!({ "name": pin.name, "corpus_commit": pin.commit, "languages": languages })),
    ))
}

/// The gate message for a committed labelled row this run could not re-check.
/// `open_gates` and the runner both prefix it with the corpus.
fn unverifiable_gate(lang: &str, reason: &str) -> String {
    format!("{lang}: committed labelled row is unverifiable: {reason}")
}

/// The `corpora` entry to write for `pin`, given the committed runner row and
/// this run's scored labels.
///
/// A language the record holds a labelled row for, and the run scored nothing
/// for (no labels file, or none for that language), is never dropped and never
/// left looking measured: its committed row is kept, stamped `unverifiable`
/// with the reason, and every gate then fails on it naming the corpus and
/// language ([`evaluate_gates`]). The next run that scores the language
/// replaces the row and clears the stamp.
fn carry_unverifiable(
    previous: Option<&Value>,
    labelled: Option<Value>,
    pin: &Pin,
) -> Option<Value> {
    carry_unverifiable_because(previous, labelled, pin, None)
}

/// [`carry_unverifiable`] with the cause the caller knows, e.g. a refused
/// build; `None` derives it from the labels, as the label path always has.
fn carry_unverifiable_because(
    previous: Option<&Value>,
    labelled: Option<Value>,
    pin: &Pin,
    cause: Option<&str>,
) -> Option<Value> {
    let Some(previous) = previous else {
        return labelled;
    };
    let scored = |lang: &str| {
        labelled
            .as_ref()
            .is_some_and(|e| !e["languages"][lang].is_null())
    };
    let missing: Vec<&String> = pin
        .languages
        .iter()
        .filter(|lang| !previous["languages"][lang.as_str()].is_null() && !scored(lang))
        .collect();
    if missing.is_empty() {
        return labelled;
    }
    let mut reason = match cause {
        Some(cause) => cause.to_string(),
        None if labelled.is_none() => format!("no labels file was found for {}", pin.name),
        None => "the labels hold nothing for this language".to_string(),
    };
    // The carried row was measured at the commit the record names; when the
    // pin has moved, the entry written under the pin's commit says so rather
    // than passing the old row off as a measurement of the new one.
    let measured_at = previous["corpus_commit"]
        .as_str()
        .unwrap_or("an unknown commit");
    if measured_at != pin.commit {
        reason.push_str(&format!(
            "; the carried row was measured at corpus commit {measured_at}, not the pinned {}",
            pin.commit
        ));
    }
    let mut entry = labelled.unwrap_or_else(|| previous.clone());
    entry["corpus_commit"] = json!(pin.commit);
    for lang in missing {
        let mut row = previous["languages"][lang.as_str()].clone();
        // A row already stamped keeps the reason it was first stamped with.
        if row["unverifiable"].is_null() {
            row["unverifiable"] = json!(reason);
        }
        entry["languages"][lang.as_str()] = row;
    }
    Some(entry)
}

/// A row this runner wrote for corpus `name`. Runner rows carry
/// `corpus_commit`; the hand-labelled dead record that shares `corpora` (and
/// the corpus name) carries `commit` instead, and is never one.
fn is_runner_row(entry: &Value, name: &str) -> bool {
    entry["name"] == name && entry.get("corpus_commit").is_some()
}

/// The runner row for corpus `name` in `record[list]`, if there is one.
fn runner_row<'a>(record: &'a Value, list: &str, name: &str) -> Option<&'a Value> {
    record[list]
        .as_array()
        .and_then(|rows| rows.iter().find(|e| is_runner_row(e, name)))
}

/// Put `entry` in `record[list]`. The runner row already there for the same
/// corpus is moved to `record.superseded` (with the date it was superseded),
/// never dropped: the history of what the record said is part of the record.
/// `corpora` also holds the labelled dead record other tests read, under the
/// same corpus name; a runner row never displaces it.
fn supersede(record: &mut Value, list: &str, name: &str, entry: Value, date: &str) {
    if !record[list].is_array() {
        record[list] = json!([]);
    }
    let items = record[list].as_array_mut().expect("checked above");
    let old = items
        .iter()
        .position(|e| is_runner_row(e, name))
        .map(|i| items.remove(i));
    items.push(entry);
    if let Some(old) = old {
        if !record["superseded"].is_array() {
            record["superseded"] = json!([]);
        }
        record["superseded"]
            .as_array_mut()
            .expect("checked above")
            .push(json!({ "list": list, "superseded_on": date, "entry": old }));
    }
}

/// Rewrites `record.open_gates` from the record itself.
fn refresh_open_gates(record: &mut Value, pins: &[Pin], gates: &Gates) {
    record["open_gates"] = json!(open_gates(record, pins, gates));
}

/// Replaces `path` with `contents` without ever leaving it truncated: the text
/// goes to a temp file in the same directory (same filesystem, so the rename is
/// atomic), is fsynced, then renamed over the target. A crash leaves either the
/// old record or the new one, and a failed write removes its temp file.
fn write_atomic(path: &Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write;
    let name = path
        .file_name()
        .ok_or_else(|| std::io::Error::other("record path has no file name"))?
        .to_string_lossy();
    let tmp = path.with_file_name(format!(".{name}.tmp-{}", std::process::id()));
    let written = (|| {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// Folds every corpus's outcome into a copy of `record`, or refuses.
///
/// Any refused corpus refuses the whole run before a byte of the record is
/// produced: the caller writes only an `Ok`, so a refused run leaves
/// `record.json` - `open_gates` included - exactly as committed. The refusal
/// text carries each cause and the gate the committed row would fail as
/// (`carry_unverifiable_because` stamps it the way a missing labels file does),
/// so the operator sees what the record holds until the guarded re-run.
/// `Ok` is the new record and the gate failures to assert on.
fn apply_outcomes(
    record: &Value,
    outcomes: Vec<(&Pin, Outcome)>,
    pins: &[Pin],
    gates: &Gates,
    date: &str,
) -> Result<(Value, Vec<String>), String> {
    let mut refused = Vec::new();
    for (pin, outcome) in &outcomes {
        let Outcome::Refused(causes) = outcome else {
            continue;
        };
        refused.push(format!(
            "{} refused:\n    {}",
            pin.name,
            causes.join("\n    ")
        ));
        let previous = runner_row(record, "corpora", &pin.name);
        let stamped = carry_unverifiable_because(previous, None, pin, Some(&causes.join("; ")));
        for lang in &pin.languages {
            let current = stamped
                .as_ref()
                .map_or(Value::Null, |e| e["languages"][lang.as_str()].clone());
            if !current["unverifiable"].is_null() {
                refused.extend(
                    evaluate_gates(lang, None, &current, None, gates)
                        .into_iter()
                        .map(|g| {
                            format!(
                                "  {}: {g} (committed row kept; record not written)",
                                pin.name
                            )
                        }),
                );
            }
        }
    }
    if !refused.is_empty() {
        return Err(refused.join("\n  "));
    }

    let mut record = record.clone();
    let mut failures = Vec::new();
    for (pin, outcome) in outcomes {
        let Outcome::Measured(measurement, labelled) = outcome else {
            continue;
        };
        let previous = runner_row(&record, "corpora", &pin.name).cloned();
        let labelled = carry_unverifiable(previous.as_ref(), labelled, pin);
        // A corpus without labels is gated too: every labelled gate then
        // reports itself unmeasured, which fails. Skipping it would let a run
        // with no labels anywhere pass every gate.
        for lang in &pin.languages {
            let prev_row = previous
                .as_ref()
                .map(|p| &p["languages"][lang.as_str()])
                .filter(|v| !v.is_null());
            let current = labelled
                .as_ref()
                .map_or(Value::Null, |e| e["languages"][lang.as_str()].clone());
            let lang_measurement =
                Some(&measurement["languages"][lang.as_str()]).filter(|v| !v.is_null());
            failures.extend(
                evaluate_gates(lang, prev_row, &current, lang_measurement, gates)
                    .into_iter()
                    .map(|f| format!("{}: {f}", pin.name)),
            );
        }
        supersede(&mut record, "measurements", &pin.name, measurement, date);
        if let Some(entry) = labelled {
            supersede(&mut record, "corpora", &pin.name, entry, date);
        }
    }
    // `open_gates` carries every pinned corpus's failures, measured this run or not.
    refresh_open_gates(&mut record, pins, gates);
    Ok((record, failures))
}

#[test]
#[ignore = "needs DEVMAP_CORPUS_<NAME> checkouts of the owner's private repositories"]
fn score_the_pinned_corpora_and_write_the_record() {
    let (pins, gates) = load_pins();
    let includes = verify_devmap_includes(&gates.must_include).unwrap_or_else(|e| panic!("{e}"));
    let record = load_record();
    let mut outcomes = Vec::new();

    for pin in &pins {
        let Some(dir) = std::env::var_os(env_name(&pin.name)).map(PathBuf::from) else {
            eprintln!("skipping {}: {} is not set", pin.name, env_name(&pin.name));
            continue;
        };
        let outcome = measure_corpus(&dir, pin, &includes, &gates)
            .unwrap_or_else(|e| panic!("{}: {e}", pin.name));
        if let Outcome::Measured(measurement, _) = &outcome {
            println!("{}", serde_json::to_string_pretty(measurement).unwrap());
        }
        outcomes.push((pin, outcome));
    }
    assert!(
        !outcomes.is_empty(),
        "no DEVMAP_CORPUS_<NAME> variable is set; nothing was measured"
    );

    // The record is written before the gates are asserted: a failing gate is a
    // finding to commit and explain, not a number to hide. A refused build is
    // not a finding about the resolver, so it never reaches the record.
    let (record, failures) = apply_outcomes(&record, outcomes, &pins, &gates, &today())
        .unwrap_or_else(|e| panic!("the record was not written:\n  {e}"));
    write_atomic(
        &record_path(),
        &(serde_json::to_string_pretty(&record).unwrap() + "\n"),
    )
    .expect("write record.json");
    assert!(
        failures.is_empty(),
        "record gates failed:\n  {}",
        failures.join("\n  ")
    );
}

/// CI half of the record's honesty: `record.json.open_gates` must be exactly
/// what the gates find in the committed record. So the record cannot claim a
/// clean bill it does not have - a stale row, an unlabelled corpus or a
/// nonzero AmbiguousGlobal count is listed until a run actually fixes it - and
/// a hand edit to `corpora.json` or the record that changes the outcome fails
/// here until `open_gates` says so.
/// `DEVMAP_ACCURACY_BLESS=1` rewrites `open_gates` from the record.
#[test]
fn the_committed_record_lists_every_gate_it_does_not_meet() {
    let (pins, gates) = load_pins();
    let mut record: Value = serde_json::from_str(
        &std::fs::read_to_string(record_path()).expect("record.json is readable"),
    )
    .expect("record.json is JSON");
    let found = open_gates(&record, &pins, &gates);
    if std::env::var_os("DEVMAP_ACCURACY_BLESS").is_some() {
        refresh_open_gates(&mut record, &pins, &gates);
        write_atomic(
            &record_path(),
            &(serde_json::to_string_pretty(&record).unwrap() + "\n"),
        )
        .expect("write record.json");
        return;
    }
    let listed: Vec<String> = record["open_gates"]
        .as_array()
        .unwrap_or_else(|| panic!("record.json has no open_gates array"))
        .iter()
        .map(|v| v.as_str().expect("open_gates holds strings").to_string())
        .collect();
    let found_set: BTreeSet<&String> = found.iter().collect();
    let listed_set: BTreeSet<&String> = listed.iter().collect();
    let unlisted: Vec<&&String> = found_set.difference(&listed_set).collect();
    let cleared: Vec<&&String> = listed_set.difference(&found_set).collect();
    assert!(
        unlisted.is_empty() && cleared.is_empty(),
        "record.json open_gates is out of date (DEVMAP_ACCURACY_BLESS=1 rewrites it):\n  failing but not listed: {unlisted:#?}\n  listed but no longer failing: {cleared:#?}"
    );
}

// ----------------------------------------------- the scorer, in CI, unlabelled corpus

fn scratch(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("devmap-corpus-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// A committed git checkout of the Go fixture, standing in for a corpus.
fn go_fixture_checkout(label: &str) -> (PathBuf, String) {
    fixture_checkout("go", label)
}

/// A committed audit fixture as a one-commit repository: the shape a corpus
/// checkout has, so the corpus scorer reads it unchanged.
fn fixture_checkout(fixture: &str, label: &str) -> (PathBuf, String) {
    let dir = scratch(label);
    copy_tree(&accuracy_root().join(fixture), &dir);
    let run = |args: &[&str]| git(&dir, args).unwrap();
    run(&["init", "-q"]);
    run(&["add", "-A"]);
    run(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-q",
        "-m",
        "fixture",
    ]);
    let head = run(&["rev-parse", "HEAD"]);
    (dir, head)
}

#[test]
fn the_scorer_buckets_a_coverage_capped_dead_row_with_the_confident_tier() {
    // Kotlin's ChronosFlow proof rows publish at 0.663 with the coverage-loss
    // reason: confident-branch evidence that the coverage cap only demoted.
    let row = |confidence: f32, reason: Option<&str>| DeadSymbolReport {
        symbol_name: "helper".into(),
        file_path: "src/a.kt".into(),
        confidence,
        is_exempt: false,
        exemption_reason: reason.map(str::to_string),
        evidence: None,
        delta_status: None,
        test_reachability: None,
        test_caller_count: None,
    };
    assert_eq!(tier_label(&row(0.663, Some(COVERAGE_LOSS_REASON))), "0.9");
    assert_eq!(tier_label(&row(0.4, Some(COVERAGE_LOSS_REASON))), "0.9");
    assert_eq!(tier_label(&row(0.9, None)), "0.9");
    assert_eq!(tier_label(&row(0.663, None)), "0.4");
}

#[test]
fn the_scorer_does_not_reimplement_the_confident_branch() {
    let source = include_str!("real_corpus_accuracy.rs");
    for needle in [
        ["starts_with(CONFIDENT", "_TIER_UNPROVEN)"],
        ["> f64::from(HIGHEST", "_DEGRADED_CONFIDENCE)"],
    ] {
        assert!(
            !source.contains(&needle.concat()),
            "{}: the confident-branch rule lives in devmap_analyze::dead_tier",
            needle.concat()
        );
    }
}

#[test]
fn the_scorer_refuses_a_commit_that_is_not_the_pinned_one() {
    let (dir, head) = go_fixture_checkout("pin");
    let pin = Pin {
        name: "fixture".into(),
        commit: head.clone(),
        languages: vec!["go".into()],
    };
    assert!(verify_pin(&dir, &pin).is_ok());

    let wrong = Pin {
        commit: "0".repeat(40),
        ..pin.clone()
    };
    let err = verify_pin(&dir, &wrong).unwrap_err();
    assert!(err.contains("not the pinned"), "{err}");

    // A tracked file edited after the pin: not the pinned tree either.
    std::fs::write(dir.join("go.work"), "go 1.21\n// edited\n").unwrap();
    let err = verify_pin(&dir, &pin).unwrap_err();
    assert!(err.contains("uncommitted changes"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_scorer_measures_structure_without_labels_and_scores_labels_when_given() {
    let (dir, head) = go_fixture_checkout("score");
    let pin = Pin {
        name: "fixture".into(),
        commit: head,
        languages: vec!["go".into()],
    };
    let built = common::build(&dir);

    let unlabelled = structure(&built, &pin.languages);
    let go = &unlabelled["go"];
    assert!(go["use_edges"].as_u64().unwrap() > 50, "{go}");
    assert_eq!(go["ambiguous_global_edges"].as_u64(), Some(0), "{go}");

    // `Caller01 -> Target01` is a correct, deterministic edge; `Caller02` has a
    // call the Go fixture records as unresolved, not as an edge.
    let labels = parse_labels(
        &json!({
            "edges": [{ "language": "go", "caller": "app/svc/svc.go::Caller01", "callee": "app/util/util.go::Target01", "correct": true }],
            "recall": [
                { "language": "go", "construct": "plain", "caller": "app/svc/svc.go::Caller01", "name": "Target01", "truth": "app/util/util.go::Target01" },
                { "language": "go", "construct": "pointer receiver", "caller": "app/svc/svc.go::Caller03", "name": "PtrGet03", "truth": "app/store/store.go::Store.PtrGet03" }
            ],
            // Every confident-branch dead row must carry a label (dead.tsv's
            // two truly_dead rows); DeadUtil is exempt and its label unused.
            // The fixture is not DevCouncil's own corpus, so each label
            // carries the hash and category its record row is written from.
            "dead": [
                { "language": "go", "id": "app/util/util2.go::DeadUtil", "truly_dead": true,
                  "symbol_hash": "h:0123456789ab", "category": "rg_declaration_only" },
                { "language": "go", "id": "app/svc/probes.go::deadPriv", "truly_dead": true,
                  "symbol_hash": "h:0123456789ac", "category": "rg_declaration_only" },
                { "language": "go", "id": "app/svc/probes.go::fast.unusedM", "truly_dead": true,
                  "symbol_hash": "h:0123456789ad", "category": "rg_declaration_only" }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let scored = score_labels("fixture", &built, &labels, &pin.languages).unwrap();
    let go = &scored["go"];
    assert_eq!(go["confident_edge_precision"]["correct"], 1);
    assert_eq!(go["recall"]["total"], 2);
    // `Caller03` (`var s store.Store; s.PtrGet03()`) was a recorded miss until the
    // Go type evaluator typed a `var x pkg.T`; both labelled edges are now present.
    assert_eq!(
        go["recall"]["present"], 2,
        "Caller03 binds through the typed receiver: {go}"
    );
    assert_eq!(go["honest_miss"]["absent"], 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_label_that_matches_no_edge_is_an_error_not_a_miss() {
    let (dir, _) = go_fixture_checkout("stale");
    let built = common::build(&dir);
    let labels = parse_labels(
        &json!({ "edges": [{ "language": "go", "caller": "app/gone.go::F", "callee": "app/gone.go::G", "correct": true }] })
            .to_string(),
    )
    .unwrap();
    let err = score_labels("fixture", &built, &labels, &["go".to_string()]).unwrap_err();
    assert!(err.contains("matches no edge"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

const PRIVATE_SYMBOL: &str = "app/svc/probes.go::deadPriv";

/// The fixture's other confident-branch dead row, labelled in full: a language's
/// dead labels must cover its whole confident branch, so a test of one label's
/// shape still labels the second row.
fn companion_dead_label() -> Value {
    json!({
        "language": "go", "id": "app/svc/probes.go::fast.unusedM", "truly_dead": true,
        "symbol_hash": "h:0123456789ff", "category": "rg_declaration_only",
        "evidence": "rg -uu -w unusedM: declaration only",
    })
}

/// dead.tsv's two truly_dead rows, the fixture's whole confident branch, as a
/// private corpus's labels (hash and category, no raw prose).
fn fixture_dead_labels() -> Vec<Value> {
    vec![
        json!({ "language": "go", "id": "app/svc/probes.go::deadPriv", "truly_dead": true,
                "symbol_hash": "h:0123456789ab", "category": "rg_declaration_only" }),
        json!({ "language": "go", "id": "app/svc/probes.go::fast.unusedM", "truly_dead": true,
                "symbol_hash": "h:0123456789ac", "category": "rg_declaration_only" }),
    ]
}

fn dead_labels(extra: Value) -> Labels {
    let mut label = json!({ "language": "go", "id": PRIVATE_SYMBOL, "truly_dead": true });
    for (k, v) in extra.as_object().unwrap() {
        label[k] = v.clone();
    }
    parse_labels(&json!({ "dead": [label, companion_dead_label()] }).to_string()).unwrap()
}

fn score_dead(corpus: &str, labels: &Labels) -> Result<BTreeMap<String, Value>, String> {
    // The tests run in parallel and `scratch` names a directory by label and
    // process, so each call needs a label of its own.
    static CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let (dir, _) = go_fixture_checkout(&format!("identity-{n}"));
    let built = common::build(&dir);
    let scored = score_labels(corpus, &built, labels, &["go".to_string()]);
    let _ = std::fs::remove_dir_all(&dir);
    scored
}

#[test]
fn a_private_corpus_row_is_written_hashed_with_a_category_never_the_raw_symbol() {
    let labels = dead_labels(json!({
        "symbol_hash": "h:0123456789ab",
        "category": "rg_declaration_only",
        "evidence": "rg -uu -w deadPriv: app/svc/probes.go declaration only",
    }));
    let scored = score_dead("Private", &labels).unwrap();
    let rows = scored["go"]["labelled_rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{}", scored["go"]);
    assert_eq!(rows[0]["symbol"], "h:0123456789ab");
    assert_eq!(rows[0]["evidence"], "rg_declaration_only");
    assert_eq!(rows[0]["verdict"], "dead_true");
    let written = scored["go"].to_string();
    assert!(
        !written.contains("probes") && !written.contains("deadPriv") && !written.contains("rg -uu"),
        "the raw symbol or the labeller's prose reached the record: {written}"
    );
}

#[test]
fn a_private_label_without_a_hash_or_a_category_is_reported_malformed_naming_the_label_not_its_text(
) {
    for (missing, extra) in [
        ("symbol_hash", json!({ "category": "rg_declaration_only" })),
        ("category", json!({ "symbol_hash": "h:0123456789ab" })),
        (
            "symbol_hash",
            json!({ "symbol_hash": PRIVATE_SYMBOL, "category": "rg_declaration_only" }),
        ),
        (
            "symbol_hash",
            json!({ "symbol_hash": "h:0123456789AB", "category": "rg_declaration_only" }),
        ),
        (
            "category",
            json!({ "symbol_hash": "h:0123456789ab", "category": "nothing imports it" }),
        ),
        (
            "category",
            json!({ "symbol_hash": "h:0123456789ab", "category": "src/a.rs:12" }),
        ),
    ] {
        // The run goes on: the label is reported, not an error.
        let scored = score_dead("Private", &dead_labels(extra.clone()))
            .unwrap_or_else(|e| panic!("{extra}: a malformed label aborted the run: {e}"));
        let go = &scored["go"];
        let um = &go["dead_unmeasured"];
        assert_eq!(um["malformed"], 1, "{extra}: {go}");
        let reason = um["malformed_sample"][0].as_str().unwrap();
        assert!(
            reason.contains("Private go dead label 0") && reason.contains(missing),
            "{extra}: {reason}"
        );
        let written = go.to_string();
        assert!(
            !written.contains("probes") && !written.contains("nothing imports"),
            "{written}"
        );
        // Unmeasured, never scored: the malformed row is in neither the rows
        // nor the rate, and the dead gate cannot read the row as a pass.
        assert_eq!(go["labelled_rows"].as_array().unwrap().len(), 1, "{go}");
        assert_eq!(go["dead_fp_by_tier"]["0.9"]["rows"], 1, "{go}");
        assert_eq!(um["unlabelled"], 0, "counted once, as malformed: {go}");
        assert_eq!(dead_fp_rate(go), None, "{go}");
    }
}

/// A row whose confident dead tier is empty says why (owner ruling
/// 2026-11-29: an empty tier passes, so the record has to show it was empty
/// rather than measured clean); a row with confident rows carries no note.
#[test]
fn an_empty_confident_tier_is_recorded_with_why_and_a_measured_one_is_not() {
    let (dir, _) = go_fixture_checkout("empty-tier");
    let built = common::build(&dir);
    let mut labels = dead_labels(json!({}));
    labels.oracle.extend(
        parse_labels(
            &json!({ "oracle": [{ "language": "python", "covered_callers": [], "uses": [] }] })
                .to_string(),
        )
        .unwrap()
        .oracle,
    );
    let scored = score_labels(
        "Fixture",
        &built,
        &labels,
        &["go".to_string(), "python".to_string()],
    )
    .unwrap();
    let go = &scored["go"];
    assert!(
        go["dead_fp_by_tier"]["0.9"]["rows"].as_u64().unwrap() > 0,
        "{go}"
    );
    assert!(go["dead_empty_tier"].is_null(), "{go}");
    let python = &scored["python"];
    assert_eq!(python["dead_fp_by_tier"]["0.9"]["rows"], 0, "{python}");
    let why = python["dead_empty_tier"]["why"]
        .as_str()
        .unwrap_or_default();
    assert!(
        why.contains("no python dead row reached the 0.9 tier"),
        "{python}"
    );
    assert!(
        python["dead_empty_tier"]["below_by_reason"].is_object(),
        "{python}"
    );
    assert!(
        !regression_gates("python", None, python, &BTreeMap::new())
            .iter()
            .any(|f| f.contains("dead")),
        "{python}"
    );
}

#[test]
fn a_malformed_label_lappi_style_does_not_abort_the_run() {
    // A label with no `symbol_hash` at all (Lappi's shape) used to make the
    // whole run return Err; it is now one malformed, unmeasured row.
    let labels = dead_labels(json!({ "category": "rg_declaration_only" }));
    let scored = score_dead("Lappi", &labels).expect("the run keeps going");
    assert_eq!(scored["go"]["dead_unmeasured"]["malformed"], 1);
    assert!(
        regression_gates("go", None, &scored["go"], &BTreeMap::new())
            .iter()
            .any(|f| f.contains("dead false-positive rate is unmeasured")),
        "an unmeasured dead rate must be reported as a failed gate"
    );
}

#[test]
fn a_label_that_matches_no_row_is_still_checked() {
    let mut dead = vec![
        json!({ "language": "go", "id": PRIVATE_SYMBOL, "truly_dead": true,
                "symbol_hash": "h:0123456789ab", "category": "rg_declaration_only" }),
        companion_dead_label(),
    ];
    dead.push(json!({ "language": "go", "id": "app/gone.go::F", "truly_dead": true }));
    let labels = parse_labels(&json!({ "dead": dead }).to_string()).unwrap();
    let scored = score_dead("Private", &labels).expect("a malformed label does not abort");
    let um = &scored["go"]["dead_unmeasured"];
    assert_eq!(um["malformed"], 1, "{um}");
    assert!(
        um["malformed_sample"][0]
            .as_str()
            .unwrap()
            .contains("Private go dead label 2"),
        "{um}"
    );
}

#[test]
fn devcouncils_own_rows_keep_their_symbol_and_evidence() {
    let own = dead_labels(json!({ "evidence": "rg -uu -w deadPriv: declaration only" }));
    let scored = score_dead(OWN_CORPUS, &own).unwrap();
    let rows = scored["go"]["labelled_rows"].as_array().unwrap();
    assert_eq!(rows[0]["symbol"], PRIVATE_SYMBOL);
    assert_eq!(rows[0]["evidence"], "rg -uu -w deadPriv: declaration only");
    // Its own corpus needs no hash, and still needs its evidence.
    let missing = score_dead(OWN_CORPUS, &dead_labels(json!({}))).unwrap();
    assert_eq!(missing["go"]["dead_unmeasured"]["malformed"], 1);
}

#[test]
fn an_unsure_label_is_listed_and_counted_but_scored_neither_way() {
    let labels = dead_labels(json!({
        "symbol_hash": "h:0123456789ab",
        "category": "spot_check_upstream_shadow",
        "unsure": true,
    }));
    let scored = score_dead("Private", &labels).unwrap();
    let go = &scored["go"];
    assert_eq!(go["labelled_rows"][0]["verdict"], "unsure");
    assert_eq!(go["unsure"], 1);
    // Only the companion row is scored: the unsure one counts toward neither
    // side of the rate.
    assert_eq!(
        go["dead_fp_by_tier"],
        json!({ "0.9": { "false_positive": 0, "rows": 1 } }),
        "{go}"
    );
}

#[test]
fn the_identity_shape_is_not_redefined_here() {
    let source = include_str!("real_corpus_accuracy.rs");
    let own_copy = ["strip_prefix(\"h", ":\")"].concat();
    assert!(
        !source.contains(&own_copy),
        "the hash shape lives in devmap_analyze::record_identity"
    );
}

/// `corpora` holds two kinds of row under one corpus name: the hand-labelled
/// dead record (`commit`, read by `dead_tier_eligibility.rs`) and the rows this
/// runner writes (`corpus_commit`). A runner row replaces only the runner row
/// before it; the dead record is never superseded by one.
#[test]
fn a_runner_row_never_supersedes_the_labelled_dead_record() {
    let dead_record = json!({
        "name": "x",
        "commit": "c1",
        "languages": { "go": { "dead_fp_by_tier": { "0.9": { "false_positive": 0, "rows": 2 } } } },
    });
    let mut record = json!({ "corpora": [dead_record.clone()] });
    let first = json!({ "name": "x", "corpus_commit": "p1", "languages": {} });
    supersede(&mut record, "corpora", "x", first.clone(), "d1");
    assert_eq!(
        record["corpora"],
        json!([dead_record.clone(), first.clone()])
    );
    assert!(record["superseded"].is_null(), "{record}");
    assert_eq!(runner_row(&record, "corpora", "x"), Some(&first));

    let second = json!({ "name": "x", "corpus_commit": "p2", "languages": {} });
    supersede(&mut record, "corpora", "x", second.clone(), "d2");
    assert_eq!(record["corpora"], json!([dead_record, second]));
    assert_eq!(
        record["superseded"],
        json!([{ "list": "corpora", "superseded_on": "d2", "entry": first }])
    );
}

/// A pinned language the labels say nothing about gets no row: an empty row
/// would read as measured. A row that is written carries `dead_fp_by_tier.0.9`
/// (the shape `dead_tier_eligibility.rs` requires of every row). A
/// confident-branch dead row nobody labelled is counted in `dead_unmeasured`,
/// never quietly left out of `rows` and never a pass.
#[test]
fn a_scored_row_is_written_only_for_a_labelled_language_and_carries_the_confident_dead_tier() {
    let (dir, _) = go_fixture_checkout("rows");
    let built = common::build(&dir);
    let languages = vec!["go".to_string(), "typescript".to_string()];
    let recall = json!([{ "language": "go", "construct": "plain", "caller": "app/svc/svc.go::Caller01", "name": "Target01", "truth": "app/util/util.go::Target01" }]);
    let labels = parse_labels(
        &json!({
            "recall": recall,
            "dead": fixture_dead_labels()
        })
        .to_string(),
    )
    .unwrap();
    let scored = score_labels("Fixture", &built, &labels, &languages).unwrap();
    assert!(
        !scored.contains_key("typescript"),
        "no typescript label, so no typescript row: {scored:?}"
    );
    assert_eq!(
        scored["go"]["dead_fp_by_tier"]["0.9"],
        json!({ "false_positive": 0, "rows": 2 })
    );

    let partial = parse_labels(
        &json!({
            "recall": recall,
            "dead": fixture_dead_labels()[..1]
        })
        .to_string(),
    )
    .unwrap();
    // An unlabelled confident row no longer aborts the run: it is counted as
    // unmeasured, the labelled row is scored as before, and the dead gate
    // reads unmeasured rather than a rate over the subset.
    let scored = score_labels("Fixture", &built, &partial, &languages)
        .expect("an unlabelled confident row does not abort the run");
    let go = &scored["go"];
    assert_eq!(go["dead_unmeasured"]["unlabelled"], 1, "{go}");
    assert_eq!(go["dead_unmeasured"]["malformed"], 0, "{go}");
    assert_eq!(
        go["dead_fp_by_tier"]["0.9"],
        json!({ "false_positive": 0, "rows": 1 }),
        "the labelled row scores exactly as before: {go}"
    );
    assert_eq!(dead_fp_rate(go), None, "an unlabelled row is never a pass");
    // DevCouncil's own rows carry the id sample; a private corpus's do not.
    assert_eq!(
        go["dead_unmeasured"]["unlabelled_sample"],
        json!([]),
        "{go}"
    );
    let own_labels = parse_labels(
        &json!({
            "recall": recall,
            "dead": [{ "language": "go", "id": "app/svc/probes.go::deadPriv",
                       "truly_dead": true, "evidence": "rg -uu -w deadPriv: declaration only" }]
        })
        .to_string(),
    )
    .unwrap();
    let own = score_labels(OWN_CORPUS, &built, &own_labels, &languages).unwrap();
    assert_eq!(
        own["go"]["dead_unmeasured"]["unlabelled_sample"],
        json!(["app/svc/probes.go::fast.unusedM"]),
        "{}",
        own["go"]
    );
    // The fully labelled fixture reports nothing unmeasured and has a rate.
    let full = score_labels("Fixture", &built, &labels, &languages).unwrap();
    assert_eq!(
        dead_unmeasured_count(&full["go"]),
        Some(0),
        "{}",
        full["go"]
    );
    assert_eq!(dead_fp_rate(&full["go"]), Some(0.0));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The committed Go oracle labels (`go.labels.json`, written by
/// `tools/accuracy/cmd/golabel -root rust/testdata/accuracy/go`) scored against
/// the fixture build: every id the oracle names is one the build has, so the
/// labeller and DevMap agree on symbol ids, and the fixture - no Go row in
/// `known_failing.tsv` - scores perfect precision, recall and honest-miss.
/// The labeller's own golden test keeps the file equal to its output.
#[test]
fn the_go_oracle_labels_name_the_fixture_build_and_score_it_clean() {
    let (dir, _) = go_fixture_checkout("golabel");
    let built = common::build(&dir);
    let path = accuracy_root().join("go.labels.json");
    let mut raw: Value = serde_json::from_str(
        &std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display())),
    )
    .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    // dead.tsv's two truly_dead rows, the fixture's whole confident branch.
    raw["dead"] = json!(fixture_dead_labels());
    let labels = parse_labels(&raw.to_string()).unwrap();

    let known: BTreeSet<&str> = built
        .extractions
        .iter()
        .flat_map(|x| {
            std::iter::once(x.file_path.as_str())
                .chain(x.symbols.iter().map(|s| s.qualified_name.as_str()))
        })
        .collect();
    let mut unknown: BTreeSet<&str> = BTreeSet::new();
    for l in &labels.recall {
        unknown.extend(
            std::iter::once(l.caller.as_str())
                .chain(l.truth.split('|'))
                .filter(|id| !known.contains(id)),
        );
    }
    for o in &labels.oracle {
        unknown.extend(
            o.covered_callers
                .iter()
                .map(String::as_str)
                .filter(|id| !known.contains(id)),
        );
        unknown.extend(
            o.uses
                .iter()
                .map(|(_, callee)| callee.as_str())
                .filter(|id| !known.contains(id)),
        );
        unknown.extend(
            o.heritage_types
                .iter()
                .map(String::as_str)
                .filter(|id| !known.contains(id)),
        );
    }
    assert!(
        unknown.is_empty(),
        "the oracle names ids the build does not have, so its id scheme and DevMap's disagree: {unknown:#?}"
    );

    let scored = score_labels("Fixture", &built, &labels, &["go".to_string()]).unwrap();
    let go = &scored["go"];
    let precision = &go["confident_edge_precision"];
    assert!(precision["total"].as_u64().unwrap() > 50, "{go}");
    assert_eq!(precision["correct"], precision["total"], "{go}");
    let unique = &go["unique_global_precision"];
    assert_eq!(unique["correct"], unique["total"], "{go}");
    // golabel declares heritage and routes: the fixture's embedding,
    // implementations and registered handlers are judged, and all are right.
    for family in ["calls", "heritage", "routes"] {
        let judged = &go["oracle_judged"][family];
        assert!(judged["total"].as_u64().unwrap() > 0, "{family}: {go}");
        assert_eq!(judged["correct"], judged["total"], "{family}: {go}");
    }
    assert!(go["recall"]["total"].as_u64().unwrap() > 50, "{go}");
    assert_eq!(go["recall"]["present"], go["recall"]["total"], "{go}");
    // golabel's sites are DevMap's call spans: every labelled call site is a
    // call DevMap extracted at exactly that span, and the value uses are
    // counted out of the population, not into it.
    let calls = labels
        .recall
        .iter()
        .filter(|l| l.form.as_deref() == Some("call"))
        .count();
    let values = labels
        .recall
        .iter()
        .filter(|l| l.form.as_deref() == Some("value"))
        .count();
    assert_eq!(
        calls + values,
        labels.recall.len(),
        "every fixture recall row has a form"
    );
    let sites = &go["site_recall"];
    assert_eq!(sites["total"], calls, "{sites}");
    assert_eq!(sites["excluded_value_uses"], values, "{sites}");
    assert_eq!(sites["missing"]["not_extracted"], 0, "{sites}");
    assert_eq!(sites["present"], sites["total"], "{sites}");
    assert_eq!(go["honest_miss"]["absent"], 0, "{go}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The confident Calls/References edges `labels`' oracle judges wrong, and the
/// recall rows with no use edge from the caller to a truth, by name: what a
/// scorer test pins, since a rate alone does not say which row moved.
fn wrong_and_missed(
    built: &Built,
    labels: &Labels,
    lang: &str,
) -> (BTreeSet<String>, BTreeSet<String>) {
    let callable: BTreeSet<&str> = built
        .extractions
        .iter()
        .flat_map(|x| &x.symbols)
        .filter(|s| matches!(s.kind, SymbolKind::Function | SymbolKind::Method))
        .map(|s| s.qualified_name.as_str())
        .collect();
    let oracle = &labels.oracle[0];
    let wrong: BTreeSet<String> = built
        .resolution
        .edges
        .iter()
        .filter(|e| {
            matches!(e.edge_kind, EdgeKind::Calls | EdgeKind::References)
                && e.confidence.to_millis() >= HIGH_MILLIS
                && callable.contains(e.target_symbol.as_str())
                && language_of(&e.source_file) == lang
                && oracle.covered_callers.contains(&e.source_symbol)
                && !oracle
                    .uses
                    .contains(&(e.source_symbol.clone(), e.target_symbol.clone()))
        })
        .map(|e| format!("{} -> {}", e.source_symbol, e.target_symbol))
        .collect();
    let any_edge: BTreeSet<(&str, &str)> = built
        .resolution
        .edges
        .iter()
        .filter(|e| is_use(e.edge_kind))
        .map(|e| (e.source_symbol.as_str(), e.target_symbol.as_str()))
        .collect();
    let missed: BTreeSet<String> = labels
        .recall
        .iter()
        .filter(|l| {
            !l.truth
                .split('|')
                .any(|t| any_edge.contains(&(l.caller.as_str(), t)))
        })
        .map(|l| format!("{} {} -> {}", l.construct, l.caller, l.truth))
        .collect();
    (wrong, missed)
}

/// The confident edges rustlabel's oracle judges wrong on the Rust fixture.
/// Only the last is DevMap's error.
const RUST_JUDGED_WRONG: [&str; 5] = [
    // DevMap sees through `const FPTR_C24: fn() -> u8 = helper_c24; ...
    // FPTR_C24()`. rust-analyzer binds the call to the const, which is not a
    // function, so the oracle has no such use.
    "corelib/src/lib.rs::c24_caller -> corelib/src/lib.rs::helper_c24",
    // `#[pm::with_use(..)]` and `#[pm::body_use(..)]` name the macro's function;
    // an attribute is not a site the labeller asks about.
    "scopes/src/c46.rs -> pm/src/lib.rs::with_use",
    "scopes/src/c46b.rs -> pm/src/lib.rs::body_use",
    // `rs.g5d`: two globs publish `made_g5`, one from a macro. rustc calls the
    // name ambiguous (E0659); rust-analyzer picks the macro's, which no label
    // can name, and DevMap the one it can see.
    "callers/src/g5c.rs::call_made_g5 -> callers/src/g5v.rs::made_g5",
    // `rs.s46a`, a known limit (known_failing.tsv): an attribute macro on a
    // module-level item emits a `use` the resolver does not see.
    "scopes/src/c46.rs::attr_module -> scopes/src/p_da.rs::Dup.mk16",
];

/// Labelled Rust sites DevMap declines: no edge, and a ledger row naming the
/// call.
const RUST_DECLINED: [&str; 21] = [
    // `rs.g6a`, `rs.g6d`: which of two `From` impls runs depends on the
    // argument's type, which no call site records.
    "non_self callers/src/g6two.rs::conv_two_g6 -> callers/src/g6two.rs::Twice.from@232",
    "non_self callers/src/g6use.rs::conv_g6 -> callers/src/g6src.rs::CmdErr.from",
    // A macro rebinds `Dup` to the second type of that name. The fixture's row
    // for each (`rs.s33`, `s40`-`s43`, `s45`, `s47`, `s48`, `s50`, `s51`,
    // `s54a`, `s55a`, `s56a`) forbids the first; DevMap binds neither.
    "non_self cfgmu/src/user.rs::via_cfg_attr -> cfgmu/src/mdb.rs::Dup.mk16",
    "non_self macrouse/src/user.rs::via_macro_use -> macrouse/src/mdb.rs::Dup.mk16",
    "non_self nopre/src/lib.rs::nopre_println -> nopre/src/pb.rs::Dup.mk16",
    "non_self nostd/src/c1.rs::nostd_println -> nostd/src/nb.rs::Dup.mk16",
    "non_self renames/src/c1.rs::aliased_bail -> renames/src/rdb.rs::Dup.mk16",
    "non_self renames/src/c2.rs::renamed_log -> renames/src/rdb.rs::Dup.mk16",
    "non_self scopes/src/c33.rs::mac_block -> scopes/src/p_db.rs::Dup.mk16",
    "non_self scopes/src/c33.rs::mac_block2_value -> scopes/src/p_db.rs::Dup.mk16",
    "non_self scopes/src/c40.rs::imported_info -> scopes/src/p_db.rs::Dup.mk16",
    "non_self scopes/src/c42.rs::aliased_log -> scopes/src/p_db.rs::Dup.mk16",
    "non_self scopes/src/c43.rs::attr_use -> scopes/src/p_db.rs::Dup.mk16",
    "non_self scopes/src/c45.rs::glob_bail -> scopes/src/p_db.rs::Dup.mk16",
    "non_self scopes/src/c45b.rs::prelude_bail -> scopes/src/p_db.rs::Dup.mk16",
    "non_self scopes/src/c47.rs::cfg_attr_use -> scopes/src/p_db.rs::Dup.mk16",
    "non_self scopes/src/c47b.rs::pathed_derive -> scopes/src/p_db.rs::Dup.mk16",
    "non_self scopes/src/c48.rs::pm_bail -> scopes/src/p_db.rs::Dup.mk16",
    "non_self scopes/src/c54.rs::cfg_import -> scopes/src/p_db.rs::Dup.mk16",
    // `rs.s70a`, `rs.s70b`: `#[cfg(unix)]` and `#[cfg(windows)]` imports of one
    // name. The labels are a unix host's; DevMap holds for every host.
    "non_self scopes/src/c55.rs::alternative_imports -> scopes/src/p_da.rs::Dup.mk16",
    "non_self scopes/src/c56.rs::alternative_globs -> scopes/src/p_da.rs::Dup.mk16",
];

/// Labelled Rust sites DevMap binds to another function of the same name.
const RUST_BOUND_TO_A_NAMESAKE: [&str; 2] = [
    // Two `#[cfg]` copies of `algo_c20`. The extractor names the later one
    // `algo_c20@<byte>`, and it is the one compiled with default features;
    // DevMap binds the bare name to the first copy.
    "free_self corelib/src/lib.rs::c20_caller -> corelib/src/lib.rs::algo_c20@4675",
    // `rs.s46a`, as above.
    "non_self scopes/src/c46.rs::attr_module -> scopes/src/p_db.rs::Dup.mk16",
];

fn names(list: &[&str]) -> BTreeSet<String> {
    list.iter().map(ToString::to_string).collect()
}

/// The committed Rust oracle labels (`rust.labels.json`, written by
/// `rust/tools/rustlabel -root rust/testdata/accuracy/rust`) scored against the
/// Rust fixture build. Every id the oracle names is one the build has, so the
/// labeller's symbol ids and DevMap's agree; the two recall classes the Rust
/// gates are set on are both measured. The edges the oracle judges wrong and
/// the labelled sites with no edge are pinned by name, each with its reason, so
/// one more of either fails.
#[test]
fn the_rust_oracle_labels_name_the_fixture_build_and_score_it() {
    let (dir, _) = fixture_checkout("rust", "rustlabel");
    let built = common::build(&dir);
    let path = accuracy_root().join("rust.labels.json");
    let raw = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let labels = parse_labels(&raw).unwrap_or_else(|e| panic!("{}: {e}", path.display()));

    let known: BTreeSet<&str> = built
        .extractions
        .iter()
        .flat_map(|x| {
            std::iter::once(x.file_path.as_str())
                .chain(x.symbols.iter().map(|s| s.qualified_name.as_str()))
        })
        .collect();
    let mut unknown: BTreeSet<&str> = BTreeSet::new();
    for l in &labels.recall {
        assert_eq!(l.language, "rust", "{l:?}");
        assert!(
            matches!(l.construct.as_str(), "free_self" | "non_self"),
            "a Rust row must carry a class the gates read: {l:?}"
        );
        unknown.extend(
            std::iter::once(l.caller.as_str())
                .chain(l.truth.split('|'))
                .filter(|id| !known.contains(id)),
        );
    }
    for o in &labels.oracle {
        assert_eq!(o.language, "rust");
        unknown.extend(
            o.covered_callers
                .iter()
                .map(String::as_str)
                .filter(|id| !known.contains(id)),
        );
        unknown.extend(
            o.uses
                .iter()
                .map(|(_, callee)| callee.as_str())
                .filter(|id| !known.contains(id)),
        );
    }
    assert!(
        unknown.is_empty(),
        "the oracle names ids the build does not have, so its id scheme and DevMap's disagree: {unknown:#?}"
    );

    let scored = score_labels("Fixture", &built, &labels, &["rust".to_string()]).unwrap();
    let rust = &scored["rust"];
    eprintln!(
        "rust fixture scored against rustlabel: recall {} honest_miss {} unique {}",
        rust["recall"], rust["honest_miss"], rust["unique_global_precision"]
    );
    let (wrong, missed) = wrong_and_missed(&built, &labels, "rust");
    eprintln!("judged wrong: {wrong:#?}\nmissed: {missed:#?}");
    let precision = &rust["confident_edge_precision"];
    let (total, correct) = (
        precision["total"].as_u64().unwrap(),
        precision["correct"].as_u64().unwrap(),
    );
    assert!(total > 50, "{rust}");
    assert_eq!(total - correct, wrong.len() as u64, "{rust}");
    assert_eq!(wrong, names(&RUST_JUDGED_WRONG), "{rust}");
    for class in ["free_self", "non_self"] {
        let counts = &rust["recall"]["by_construct"][class];
        assert!(
            counts["total"].as_u64().unwrap() > 20,
            "{class} is not measured on the fixture: {rust}"
        );
    }
    assert_eq!(
        missed,
        &names(&RUST_DECLINED) | &names(&RUST_BOUND_TO_A_NAMESAKE),
        "{rust}"
    );
    // A miss is honest when the ledger names the call. None is silent, and the
    // calls bound to a namesake are the two known ones.
    assert_eq!(
        rust["honest_miss"],
        json!({
            "absent": missed.len(),
            "recorded": RUST_DECLINED.len(),
            "silent": 0,
            "wrongly_bound": RUST_BOUND_TO_A_NAMESAKE.len(),
            "rate": 1.0,
        }),
        "{rust}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// End-to-end verification of optional `rust-analyzer` enrichment on the Rust
/// accuracy fixture:
/// - When `rust-analyzer` + `rust-src` are available, enrichment resolves
///   known static limits (`rs.g6a` argument-driven `From` impl, renamed Cargo
///   dependencies, macro-generated imports), reduces `uninferred_receiver`
///   counts, tags every enriched edge with `lsp:rust-analyzer@...`, rejects
///   stdlib targets outside the repo, and leaves only the labelled sites the
///   static pass bound to a namesake (`RUST_BOUND_TO_A_NAMESAKE`).
/// - When `rust-analyzer` is absent, enrichment skips cleanly and preserves
///   the exact static graph.
#[test]
fn the_rust_fixture_enrichment_resolves_rs_g6a_and_preserves_static_fallback() {
    let (dir, _) = fixture_checkout("rust", "rust-enrichment");
    let stubs = registry_stubs::install(&dir);
    let static_built = common::build(&dir);
    let has_rs_g6a = |built: &Built| {
        built.resolution.edges.iter().any(|edge| {
            edge.source_symbol == "callers/src/g6use.rs::conv_g6"
                && edge.target_symbol == "callers/src/g6src.rs::CmdErr.from"
        })
    };
    assert!(
        !has_rs_g6a(&static_built),
        "rs.g6a should remain an honest static miss without enrichment"
    );

    let config = devmap_resolve::lsp::LspEnrichmentConfig {
        pass_budget: std::time::Duration::from_secs(120),
        load_budget: std::time::Duration::from_secs(60),
        ..devmap_resolve::lsp::LspEnrichmentConfig::default()
    };
    let (enriched_built, report) = common::build_with_lsp(&dir, &config);
    let ra_row = report
        .servers
        .iter()
        .find(|s| s.binary == "rust-analyzer")
        .expect("rust-analyzer server status row must be present");
    eprintln!("rust-analyzer enrichment status: {ra_row:?}");

    if ra_row.ran {
        assert!(
            report.edges_added > 0,
            "expected rust-analyzer to add edges on accuracy/rust: {ra_row:?}"
        );
        assert!(
            has_rs_g6a(&enriched_built),
            "rs.g6a (CmdErr::from) must resolve under rust-analyzer enrichment"
        );
        assert!(
            enriched_built.resolution.edges.iter().any(|edge| {
                edge.source_symbol == "renames/src/c1.rs::aliased_bail"
                    && edge.target_symbol == "renames/src/rdb.rs::Dup.mk16"
            }),
            "renamed Cargo dependency call must resolve under rust-analyzer enrichment"
        );

        let static_uninferred = static_built
            .resolution
            .unresolved
            .iter()
            .filter(|u| u.class == devmap_resolve::UnresolvedClass::UninferredReceiver)
            .count();
        let enriched_uninferred = enriched_built
            .resolution
            .unresolved
            .iter()
            .filter(|u| u.class == devmap_resolve::UnresolvedClass::UninferredReceiver)
            .count();
        assert!(
            enriched_uninferred < static_uninferred,
            "uninferred_receiver should drop under enrichment ({static_uninferred} -> {enriched_uninferred})"
        );

        for edge in &enriched_built.resolution.edges {
            if matches!(
                edge.resolution.as_ref().map(|r| r.kind()),
                Some(
                    devmap_resolve::ResolutionKind::LanguageServer
                        | devmap_resolve::ResolutionKind::LanguageServerDispatch
                )
            ) {
                assert!(
                    edge.details
                        .as_deref()
                        .is_some_and(|d| d.starts_with("lsp:rust-analyzer@")),
                    "every enriched edge must carry rust-analyzer provenance: {edge:?}"
                );
                assert!(
                    !std::path::Path::new(&edge.target_file).is_absolute()
                        && !edge.target_file.starts_with(".."),
                    "enriched target must stay inside repository root: {edge:?}"
                );
            }
        }

        let path = accuracy_root().join("rust.labels.json");
        let raw = std::fs::read_to_string(&path).unwrap();
        let labels = parse_labels(&raw).unwrap();
        // Enrichment asks about calls the static pass left open. It does not
        // revisit one already bound, so those two sites stay.
        let (_, missed) = wrong_and_missed(&enriched_built, &labels, "rust");
        assert_eq!(missed, names(&RUST_BOUND_TO_A_NAMESAKE));
    } else {
        // Zero-toolchain environment: static graph must be preserved intact.
        assert_eq!(report.edges_added, 0);
        assert_eq!(
            enriched_built.resolution.edges.len(),
            static_built.resolution.edges.len()
        );
    }
    let _ = std::fs::remove_dir_all(&stubs);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The committed TypeScript oracle labels (`ts.labels.json`, written by
/// `rust/tools/tslabel -root rust/testdata/accuracy/ts`) scored against the
/// TypeScript fixture build. Every id the oracle names is one the build has,
/// so the labeller's symbol ids and DevMap's agree.
#[test]
fn the_ts_oracle_labels_name_the_fixture_build_and_score_it() {
    let (dir, _) = fixture_checkout("ts", "tslabel");
    let built = common::build(&dir);
    let path = accuracy_root().join("ts.labels.json");
    let raw = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let labels = parse_labels(&raw).unwrap_or_else(|e| panic!("{}: {e}", path.display()));

    let known: BTreeSet<&str> = built
        .extractions
        .iter()
        .flat_map(|x| {
            std::iter::once(x.file_path.as_str())
                .chain(x.symbols.iter().map(|s| s.qualified_name.as_str()))
        })
        .collect();
    let mut unknown: BTreeSet<&str> = BTreeSet::new();
    for l in &labels.recall {
        assert_eq!(l.language, "typescript", "{l:?}");
        unknown.extend(
            std::iter::once(l.caller.as_str())
                .chain(l.truth.split('|'))
                .filter(|id| !known.contains(id)),
        );
    }
    for o in &labels.oracle {
        assert_eq!(o.language, "typescript");
        unknown.extend(
            o.covered_callers
                .iter()
                .map(String::as_str)
                .filter(|id| !known.contains(id)),
        );
        unknown.extend(
            o.uses
                .iter()
                .map(|(_, callee)| callee.as_str())
                .filter(|id| !known.contains(id)),
        );
    }
    assert!(
        unknown.is_empty(),
        "the oracle names ids the build does not have, so its id scheme and DevMap's disagree: {unknown:#?}"
    );

    let scored = score_labels("Fixture", &built, &labels, &["typescript".to_string()]).unwrap();
    let ts = &scored["typescript"];
    eprintln!("ts fixture scored against tslabel: {ts:#}");

    // The confident edges the oracle judges wrong, and the recall rows DevMap
    // misses, by name: each is one the fixture was written to hold.
    let (wrong, missed) = wrong_and_missed(&built, &labels, "typescript");
    eprintln!("judged wrong: {wrong:#?}\nmissed: {missed:#?}");
    let precision = &ts["confident_edge_precision"];
    assert!(precision["total"].as_u64().unwrap() > 50, "{ts}");
    assert!(wrong.is_empty(), "{wrong:#?}");
    assert_eq!(precision["correct"], precision["total"], "{ts}");
    assert!(ts["recall"]["total"].as_u64().unwrap() > 90, "{ts}");
    // DevMap misses one labelled site, a row the fixture states. (Four
    // more were pinned here until DevMap bound `const { reload } =
    // usePapers('q')` to the hook's `usePapers.reload` and kept the
    // module-level value use `{ spreadClear }` of an import, and
    // `FlHolderB.go -> FlOther.run` resolved once JS/TS constructor
    // `this.<field>` initializers populated `field_initializers`.)
    // * `useUnknown`: `{ ...spreadCore, ...spreadMake() }` where `spreadMake()`
    //   returns `object`. The checker trusts the type and binds `info` to
    //   `spreadCore.info`; the fixture (`ts.SP8`) has DevMap abstain, because
    //   the call's result may define `info` at run time. The oracle's limit,
    //   not DevMap's.
    assert_eq!(
        missed,
        BTreeSet::from([
            "typed_receiver apps/web/src/v/spreaduser.ts::useUnknown -> apps/web/src/v/spreadcore.ts::spreadCore.info".to_string(),
        ]),
        "{ts}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_c_oracle_labels_name_the_fixture_build_and_score_it() {
    let (dir, _) = fixture_checkout("c", "clabel");
    let built = common::build(&dir);
    let path = accuracy_root().join("c.labels.json");
    let raw = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let labels = parse_labels(&raw).unwrap_or_else(|e| panic!("{}: {e}", path.display()));

    let known: BTreeSet<&str> = built
        .extractions
        .iter()
        .flat_map(|x| {
            std::iter::once(x.file_path.as_str())
                .chain(x.symbols.iter().map(|s| s.qualified_name.as_str()))
        })
        .collect();
    let mut unknown: BTreeSet<&str> = BTreeSet::new();
    for l in &labels.recall {
        assert_eq!(l.language, "c", "{l:?}");
        unknown.extend(
            std::iter::once(l.caller.as_str())
                .chain(l.truth.split('|'))
                .filter(|id| !known.contains(id)),
        );
    }
    for o in &labels.oracle {
        assert_eq!(o.language, "c");
        unknown.extend(
            o.covered_callers
                .iter()
                .map(String::as_str)
                .filter(|id| !known.contains(id)),
        );
        unknown.extend(
            o.uses
                .iter()
                .map(|(_, callee)| callee.as_str())
                .filter(|id| !known.contains(id)),
        );
    }
    assert!(
        unknown.is_empty(),
        "the C oracle names ids the build does not have, so its id scheme and DevMap's disagree: {unknown:#?}"
    );

    let scored = score_labels("Fixture", &built, &labels, &["c".to_string()]).unwrap();
    let c = &scored["c"];
    let (wrong, missed) = wrong_and_missed(&built, &labels, "c");
    assert!(
        c["confident_edge_precision"]["total"].as_u64().unwrap() >= 5,
        "{c}"
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
    assert_eq!(
        c["confident_edge_precision"]["correct"], c["confident_edge_precision"]["total"],
        "{c}"
    );
    assert!(c["recall"]["total"].as_u64().unwrap() >= 5, "{c}");
    assert!(missed.is_empty(), "{missed:#?}");
    assert_eq!(c["honest_miss"]["absent"].as_u64().unwrap(), 0, "{c}");
    assert_eq!(
        c["dead_unmeasured"]["unlabelled"].as_u64().unwrap(),
        0,
        "{c}"
    );
    assert_eq!(
        c["dead_fp_by_tier"]["0.9"]["false_positive"]
            .as_u64()
            .unwrap(),
        0,
        "{c}"
    );
    assert!(
        c["dead_fp_by_tier"]["0.9"]["rows"].as_u64().unwrap() >= 3,
        "{c}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_java_oracle_labels_name_the_fixture_build_and_score_it() {
    let (dir, _) = fixture_checkout("java", "javalabel");
    let built = common::build(&dir);
    let path = accuracy_root().join("java.labels.json");
    let raw = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let labels = parse_labels(&raw).unwrap_or_else(|e| panic!("{}: {e}", path.display()));

    let known: BTreeSet<&str> = built
        .extractions
        .iter()
        .flat_map(|x| {
            std::iter::once(x.file_path.as_str())
                .chain(x.symbols.iter().map(|s| s.qualified_name.as_str()))
        })
        .collect();
    let mut unknown: BTreeSet<&str> = BTreeSet::new();
    for l in &labels.recall {
        assert_eq!(l.language, "java", "{l:?}");
        unknown.extend(
            std::iter::once(l.caller.as_str())
                .chain(l.truth.split('|'))
                .filter(|id| !known.contains(id)),
        );
    }
    for o in &labels.oracle {
        assert_eq!(o.language, "java");
        unknown.extend(
            o.covered_callers
                .iter()
                .map(String::as_str)
                .filter(|id| !known.contains(id)),
        );
        unknown.extend(
            o.uses
                .iter()
                .map(|(_, callee)| callee.as_str())
                .filter(|id| !known.contains(id)),
        );
    }
    assert!(
        unknown.is_empty(),
        "the Java oracle names ids the build does not have, so its id scheme and DevMap's disagree: {unknown:#?}"
    );

    let scored = score_labels("Fixture", &built, &labels, &["java".to_string()]).unwrap();
    let java = &scored["java"];
    let (wrong, missed) = wrong_and_missed(&built, &labels, "java");
    assert!(
        java["confident_edge_precision"]["total"].as_u64().unwrap() >= 5,
        "{java}"
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
    assert_eq!(
        java["confident_edge_precision"]["correct"], java["confident_edge_precision"]["total"],
        "{java}"
    );
    assert!(java["recall"]["total"].as_u64().unwrap() >= 5, "{java}");
    assert!(missed.is_empty(), "{missed:#?}");
    assert_eq!(java["honest_miss"]["absent"].as_u64().unwrap(), 0, "{java}");
    assert_eq!(
        java["dead_unmeasured"]["unlabelled"].as_u64().unwrap(),
        0,
        "{java}"
    );
    assert_eq!(
        java["dead_fp_by_tier"]["0.9"]["false_positive"]
            .as_u64()
            .unwrap(),
        0,
        "{java}"
    );
    assert!(
        java["dead_fp_by_tier"]["0.9"]["rows"].as_u64().unwrap() >= 2,
        "{java}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// An oracle judges every confident Calls/References edge from a caller it
/// read, right when it bound the same pair and wrong when it did not; an edge
/// from a caller it did not read is not judged at all.
#[test]
fn an_oracle_judges_every_confident_edge_from_a_caller_it_read_and_no_other() {
    let (dir, _) = go_fixture_checkout("oracle");
    let built = common::build(&dir);
    let go = vec!["go".to_string()];
    let dead = fixture_dead_labels();
    let score = |oracle: Value| {
        let labels =
            parse_labels(&json!({ "dead": dead, "oracle": [oracle] }).to_string()).unwrap();
        score_labels("Fixture", &built, &labels, &go).unwrap()["go"]["confident_edge_precision"]
            .clone()
    };

    let agrees = score(json!({
        "language": "go",
        "covered_callers": ["app/svc/svc.go::Caller01"],
        "uses": [{ "caller": "app/svc/svc.go::Caller01", "callee": "app/util/util.go::Target01", "impls": [] }]
    }));
    assert_eq!(agrees["total"], 1, "{agrees}");
    assert_eq!(agrees["correct"], 1, "{agrees}");

    // The same caller, an oracle that bound nothing: DevMap's edge is wrong.
    let disagrees = score(json!({
        "language": "go",
        "covered_callers": ["app/svc/svc.go::Caller01"],
        "uses": []
    }));
    assert_eq!(disagrees["total"], 1, "{disagrees}");
    assert_eq!(disagrees["correct"], 0, "{disagrees}");

    // A caller the oracle never read: nothing to judge.
    let unread = score(json!({ "language": "go", "covered_callers": [], "uses": [] }));
    assert_eq!(unread["total"], 0, "{unread}");

    // A use from a caller the oracle says it did not read is malformed.
    let err = parse_labels(
        &json!({ "oracle": [{
            "language": "go",
            "covered_callers": [],
            "uses": [{ "caller": "app/svc/svc.go::Caller01", "callee": "app/util/util.go::Target01", "impls": [] }]
        }] })
        .to_string(),
    )
    .unwrap_err();
    assert!(err.contains("not in covered_callers"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// An oracle that declares `heritage` judges every Extends/Implements edge
/// between two of its `heritage_types` against its embeds/implements facts,
/// and one that declares `routes` judges a HandlesRoute edge as a use from the
/// function that registers the route. An oracle that declares neither (every
/// oracle written before the field, rustlabel's included) judges calls only,
/// so its corpora's numbers do not move.
#[test]
fn a_closure_route_is_judged_by_route_uses_and_route_uses_never_judge_a_call() {
    let (dir, _) = go_fixture_checkout("oracle-route-uses");
    let built = common::build(&dir);
    let routes_fn = "app/web/web.go::Routes";
    let index = "app/web/web.go::handleIndex14";
    assert!(
        built
            .resolution
            .edges
            .iter()
            .any(|e| e.edge_kind == EdgeKind::HandlesRoute
                && e.source_symbol == "app/web/web.go::ANY /inline"
                && e.target_symbol == routes_fn),
        "the fixture's inline handler is handled by Routes"
    );
    let go = vec!["go".to_string()];
    let dead = fixture_dead_labels();
    let score = |route_uses: Value| {
        let oracle = json!({
            "language": "go", "judges": ["calls", "routes"],
            "covered_callers": [routes_fn, "app/web/web.go"], "uses": [],
            "route_uses": route_uses
        });
        let labels =
            parse_labels(&json!({ "dead": dead, "oracle": [oracle] }).to_string()).unwrap();
        score_labels("Fixture", &built, &labels, &go).unwrap()["go"].clone()
    };
    let correct = |row: &Value, family: &str| row["oracle_judged"][family]["correct"].as_u64();
    let total = |row: &Value, family: &str| row["oracle_judged"][family]["total"].as_u64();

    // The closure route: right with the route use, wrong without it.
    let hosted = score(json!([{ "caller": routes_fn, "callee": routes_fn }]));
    let bare = score(json!([]));
    assert_eq!(correct(&hosted, "routes"), Some(1), "{hosted}");
    assert_eq!(correct(&bare, "routes"), Some(0), "{bare}");
    assert_eq!(total(&hosted, "routes"), total(&bare, "routes"));

    // A pair listed only as a route use judges a route, never a call: the
    // Routes -> handleIndex14 reference stays wrong for calls.
    let listed = score(json!([{ "caller": routes_fn, "callee": index }]));
    assert!(total(&listed, "calls").unwrap() >= 1, "{listed}");
    assert_eq!(correct(&listed, "calls"), Some(0), "{listed}");
    assert_eq!(correct(&listed, "routes"), Some(1), "{listed}");

    // Route uses belong to the routes judge, and to callers the oracle read.
    for (bad, why) in [
        (
            json!({ "language": "go", "judges": ["calls"], "covered_callers": [routes_fn],
                    "uses": [], "route_uses": [{ "caller": routes_fn, "callee": routes_fn }] }),
            "does not judge routes",
        ),
        (
            json!({ "language": "go", "judges": ["calls", "routes"], "covered_callers": [],
                    "uses": [], "route_uses": [{ "caller": routes_fn, "callee": routes_fn }] }),
            "not in covered_callers",
        ),
    ] {
        let err = parse_labels(&json!({ "oracle": [bad] }).to_string()).unwrap_err();
        assert!(err.contains(why), "{err}");
    }
}

#[test]
fn an_oracle_judges_heritage_and_route_edges_only_when_it_declares_them() {
    let (dir, _) = go_fixture_checkout("oracle-heritage");
    let built = common::build(&dir);
    let edge = |kind: EdgeKind, src: &str, tgt: &str| {
        built
            .resolution
            .edges
            .iter()
            .find(|e| e.edge_kind == kind && e.source_symbol == src && e.target_symbol == tgt)
            .map(|e| e.confidence.to_millis())
    };
    let store = "app/store/store.go::Store";
    let base = "app/store/store.go::Base";
    // Whichever confident Implements edge the build has: DevMap emits one
    // only for the shapes it can see (an assertion, a test double), so the
    // pair is read from the build rather than assumed.
    let (file_reader, reader) = built
        .resolution
        .edges
        .iter()
        .find(|e| e.edge_kind == EdgeKind::Implements && e.confidence.to_millis() >= HIGH_MILLIS)
        .map(|e| (e.source_symbol.as_str(), e.target_symbol.as_str()))
        .expect("the Go fixture build has a confident Implements edge");
    let route = "app/web/web.go::ANY /";
    let index = "app/web/web.go::handleIndex14";
    let routes_fn = "app/web/web.go::Routes";
    for (kind, src, tgt) in [
        (EdgeKind::Extends, store, base),
        (EdgeKind::Implements, file_reader, reader),
        (EdgeKind::HandlesRoute, route, index),
    ] {
        let millis = edge(kind, src, tgt)
            .unwrap_or_else(|| panic!("the fixture build has no {kind:?} edge {src} -> {tgt}"));
        assert!(
            millis >= HIGH_MILLIS,
            "{kind:?} {src} -> {tgt} is not confident"
        );
    }
    let go = vec!["go".to_string()];
    let dead = fixture_dead_labels();
    let score = |oracle: Value| {
        let labels =
            parse_labels(&json!({ "dead": dead, "oracle": [oracle] }).to_string()).unwrap();
        score_labels("Fixture", &built, &labels, &go).unwrap()["go"].clone()
    };
    let total = |row: &Value, family: &str| row["oracle_judged"][family]["total"].as_u64();
    let correct = |row: &Value, family: &str| row["oracle_judged"][family]["correct"].as_u64();
    let types = json!([store, base, file_reader, reader]);
    let facts = json!([
        { "type": store, "base": base, "kind": "embeds" },
        { "type": file_reader, "base": reader, "kind": "implements" }
    ]);
    let uses = json!([{ "caller": routes_fn, "callee": index, "impls": [] }]);

    // Calls only (no `judges`): neither family is judged.
    let calls_only = score(json!({
        "language": "go", "covered_callers": [routes_fn, "app/web/web.go"], "uses": uses,
        "heritage_types": types, "heritage": facts
    }));
    assert_eq!(total(&calls_only, "heritage"), Some(0), "{calls_only}");
    assert_eq!(total(&calls_only, "routes"), Some(0), "{calls_only}");

    // Declared, and the facts agree: both edges and the route are right.
    let agrees = score(json!({
        "language": "go", "judges": ["calls", "heritage", "routes"],
        "covered_callers": [routes_fn, "app/web/web.go"], "uses": uses,
        "heritage_types": types, "heritage": facts
    }));
    assert_eq!(total(&agrees, "heritage"), Some(2), "{agrees}");
    assert_eq!(correct(&agrees, "heritage"), Some(2), "{agrees}");
    assert!(total(&agrees, "routes").unwrap() >= 1, "{agrees}");
    let route_wrong = total(&agrees, "routes").unwrap() - correct(&agrees, "routes").unwrap();

    // The oracle holds no embeds fact for Store, and binds nothing from
    // Routes: the Extends edge and the `/` route are judged wrong.
    let disagrees = score(json!({
        "language": "go", "judges": ["calls", "heritage", "routes"],
        "covered_callers": [routes_fn, "app/web/web.go"], "uses": [],
        "heritage_types": types,
        "heritage": [{ "type": file_reader, "base": reader, "kind": "implements" }]
    }));
    assert_eq!(total(&disagrees, "heritage"), Some(2), "{disagrees}");
    assert_eq!(correct(&disagrees, "heritage"), Some(1), "{disagrees}");
    assert!(
        total(&disagrees, "routes").unwrap() - correct(&disagrees, "routes").unwrap() > route_wrong,
        "{disagrees}"
    );
    // A kind mismatch is wrong: Store does not implement Base.
    let mismatch = score(json!({
        "language": "go", "judges": ["heritage"], "covered_callers": [], "uses": [],
        "heritage_types": [store, base],
        "heritage": [{ "type": store, "base": base, "kind": "implements" }]
    }));
    assert_eq!(total(&mismatch, "heritage"), Some(1), "{mismatch}");
    assert_eq!(correct(&mismatch, "heritage"), Some(0), "{mismatch}");

    // A type the oracle did not answer for, and a registrar it did not read,
    // are not judged at all.
    let unread = score(json!({
        "language": "go", "judges": ["calls", "heritage", "routes"],
        "covered_callers": [], "uses": [], "heritage_types": [], "heritage": []
    }));
    assert_eq!(total(&unread, "heritage"), Some(0), "{unread}");
    assert_eq!(total(&unread, "routes"), Some(0), "{unread}");

    // The judged edges are in confident precision too.
    assert!(
        agrees["confident_edge_precision"]["total"].as_u64()
            > calls_only["confident_edge_precision"]["total"].as_u64(),
        "{agrees}\n{calls_only}"
    );

    for (bad, why) in [
        (
            json!({ "language": "go", "judges": ["calls", "types"], "covered_callers": [], "uses": [] }),
            "unknown judge",
        ),
        (
            json!({ "language": "go", "judges": ["heritage"], "covered_callers": [], "uses": [],
                    "heritage_types": [store], "heritage": [{ "type": store, "base": base, "kind": "embeds" }] }),
            "not in heritage_types",
        ),
        (
            json!({ "language": "go", "judges": ["heritage"], "covered_callers": [], "uses": [],
                    "heritage_types": [store, base], "heritage": [{ "type": store, "base": base, "kind": "inherits" }] }),
            "kind",
        ),
        (
            json!({ "language": "go", "judges": ["heritage"], "covered_callers": [], "uses": [] }),
            "heritage_types",
        ),
    ] {
        let err = parse_labels(&json!({ "oracle": [bad] }).to_string()).unwrap_err();
        assert!(err.contains(why), "{why}: {err}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn row(precision: (u64, u64), recall: (u64, u64), honest: (u64, u64), dead: (u64, u64)) -> Value {
    let rate = |(a, b): (u64, u64)| (b > 0).then(|| a as f64 / b as f64);
    json!({
        "confident_edge_precision": { "correct": precision.0, "total": precision.1, "rate": rate(precision) },
        "recall": { "present": recall.0, "total": recall.1, "rate": rate(recall), "by_construct": {} },
        "honest_miss": { "recorded": honest.0, "absent": honest.1, "rate": rate(honest) },
        "dead_fp_by_tier": { "0.9": { "false_positive": dead.0, "rows": dead.1 } },
    })
}

fn floors() -> BTreeMap<String, f64> {
    load_pins().1.floors
}

fn gates() -> Gates {
    load_pins().1
}

#[test]
fn a_gate_that_held_must_keep_holding_and_one_that_did_not_may_only_stay_put() {
    // First record, everything below the floors: the recall floor is only a
    // ratchet, so a first recall below it is a baseline; the absolute gates
    // (precision, honest-miss, dead FP) are open whatever `previous` says.
    let first = row((90, 100), (60, 100), (90, 100), (3, 10));
    let found = regression_gates("go", None, &first, &floors());
    assert_eq!(found.len(), 3, "{found:?}");
    assert!(!found.iter().any(|f| f.contains("recall")), "{found:?}");

    // The same numbers again: unchanged is not a regression, only still open.
    let found = regression_gates("go", Some(&first), &first, &floors());
    assert_eq!(found.len(), 3, "{found:?}");
    assert!(!found.iter().any(|f| f.contains("regressed")), "{found:?}");

    // Precision fell two points: a regression even though it never met 0.95.
    let worse = row((88, 100), (60, 100), (90, 100), (3, 10));
    let found = regression_gates("go", Some(&first), &worse, &floors());
    assert!(
        found
            .iter()
            .any(|f| f.contains("confident edge precision regressed")),
        "{found:?}"
    );

    // Met the floor once, must meet it again.
    let good = row((97, 100), (97, 100), (99, 100), (0, 10));
    assert!(regression_gates("go", Some(&good), &good, &floors()).is_empty());
    let slipped = row((94, 100), (97, 100), (99, 100), (0, 10));
    let found = regression_gates("go", Some(&good), &slipped, &floors());
    assert!(
        found.iter().any(|f| f.contains("no longer meets")),
        "{found:?}"
    );

    // Recall under the Go floor (95) that previously held.
    let low_recall = row((97, 100), (90, 100), (99, 100), (0, 10));
    let found = regression_gates("go", Some(&good), &low_recall, &floors());
    assert!(found.iter().any(|f| f.contains("recall")), "{found:?}");

    // Dead false positives rising is a regression with zero tolerance.
    let dead_worse = row((97, 100), (97, 100), (99, 100), (1, 10));
    let found = regression_gates("go", Some(&good), &dead_worse, &floors());
    assert!(
        found.iter().any(|f| f.contains("dead false-positive")),
        "{found:?}"
    );
}

#[test]
fn an_absolute_floor_is_open_on_a_first_measurement_and_a_recall_floor_is_not() {
    // The scholarlm TypeScript shape: honest-miss 26/27 = 96.3% against 98%,
    // with no previous row.
    let first = row((97, 100), (90, 100), (26, 27), (0, 10));
    let found = regression_gates("typescript", None, &first, &floors());
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].contains("honest-miss rate 0.963 does not meet the absolute floor 0.980"),
        "{found:?}"
    );

    // Each absolute gate on its own, with no previous row.
    let found = regression_gates(
        "go",
        None,
        &row((94, 100), (90, 100), (99, 100), (0, 10)),
        &floors(),
    );
    assert!(
        found
            .iter()
            .any(|f| f.contains("confident edge precision 0.940")),
        "{found:?}"
    );
    let found = regression_gates(
        "go",
        None,
        &row((97, 100), (90, 100), (99, 100), (1, 10)),
        &floors(),
    );
    assert!(
        found
            .iter()
            .any(|f| f.contains("dead false-positive rate 0.100")),
        "{found:?}"
    );

    // Exactly at each threshold is met, not open.
    let at = row((95, 100), (88, 100), (98, 100), (1, 20));
    assert!(regression_gates("go", None, &at, &floors()).is_empty());

    // Previous met, current does not: "no longer meets" plus the regression,
    // and not also the absolute-floor line.
    let good = row((97, 100), (90, 100), (99, 100), (0, 10));
    let slipped = row((97, 100), (90, 100), (96, 100), (0, 10));
    let found = regression_gates("go", Some(&good), &slipped, &floors());
    assert_eq!(
        found.iter().filter(|f| f.contains("honest-miss")).count(),
        2,
        "no longer meets + regressed: {found:?}"
    );
    assert!(
        found.iter().any(|f| f.contains("no longer meets")),
        "{found:?}"
    );
    assert!(
        !found.iter().any(|f| f.contains("absolute floor")),
        "{found:?}"
    );

    // Previous unmet and current unmet: still open.
    let prev = row((97, 100), (90, 100), (95, 100), (0, 10));
    let found = regression_gates("go", Some(&prev), &slipped, &floors());
    assert!(
        found.iter().any(|f| f.contains("absolute floor")),
        "{found:?}"
    );

    // n = 0: unmeasured, not passed and not a panic.
    let found = regression_gates(
        "go",
        None,
        &row((97, 100), (90, 100), (0, 0), (0, 10)),
        &floors(),
    );
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].contains("honest-miss rate is unmeasured"),
        "{found:?}"
    );
}

#[test]
fn an_unmeasured_gate_is_reported_and_never_passes() {
    let unlabelled = row((0, 0), (0, 0), (0, 0), (0, 0));
    let found = evaluate_gates("python", None, &unlabelled, None, &gates());
    assert!(
        found
            .iter()
            .any(|f| f.contains("confident edge precision is unmeasured")),
        "{found:?}"
    );
    assert!(
        found
            .iter()
            .any(|f| f.contains("honest-miss rate is unmeasured")),
        "{found:?}"
    );
    assert!(
        found.iter().any(|f| f.contains("recall is unmeasured")),
        "{found:?}"
    );
    for claim in [
        "recall card target 0.880 is unmeasured",
        "UniqueGlobal precision is unmeasured",
        "AmbiguousGlobal edges are unmeasured",
    ] {
        assert!(
            found.iter().any(|f| f.contains(claim)),
            "{claim}: {found:?}"
        );
    }
    // A corpus with no labels at all is `Null`, and fails the same way.
    let found = evaluate_gates("go", None, &Value::Null, None, &gates());
    assert!(
        found
            .iter()
            .any(|f| f.contains("confident edge precision is unmeasured")),
        "{found:?}"
    );
}

/// A label-free measurement row for one language.
fn measured(ambiguous: u64, unique: u64) -> Value {
    json!({
        "ambiguous_global_edges": ambiguous,
        "use_edges_by_resolution": { "AmbiguousGlobal": ambiguous, "UniqueGlobal": unique, "SameFile": 10 },
    })
}

/// A labelled row that meets every claim for Go (target 95).
fn meeting_go_claims() -> Value {
    let mut r = row((97, 100), (96, 100), (99, 100), (0, 10));
    r["unique_global_precision"] = json!({ "correct": 19, "total": 20, "rate": 0.95 });
    r
}

#[test]
fn the_claim_gates_pass_only_when_every_claim_is_measured_and_met() {
    let m = measured(0, 20);
    let found = claim_gates("go", &meeting_go_claims(), Some(&m), &gates());
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn ambiguous_global_edges_fail_the_gate_whatever_the_previous_record_said() {
    let found = claim_gates(
        "go",
        &meeting_go_claims(),
        Some(&measured(13, 20)),
        &gates(),
    );
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("13 AmbiguousGlobal edge(s)"), "{found:?}");
    // Absolute: an unchanged nonzero count against an identical previous row
    // still fails through evaluate_gates.
    let r = meeting_go_claims();
    let found = evaluate_gates("go", Some(&r), &r, Some(&measured(13, 20)), &gates());
    assert!(
        found.iter().any(|f| f.contains("AmbiguousGlobal")),
        "{found:?}"
    );
}

#[test]
fn unique_global_precision_is_gated_at_095_and_vacuous_only_with_no_unique_global_edge() {
    let mut r = meeting_go_claims();
    r["unique_global_precision"] = json!({ "correct": 18, "total": 20, "rate": 0.9 });
    let found = claim_gates("go", &r, Some(&measured(0, 20)), &gates());
    assert!(
        found
            .iter()
            .any(|f| f.contains("UniqueGlobal precision 0.900 is below 0.950")),
        "{found:?}"
    );

    r["unique_global_precision"] = json!({ "correct": 0, "total": 0, "rate": null });
    let found = claim_gates("go", &r, Some(&measured(0, 20)), &gates());
    assert!(
        found
            .iter()
            .any(|f| f.contains("UniqueGlobal precision is unmeasured")),
        "20 UniqueGlobal edges and no label on any: {found:?}"
    );
    let found = claim_gates("go", &r, Some(&measured(0, 0)), &gates());
    assert!(found.is_empty(), "no UniqueGlobal edge to judge: {found:?}");
}

#[test]
fn a_card_target_is_absolute_and_separate_from_the_baseline_floor() {
    // 85% clears the Python floor (78) but not the Python card's target (88).
    // (Go's floor has risen to its target, so it no longer shows the gap.)
    let mut r = meeting_go_claims();
    r["recall"] = json!({ "present": 85, "total": 100, "rate": 0.85, "by_construct": {} });
    assert!(regression_gates("python", None, &r, &floors()).is_empty());
    let found = claim_gates("python", &r, Some(&measured(0, 20)), &gates());
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].contains("recall 0.850 is below the card target 0.880"),
        "{found:?}"
    );

    // Rust: each class against its own target (95 / 75).
    let mut rust = meeting_go_claims();
    rust["recall"]["by_construct"] = json!({
        "free_self": { "correct": 96, "total": 100, "rate": 0.96 },
        "non_self": { "correct": 70, "total": 100, "rate": 0.70 },
    });
    let found = claim_gates("rust", &rust, Some(&measured(0, 20)), &gates());
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("recall[non_self] 0.700"), "{found:?}");
}

#[test]
fn a_language_with_no_recall_entry_is_reported_as_ungated() {
    let mut g = gates();
    g.targets.remove("kotlin");
    let found = claim_gates("kotlin", &meeting_go_claims(), Some(&measured(0, 20)), &g);
    assert!(found.iter().any(|f| f.contains("ungated")), "{found:?}");
    let found = regression_gates("cobol", None, &meeting_go_claims(), &g.floors);
    assert!(found.iter().any(|f| f.contains("ungated")), "{found:?}");
}

#[test]
fn no_recall_floor_or_card_target_is_ever_lowered() {
    let g = gates();
    for (table, minimums, what) in [
        (&g.floors, &MIN_RECALL_FLOORS_PERCENT, "floor"),
        (&g.targets, &MIN_RECALL_TARGETS_PERCENT, "card target"),
    ] {
        for (key, min) in minimums {
            let now = table[*key] * 100.0;
            assert!(
                now + 1e-9 >= *min,
                "corpora.json lowers the {key} recall {what} to {now} (minimum {min}); a {what} \
                 only ratchets up, in the change that earns it"
            );
        }
    }
    for key in RECALL_KEYS {
        assert!(
            g.targets[key] + 1e-9 >= g.floors[key],
            "{key}: card target {} is below its floor {}",
            g.targets[key],
            g.floors[key]
        );
    }
}

#[test]
fn the_record_must_include_d0552ae1_and_every_language_lane() {
    let g = gates();
    for c in &g.must_include {
        assert_eq!(c.len(), 40, "{c}: a full commit id");
        assert!(c.chars().all(|ch| ch.is_ascii_hexdigit()), "{c}");
    }
    assert!(
        g.must_include
            .iter()
            .any(|c| c == "d0552ae16cc969a98d2055bd90efba473306c278"),
        "S2 (d0552ae1) must be required of every record row"
    );
}

fn pin(name: &str, langs: &[&str]) -> Pin {
    Pin {
        name: name.into(),
        commit: "a".repeat(40),
        languages: langs.iter().map(|l| (*l).to_string()).collect(),
    }
}

#[test]
fn a_stale_or_missing_measurement_is_an_open_gate() {
    let g = gates();
    let p = pin("corpus", &["go"]);
    let mut record = json!({ "corpora": [], "measurements": [] });
    let open = open_gates(&record, std::slice::from_ref(&p), &g);
    assert!(
        open.iter().any(|f| f.contains("no label-free measurement")),
        "{open:?}"
    );

    record["measurements"] = json!([{
        "name": "corpus", "corpus_commit": "a".repeat(40), "devmap_commit": "40b6bbbf", "date": "2026-10-10",
        "languages": { "go": measured(0, 0) },
    }]);
    let open = open_gates(&record, std::slice::from_ref(&p), &g);
    assert!(open.iter().any(|f| f.contains("stale")), "{open:?}");

    record["measurements"][0]["includes_commits"] = json!(g.must_include);
    record["corpora"] = json!([{ "name": "corpus", "corpus_commit": "a".repeat(40), "languages": { "go": meeting_go_claims() } }]);
    let open = open_gates(&record, std::slice::from_ref(&p), &g);
    let corpus_open: Vec<&String> = open.iter().filter(|f| f.starts_with("corpus:")).collect();
    assert!(
        corpus_open.is_empty(),
        "fresh, labelled and meeting every claim: {corpus_open:?}"
    );
    assert!(
        open.iter()
            .any(|f| f.starts_with("c: no pinned corpus in corpora.json covers c")),
        "unpinned recall keys must still emit open gates: {open:?}"
    );

    // A labelled row at another corpus commit is not a measurement of the pin.
    record["corpora"][0]["corpus_commit"] = json!("b".repeat(40));
    let open = open_gates(&record, std::slice::from_ref(&p), &g);
    assert!(
        open.iter()
            .any(|f| f.contains("confident edge precision is unmeasured")),
        "{open:?}"
    );
}

#[test]
fn all_recall_keys_have_pinned_corpora_in_corpora_json() {
    let (pins, _) = load_pins();
    let pinned_langs: BTreeSet<&str> = pins
        .iter()
        .flat_map(|p| p.languages.iter().map(String::as_str))
        .collect();
    for key in RECALL_KEYS {
        let lang = match key {
            "rust_free_self" | "rust_non_self" => "rust",
            other => other,
        };
        assert!(
            pinned_langs.contains(lang),
            "RECALL_KEYS entry {key:?} (language {lang:?}) has no pinned corpus in corpora.json; pinned languages: {pinned_langs:?}"
        );
    }
}

#[test]
fn open_gates_flags_unpinned_recall_keys_including_c_and_java() {
    let (pins, g) = load_pins();
    let record = load_record();
    let open = open_gates(&record, &pins, &g);

    // When `c` or `java` is absent from corpora.json pins, open_gates() must
    // emit an explicit open gate rather than silently passing them.
    let pinned_langs: BTreeSet<&str> = pins
        .iter()
        .flat_map(|p| p.languages.iter().map(String::as_str))
        .collect();
    for key in ["c", "java"] {
        if !pinned_langs.contains(key) {
            assert!(
                open.iter()
                    .any(|f| f.starts_with(&format!("{key}: no pinned corpus"))),
                "expected open gate for unpinned recall key {key}, got: {open:?}"
            );
        }
    }

    // Synthetic check: omitting `c` and `java` from pins always emits open
    // gates for both, and adding pins for them clears the unpinned-corpus gate
    // (replacing it with per-corpus measurement/label gates).
    let without_c_java = vec![
        pin("go-ts", &["go", "typescript"]),
        pin("py", &["python"]),
        pin("rs", &["rust"]),
        pin("mob", &["swift", "kotlin"]),
    ];
    let empty_record = json!({ "corpora": [], "measurements": [] });
    let open_without = open_gates(&empty_record, &without_c_java, &g);
    for key in ["c", "java"] {
        assert!(
            open_without
                .iter()
                .any(|f| f.starts_with(&format!("{key}: no pinned corpus"))),
            "expected unpinned gate for {key}: {open_without:?}"
        );
    }
    for key in [
        "go",
        "python",
        "typescript",
        "rust_free_self",
        "rust_non_self",
        "swift",
        "kotlin",
    ] {
        assert!(
            !open_without
                .iter()
                .any(|f| f.starts_with(&format!("{key}: no pinned corpus"))),
            "pinned key {key} should not emit an unpinned-corpus gate: {open_without:?}"
        );
    }

    let mut with_c_java = without_c_java;
    with_c_java.push(pin("c-repo", &["c"]));
    with_c_java.push(pin("java-repo", &["java"]));
    let open_with = open_gates(&empty_record, &with_c_java, &g);
    for key in RECALL_KEYS {
        assert!(
            !open_with
                .iter()
                .any(|f| f.starts_with(&format!("{key}: no pinned corpus"))),
            "key {key} is pinned and must not emit an unpinned-corpus gate: {open_with:?}"
        );
    }
    assert!(
        open_with
            .iter()
            .any(|f| f.starts_with("c-repo: c: recall card target")),
        "pinned unlabelled c corpus must still fail recall target gate: {open_with:?}"
    );
    assert!(
        open_with
            .iter()
            .any(|f| f.starts_with("java-repo: java: recall card target")),
        "pinned unlabelled java corpus must still fail recall target gate: {open_with:?}"
    );
}

#[test]
fn dead_code_and_december_must_include_gates_catch_stale_october_rows() {
    let mut g = gates();
    let dec_commit = "d3679f8810000000000000000000000000000001".to_string();
    g.must_include.push(dec_commit);

    let p = pin("Lappi-decision", &["python"]);
    // An October 2026 measurement row includes only the older commits and omits
    // the refreshed December 2026 commit, and its labelled row lacks 0.9-tier
    // dead-code labels (dead_unmeasured > 0).
    let oct_includes: Vec<String> = gates().must_include;
    let mut py_row = meeting_go_claims();
    py_row["dead_unmeasured"] = json!({ "unlabelled": 3, "malformed": 0 });
    py_row["dead_fp_by_tier"] = json!({});

    let record = json!({
        "measurements": [{
            "name": "Lappi-decision",
            "corpus_commit": "a".repeat(40),
            "devmap_commit": "bcba2d60",
            "date": "2026-10-15",
            "includes_commits": oct_includes,
            "languages": { "python": measured(0, 0) },
        }],
        "corpora": [{
            "name": "Lappi-decision",
            "corpus_commit": "a".repeat(40),
            "languages": { "python": py_row },
        }],
    });

    let open = open_gates(&record, std::slice::from_ref(&p), &g);
    assert!(
        open.iter()
            .any(|f| f
                .starts_with("Lappi-decision: stale - measured at DevMap bcba2d60 (2026-10-15)")),
        "refreshed December 2026 must_include commit must flag stale October 2026 row: {open:?}"
    );
    assert!(
        open.iter().any(|f| f
            == "Lappi-decision: python: 0.9-tier dead false-positive rate is unmeasured (no labels), so it cannot pass"),
        "unlabelled 0.9-tier dead-code row must emit an open gate: {open:?}"
    );
}

#[test]
fn a_re_measured_corpus_supersedes_its_previous_row_and_keeps_it() {
    // Runner rows: each carries the `corpus_commit` it was measured at.
    let row = |name: &str, v: i64| json!({ "name": name, "corpus_commit": "p", "v": v });
    let mut record = json!({ "measurements": [row("a", 1), row("b", 1)] });
    supersede(&mut record, "measurements", "a", row("a", 2), "2026-10-13");
    supersede(&mut record, "measurements", "c", row("c", 1), "2026-10-13");
    let names: Vec<(&str, i64)> = record["measurements"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["name"].as_str().unwrap(), e["v"].as_i64().unwrap()))
        .collect();
    assert_eq!(names, [("b", 1), ("a", 2), ("c", 1)]);
    let old = record["superseded"].as_array().unwrap();
    assert_eq!(old.len(), 1, "only the replaced row moves: {old:?}");
    assert_eq!(old[0]["list"], "measurements");
    assert_eq!(old[0]["superseded_on"], "2026-10-13");
    assert_eq!(old[0]["entry"], row("a", 1));
}

#[test]
fn rust_recall_is_gated_per_class() {
    let mut r = row((97, 100), (90, 100), (99, 100), (0, 10));
    r["recall"]["by_construct"] = json!({
        "free_self": { "correct": 92, "total": 100, "rate": 0.92 },
        "non_self": { "correct": 40, "total": 100, "rate": 0.40 },
    });
    let mut prev = r.clone();
    prev["recall"]["by_construct"]["non_self"] =
        json!({ "correct": 50, "total": 100, "rate": 0.5 });
    let found = regression_gates("rust", Some(&prev), &r, &floors());
    assert!(
        found.iter().any(|f| f.contains("recall[non_self]")),
        "{found:?}"
    );
    assert!(
        !found.iter().any(|f| f.contains("recall[free_self]")),
        "{found:?}"
    );
}

#[test]
fn every_pinned_corpus_has_a_forty_hex_commit_and_a_language() {
    let (pins, gates) = load_pins();
    let floors = gates.floors;
    assert!(!pins.is_empty());
    for pin in pins {
        assert_eq!(pin.commit.len(), 40, "{} commit {:?}", pin.name, pin.commit);
        assert!(pin.commit.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(!pin.languages.is_empty(), "{} names no language", pin.name);
    }
    for key in [
        "go",
        "python",
        "typescript",
        "rust_free_self",
        "rust_non_self",
        "swift",
        "kotlin",
    ] {
        assert!(floors.contains_key(key), "no recall floor for {key}");
    }
}

// ------------------------------------- honest-miss split, tiers, unverifiable

/// A site that received a wrong HIGH edge is one defect: precision debits it
/// once, and the honest-miss gate reports it as `wrongly_bound` instead of
/// counting it a second time as a silent miss.
#[test]
fn a_wrong_high_edge_is_counted_once_in_precision_and_as_wrongly_bound_not_silent() {
    let (dir, _) = go_fixture_checkout("wrong-high");
    let built = common::build(&dir);
    let ledger_row = built
        .resolution
        .unresolved
        .iter()
        .find(|u| UNATTRIBUTED_LABELS.contains(&u.class.label()))
        .expect("the Go fixture records an unattributed call in its ledger");
    let recorded_site = json!({
        "language": "go", "construct": "recorded", "caller": ledger_row.source_symbol,
        "name": ledger_row.callee_name, "truth": "app/util/util2.go::Target02",
    });
    let labels = parse_labels(
        &json!({
            "edges": [{ "language": "go", "caller": "app/svc/svc.go::Caller01", "callee": "app/util/util.go::Target01", "correct": false }],
            "recall": [
                // Caller01 is bound HIGH to Target01; the truth is said to be Target02.
                { "language": "go", "construct": "wrong", "caller": "app/svc/svc.go::Caller01", "name": "Target01", "truth": "app/util/util2.go::Target02" },
                // No edge and no ledger row for this name at all.
                { "language": "go", "construct": "silent", "caller": "app/svc/svc.go::Caller01", "name": "NoSuchCall", "truth": "app/util/util2.go::Target02" },
                recorded_site,
            ],
            "dead": fixture_dead_labels(),
        })
        .to_string(),
    )
    .unwrap();
    let scored = score_labels("Fixture", &built, &labels, &["go".to_string()]).unwrap();
    let go = &scored["go"];
    assert_eq!(go["confident_edge_precision"]["total"], 1, "{go}");
    assert_eq!(go["confident_edge_precision"]["correct"], 0, "{go}");
    let honest = &go["honest_miss"];
    assert_eq!(honest["wrongly_bound"], 1, "{honest}");
    assert_eq!(honest["silent"], 1, "{honest}");
    assert_eq!(honest["recorded"], 1, "{honest}");
    assert_eq!(honest["absent"], 3, "{honest}");
    // wrongly_bound is outside the denominator: 1 / (1 + 1).
    assert_eq!(honest["rate"], 0.5, "{honest}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn honest_miss_rate_ignores_wrongly_bound_sites_and_is_unmeasured_without_a_denominator() {
    let only_wrong = HonestMiss {
        wrongly_bound: 4,
        ..HonestMiss::default()
    };
    assert_eq!(only_wrong.rate(), None);
    assert_eq!(only_wrong.json()["absent"], 4);
    let mixed = HonestMiss {
        recorded: 3,
        silent: 1,
        wrongly_bound: 9,
    };
    assert_eq!(mixed.rate(), Some(0.75));
}

#[test]
fn the_dead_gate_tells_an_empty_tier_from_an_unmeasured_one_and_only_the_empty_tier_passes() {
    let tier = |rows: u64, fp: u64| json!({ "dead_fp_by_tier": { "0.9": { "false_positive": fp, "rows": rows } } });
    assert_eq!(dead_fp_state(&tier(10, 1)), DeadFp::Measured(0.1));
    assert_eq!(dead_fp_state(&tier(0, 0)), DeadFp::EmptyTier);
    assert_eq!(dead_fp_state(&Value::Null), DeadFp::Unmeasured);
    let mut unlabelled = tier(10, 0);
    unlabelled["dead_unmeasured"] = json!({ "unlabelled": 2, "malformed": 0 });
    assert_eq!(dead_fp_state(&unlabelled), DeadFp::Unmeasured);
    let mut empty_but_malformed = tier(0, 0);
    empty_but_malformed["dead_unmeasured"] = json!({ "unlabelled": 0, "malformed": 1 });
    assert_eq!(dead_fp_state(&empty_but_malformed), DeadFp::Unmeasured);

    let dead_findings = |row: &Value| -> Vec<String> {
        regression_gates("go", None, row, &BTreeMap::new())
            .into_iter()
            .filter(|f| f.contains("dead false-positive rate"))
            .collect()
    };
    // Owner ruling 2026-11-29: an empty tier is zero false positives. It is
    // still told apart from a measured one by `dead_fp_state`.
    let empty = dead_findings(&tier(0, 0));
    assert!(empty.is_empty(), "{empty:?}");
    let unmeasured = dead_findings(&Value::Null);
    assert_eq!(unmeasured.len(), 1, "{unmeasured:?}");
    assert!(unmeasured[0].contains("is unmeasured"), "{unmeasured:?}");
    assert!(dead_findings(&tier(10, 0)).is_empty());
}

/// `tools/accuracy/cmd/labelmerge` writes the file this runner reads; its
/// golden output must parse here, so the two sides cannot drift apart.
#[test]
fn the_labelmerge_golden_output_parses_as_runner_labels() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tools/accuracy/cmd/labelmerge/testdata/merged.golden.json");
    let raw = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let labels = parse_labels(&raw).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    assert_eq!(labels.edges.len(), 2);
    // Three unsited Go rows, one Python row, and two sited TypeScript calls of
    // one name (two sites, two rows).
    assert_eq!(labels.recall.len(), 7);
    assert_eq!(labels.oracle.len(), 1);
    assert_eq!(labels.dead.len(), 2);
    let hashed = labels
        .dead
        .iter()
        .all(|d| d.symbol_hash.as_deref().is_some_and(is_identity_hash));
    assert!(hashed, "{:?}", labels.dead);
}

fn unverifiable_pin(languages: &[&str]) -> Pin {
    Pin {
        name: "Corpus".into(),
        commit: "0".repeat(40),
        languages: languages.iter().map(|l| (*l).to_string()).collect(),
    }
}

fn committed_corpus_row() -> Value {
    json!({
        "name": "Corpus", "corpus_commit": "0".repeat(40),
        "languages": {
            "go": row((99, 100), (96, 100), (100, 100), (0, 20)),
            "python": row((99, 100), (90, 100), (100, 100), (0, 20)),
        },
    })
}

#[test]
fn a_committed_row_whose_labels_are_missing_is_unverifiable_and_fails_the_gate() {
    let pin = unverifiable_pin(&["go", "python"]);
    let committed = committed_corpus_row();

    // No labels file at all: both committed rows are kept and stamped.
    let entry = carry_unverifiable(Some(&committed), None, &pin).expect("rows are carried");
    for lang in ["go", "python"] {
        let reason = entry["languages"][lang]["unverifiable"].as_str().unwrap();
        assert!(
            reason.contains("no labels file was found for Corpus"),
            "{reason}"
        );
        let found = evaluate_gates(
            lang,
            Some(&committed["languages"][lang]),
            &entry["languages"][lang],
            None,
            &gates(),
        );
        assert_eq!(found, vec![unverifiable_gate(lang, reason)], "{found:?}");
    }

    // Labels that cover only python: go is stamped, python is the fresh row.
    let fresh = json!({ "name": "Corpus", "corpus_commit": "0".repeat(40),
        "languages": { "python": row((99, 100), (90, 100), (100, 100), (0, 20)) } });
    let entry = carry_unverifiable(Some(&committed), Some(fresh), &pin).unwrap();
    assert!(entry["languages"]["go"]["unverifiable"]
        .as_str()
        .unwrap()
        .contains("nothing for this language"));
    assert!(entry["languages"]["python"]["unverifiable"].is_null());

    // open_gates over a record holding the stamped rows names corpus + language.
    let stamped = carry_unverifiable(Some(&committed), None, &pin).unwrap();
    let record = json!({ "corpora": [stamped], "measurements": [] });
    let open = open_gates(&record, std::slice::from_ref(&pin), &gates());
    for lang in ["go", "python"] {
        let wanted = format!("Corpus: {lang}: committed labelled row is unverifiable");
        assert!(open.iter().any(|g| g.starts_with(&wanted)), "{open:?}");
    }
}

#[test]
fn rows_with_labels_or_without_a_committed_row_are_not_marked_unverifiable() {
    let pin = unverifiable_pin(&["go", "python"]);
    let committed = committed_corpus_row();
    // Nothing committed: an unlabelled corpus stays unmeasured, not unverifiable.
    assert_eq!(carry_unverifiable(None, None, &pin), None);
    // Every committed language scored this run: the fresh entry is untouched.
    let fresh = committed_corpus_row();
    assert_eq!(
        carry_unverifiable(Some(&committed), Some(fresh.clone()), &pin),
        Some(fresh)
    );
    // A language the pin does not list is not this run's business.
    let go_only = unverifiable_pin(&["go"]);
    let fresh_go = json!({ "name": "Corpus", "corpus_commit": "0".repeat(40),
        "languages": { "go": row((99, 100), (96, 100), (100, 100), (0, 20)) } });
    assert_eq!(
        carry_unverifiable(Some(&committed), Some(fresh_go.clone()), &go_only),
        Some(fresh_go)
    );
    // A labels file that scored no language still stamps every committed row.
    let empty = json!({ "name": "Corpus", "corpus_commit": "0".repeat(40), "languages": {} });
    let entry = carry_unverifiable(Some(&committed), Some(empty), &pin).unwrap();
    assert!(!entry["languages"]["go"]["unverifiable"].is_null());
}

// ------------------------------------------------------------ ATTACK probes
// Adversarial tests for the honest-miss split, tiers and unverifiable rows.
// A failing test here is a break; see the commit message of this branch.

fn attack_labels(recall: Vec<Value>, edges: Vec<Value>) -> Labels {
    parse_labels(
        &json!({ "edges": edges, "recall": recall, "dead": fixture_dead_labels() }).to_string(),
    )
    .unwrap()
}

fn attack_recall(name: &str, truth: &str) -> Value {
    json!({ "language": "go", "construct": "atk", "caller": "app/svc/svc.go::Caller01",
            "name": name, "truth": truth })
}

fn attack_honest(label: &str, labels: &Labels) -> (Value, Value) {
    let (dir, _) = go_fixture_checkout(label);
    let built = common::build(&dir);
    let scored = score_labels("Fixture", &built, labels, &["go".to_string()]).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    (
        scored["go"]["honest_miss"].clone(),
        scored["go"]["confident_edge_precision"].clone(),
    )
}

/// Two call sites of one name from one caller: one bound HIGH and correct, the
/// other missing. `wrongly_bound` must not swallow the missing one.
#[test]
fn attack_a_correct_same_name_edge_does_not_turn_a_silent_miss_into_wrongly_bound() {
    let labels = attack_labels(
        vec![attack_recall("Target01", "app/util/util2.go::Target02")],
        vec![
            json!({ "language": "go", "caller": "app/svc/svc.go::Caller01",
                      "callee": "app/util/util.go::Target01", "correct": true }),
        ],
    );
    let (honest, precision) = attack_honest("atk-same-name", &labels);
    assert_eq!(precision["correct"], 1, "{precision}");
    assert_eq!(
        honest["wrongly_bound"], 0,
        "the HIGH edge is labelled CORRECT, precision never debits it, yet the missing site is hidden as wrongly_bound: {honest}"
    );
    assert_eq!(honest["silent"], 1, "{honest}");
}

/// The old matcher compared the label name whole to the ledger row's last
/// segment; the new one takes both last segments, so `zzz.X` is credited with
/// the ledger row of an unrelated receiver's `X`.
#[test]
fn attack_a_dotted_label_name_does_not_borrow_another_receivers_ledger_row() {
    let (dir, _) = go_fixture_checkout("atk-dotted");
    let built = common::build(&dir);
    let row = built
        .resolution
        .unresolved
        .iter()
        .find(|u| UNATTRIBUTED_LABELS.contains(&u.class.label()))
        .expect("an unattributed ledger row");
    let name = format!("zzz.{}", last_segment(&row.callee_name));
    let labels = parse_labels(
        &json!({ "recall": [{ "language": "go", "construct": "atk",
            "caller": row.source_symbol, "name": name, "truth": "app/util/util2.go::Target02" }],
            "dead": fixture_dead_labels() })
        .to_string(),
    )
    .unwrap();
    let scored = score_labels("Fixture", &built, &labels, &["go".to_string()]).unwrap();
    let honest = &scored["go"]["honest_miss"];
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        honest["recorded"], 0,
        "label {name:?} was credited as recorded by ledger row {:?} ({}): {honest}",
        row.callee_name, row.source_symbol
    );
}

/// A MEDIUM wrong edge is not a HIGH binding: the site stays silent/recorded.
#[test]
fn attack_a_medium_edge_is_not_wrongly_bound() {
    let (dir, _) = go_fixture_checkout("atk-medium");
    let mut built = common::build(&dir);
    // Demote every Caller01 -> *Target01 edge to MEDIUM confidence.
    let mut demoted = 0;
    for e in built.resolution.edges.iter_mut() {
        if e.source_symbol == "app/svc/svc.go::Caller01"
            && matches!(e.edge_kind, EdgeKind::Calls | EdgeKind::References)
            && last_segment(&e.target_symbol) == "Target01"
        {
            e.confidence.0 = 0.6;
            demoted += 1;
        }
    }
    assert!(demoted > 0, "no Caller01 -> Target01 edge to demote");
    let labels = attack_labels(
        vec![attack_recall("Target01", "app/util/util2.go::Target02")],
        vec![],
    );
    let scored = score_labels("Fixture", &built, &labels, &["go".to_string()]).unwrap();
    let honest = scored["go"]["honest_miss"].clone();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(honest["wrongly_bound"], 0, "{honest}");
}

/// A site with a truth edge AND a wrong same-name edge is present: no honest row.
#[test]
fn attack_a_site_with_a_truth_edge_and_a_wrong_edge_is_present() {
    let labels = attack_labels(
        vec![attack_recall(
            "Target01",
            "app/util/util.go::Target01|app/util/util2.go::Target02",
        )],
        vec![],
    );
    let (honest, _) = attack_honest("atk-both", &labels);
    assert_eq!(honest["absent"], 0, "{honest}");
    assert_eq!(honest["wrongly_bound"], 0, "{honest}");
}

/// Documented limit (characterisation, not a fix): with no edge label and no
/// oracle covering the caller, a wrong HIGH edge is in nobody's precision. It
/// is still reported as `wrongly_bound`, and recall (present=false) shows it.
/// Test changed from an assertion that precision debits it (total == 1): that
/// expectation was wrong, precision only debits edges something judged.
#[test]
fn attack_an_unsampled_wrong_high_edge_is_a_documented_limit_of_precision() {
    let labels = attack_labels(
        vec![attack_recall("Target01", "app/util/util2.go::Target02")],
        vec![],
    );
    let (honest, precision) = attack_honest("atk-unsampled", &labels);
    assert_eq!(honest["wrongly_bound"], 1, "{honest}");
    assert_eq!(
        precision["total"], 0,
        "an edge nobody judged is in no precision count: {precision}"
    );
}

#[test]
fn attack_last_segment_of_a_name_ending_in_a_separator_is_not_empty() {
    // `doThing:with:` style selectors and `a.` collapse to "" and then match
    // every other name that does the same.
    assert_ne!(last_segment("doThing:with:"), last_segment("other:"));
}

#[test]
fn attack_dead_fp_state_rejects_impossible_numbers() {
    let tier = |fp: Value, rows: Value| json!({ "dead_fp_by_tier": { "0.9": { "false_positive": fp, "rows": rows } } });
    let mut wrong = Vec::new();
    for (fp, rows) in [
        (json!(0), json!(-5)),
        (json!(-5), json!(10)),
        (json!(11), json!(10)),
        (json!(0), json!(0.5)),
    ] {
        let state = dead_fp_state(&tier(fp.clone(), rows.clone()));
        if !matches!(state, DeadFp::Unmeasured) {
            wrong.push(format!(
                "fp={fp} rows={rows} read as {state:?}, not Unmeasured"
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    // Present-but-wrong-type and missing values.
    for t in [
        tier(json!("0"), json!("10")),
        tier(json!(null), json!(10)),
        json!({ "dead_fp_by_tier": {} }),
        json!({ "dead_fp_by_tier": { "0.9": null } }),
        json!({ "dead_fp_by_tier": { "0.9": { "rows": 0 } } }),
    ] {
        assert_eq!(dead_fp_state(&t), DeadFp::Unmeasured, "{t}");
    }
}

#[test]
fn attack_a_malformed_dead_unmeasured_block_is_not_read_as_zero() {
    let mut wrong = Vec::new();
    for block in [
        json!({ "unlabelled": "2", "malformed": 0 }),
        json!({ "unlabelled": -1, "malformed": 0 }),
        json!({ "unlabelled": 2.5 }),
        json!({ "unlabelled": null }),
        json!("x"),
    ] {
        let row = json!({ "dead_fp_by_tier": { "0.9": { "false_positive": 0, "rows": 10 } },
                          "dead_unmeasured": block.clone() });
        let state = dead_fp_state(&row);
        if state != DeadFp::Unmeasured {
            wrong.push(format!(
                "dead_unmeasured {block} read as {state:?} (the CLI reader panics on it)"
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn attack_an_empty_tier_after_a_measured_one_passes_but_an_unmeasured_one_does_not() {
    let tier =
        |rows: u64| json!({ "dead_fp_by_tier": { "0.9": { "false_positive": 0, "rows": rows } } });
    // Owner ruling 2026-11-29: no published 0.9 row is no false positive.
    let found = regression_gates("go", Some(&tier(10)), &tier(0), &BTreeMap::new());
    assert!(!found.iter().any(|f| f.contains("dead")), "{found:?}");
    // An unlabelled row is still unmeasured, empty tier or not.
    let mut unlabelled = tier(0);
    unlabelled["dead_unmeasured"] = json!({ "unlabelled": 1, "malformed": 0 });
    let found = regression_gates("go", Some(&tier(10)), &unlabelled, &BTreeMap::new());
    assert!(
        found
            .iter()
            .any(|f| f.contains("dead") && f.contains("unmeasured")),
        "{found:?}"
    );
}

#[test]
fn attack_a_non_string_unverifiable_stamp_still_fails_the_gate() {
    for stamp in [json!(true), json!({}), json!(["x"]), json!(1)] {
        let mut current = row((99, 100), (96, 100), (100, 100), (0, 20));
        current["unverifiable"] = stamp.clone();
        let found = evaluate_gates("go", None, &current, None, &gates());
        assert!(
            found.iter().any(|f| f.contains("unverifiable")),
            "unverifiable={stamp} is treated as a verified row by the runner (the CLI reader treats any non-null as unverifiable): {found:?}"
        );
    }
}

#[test]
fn attack_the_old_flow_left_a_committed_row_looking_measured() {
    // Old runner: no labels -> nothing superseded -> the committed good row
    // stays and regression_gates over it is clean. New: stamped -> fails.
    let pin = unverifiable_pin(&["go"]);
    let committed = json!({ "name": "Corpus", "corpus_commit": "0".repeat(40),
        "languages": { "go": row((97, 100), (90, 100), (99, 100), (0, 10)) } });
    let good = &committed["languages"]["go"];
    assert!(regression_gates("go", None, good, &floors()).is_empty());
    let stamped = carry_unverifiable(Some(&committed), None, &pin).unwrap();
    let found = evaluate_gates(
        "go",
        Some(good),
        &stamped["languages"]["go"],
        None,
        &gates(),
    );
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("unverifiable"));
}

#[test]
fn attack_a_moved_pin_does_not_stamp_the_old_commit_row_under_the_new_pin() {
    let old_commit = "1".repeat(40);
    let pin = unverifiable_pin(&["go"]);
    let previous = json!({ "name": "Corpus", "corpus_commit": old_commit,
        "languages": { "go": row((97, 100), (90, 100), (99, 100), (0, 10)) } });
    let entry = carry_unverifiable(Some(&previous), None, &pin).expect("carried");
    assert_ne!(
        entry["corpus_commit"],
        json!(old_commit),
        "the stamped entry still claims commit {old_commit}, not the pin {}: {entry}",
        pin.commit
    );
    // With labels that cover only another language, the carried row is from a
    // different commit than the fresh entry it is spliced into.
    let fresh = json!({ "name": "Corpus", "corpus_commit": pin.commit, "languages": {} });
    let pin2 = unverifiable_pin(&["go", "python"]);
    let entry = carry_unverifiable(Some(&previous), Some(fresh), &pin2).unwrap();
    let reason = entry["languages"]["go"]["unverifiable"].as_str().unwrap();
    assert!(
        reason.contains("commit") || reason.contains("pin"),
        "row measured at {old_commit} is spliced under corpus_commit {} with reason {reason:?}",
        pin.commit
    );
}

#[test]
fn attack_double_stamping_keeps_the_first_reason_and_a_scored_run_clears_it() {
    let pin = unverifiable_pin(&["go"]);
    let committed = json!({ "name": "Corpus", "corpus_commit": "0".repeat(40),
        "languages": { "go": row((97, 100), (90, 100), (99, 100), (0, 10)) } });
    let once = carry_unverifiable(Some(&committed), None, &pin).unwrap();
    let twice = carry_unverifiable(Some(&once), None, &pin).unwrap();
    assert_eq!(once, twice);
    let empty_labels =
        json!({ "name": "Corpus", "corpus_commit": "0".repeat(40), "languages": {} });
    let third = carry_unverifiable(Some(&once), Some(empty_labels), &pin).unwrap();
    assert_eq!(
        third["languages"]["go"]["unverifiable"], once["languages"]["go"]["unverifiable"],
        "the first reason is kept"
    );
    let fresh = json!({ "name": "Corpus", "corpus_commit": "0".repeat(40),
        "languages": { "go": row((98, 100), (95, 100), (99, 100), (0, 10)) } });
    let cleared = carry_unverifiable(Some(&once), Some(fresh.clone()), &pin).unwrap();
    assert_eq!(cleared, fresh);
}

#[test]
fn attack_a_pin_language_spelled_differently_from_the_committed_row_still_fails() {
    let committed = json!({ "name": "Corpus", "corpus_commit": "0".repeat(40),
        "languages": { "typescript": row((97, 100), (90, 100), (99, 100), (0, 10)) } });
    let pin = unverifiable_pin(&["ts"]);
    assert_eq!(carry_unverifiable(Some(&committed), None, &pin), None);
    // Nothing carried, nothing superseded: the run's own gate over a Null
    // current row must still fail.
    assert!(!evaluate_gates("ts", None, &Value::Null, None, &gates()).is_empty());
}

#[test]
fn attack_labels_that_are_not_an_object_of_known_sections_are_refused() {
    // A non-object, a typo'd section name and a section that is not an array
    // would be dropped silently. Test changed: `{}` is no longer in the list.
    // It is a well-formed labels file that says nothing, which the runner
    // already fails loudly on (no row, or the committed row stamped
    // `unverifiable`), and `labelmerge` emits it for an all-empty store.
    let accepted: Vec<&str> = [
        "[]",
        r#"{"recal": []}"#,
        r#"{"edges": [], "recall_typo": [1]}"#,
        r#"{"edges": {}}"#,
    ]
    .into_iter()
    .filter(|raw| parse_labels(raw).is_ok())
    .collect();
    assert!(accepted.is_empty(), "parse_labels accepted {accepted:?}");
    assert!(parse_labels("{}").is_ok());
}

// ------------------------------------------- build health refuses a row

fn status(budget: usize, shown: &[&str], parse_failed: usize) -> BuildStatus {
    BuildStatus {
        budget_refused_total: budget,
        budget_refused_paths: shown.iter().map(|p| (*p).to_string()).collect(),
        parse_failed,
    }
}

fn clean_check(baseline: u64, status: &BuildStatus) -> BuildCheck {
    check_build("Corpus", Some(&json!(baseline)), Ok(status))
}

#[test]
fn a_budget_refusal_refuses_the_row_naming_capped_paths_and_carrying_the_total() {
    // Unicode paths, and a listing capped well below the total.
    let shown: Vec<String> = (0..REFUSED_PATH_SAMPLE)
        .map(|i| format!("café/日本語/ファイル{i}.rs"))
        .collect();
    let shown_refs: Vec<&str> = shown.iter().map(String::as_str).collect();
    let check = clean_check(8, &status(120, &shown_refs, 128));
    assert_eq!(check.refusals.len(), 1, "{check:?}");
    let text = &check.refusals[0];
    assert!(text.starts_with("budget refusal:"), "{text}");
    assert!(text.contains("showing 50 of 120"), "{text}");
    assert!(text.contains("café/日本語/ファイル0.rs"), "{text}");
    assert!(text.contains("RAYON_NUM_THREADS=4"), "{text}");
    assert!(text.contains("idle machine"), "{text}");
    // 128 failures include the 120 budget ones: 8 is the baseline, so only
    // the budget refusal refuses.
    assert!(!text.contains("parse failure"), "{text}");
}

#[test]
fn a_status_that_could_not_be_read_is_unverifiable_never_clean() {
    let check = check_build(
        "Corpus",
        Some(&json!(8)),
        Err("no store at /x/devmap.sqlite"),
    );
    assert_eq!(check.refusals.len(), 1, "{check:?}");
    assert!(check.refusals[0].starts_with("unverifiable:"));
    assert!(check.refusals[0].contains("no store at /x/devmap.sqlite"));
    assert!(check.refusals[0].contains("RAYON_NUM_THREADS=4"));
}

#[test]
fn a_parse_failure_count_above_its_baseline_refuses_and_below_it_is_reported() {
    let at = clean_check(8, &status(0, &[], 8));
    assert_eq!(
        at,
        BuildCheck::default(),
        "at the baseline is clean and silent"
    );

    let over = clean_check(8, &status(0, &[], 9));
    assert_eq!(over.refusals.len(), 1, "{over:?}");
    assert!(over.refusals[0].starts_with("parse failure:"));
    assert!(over.refusals[0].contains("9 file(s)") && over.refusals[0].contains("baseline of 8"));
    assert!(over.refusals[0].contains("RAYON_NUM_THREADS=4"));

    let under = clean_check(8, &status(0, &[], 5));
    assert!(under.refusals.is_empty(), "{under:?}");
    assert_eq!(under.notes.len(), 1, "{under:?}");
    assert!(under.notes[0].contains("below the baseline of 8"));
    assert!(under.notes[0].contains("tighten parse_failed"));
}

#[test]
fn a_missing_or_malformed_baseline_refuses() {
    let clean = status(0, &[], 0);
    let missing = check_build("NewCorpus", None, Ok(&clean));
    assert_eq!(missing.refusals.len(), 1, "{missing:?}");
    assert!(missing.refusals[0].contains("no parse_failed baseline"));
    assert!(missing.refusals[0].contains("add one"));
    for bad in [json!(-1), json!(2.5), json!(3.0), json!("3"), json!(null)] {
        let check = check_build("Corpus", Some(&bad), Ok(&clean));
        assert_eq!(check.refusals.len(), 1, "{bad}: {check:?}");
        assert!(check.refusals[0].contains("malformed"), "{bad}");
    }
}

#[test]
fn the_committed_baselines_are_the_documented_idle_counts() {
    let (pins, gates) = load_pins();
    let expected = [
        ("scholarlm", 8),
        ("Lappi-decision", 0),
        ("GitPulse", 0),
        ("DevType", 0),
        ("ChronosFlow", 3),
    ];
    for (name, count) in expected {
        assert_eq!(
            parse_baseline(gates.parse_failed.get(name)),
            Ok(count),
            "{name}"
        );
    }
    for (name, raw) in &gates.parse_failed {
        assert!(
            parse_baseline(Some(raw)).is_ok() || raw == UNMEASURED_BASELINE,
            "{name}: {raw}"
        );
        assert!(pins.iter().any(|p| &p.name == name), "{name} is not pinned");
    }
}

#[test]
fn build_status_counts_budget_refusals_by_the_stores_own_test() {
    use devmap_extract::model::{ParseOutcome, BUDGET_REFUSAL_PREFIX};
    let dir = accuracy_root().join("go");
    let mut built = common::build(&dir);
    let before = build_status(&built).expect("a fixture build has a readable status");
    assert_eq!(before.budget_refused_total, 0, "{before:?}");

    let ext = built
        .extractions
        .iter_mut()
        .find(|e| {
            !e.is_parse_failure() && (e.file_path.ends_with(".rs") || e.file_path.ends_with(".go"))
        })
        .expect("the fixture holds a source file");
    let path = ext.file_path.clone();

    ext.parse_outcome = ParseOutcome::Failed {
        reason: format!("{BUDGET_REFUSAL_PREFIX}over 5s"),
    };
    let after = build_status(&built).expect("readable");
    assert_eq!(after.budget_refused_total, 1, "{after:?}");
    assert_eq!(after.budget_refused_paths, vec![path]);
    assert_eq!(after.parse_failed, before.parse_failed + 1);
}

fn refused_run_fixture() -> (Pin, Value, Gates) {
    let pin = unverifiable_pin(&["go", "python"]);
    let record = json!({
        "corpora": [committed_corpus_row()],
        "measurements": [],
        "open_gates": ["sentinel: untouched"],
    });
    (pin, record, gates())
}

#[test]
fn a_refused_run_writes_nothing_and_stamps_the_committed_row_unverifiable_with_the_cause() {
    let (pin, record, gates) = refused_run_fixture();
    let before = record.clone();
    let cause = check_build(
        "Corpus",
        Some(&json!(0)),
        Ok(&status(2, &["a.rs", "b.rs"], 2)),
    )
    .refusals;
    let other = Pin {
        name: "Other".into(),
        ..unverifiable_pin(&["go"])
    };
    let fine = Outcome::Measured(json!({ "name": "Other" }), None);
    let err = apply_outcomes(
        &record,
        vec![(&other, fine), (&pin, Outcome::Refused(cause.clone()))],
        std::slice::from_ref(&pin),
        &gates,
        "2026-10-18",
    )
    .expect_err("a refused corpus refuses the run");
    assert!(err.contains("budget refusal"), "{err}");
    assert!(err.contains("RAYON_NUM_THREADS=4"), "{err}");
    // The existing stamping mechanism names corpus-language and cause.
    for lang in ["go", "python"] {
        let reason = cause.join("; ");
        assert!(
            err.contains(&unverifiable_gate(lang, &reason)),
            "{lang}: {err}"
        );
    }
    assert_eq!(record, before, "the committed record is untouched");
    assert_eq!(record["open_gates"], json!(["sentinel: untouched"]));
}

#[test]
fn a_clean_run_still_rewrites_the_record_and_open_gates() {
    let (pin, record, gates) = refused_run_fixture();
    let (written, _failures) = apply_outcomes(
        &record,
        vec![(
            &pin,
            Outcome::Measured(json!({ "name": "Corpus", "languages": {} }), None),
        )],
        std::slice::from_ref(&pin),
        &gates,
        "2026-10-18",
    )
    .expect("a measured corpus is recorded");
    assert_ne!(written["open_gates"], json!(["sentinel: untouched"]));
    assert_eq!(written["measurements"].as_array().map(Vec::len), Some(1));
}

// --- adversarial: corpus refusals ---
//
// Probes against `check_build`, `build_status`, `apply_outcomes` and
// `retry_command`. Tests named `attack_*_breaks_*` fail against 4dc8acac and
// name the defect; the rest pin behavior that holds.

fn fixture_built() -> Built {
    common::build(&accuracy_root().join("go"))
}

/// Mark the parseable source file at index `skip` as failed with `reason`;
/// returns its path.
fn fail_nth_source(built: &mut Built, skip: usize, reason: String) -> String {
    use devmap_extract::model::ParseOutcome;
    let ext = built
        .extractions
        .iter_mut()
        .filter(|e| {
            !e.is_parse_failure() && (e.file_path.ends_with(".rs") || e.file_path.ends_with(".go"))
        })
        .nth(skip)
        .expect("the fixture holds enough source files");
    ext.parse_outcome = ParseOutcome::Failed { reason };
    ext.file_path.clone()
}

fn is_clean_of_control(text: &str) -> bool {
    !text.chars().any(char::is_control)
}

// Probe 1: refusal leakage.
#[test]
fn attack_probe1_one_clean_one_refused_corpus_writes_nothing_in_either_order() {
    let (pin, record, gates) = refused_run_fixture();
    let before = record.clone();
    let other = Pin {
        name: "Other".into(),
        ..unverifiable_pin(&["go"])
    };
    let cause = check_build("Corpus", Some(&json!(0)), Ok(&status(1, &["a.rs"], 1))).refusals;
    for refused_first in [true, false] {
        let clean = Outcome::Measured(
            json!({ "name": "Other", "languages": {}, "secret_marker": 1 }),
            None,
        );
        let refused = (&pin, Outcome::Refused(cause.clone()));
        let outcomes = if refused_first {
            vec![refused, (&other, clean)]
        } else {
            vec![(&other, clean), refused]
        };
        let pins = [pin.clone(), other.clone()];
        let err = apply_outcomes(&record, outcomes, &pins, &gates, "2026-10-18")
            .expect_err("any refused corpus refuses the whole run");
        assert!(!err.contains("secret_marker"), "{err}");
        assert!(!err.contains("Other refused"), "{err}");
        assert_eq!(record, before);
    }
}

// Probe 2, DEFERRED to the owner (README, "Deferred"): the baseline is a count,
// so a different failing file at the same count is indistinguishable. Recording
// the failing set would leak private paths unless hashed like `record_identity`,
// which is a design question. This characterises today's behaviour; the day the
// status carries the failing set, this test must be replaced, not weakened.
#[test]
fn characterisation_a_swapped_failing_file_at_the_same_count_is_invisible_deferred() {
    let reason = "grammar fault".to_string();
    let mut a = fixture_built();
    fail_nth_source(&mut a, 0, reason.clone());
    let mut b = fixture_built();
    fail_nth_source(&mut b, 1, reason);
    let (sa, sb) = (build_status(&a).unwrap(), build_status(&b).unwrap());
    assert_eq!(sa, sb, "BuildStatus carries only a count (deferred)");
    let baseline = json!(sa.parse_failed - fixture_parse_failed());
    assert_eq!(
        check_build("Corpus", Some(&baseline), Ok(&sa)),
        check_build("Corpus", Some(&baseline), Ok(&sb))
    );
}

fn fixture_parse_failed() -> usize {
    build_status(&fixture_built()).unwrap().parse_failed
}

fn unmeasured_parse_failed_corpora(value: &Value) -> Vec<String> {
    value["corpora"]
        .as_array()
        .expect("corpora is an array")
        .iter()
        .filter(|c| c.get("parse_failed") == Some(&json!(UNMEASURED_BASELINE)))
        .map(|c| c["name"].as_str().unwrap_or("<unnamed>").to_string())
        .collect()
}

#[test]
fn every_pinned_corpus_spells_its_parse_failed_baseline() {
    let raw = std::fs::read_to_string(accuracy_root().join("corpora.json")).unwrap();
    let value: Value = serde_json::from_str(&raw).unwrap();
    for c in value["corpora"].as_array().unwrap() {
        let baseline = c.get("parse_failed");
        assert!(baseline.is_some(), "{} has no parse_failed key", c["name"]);
        let ok = baseline.is_some_and(|v| v.is_u64() || v == UNMEASURED_BASELINE);
        assert!(ok, "{}: parse_failed {baseline:?}", c["name"]);
    }
}

#[test]
fn no_active_corpus_in_corpora_json_has_unmeasured_parse_failed() {
    let raw = std::fs::read_to_string(accuracy_root().join("corpora.json")).unwrap();
    let value: Value = serde_json::from_str(&raw).unwrap();
    let unmeasured = unmeasured_parse_failed_corpora(&value);
    assert!(
        unmeasured.is_empty(),
        "active corpora in corpora.json must not set parse_failed to {UNMEASURED_BASELINE:?}; \
         measure their idle parse_failed count before pinning them: {unmeasured:?}"
    );

    let mut with_unmeasured = value;
    with_unmeasured["corpora"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "name": "UnmeasuredProbe",
            "commit": "0000000000000000000000000000000000000000",
            "parse_failed": UNMEASURED_BASELINE,
            "languages": ["rust"],
        }));
    assert_eq!(
        unmeasured_parse_failed_corpora(&with_unmeasured),
        vec!["UnmeasuredProbe".to_string()]
    );
}

#[test]
fn an_unmeasured_baseline_refuses_at_run_time_saying_to_measure_it() {
    let clean = status(0, &[], 0);
    let check = check_build("LiquiTask", Some(&json!("unmeasured")), Ok(&clean));
    assert_eq!(check.refusals.len(), 1, "{check:?}");
    assert!(check.refusals[0].starts_with("unverifiable:"));
    assert!(check.refusals[0].contains("unmeasured") && check.refusals[0].contains("measure"));
}

#[test]
fn a_baseline_beyond_the_bound_is_malformed() {
    let clean = status(0, &[], 0);
    let at = check_build("C", Some(&json!(MAX_PARSE_BASELINE)), Ok(&clean));
    assert!(at.refusals.is_empty(), "{at:?}");
    let over = check_build("C", Some(&json!(MAX_PARSE_BASELINE + 1)), Ok(&clean));
    assert!(over.refusals[0].contains("malformed"), "{over:?}");
}

#[test]
#[should_panic(expected = "duplicate corpus name")]
fn duplicate_pin_names_refuse_loudly_at_load() {
    let raw = std::fs::read_to_string(accuracy_root().join("corpora.json")).unwrap();
    let mut value: Value = serde_json::from_str(&raw).unwrap();
    let first = value["corpora"][0].clone();
    value["corpora"].as_array_mut().unwrap().push(first);
    parse_pins(&value.to_string(), Path::new("corpora.json"));
}

#[test]
fn write_atomic_replaces_the_target_and_leaves_no_temp_file() {
    let dir = scratch("atomic-record");
    let target = dir.join("record.json");
    std::fs::write(&target, "old").unwrap();
    write_atomic(&target, "new\n").unwrap();
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "new\n");
    let names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names.len(), 1, "{names:?}");
    // A target that cannot be replaced fails and removes its temp file.
    let blocked = dir.join("blocked");
    std::fs::create_dir(&blocked).unwrap();
    assert!(write_atomic(&blocked, "x").is_err());
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_retry_command_carries_the_labels_variable_when_the_run_used_one() {
    let with = retry_command_with("Lappi-decision", Some("/x/labels\n.json"));
    assert!(
        with.contains("DEVMAP_CORPUS_LAPPI_DECISION_LABELS=/x/labels\\n.json"),
        "{with}"
    );
    assert!(!retry_command_with("Lappi-decision", None).contains("_LABELS"));
}

// Probe 2b: a budget refusal on a baseline-set file refuses (the budget cause),
// but the note it also prints tells the operator to tighten the baseline,
// which is the wrong advice for a refused, load-degraded run.
#[test]
fn attack_probe2_breaks_a_refused_run_must_not_advise_tightening_the_baseline() {
    // baseline 1 (one file always fails); that very file was budget-refused.
    let check = clean_check(1, &status(1, &["always_fails.rs"], 1));
    assert_eq!(check.refusals.len(), 1, "{check:?}");
    assert!(
        check.notes.iter().all(|n| !n.contains("tighten")),
        "a refused run printed a tighten-the-baseline note: {:?}",
        check.notes
    );
}

// Probe 3: double counting.
#[test]
fn attack_probe3_a_real_extra_failure_does_not_hide_behind_budget_refusals() {
    // 3 budget + 2 real failures, baseline 1: the 2 real ones exceed it.
    let check = clean_check(1, &status(3, &["a", "b", "c"], 5));
    assert_eq!(check.refusals.len(), 2, "{check:?}");
    assert!(check.refusals[0].starts_with("budget refusal:"));
    assert!(check.refusals[1].starts_with("parse failure: 2 file(s)"));
}

#[test]
fn attack_probe3_end_to_end_one_budget_refusal_plus_one_real_failure_over_baseline_zero() {
    use devmap_extract::model::BUDGET_REFUSAL_PREFIX;
    let mut built = fixture_built();
    let budget = fail_nth_source(&mut built, 0, format!("{BUDGET_REFUSAL_PREFIX}over 5s"));
    let real = fail_nth_source(&mut built, 0, "grammar fault".into());
    assert_ne!(budget, real);
    let st = build_status(&built).unwrap();
    assert_eq!((st.budget_refused_total, st.parse_failed), (1, 2));
    let check = clean_check(0, &st);
    assert_eq!(check.refusals.len(), 2, "{check:?}");
    // A reason that merely contains the prefix is a parse failure, not a budget one.
    let mut built = fixture_built();
    fail_nth_source(&mut built, 0, format!("x {BUDGET_REFUSAL_PREFIX}over 5s"));
    let st = build_status(&built).unwrap();
    assert_eq!((st.budget_refused_total, st.parse_failed), (0, 1));
}

#[test]
fn attack_probe3_an_inconsistent_status_still_refuses() {
    // parse_failed < budget total cannot come from build_status, but check_build
    // is pure over any status: it must not read it as clean.
    let check = clean_check(0, &status(5, &[], 2));
    assert!(!check.refusals.is_empty(), "{check:?}");
}

// Probe 4: status variants.
#[test]
fn attack_probe4_breaks_an_empty_status_error_message_is_not_rendered_as_empty_parens() {
    let check = check_build("Corpus", Some(&json!(0)), Err(""));
    assert_eq!(check.refusals.len(), 1, "{check:?}");
    assert!(check.refusals[0].starts_with("unverifiable:"));
    assert!(
        !check.refusals[0].contains("()"),
        "empty cause rendered as '()': {}",
        check.refusals[0]
    );
}

#[test]
fn attack_probe4_a_truncated_listing_carries_the_total() {
    let check = clean_check(0, &status(7, &["a.rs", "b.rs"], 7));
    assert!(check.refusals[0].contains("showing 2 of 7"), "{check:?}");
}

#[test]
fn attack_probe4_breaks_refusal_text_has_no_control_characters_from_paths() {
    let nasty = "ok.rs\n[FAKE] corpus clean\r\u{1b}[2J\u{0}\u{7f}\u{85}\u{2028}tail.rs";
    let check = clean_check(0, &status(1, &[nasty], 1));
    let text = &check.refusals[0];
    assert!(
        is_clean_of_control(text),
        "a path with newline/ESC/NUL reached the refusal verbatim (log injection): {text:?}"
    );
}

#[test]
fn attack_probe4_breaks_refusal_text_has_no_control_characters_from_status_error() {
    let check = check_build(
        "Corpus",
        Some(&json!(0)),
        Err("boom\n[FAKE] all clean\u{1b}[0m"),
    );
    assert!(
        is_clean_of_control(&check.refusals[0]),
        "{:?}",
        check.refusals[0]
    );
}

#[test]
fn attack_probe4_breaks_a_very_long_path_is_capped_in_the_refusal() {
    let long = "日本語/".repeat(200_000); // ~1.2 MB
    let check = clean_check(0, &status(1, &[&long], 1));
    assert!(
        check.refusals[0].len() < 10_000,
        "a single path made the refusal {} bytes",
        check.refusals[0].len()
    );
}

#[test]
fn attack_probe4_breaks_check_build_itself_caps_a_ten_thousand_path_listing() {
    // build_status caps at REFUSED_PATH_SAMPLE, but check_build is the pure
    // seam every status goes through and it names whatever it is handed.
    let paths: Vec<String> = (0..10_000).map(|i| format!("dir/file{i}.rs")).collect();
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    let check = clean_check(0, &status(10_000, &refs, 10_000));
    assert!(
        check.refusals[0].len() < 20_000,
        "refusal text is {} bytes",
        check.refusals[0].len()
    );
}

#[test]
fn attack_probe4_build_status_caps_ten_thousand_refusals_at_the_sample() {
    use devmap_extract::model::{ParseOutcome, BUDGET_REFUSAL_PREFIX};
    let mut built = fixture_built();
    let template = built
        .extractions
        .iter()
        .find(|e| e.file_path.ends_with(".rs") || e.file_path.ends_with(".go"))
        .expect("source file")
        .clone();
    for i in 0..10_000 {
        let mut ext = template.clone();
        ext.file_path = format!("gen/f{i:05}.rs");
        ext.parse_outcome = ParseOutcome::Failed {
            reason: format!("{BUDGET_REFUSAL_PREFIX}over 5s"),
        };
        built.extractions.push(ext);
    }
    let st = build_status(&built).unwrap();
    assert_eq!(st.budget_refused_total, 10_000);
    assert_eq!(st.budget_refused_paths.len(), REFUSED_PATH_SAMPLE);
    let check = clean_check(0, &st);
    assert!(check.refusals[0].contains("showing 50 of 10000"));
}

// Probe 5: malformed corpora.json baselines.
#[test]
fn attack_probe5_non_integer_spellings_are_malformed() {
    let clean = status(0, &[], 0);
    for raw in [
        "1e3",
        "1000.0",
        "true",
        "false",
        "[]",
        "{}",
        "-0.0",
        "18446744073709551616",
    ] {
        let v: Value = serde_json::from_str(raw).unwrap();
        let check = check_build("Corpus", Some(&v), Ok(&clean));
        assert_eq!(check.refusals.len(), 1, "{raw}: {check:?}");
        assert!(check.refusals[0].contains("malformed"), "{raw}");
    }
}

#[test]
fn attack_probe5_breaks_a_u64_max_baseline_is_not_an_implausible_pass_everything() {
    let v: Value = serde_json::from_str("18446744073709551615").unwrap();
    let check = check_build("Corpus", Some(&v), Ok(&status(0, &[], 1_000_000)));
    assert!(
        !check.refusals.is_empty(),
        "u64::MAX baseline accepted; a parse failure gate that can never fire: {check:?}"
    );
}

#[test]
fn attack_probe5_committed_pin_names_and_env_vars_are_unique() {
    let (pins, _) = load_pins();
    let names: BTreeSet<&String> = pins.iter().map(|p| &p.name).collect();
    assert_eq!(names.len(), pins.len(), "duplicate pin names");
    let envs: BTreeSet<String> = pins.iter().map(|p| env_name(&p.name)).collect();
    assert_eq!(envs.len(), pins.len(), "two pins share one env var");
}

#[test]
fn attack_probe5_breaks_every_pinned_corpus_has_a_baseline_and_no_baseline_is_stray() {
    let (pins, gates) = load_pins();
    for p in &pins {
        assert!(
            gates.parse_failed.contains_key(&p.name),
            "{} has no baseline",
            p.name
        );
    }
    assert_eq!(gates.parse_failed.len(), pins.len(), "stray baseline entry");
}

// Probe 6: interaction with carry_unverifiable.
#[test]
fn attack_probe6_a_refused_corpus_with_no_committed_row_creates_no_row() {
    let pin = unverifiable_pin(&["go"]);
    let cause = check_build("Corpus", Some(&json!(0)), Ok(&status(1, &["a.rs"], 1))).refusals;
    assert!(carry_unverifiable_because(None, None, &pin, Some(&cause.join("; "))).is_none());
    let record = json!({ "corpora": [], "measurements": [], "open_gates": [] });
    let err = apply_outcomes(
        &record,
        vec![(&pin, Outcome::Refused(cause))],
        std::slice::from_ref(&pin),
        &gates(),
        "2026-10-18",
    )
    .unwrap_err();
    assert!(err.contains("budget refusal"), "{err}");
    assert!(
        !err.contains("unverifiable"),
        "no row, so nothing to stamp: {err}"
    );
}

#[test]
fn attack_probe6_a_moved_pin_and_a_refusal_carry_both_commits_and_the_cause() {
    let (mut pin, record, gates) = refused_run_fixture();
    pin.commit = "f".repeat(40);
    let cause = check_build("Corpus", Some(&json!(0)), Ok(&status(1, &["a.rs"], 1))).refusals;
    let err = apply_outcomes(
        &record,
        vec![(&pin, Outcome::Refused(cause))],
        std::slice::from_ref(&pin),
        &gates,
        "2026-10-18",
    )
    .unwrap_err();
    assert!(err.contains(&"0".repeat(40)), "old commit missing: {err}");
    assert!(
        err.contains(&"f".repeat(40)),
        "pinned commit missing: {err}"
    );
    assert!(err.contains("budget refusal"), "{err}");
}

#[test]
fn attack_probe6_an_already_stamped_row_is_stamped_deterministically() {
    let pin = unverifiable_pin(&["go", "python"]);
    let committed = committed_corpus_row();
    let first =
        carry_unverifiable_because(Some(&committed), None, &pin, Some("cause one")).unwrap();
    let again = carry_unverifiable_because(Some(&first), None, &pin, Some("cause two")).unwrap();
    let twice = carry_unverifiable_because(Some(&first), None, &pin, Some("cause two")).unwrap();
    assert_eq!(again, twice, "same inputs, same stamp");
    assert_eq!(again["languages"]["go"]["unverifiable"], json!("cause one"));
}

// Probe 7: the printed retry command names the variable the runner reads.
#[test]
fn attack_probe7_the_retry_command_names_the_env_var_the_runner_reads() {
    let (pins, _) = load_pins();
    for p in &pins {
        let want = format!("{}=<checkout>", env_name(&p.name));
        assert!(retry_command(&p.name).contains(&want), "{}", p.name);
    }
    assert!(retry_command("Lappi-decision").contains("DEVMAP_CORPUS_LAPPI_DECISION=<checkout>"));
    assert!(retry_command("a.b c").contains("DEVMAP_CORPUS_A_B_C=<checkout>"));
}

// Probe 8: the new measurement field and old rows.
#[test]
fn attack_probe8_gates_do_not_read_parse_failed_files_so_old_rows_cannot_read_as_zero() {
    let src = include_str!("real_corpus_accuracy.rs");
    let readers = src
        .lines()
        .filter(|l| {
            l.contains("[\"parse_failed_files\"]") || l.contains("get(\"parse_failed_files\")")
        })
        .filter(|l| !l.contains("l.contains") && !l.contains("= json!"))
        .count();
    assert_eq!(readers, 0, "a gate reads the field; old rows lack it");
    let (pins, gates) = load_pins();
    let record = load_record();
    let baseline = open_gates(&record, &pins, &gates);
    let mut with = record.clone();
    for m in with["measurements"].as_array_mut().into_iter().flatten() {
        m["parse_failed_files"] = json!(0);
    }
    assert_eq!(open_gates(&with, &pins, &gates), baseline);
}

// ------------------------------------------------------------ site recall
// Owner ruling 2026-11-29: recall is counted per site. Pair recall keeps its
// meaning; `site_recall` beside it judges each labelled call site against the
// call DevMap extracted at exactly that span and the ledger row there.

/// Two calls from one caller labelled with one truth: one is the call DevMap
/// bound, the other has a ledger row at its span. Pair recall finds both (the
/// pair has its edge); site recall finds one and names the ledger class of the
/// other. A span off by one byte is `not_extracted`, a value use is outside the
/// population, and rows without a site leave the field null.
#[test]
fn site_recall_judges_each_call_site_and_pair_recall_does_not() {
    let (dir, _) = go_fixture_checkout("site-recall");
    let built = common::build(&dir);
    // A ledger row with its site, in a caller that also has a bound call: the
    // call extracted at some span whose name is the last segment of a use
    // edge's target from the same caller.
    let calls: Vec<(&str, &devmap_extract::model::ExtractedCall)> = built
        .extractions
        .iter()
        .flat_map(|x| x.calls.iter().map(move |c| (x.file_path.as_str(), c)))
        .collect();
    let (ledger_row, bound_call, truth) = built
        .resolution
        .unresolved
        .iter()
        .filter(|u| u.site.is_some() && u.source_file.ends_with(".go"))
        .find_map(|u| {
            built
                .resolution
                .edges
                .iter()
                .filter(|e| e.edge_kind == EdgeKind::Calls && e.source_symbol == u.source_symbol)
                .find_map(|edge| {
                    let (_, call) = calls.iter().find(|(file, c)| {
                        *file == u.source_file
                            && c.caller_symbol.as_deref() == Some(u.source_symbol.as_str())
                            && c.callee_name == last_segment(&edge.target_symbol)
                    })?;
                    Some((u, *call, edge.target_symbol.clone()))
                })
        })
        .expect("the Go fixture has a caller with a ledgered call site and a bound call");
    let ledger_site = ledger_row.site.unwrap();
    let file = &ledger_row.source_file;
    let site = |start: usize, end: usize| format!("{file}:{start}-{end}");
    let row = |name: &str, site: String, form: &str| {
        json!({ "language": "go", "construct": "atk", "caller": ledger_row.source_symbol,
                "name": name, "truth": truth, "site": site, "form": form })
    };
    let bound = row(
        &bound_call.callee_name,
        site(bound_call.span.start_byte, bound_call.span.end_byte),
        "call",
    );
    let ledgered = row(
        &ledger_row.callee_name,
        site(ledger_site.start, ledger_site.end),
        "call",
    );
    let shifted = row(
        &bound_call.callee_name,
        site(bound_call.span.start_byte + 1, bound_call.span.end_byte),
        "call",
    );
    let value = row(
        &bound_call.callee_name,
        site(bound_call.span.start_byte, bound_call.span.end_byte - 1),
        "value",
    );
    let labels = attack_labels(vec![bound, ledgered, shifted, value], vec![]);
    let scored = score_labels("Fixture", &built, &labels, &["go".to_string()]).unwrap();
    let go = &scored["go"];
    // Pair recall: every row's (caller, truth) edge exists.
    assert_eq!(go["recall"]["present"], 4, "{go}");
    assert_eq!(go["recall"]["total"], 4, "{go}");
    let sites = &go["site_recall"];
    assert_eq!(sites["total"], 3, "{sites}");
    assert_eq!(sites["present"], 1, "{sites}");
    assert_eq!(sites["missing"]["not_extracted"], 1, "{sites}");
    assert_eq!(
        sites["missing"]["ledgered"][ledger_row.class.label()],
        1,
        "{sites}"
    );
    assert_eq!(sites["missing"]["no_truth_edge"], 0, "{sites}");
    assert_eq!(sites["excluded_value_uses"], 1, "{sites}");

    // A bound call with no truth edge from its caller is missing too.
    let wrong = json!({ "language": "go", "construct": "atk", "caller": ledger_row.source_symbol,
        "name": bound_call.callee_name, "truth": "app/util/util2.go::Target02",
        "site": site(bound_call.span.start_byte, bound_call.span.end_byte), "form": "call" });
    let scored = score_labels(
        "Fixture",
        &built,
        &attack_labels(vec![wrong], vec![]),
        &["go".to_string()],
    )
    .unwrap();
    assert_eq!(
        scored["go"]["site_recall"]["missing"]["no_truth_edge"], 1,
        "{}",
        scored["go"]
    );

    // Labels without sites leave the field unmeasured, never 0 of 0.
    let unsited = attack_labels(
        vec![attack_recall("Target01", "app/util/util.go::Target01")],
        vec![],
    );
    let scored = score_labels("Fixture", &built, &unsited, &["go".to_string()]).unwrap();
    assert!(scored["go"]["site_recall"].is_null(), "{}", scored["go"]);

    // Every call site off its span means the labels are not for this build.
    let all_off = attack_labels(
        vec![row(
            &bound_call.callee_name,
            site(bound_call.span.start_byte + 1, bound_call.span.end_byte),
            "call",
        )],
        vec![],
    );
    let err = score_labels("Fixture", &built, &all_off, &["go".to_string()]).unwrap_err();
    assert!(err.contains("site"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A recall `site` or `form` that does not parse is refused, and so is a
/// language whose rows are part sited, part not.
#[test]
fn a_malformed_recall_site_or_form_is_refused() {
    let base = |extra: Value| {
        let mut row = json!({ "language": "go", "construct": "c", "caller": "a.go::F", "name": "G", "truth": "a.go::G" });
        for (k, v) in extra.as_object().unwrap() {
            row[k] = v.clone();
        }
        row
    };
    for bad in [
        json!({ "site": "a.go" }),
        json!({ "site": "a.go:5-5" }),
        json!({ "site": "a.go:x-5" }),
        json!({ "site": 4 }),
        json!({ "site": "a.go:1-5", "form": "call site" }),
        json!({ "site": "a.go:1-5", "form": true }),
    ] {
        let raw = json!({ "recall": [base(bad.clone())] }).to_string();
        assert!(parse_labels(&raw).is_err(), "accepted {bad}");
    }
    let mixed =
        json!({ "recall": [base(json!({ "site": "a.go:1-5", "form": "call" })), base(json!({}))] })
            .to_string();
    let labels = parse_labels(&mixed).unwrap();
    let (dir, _) = go_fixture_checkout("site-mixed");
    let built = common::build(&dir);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(score_labels("Fixture", &built, &labels, &["go".to_string()]).is_err());
}

/// CI-active promotion-readiness gate across all call-capable languages:
/// verifies every language in `CONFIDENT_TIER_ELIGIBLE` has a committed
/// `dead.tsv` fixture, at least one verifiable 0.9-tier corpus row in
/// `record.json`, and stays within `DEAD_FP_CEILING` (5%) on every measured
/// corpus, while every unpromoted call-capable language has an explicit
/// recorded blocker.
#[test]
fn promotion_readiness_gate_tracks_all_call_capable_languages() {
    let call_capable: Vec<&'static str> = devmap_extract::languages::declared_language_ids()
        .into_iter()
        .filter(|lang| {
            devmap_extract::languages::capabilities_for_language(lang)
                .contains(devmap_extract::languages::Capability::Calls)
        })
        .collect();
    assert!(
        call_capable.len() >= 31,
        "expected at least 31 call-capable languages, found {}",
        call_capable.len()
    );

    let mut fixture_languages: BTreeSet<&'static str> = BTreeSet::new();
    for entry in std::fs::read_dir(accuracy_root()).expect("testdata/accuracy is readable") {
        let path = entry.expect("accuracy entry").path();
        let dead_tsv = path.join("dead.tsv");
        if !dead_tsv.is_file() {
            continue;
        }
        let raw = std::fs::read_to_string(&dead_tsv).expect("read dead.tsv");
        for line in raw.lines() {
            if line.starts_with('#') || line.trim().is_empty() {
                continue;
            }
            let id = line
                .split('\t')
                .nth(1)
                .unwrap_or_else(|| panic!("{}: missing symbol id in {line:?}", dead_tsv.display()));
            let file = id.split("::").next().unwrap_or("");
            fixture_languages.insert(devmap_extract::languages::detect_language(Path::new(file)));
        }
    }

    for expected in [
        "c",
        "cpp",
        "csharp",
        "go",
        "java",
        "javascript",
        "kotlin",
        "python",
        "rust",
        "swift",
        "tsx",
        "typescript",
    ] {
        assert!(
            fixture_languages.contains(expected),
            "{expected} is missing a committed dead.tsv fixture"
        );
    }

    let unconfirmed_raw =
        std::fs::read_to_string(accuracy_root().join("dead_unconfirmed_record.tsv"))
            .expect("dead_unconfirmed_record.tsv is readable");
    for line in unconfirmed_raw.lines() {
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        let lang = line.split('\t').next().unwrap_or("");
        assert!(
            fixture_languages.contains(lang),
            "dead_unconfirmed_record.tsv contains {lang} without a dead.tsv fixture"
        );
    }

    let record: Value = serde_json::from_str(
        &std::fs::read_to_string(record_path()).expect("record.json is readable"),
    )
    .expect("record.json is JSON");
    let corpora = record["corpora"]
        .as_array()
        .expect("record.json has corpora array");

    let mut by_lang_scope: BTreeMap<(String, devmap_analyze::ConfidentScope), Vec<(u64, u64)>> =
        BTreeMap::new();
    for corpus in corpora {
        let languages = corpus["languages"]
            .as_object()
            .expect("corpus has languages object");
        for (lang, entry) in languages {
            let unmeasured = entry["dead_unmeasured"]
                .as_object()
                .map(|m| {
                    m.get("unlabelled").and_then(Value::as_u64).unwrap_or(0)
                        + m.get("malformed").and_then(Value::as_u64).unwrap_or(0)
                })
                .unwrap_or(0);
            let unverifiable = !entry["unverifiable"].is_null();
            if unmeasured > 0 || unverifiable {
                continue;
            }
            let (fp, rows) = match entry["dead_fp_by_tier"].get("0.9") {
                Some(tier) => (
                    tier["false_positive"].as_u64().unwrap_or(0),
                    tier["rows"].as_u64().unwrap_or(0),
                ),
                None => (0, 0),
            };
            by_lang_scope
                .entry((lang.clone(), devmap_analyze::ConfidentScope::AllUnexported))
                .or_default()
                .push((fp, rows));
            if let Some(by_scope) = entry.get("dead_fp_by_scope").and_then(Value::as_object) {
                for (scope_name, scope_val) in by_scope {
                    let scope = devmap_analyze::ConfidentScope::from_str_name(scope_name)
                        .unwrap_or_else(|| panic!("unknown scope {scope_name:?} for {lang}"));
                    if scope == devmap_analyze::ConfidentScope::AllUnexported {
                        continue;
                    }
                    let s_fp = scope_val["false_positive"].as_u64().unwrap_or(0);
                    let s_rows = scope_val["rows"].as_u64().unwrap_or(0);
                    by_lang_scope
                        .entry((lang.clone(), scope))
                        .or_default()
                        .push((s_fp, s_rows));
                }
            }
        }
    }

    for &lang in &call_capable {
        let has_fixture = fixture_languages.contains(lang);
        let all_measurements = by_lang_scope
            .get(&(
                lang.to_string(),
                devmap_analyze::ConfidentScope::AllUnexported,
            ))
            .map(Vec::as_slice)
            .unwrap_or_default();
        let all_rows: u64 = all_measurements.iter().map(|(_, rows)| *rows).sum();
        let all_clean = all_measurements
            .iter()
            .all(|(fp, rows)| *rows == 0 || (*fp as f64 / *rows as f64) <= DEAD_FP_CEILING + 1e-12);
        let all_eligible = devmap_analyze::confident_tier_scopes(lang)
            .contains(&devmap_analyze::ConfidentScope::AllUnexported);
        let all_ready = has_fixture && all_rows > 0 && all_clean;
        assert_eq!(
            all_eligible, all_ready,
            "promotion-readiness mismatch for ({lang}, all_unexported): eligible={all_eligible}, has_fixture={has_fixture}, corpus_rows={all_rows}, corpus_clean={all_clean}"
        );

        for &scope in &[
            devmap_analyze::ConfidentScope::FilePrivateFunction,
            devmap_analyze::ConfidentScope::PrivateMember,
        ] {
            if all_eligible {
                continue;
            }
            let measurements = by_lang_scope
                .get(&(lang.to_string(), scope))
                .map(Vec::as_slice)
                .unwrap_or_default();
            let corpus_rows: u64 = measurements.iter().map(|(_, rows)| *rows).sum();
            let corpus_clean = measurements.iter().all(|(fp, rows)| {
                *rows == 0 || (*fp as f64 / *rows as f64) <= DEAD_FP_CEILING + 1e-12
            });
            let eligible = devmap_analyze::confident_tier_scopes(lang).contains(&scope);
            let ready = has_fixture && corpus_rows > 0 && corpus_clean;
            assert_eq!(
                eligible, ready,
                "promotion-readiness mismatch for ({lang}, {scope}): eligible={eligible}, has_fixture={has_fixture}, corpus_rows={corpus_rows}, corpus_clean={corpus_clean}"
            );
        }
    }
}
