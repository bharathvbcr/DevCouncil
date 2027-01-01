# DevMap accuracy fixtures

Six labelled fixtures from the 2026-10-09 language audits (Rust, Go, TypeScript,
Python, Swift, Kotlin). Each fixture's `expected.tsv` / `EXPECTED.tsv` was
written **before** DevMap ran on it; that ordering is what makes it truth rather
than a snapshot. Source only — no `.git`, `node_modules`, `target` or `.build`.

`dead.tsv` in each fixture is the dead-code truth that
`devmap-cli/tests/dead_tier_eligibility.rs` reads. It binds
`devmap_analyze::CONFIDENT_TIER_ELIGIBLE` to measurement: a language is listed
exactly when its fixture rows that reach the confident branch are all labelled
`truly_dead`, every `truly_dead` marker of that language reaches it, and the
corpus record below holds labelled rows for it (see there).
Rows added for the dead-policy card (Go `W1`–`W5`, Rust `C50`/`C51`, TypeScript
`V19`, Kotlin `K30`/`K31`, Python `replay.py`; second pass: Rust `C52`–`C54`,
Kotlin `K32`/`K33`, Swift `P5`/`P6`, TypeScript `V20`, Python `handlers.py`;
third pass: Swift `P7` `@objc`/`#selector`, Rust `C26` operator traits as
`exempt`) are marked as such where they are declared.

Every row `dead` reports on a fixture must be labelled in its `dead.tsv`; the
test fails on an unlabelled one, because an unlabelled row is a row nobody
scored. Labels added on 2026-10-10 for rows the first pass left unlabelled
(Kotlin/Java, TypeScript/TSX) were read off the fixture source — the `why`
column names the call site or says nothing references it — not copied from
DevMap's answer.

Second-pass rows (2026-10-10) cover what the corpus record found: Kotlin
`K32`/`K33`, Rust `C52`–`C54`, Swift `P5`/`P6`, TypeScript `V20`, Python
`handlers.py`.

Known miss, owned elsewhere: Python's `other/dup.py::split`/`helper` are
`truly_dead` but reported at 0.4 `only_ambiguous_callers`. `from pkg.util
import helper` under a `lib/` source root does not bind, so the call falls to
the bare-name global rung, which offers `dup.py`'s namesake too — though
`other/dup.py` can never be module `pkg.util`. Python source roots (ft-837a6f05)
and S2's bare-name binding (ft-32522da4) own it; until then the miss keeps
Python unproven on its fixture as well as on the record.

`transitively_dead` (added with iterative dead peeling, #300, 2026-12-13) labels a
symbol whose every caller is itself dead: nothing that runs reaches it, but it
is reported only through its dead callers, capped below the confident tier, so
it can never be a `truly_dead` marker a listed language must publish at 0.9.
Both tests require it to be reported and keep it out of the confident branch.
Rows that had been labelled `live` because a dead probe called them were
relabelled in the same change (the old reason is kept after "was live:"); an
exported symbol reached only from dead code is labelled `exported_unreferenced`.

`dead_unconfirmed_record.tsv` is the recorded 0.4-tier false-positive rate per
language (rows labelled `live` or `exempt` among the 0.4 rows). It has no gate,
since 0.4 is "unconfirmed" by contract, but the test binds it to the fixtures so
it moves only in the same change as the behaviour that moved it. On 2026-10-11,
after the dead-policy lane merged with the language lanes: Go 2/4, Java 0/1,
Kotlin 3/11, Python 1/25, Rust 0/3, Swift 0/8, TSX 1/7, TypeScript 4/25. Python's and Swift's 0.4 rows include their fixture rows capped
`confident_tier_unproven` since each came off the list. These are probe-dense
audit fixtures, many of whose `live` rows are probes built to be reached only
through shapes the resolver cannot bind — the namesake veto keeping them out of
0.9 is the intended outcome — so the rates describe the fixtures, not a corpus.
The < 50% target per language is not met by Go on these fixtures (the target
is for after each language card lands).

## The gates

`edges.tsv` in each fixture is the normalized edge truth (columns documented in
its header): caller, callee, `edge`/`import`/`forbid`/`forbid_any_tier`/
`route`/`external`, `must`/`should`. Rows were
derived from the audit's original labels and the language's own semantics, never
from DevMap's output. `devmap-analyze/tests/accuracy_fixtures.rs` runs the
product's own scan -> manifests -> extract -> resolve -> analyze path over every
fixture and gates, per language:

1. precision at >= 0.9 (no HIGH edge to a forbidden or wrong-namesake symbol),
2. honest miss (an absent expected edge has an unattributed ledger row naming it),
3. dead code (`dead.tsv`: no confident-branch row that is not truly dead, every
   truly-dead symbol reported, no live symbol above 0.4),
4. recall as a ratchet.

A `forbid` row rules out an edge at >= 0.9 only. A criterion worded "no edge of
any tier" needs a `forbid_any_tier` row, which fails on a use edge at any
confidence: TypeScript `ts.V2`, Swift `sw.M4b`/`sw.M4d`, Kotlin `kg.S2a`/`kg.S2b`,
Rust `rr.count`, Go `go.Q2c.*` (no edge between two functions' same-named local
types) and Go `go.R1.deep` (a method hidden at a deeper embedding depth). Every
forbid row must name a caller and callee the build actually has — one naming a
renamed or mistyped symbol would pass vacuously, so it fails. A language with no
expected-edge row, no HIGH edge to score precision on, or no truly-dead row
fails as unmeasured; a rate over nothing is written as `null` in
`record.json`'s `fixtures`, never as 1.0.

A `route` row is satisfied only by a `HandlesRoute` edge from the route node
(caller `<file>::<VERB> <path>`) to the handler; the registering function's
reference to the handler does not count. An `external` row (callee
`pkg::Type.Method`, out of the repository) passes only when the call has no use
edge to an in-repo namesake and a ledger row in the `external` class:
`no_namesake`, which says nothing declares the name, is the wrong explanation
for a call whose written type says where it comes from (Go `go.R2*`: `Lock` and
`Unlock` promoted from an embedded `sync.Mutex`). An `external` row counts with
the forbid rows and needs only its caller to exist; a `route` row counts with
the expected edges.

Rows that fail today are in `known_failing.tsv`, each keyed by the card that
owns the fix. The test fails when a listed row starts passing, when a passing row
regresses, and when `ratchet.json` (counts: present edges and expected and
`forbid_any_tier` rows may not fall, known failures may not grow) would move the
wrong way. After an
improvement, `DEVMAP_ACCURACY_BLESS=1 cargo test -p devmap-analyze --test
accuracy_fixtures` deletes the fixed rows and rewrites `ratchet.json` and the
`fixtures` section of `record.json`; it refuses to write a worse state and never
adds a row. A card's acceptance is "its rows are out of `known_failing.tsv`".

Beyond the six audit fixtures, `go-rootpkg/`, `rust-rootcrate/`, `python-{hatch,ruff,setupcfg,
nomanifest}/` and `kotlin-gaps/` carry the cases the manifest, resolver-seam and
Kotlin cards name that the audit fixtures did not (a Go module at the repository
root imported from external test packages, a crate at the repository root,
one source-root manifest per fixture, a function-typed parameter beside a
namesake method, `apply {}` over a namesake, callable references, `invoke`,
import aliases, `super.m()`, companions, nested constructors). They carry no
`dead.tsv`, so the dead-tier eligibility binding does not read them.

## The smoke gate (`devmap-accuracy-smoke`)

`rust/devmap-accuracy-smoke` is the part of the accuracy question that runs
everywhere, in seconds: six small fixtures (Rust, Go, Python, TypeScript, Java,
C), each built through the product's scan, manifest, extract, resolve and
analyze path and scored against complete truth written from the language's
semantics (`src/fixtures.rs`). The world is closed, so every confident
`Calls`/`References` edge to a fixture function or method must be a listed use
(precision), every listed use must be a confident edge (recall), every symbol
nothing reaches must be reported dead in the confident branch, and no symbol
something reaches may be reported dead above 0.4. Each fixture carries two
namesakes (one function name in two modules, one method name on two types), so
binding by name alone fails it. A gate with nothing to judge fails, and so does
a truth row naming a symbol the build lacks. Its own tests break real builds
(drop a use, bind the namesake, demote an edge, lose a dead row, report a live
symbol dead) and require the scorer to name each break.

It is a workspace member, so `cargo test --workspace` (CI and `verify.sh`) runs
it. Its tests live under `src/` because embedders vendor DevMap crates by
copying `Cargo.toml`, `src/` and `build.rs` only; Waylode runs the vendored copy
with:

```text
DEVMAP_GRAMMAR_LOCKFILE="$PWD/src-tauri/vendored/devmap-accuracy-smoke/Cargo.lock" \
  cargo test --manifest-path src-tauri/vendored/devmap-accuracy-smoke/Cargo.toml \
  -p devmap-accuracy-smoke
```

`DEVMAP_GRAMMAR_LOCKFILE` is needed there because `devmap-extract`'s build script
stamps grammar versions from the build's lockfile and Cargo does not tell a
build script where that is: the nearest ancestor of the vendored
`devmap-extract` is the app's `src-tauri/Cargo.lock`, where `parse` is off.
Without it the build refuses and names the variable
(`devmap-extract/src/build_lockfile.rs`). The smoke gate does not replace the
corpus record: it measures six toy programs, so it says nothing about the
private corpora's gates and lists none of them.

## The corpus record

`corpora.json` pins one commit per private corpus. The `#[ignore]`d runner
`devmap-analyze/tests/real_corpus_accuracy.rs` takes `DEVMAP_CORPUS_<NAME>=<checkout>`,
refuses any other commit or a dirty tree, and writes `record.json`:

* `measurements`: label-free counts per corpus and language (edges by resolution
  kind, HIGH edges, AmbiguousGlobal edges, unresolved rows by class, resolution
  rate, dead rows by tier). Written for every corpus run.
* `corpora`: labelled rows (confident-edge precision, UniqueGlobal precision,
  recall by construct, honest-miss, dead false positives by tier with counts), in
  the shape `devmap-cli/tests/dead_tier_eligibility.rs` reads. Written only for a
  corpus that has labels, which live **beside the corpus**
  (`<checkout>/.devmap-accuracy/labels.json` or `DEVMAP_CORPUS_<NAME>_LABELS`)
  because they name private paths and symbols. A corpus without labels gets no
  row: an unmeasured number must not look like a passing one.
* `superseded`: every `measurements` or `corpora` row a later run replaced, with
  the date — superseded, never deleted.
* `open_gates`: every gate the record does not meet, over every pinned corpus
  and language, whether or not the last run measured it. CI
  (`the_committed_record_lists_every_gate_it_does_not_meet`) recomputes it from
  the committed record and fails when it is out of date, so the record cannot
  claim a clean bill it does not have. The runner rewrites it;
  `DEVMAP_ACCURACY_BLESS=1 cargo test -p devmap-analyze --test
  real_corpus_accuracy the_committed_record` rewrites it from the record alone.
* `fixtures`: the per-language fixture measurement, rewritten by the bless above.

Labels file shape:

```json
{
  "edges":  [{"language": "go", "caller": "<symbol id>", "callee": "<symbol id>", "correct": true}],
  "recall": [{"language": "go", "construct": "typed receiver", "caller": "<symbol id>", "name": "Get", "truth": "<symbol id>|<symbol id>",
              "site": "<rel>:<start>-<end>", "form": "call|value"}],
  "oracle": [{"language": "go", "judges": ["calls", "heritage", "routes"],
              "covered_callers": ["<symbol id or file>"],
              "uses": [{"caller": "<symbol id>", "callee": "<symbol id>", "impls": ["<symbol id>"]}],
              "heritage_types": ["<type id>"],
              "heritage": [{"type": "<type id>", "base": "<type id>", "kind": "embeds|implements"}],
              "route_uses": [{"caller": "<symbol id>", "callee": "<symbol id>"}]}],
  "dead":   [{"language": "go", "id": "<file>::<symbol>", "truly_dead": false}]
}
```

* `edges` are hand judgements of edges DevMap emitted; one naming no edge in
  the build is an error (regenerate the labels).
* `recall` rows are call sites with their true callee; `a|b` in `truth` means
  an edge to any one of them is the call (an interface method or one of its
  implementations). **Recall is pair recall.** A row counts as found when
  the build has any use edge (every kind but `Contains`, `MemberOf`, `Imports`
  and `Defines`) from `caller` to a `truth` symbol, at any confidence. That edge may come from a different call site in the same
  caller, because the scorer matches on the (caller, callee) pair and never on
  the site. So two calls from one caller to one callee are found or missed
  together, and a found row does not show that DevMap bound that exact site.
  A row may carry `site`, `<rel>:<start>-<end>` in the caller's file: 0-based
  byte offsets, end exclusive, over the whole call expression (the span of
  DevMap's extracted call and of its ledger row), or over the value expression
  for a function used as a value. golabel and tslabel emit one row per site,
  so two calls of one name from one caller are two rows. golabel also writes
  `form`: `call`, or `value` for a function or method used as a value
  (including an uncalled method expression). Recall is counted per site
  (owner ruling 2026-11-29): the denominator is labelled sites, in both
  languages, while the found test above stays the pair's.
* **`site_recall`** (beside `recall`, reported, never gated) judges each
  labelled call site on its own, for a language whose rows all carry `site`
  and `form` (Go today; null otherwise, and a part-sited language is an
  error). Its population is the `form: call` rows. A site is `present` when
  DevMap extracted a call at exactly its span, recorded no ledger row at that
  span, and has a use edge from the caller to a truth. `missing` splits the
  rest: `not_extracted` (no extracted call at the span: a missed call, or a
  span drawn differently, such as TypeScript's call span starting at `await`),
  `ledgered` (a ledger row at the span, by class) and `no_truth_edge` (a call
  at the span, no ledger row, no edge to the truth). Edges carry no site, so
  the truth-edge test is still the pair's: a call DevMap dropped with neither
  an edge nor a ledger row, in a caller whose truth is bound at another site,
  counts present, and the rate is an upper bound at that margin. Every call
  and reference ledger row carries its site; only import and route rows do
  not. Labels whose every call site misses an extracted call are an error
  (labels for another checkout). `form: value` rows are excluded and counted
  (`excluded_value_uses`). A value use is extracted as a reference, not a
  call, so it has no call span to judge. And a failed bare-name value is
  declined with neither an edge nor a ledger row (`resolve_all.rs`: the bare
  `Name` rung declines rather than fails), so a per-site judgment could not
  tell its miss from a decline. A receiver-qualified value (`s.Method`) does
  get a ledger row, but it is a reference all the same. Pair recall still
  counts every value row.
* `oracle` is a type checker's account of a language: every use of an in-repo
  function or method it bound, from every caller it read. Every confident
  Calls/References edge to a function or method from a covered caller is
  judged against it (right when the oracle bound the pair or the interface
  method it implements); edges from callers it did not read (build-tagged
  files) stay unjudged. It depends on the corpus alone, so it does not go
  stale when DevMap's edges move. `judges` says what else it judges, and an
  oracle without the field judges `calls` only (rustlabel's does not carry
  it, so the Rust numbers are unchanged by the wider families):
  * `heritage`: every Extends edge is judged as an `embeds` fact and every
    Implements edge as an `implements` fact, when both ends are in
    `heritage_types` (the types whose embeds and implementations the oracle
    lists in full; golabel leaves generic types out, since it does not ask
    go/types whether one implements anything). A non-generic corpus alias of a
    struct or interface type is one: DevMap binds an embedding written through
    the alias to the alias's declaration, so the alias carries its target's
    facts under its own id. A heritage fact naming a type outside
    `heritage_types` is malformed.
  * `routes`: a HandlesRoute edge is judged as a use from the route's
    registrar, the innermost function or method whose span holds the route in
    DevMap's own extraction (the file, for one registered outside every
    function), when the oracle read that registrar. A route whose handler is a
    function literal is handled, in DevMap's graph, by the function the
    literal is written in (its body is that function's code, as every call
    inside it is), so the edge runs from the route to its own registrar. The
    oracle judges it through `route_uses`: golabel lists, for every function
    that passes a function literal as an HTTP handler (net/http's signature,
    or a parameter typed `HandlerFunc`), the use of itself. `route_uses` are
    read by the `routes` family alone; a function binding itself in a call is
    still judged wrong.
  Judged heritage and route edges count in confident and UniqueGlobal
  precision like calls. The row's `oracle_judged` gives correct/total per
  family over every judged edge at any confidence, so a reader can see how
  much of each population was judged.
* `dead` should label every confident-branch dead row of each language the
  file labels; the row always carries `dead_fp_by_tier.0.9`, which counts only
  the rows that were scored. A confident row with no label does not abort the
  run: it is counted as unmeasured, per corpus and language, in the row's
  `dead_unmeasured` block (`unlabelled`, a capped `unlabelled_sample` of ids,
  `sample_cap`). The sample is filled for DevCouncil's own corpus only; a
  private corpus's raw ids go to the run's stderr, never the committed record.
  A label that cannot be written safely (a private label missing or misshaping
  `symbol_hash` or `category`, or an own-corpus label missing `evidence`) is
  likewise reported, as `malformed` with a capped `malformed_sample` of
  reasons that name the label's index and never its text, and is left out of
  the rows and the rate. A row whose label is malformed is counted once, as
  malformed. A language with any unlabelled or malformed dead row has an
  unmeasured 0.9-tier dead false-positive gate, which fails: unmeasured is
  never a pass, and the labelled rows are scored exactly as before. An
  `unsure` label counts as labelled (it is listed, scored neither way).
* A pinned language the file says nothing about gets no `corpora` row at all
  (its gates stay unmeasured), never an empty one.
* **`honest_miss` is split three ways.** For each recall site whose truth edge
  is absent: `recorded` (an unattributed ledger row names the call), `silent`
  (no ledger row and no edge at all) and `wrongly_bound` (the caller has a HIGH
  Calls/References edge for that call name to a non-truth target, read from the
  build's edges, and none of those same-name edges is judged correct by an edge
  label or the oracle). The rate is `recorded / (recorded + silent)`;
  `wrongly_bound` is outside the denominator because it is precision's defect
  and counting it again as a silent miss would move two gates for one fault.
  Limits: precision debits that edge only when an edge label or the oracle
  judges it, so a wrong HIGH edge nobody judged is reported as `wrongly_bound`
  and shows in recall, but in no precision count. And `(caller, name)` cannot
  tell two call sites of one name apart: a correct same-name edge elsewhere in
  the caller leaves a missing site `silent`, never `wrongly_bound`. A ledger
  row is matched on the whole call name, not its last segment. `absent` keeps its old meaning
  (all three summed), so rows committed before the split stay comparable; they
  carry no `silent` or `wrongly_bound` key.
* **The dead gate has three states**: measured (a rate over >= 1 confident row,
  all labelled), *empty tier* (the language was labelled and scored but no row
  reached the 0.9 tier: `rows` is 0) and unmeasured (no labels, or an
  unlabelled or malformed row). The gate output names empty tier as
  `empty tier (0 rows)`, distinct from `is unmeasured`. **An empty tier passes
  as zero false positives** (owner ruling 2026-11-29: the gate asks whether a
  published 0.9 row is wrong, and none was published); unmeasured still fails.
  The row says why the tier is empty: `dead_empty_tier` holds a sentence and the
  dead rows below 0.9 counted by the reason that capped them. The CLI reader
  (`devmap-cli/tests/dead_tier_eligibility.rs`) asks a different question,
  whether a language has earned the confident tier at all: it already counts
  an empty corpus as clean, and still needs at least one labelled confident row
  across the record before a language may be listed.
* **A committed row never silently loses its labels.** When `record.json` holds
  a runner row for a corpus and language and this run finds no labels file, or
  none for that language, the runner keeps the committed row, stamps it
  `"unverifiable": "<reason>"` and fails the gate naming the corpus and
  language (`<corpus>: <lang>: committed labelled row is unverifiable: ...`).
  `open_gates` lists it from the committed record, its stale numbers are not
  read, and `dead_tier_eligibility.rs` counts it as no proof. Any non-null
  `unverifiable` value counts, in the runner and the CLI alike. When the pinned
  corpus commit has moved since the row was measured, the entry is written under
  the pin's commit and the reason names both commits. A later run that scores
  the language replaces the row and clears the stamp.
* A `dead_unmeasured` block, or a `dead_fp_by_tier.0.9` count, that is not
  non-negative integers (or has more false positives than rows) is unmeasured in
  the runner; the CLI reader refuses it (it panics, as it always has).
* The runner refuses a labels file that is not a JSON object, has a section
  other than `edges`, `recall`, `oracle`, `dead`, or has one that is not an
  array.

**Merging a label store.** Labels live beside the corpus, one file per language
and round (`labels-<lang>[-rN].json`). `tools/accuracy/cmd/labelmerge` merges a
directory of them into the single file the runner reads:

```text
go -C tools/accuracy run ./cmd/labelmerge -dir <store> [-private] \
  -o <checkout>/.devmap-accuracy/labels.json
```

The output has the four arrays (`edges`, `recall`, `oracle`, `dead`) in a fixed
order (sorted by language, then caller/callee/name/id), entries' fields sorted,
unknown fields kept. A site two files label differently (same language and
caller and call name, or the same language and `site` for a recall row that
carries one; edge pair, dead id or oracle language) is an error naming both
files, never last-wins; an identical repeat in a later round is kept once.
Within one file a repeated site is refused too (identical or conflicting; two
unsited recall rows may share caller and name if their `truth` differs, two
sited rows never share a `site`). A language's recall rows are all sited or all
unsited, across every round: a mix would count one call twice. A `site` that is
not `<rel>:<start>-<end>` with start < end in the caller's file is refused. So is a
repeated JSON key, a file over 64 MiB, a store whose files hold no labels in
total, and a case variant of a label file name (`Labels-go.json`). Names that
differ otherwise (`label-go.json`, `labels_go.json`) are not label files and
are skipped. The output is written through a temporary file, synced and
renamed, and `-o` may not be inside the store or a symbolic link.
It also refuses a malformed file, a row whose `language` is not the file's, a
`labels-*.json` name that does not follow the pattern, an empty store, a
`symbol_hash` that is not `h:` + 12 lowercase hex digits, and an `-o` that is
(or links to) one of its inputs. `-private` additionally requires `symbol_hash`
and an evidence `category` on every dead label, as the runner does for any
corpus but DevCouncil's. A test keeps its hash and category rules equal to
`record_identity.rs`, and the runner's `parse_labels` is tested against its
golden output.

`corpora` holds two kinds of row under one corpus name: the labelled dead
record below (`commit`) and the runner's rows (`corpus_commit`). A runner row
supersedes only the runner row before it.

**Go labels** come from `tools/accuracy/cmd/golabel`, a `go/types` oracle
(`golang.org/x/tools/go/packages`, owner decision D-8, in its own module, not
the host's): it loads every module under the root with its tests and writes
`recall` (constructs: the audit's receiver shapes) and `oracle`. Dead rows are
a judgement it does not make; `-dead <file>` merges hand-labelled ones:

```text
go -C tools/accuracy run ./cmd/golabel -root <checkout> -dead <dead.json> \
  -o <checkout>/.devmap-accuracy/labels.json
```

`go.labels.json` beside this README is its output on the Go fixture. Its
golden test (`go test ./...` in `tools/accuracy`) keeps the file equal to the
labeller; `the_go_oracle_labels_name_the_fixture_build_and_score_it_clean`
scores DevMap against it, so the labeller's symbol ids and DevMap's are held
equal on every construct the fixture has.

**Rust labels** come from `rust/tools/rustlabel` (workspace member
`devmap-rustlabel`, `publish = false`, `dist = false`, so no released binary
links it, like `tools/soak`). It asks rust-analyzer `textDocument/definition`
at every call, method call, function used as a value and overloadable operator
in every `.rs` file DevMap indexes, through the one language-server client the
workspace has (`devmap-resolve`'s `lsp.rs`, extended with a session API for
it), and writes the same file `golabel` writes. It adds no dependency: the
walk is `tree-sitter-rust`, the symbol ids come from `devmap_extract`.

```text
cargo run --release -p devmap-rustlabel --manifest-path rust/Cargo.toml -- \
  -root <checkout> [-dead <dead.json>] \
  -o <checkout>/.devmap-accuracy/labels.json \
  -report <checkout>/.devmap-accuracy/rustlabel-report.json \
  -trace <checkout>/.devmap-accuracy/rustlabel-trace.txt
```

Needs `rust-analyzer` and the `rust-src` component for the toolchain that runs
in the checkout (`rustup component add rust-src`); without std sources every
call that goes through a std type is unanswerable, so it refuses to start. It
starts rust-analyzer with `CARGO_NET_OFFLINE` (pass `-online` for a checkout
whose dependencies are not fetched) and a build directory of its own
(`-target-dir` keeps one between runs), so build output stays out of the
checkout. **The checkout is not read-only, though.** rust-analyzer runs
`cargo metadata` in it, which writes a `Cargo.lock` into a checkout that has
none (the golden test labels a copy of the fixture for that reason). It also
runs the checkout's build scripts and proc-macros, which are arbitrary code
and can write anywhere. Label a clone you can throw away, never a working tree.
`-no-build-scripts` stops the build scripts.
`-max-sites`, `-deadline-secs`, `-request-secs` and `-load-secs` bound it; the
defaults are 2,000,000 sites, 4 h, 30 s and 15 min. `-no-references` labels
calls only.

`rust.labels.json` beside this README is its output on the Rust fixture. Its
golden test (`cargo test -p devmap-rustlabel --test it golden -- --ignored`,
`RUSTLABEL_UPDATE=1` to rewrite) keeps the file equal to the labeller; it is
`#[ignore]`d because it needs rust-analyzer and `rust-src`, so a default run
reports it as ignored, never as passed, and an explicit run without them
fails. The `rustlabel-golden` job in `.github/workflows/ignored-tests.yml`
installs both and runs it weekly and on demand. The job also fails unless
exactly one test ran and passed. The test patches the fixture's crates.io
dependencies with empty stand-ins (`rust/testsupport/registry_stubs.rs`) and
fails unless rust-analyzer's health is `ok`: when `cargo metadata` cannot
resolve a package offline, rust-analyzer only warns, drops every dependency
between the workspace's crates, and answers cross-crate calls wrongly or not at
all. A new crates.io dependency in the fixture needs a stand-in there.
`the_rust_oracle_labels_name_the_fixture_build_and_score_it` (in
`real_corpus_accuracy.rs`, runs everywhere) scores DevMap against the file:
every id is one the build has, both recall classes are measured, and the
confident edges the oracle judges wrong and the labelled sites with no edge are
each named in the test with the reason.

What a label is worth:

* A site rust-analyzer cannot answer is **unknown, never a label**, and its
  caller is left out of the oracle's `covered_callers`, so DevMap's edges from
  it are unjudged, not judged wrong. The report counts every site once:
  `labelled + external + unknown + skipped = sites_enumerated`, by reason
  (`no_answer`, `request_error`, `session_lost`, `deadline`, `target_unnamed`,
  `mixed_targets`, `impls_unanswered`, `operator_unresolved`, `over_cap`,
  `non_function_target`, `not_in_repo_name`), and `asked` against `-max-sites`
  carries the cap. A session that dies mid-run keeps its labels and counts the
  rest as `session_lost`; a workspace that does not load, or reports
  `health: error`, produces no file. A run cut short (the session died, the
  deadline passed, or `-max-sites` stopped it) still writes every output, but
  **exits 3** and says why on stderr, because the labels file cannot show that
  it covers only part of the checkout. Exit 1 is "could not label", and 2 is
  usage.
* "Defined outside the repository" (`external`) is an answer; it labels nothing
  and does not uncover the caller.
* A site that spells no function name the corpus declares (nor a `use ... as`
  alias) is not asked (`not_in_repo_name`): it cannot bind in the repository.
  A function a macro generates under a name no `fn` item spells is invisible to
  that rule.
* A call whose answer is not a function name the grammar saw is skipped as
  `non_function_target`, and its caller **stays covered**. One way to get there
  is a function a macro defines, when a real `fn` elsewhere has the same name,
  so the site is asked. Another is a declaration inside a region the grammar
  could not parse. The call is then in neither `recall` nor the oracle's
  `uses`, so a confident DevMap edge from that caller for that call is judged
  wrong, unless another site in the same caller makes the same pair a use. That
  is fair when DevMap bound the namesake. It is not fair when DevMap
  has a symbol for the real target, for example one the extractor recovered from
  a region the grammar could not parse. This is one more reason precision is a
  **lower bound**.
* Trait methods: a call bound to a trait method's declaration has `truth`
  `decl|impl|impl...` (`textDocument/implementation`), the same shape as Go's
  interface dispatch; a call bound to a trait implementation's method also
  accepts the trait's declaration (`textDocument/declaration`), because DevMap
  keeps the written type (`impl Trait` returns) and rust-analyzer does not.
* Macros: the grammar does not parse a macro's arguments. A call inside one is
  not a site, and any macro invocation or `macro_rules!` body that spells the
  name of a corpus function, and every invocation of a macro the corpus defines,
  uncovers its caller.
* Operators, `?` and indexing are sites (`non_self`), asked at the operator
  token. rust-analyzer answers for whichever token neighbours the offset, so an
  operator answer counts only when it is a function the operator's trait names;
  otherwise it is `operator_unresolved` (unknown). `t[0]` is always that.
* **Implicit calls are not seen**: scope-end `Drop`, `.into()` reaching `From`,
  `for` reaching `IntoIterator`, `{}` reaching `Display`, deref coercion, and a
  call through a `const` function pointer. A confident DevMap edge that rests
  on one is judged wrong by the oracle without being wrong, so precision over a
  corpus is a **lower bound**. The report lists, by name, the std-trait method
  names the corpus declares (`implicit_callee_names`: `drop`, `from`, `next`,
  `fmt`, ...); read the precision number against it.
* Symbol ids are DevMap's own (`devmap_extract`'s qualified names), because
  they are the join key. A naming defect in the extractor therefore appears on
  both sides of a label and is not caught by it; a binding defect is.
* Classes: `free_self` is a bare or module-qualified call, a function used as a
  value, and anything through the enclosing type (`self.m()`, `Self::f()`);
  `non_self` is a method call on any other receiver, a path to a method of a
  named type or trait, and an operator.
* Code behind a `cfg` that is off, a crate outside the Cargo workspace
  (`tauri_like` in the fixture) and a file no crate includes are `no_answer`.
  Proc-macro-generated and build-script-generated code resolves only when the
  build ran (`-no-build-scripts` turns it off).

`-trace` writes one line per site (`file:line name outcome`); it names private
symbols, so keep it beside the corpus.

**TypeScript labels** come from `rust/tools/tslabel` (workspace member
`devmap-tslabel`, `publish = false`, `dist = false`). The TypeScript checker
only exists as JavaScript with a stable API (TypeScript 7, the Go port,
publishes its API as `unstable/*` exports only), so the work is split where the
platform forces it: a node shim (`shim/tslabel-shim.mjs`, `typescript@6.0.3`
pinned in `shim/package.json` and `shim/package-lock.json` with its integrity
hash; scholarlm itself pins TypeScript 6) binds every site to declaration
positions, and the Rust host does everything else. It reads the files DevMap
indexes (`collect_sources_with_report`, the TypeScript, TSX, JavaScript and JSX
files the runner scores as `typescript`), names every position with DevMap's
own extractor through rustlabel's `Namer`, buckets each site, and writes the
same file `golabel` writes. The only dependency it adds is the compiler, run by
node and never linked.

```text
npm ci --prefix rust/tools/tslabel/shim
cargo run --release -p devmap-tslabel --manifest-path rust/Cargo.toml -- \
  -root <checkout> [-dead <dead.json>] \
  -o <checkout>/.devmap-accuracy/labels.json \
  -report <checkout>/.devmap-accuracy/tslabel-report.json \
  -trace <checkout>/.devmap-accuracy/tslabel-trace.txt
```

`-modules <node_modules>` (or `TSLABEL_NODE_MODULES`) points at a compiler
installed elsewhere; the shim refuses a `typescript` whose version is not the
pinned one. `-max-sites` and `-deadline-secs` bound it (defaults 5,000,000 and
2 h). It never writes into the checkout: every program is created with
`noEmit` and without incremental build info, nothing calls emit, the request
goes to the system temp directory, and the golden test compares the checkout's
listing (sizes and modification times) before and after. Exit codes are
rustlabel's: 1 could not label (no node, no pinned compiler, a `tsconfig.json`
the checker cannot read), 2 usage, 3 a partial run (the deadline passed,
`-max-sites` stopped it, or the shim stopped partway), with every output still
written and the reason on stderr.

`ts.labels.json` beside this README is its output on the TypeScript fixture.
Its golden tests (`cargo test -p devmap-tslabel --test it golden --
--ignored`, `TSLABEL_UPDATE=1` to rewrite) keep the file equal to the labeller
and check that positions after a BOM and two-, three- and four-byte characters
name the right symbols (the checker counts UTF-16 units, DevMap bytes). They
are `#[ignore]`d because they need node and the compiler; the
`tslabel-golden` job in `.github/workflows/ignored-tests.yml` installs the
compiler with `npm ci` from the shim's lockfile, outside the checkout, and
fails unless all three ran and passed. The third holds that a `const`
destructuring of `await import(...)` binds, one from a parameter does not, one
from an uninstalled package is external,
`typeof f` in a signature is a use, and `Card.displayName = ...` reads `Card`. `every_fixture_call_is_attributed_to_the_caller_devmap_records`
(runs everywhere) holds the namer's caller for every call the extractor reads
in the fixture equal to the caller the extractor records.
`the_ts_oracle_labels_name_the_fixture_build_and_score_it` (in
`real_corpus_accuracy.rs`) scores DevMap against the file and fails on any id
the build does not have.

**scholarlm's TypeScript honest-miss history.** The row superseded on
2026-11-29 with honest-miss 0.963 was scored on 270 hand labels. The row after
it, 0.890 against 35,093 oracle rows, was the first one labelled by tslabel,
so the "regression 0.963 -> 0.890" that `open_gates` listed compared two label
sets, not two DevMaps. That row had 159 silent sites:
* 68 were module-level reads of an import. 39 of them sit in facades that also
  re-export the name (`export { f } from`), which was filed as a local too.
* 76 were names destructured from a call (`const { goBack } = useNav()`).
* 8 were `X.displayName = …` receivers of components exported through a local
  `export { X }` list.
* 7 were oracle artefacts: a renamed destructuring key, `{ helper: h }`, read
  as a use of `helper`.

DevMap now keeps module-level reads of imports, and no export specifier is
filed as a local. Destructured call results bind to the callee's member. A
destructured parameter's names (`{ run = spawnSync }`) are parameters, which
removes six wrong UniqueGlobal edges (of seven) and two wrong SameFile edges.
tslabel no longer reads a renamed key as a use, and it now counts a call
through a renamed binding (`back()` after `{ goBack: back }`).

At e76650f3, honest-miss is 1156/1162 = 0.995, with 18 sites wrongly
bound. The 6 still silent are 3 `vi.hoisted` mock bindings in one test and 3
value uses of names reached through two `export *` barrels. The one UniqueGlobal
edge left is an `import.meta` read typed by `vite-env.d.ts`'s `ImportMeta`. It
carries a hand edge label, because it is a type edge the oracle does not judge.
The 17 rows in the confident dead tier are hand-labelled `rg_declaration_only`:
each one's only code hit under `rg -uu -w` is its declaration.

Of the 21 confident edges the oracle judges wrong, 11 are DevMap's. Each is a
method that delegates to a module function of its own name and is bound to
itself. The other 10 are oracle limits: 6 annotated return types, 3 getter
reads and 1 `Record` read (see below).

How it reads a checkout:

* **Projects.** Every `tsconfig.json` under the root (and every project it
  references) is a program with its own options, `paths` included; a file
  belongs to the deepest project that lists it, and a file no project lists is
  bound by one fallback program (`allowJs`, `jsx: react-jsx`, bundler
  resolution). A `tsconfig.json` whose options the checker reports errors for
  refuses the run, because its files would be bound under the wrong options.
  TypeScript 6's deprecation errors are answered with `ignoreDeprecations`.
* **No `node_modules`.** The checkout is labelled as it is committed. An import
  of a package no checkout `package.json` names is outside the repository, so
  what it brings (and any value derived from it, or any binding written with
  one of its types, `res: Response`) is `external`. So is a call through a
  name no scope of the program declares (`process`, `vi`, `chrome` without
  their type packages): a global of an environment the checkout does not ship.
  A call on any other receiver the checker types as `any` is unknown. An import of a
  checkout package (`@acme/shared`) resolves to that package's directory as a
  workspace install would link it. Resolution is case-exact on every disk, so
  the labels do not depend on the file system they were made on.
* **Sites.** A call, `new`, `super(...)`, tagged template, bare decorator and
  capitalised JSX tag is a call site; a function or method named without being
  called (passed, stored, returned, `{ f }`, `f.bind(this)`) is a `value` site;
  a class or a plain object named as a value is not. The receiver of an
  assignment (`Card.displayName = ...`) is read, so it is a value site.
  `export { f }`, `export default f` and `typeof f` in a type are uses the
  oracle records, never recall sites: the scorer accepts DevMap's reference
  edge for them and does not count a missing one.
  Dynamic `import()` and immediately invoked function expressions are not
  sites.
* **Binding** is the checker's symbol for the name, through import aliases, to
  its declaration (an overload set to its implementation). `const f = g` and
  `{ clear: spreadClear }` rename a function and are followed to it (a `let` or
  `var` is not). A `const` object destructuring (`const { f } = await
  import('./m')`, `const { reload } = usePapers()`) is the property it
  copies, followed to the property's declaration; a destructured parameter,
  a `const` destructured from a parameter (`const { h } = deps`: the value is
  the caller's, whatever the type declares), `let` or `var`, a default value
  or a rest element is not followed. A destructured property the checker does
  not show (an uninstalled package's `render()`) is `external` when the value
  comes from outside the checkout and unknown otherwise. A call of an interface or abstract method, or of a method of a
  class some checkout class extends, has `truth` `decl|impl...` from the
  language service's own implementation search. `new C()` and `<C/>` on a class
  accept `C` or `C.constructor`.

What a label is worth:

* A site the checker cannot answer (no symbol, an import that does not
  resolve, a declaration DevMap has no callable for, targets inside and
  outside the repository at once) is **unknown, never a label**, and its caller
  is left out of `covered_callers`. So is a call with no name to bind
  (`f()()`, `handlers[k]()`) and every caller in a file with syntax errors. The
  report counts every call and value site once: `labelled + external + unknown
  + skipped = sites_enumerated`, by reason (`no_symbol`, `no_declaration`,
  `unresolved_import`, `mixed_targets`, `alias_unanswered`, `wrapped_value`,
  `target_unnamed`; skipped `not_in_repo_name`, `non_function_target`,
  `over_cap`), and lists the in-repo imports that did not resolve.
* A site that spells no name the checkout declares as something callable is
  not asked (`not_in_repo_name`): it cannot bind in the repository.
* A name bound to something that is not a function (a parameter, a
  destructured parameter, `let` or `var`, a plain variable, a property typed as a callback) is
  skipped as `non_function_target`, and its caller **stays covered**, as in
  rustlabel. So a DevMap edge that sees through a callback is judged wrong
  without being wrong; precision is a **lower bound**.
* A binding to the result of a call that wraps a function (an arrow or
  function argument, or a checkout function or class passed by name: `const
  reload = useCallback(...)`, `export default memo(Card)`, `lazy(() =>
  import(...))`) is labelled only when DevMap
  holds a callable symbol for the binding itself; otherwise a call or JSX tag
  of it is `wrapped_value`, unknown, because what the wrapper calls is the
  wrapper's business, and naming it as a value is skipped
  (`non_function_target`). Any other call's result (`s.trim()`, `vi.fn()`) is
  a plain value: a call of it is `non_function_target`.
* **Implicit calls are not seen**: getters and setters, `toString` and
  `valueOf`, iterator protocols, `await` reaching `then`, and framework calls
  (React rendering a component it was handed). A union of two function values
  is bound to whatever the checker's symbol names. Structural implementers of
  an interface that the language service's implementation search does not
  find are missing from `truth`. A property read through a type that declares
  no such property (`GENERATORS.ripple` on a `Record<Kind, Generator>`) is not
  a site. A member of a value whose function annotates its return type is
  bound to that type's member, not the code that runs. For example,
  `const { clear } = makeTimeoutController(ms)`, where the function is declared
  `(): { clear: () => void }` and returns `{ clear: () => clearTimeout(t) }`.
  Another is a hook returning `Pick<Actions, "handleSkip">`. Such a call has no
  use in the oracle, so DevMap's edge to the implementation is judged wrong.
* Symbol ids are DevMap's own (the extractor's qualified names), so a naming
  defect in the extractor is on both sides of a label and is not caught by it;
  a binding defect is.
* **Recall rows are one per site**, as golabel writes them: two calls of one
  function from one caller are two rows, each with `site` (`file:start-end`,
  the 0-based byte range, end exclusive, of the whole call: `a.b.m(x)`,
  `new X()`, the JSX element or opening element, `super(...)`; a value site's
  is its name), so TypeScript recall is weighted per site like Go's. A call
  row's range is the span DevMap's extractor stores for that call; the golden
  test holds every fixture call row to it. Only one site bound twice is one row; the report counts those.
  The scorer ignores `site`. `labelmerge` keys a file's recall rows on
  (caller, name, truth) and refuses the repeats until it also keys on `site`.
* **No dead rows.** Whether a TypeScript symbol is dead is a judgement the
  checker cannot make soundly (framework entry points, dynamic `import()`,
  exports consumed outside the checkout), so `-dead` merges hand-labelled rows
  verbatim, as for Go and Rust.

For TypeScript, `construct` is how the site is written: `bare` (`f()`),
`module_qualified` (`ns.f()` on a namespace import), `self_method`
(`this.m()`, `super.m()`), `static` (`C.m()`), `typed_receiver` (any other
receiver), `constructor` (`new C()`, `super(...)`), `jsx`, `decorator` and
`value`. The TypeScript recall gates read the overall rate.

For Rust, `construct` is `free_self` or `non_self`, the two classes the recall
floors (Rust 91 / 46) are set on. The gates: confident precision >= 0.95,
honest-miss >= 98%, 0.9-tier dead false positives <= 5%, no regression against the
previous row (precision -1 pt, recall -2 pt), and the recall floors in
`corpora.json`. A gate that held in the previous row must keep holding; one that
did not may only stay put, so the first record is a baseline and each language
card moves it.

The claims are gated absolutely, whatever the previous row said:

* recall at or above each language card's target (`recall_targets_percent`: Go 95,
  Python 88, TypeScript 85, Rust 95 free/self and 75 non-self, Swift 90, Kotlin 85),
  kept separate from the baseline floors, which stay at the measured baseline
  until a run measures better. Neither table may be lowered, and every language
  needs an entry in both; a missing one is reported as ungated;
* UniqueGlobal precision >= 0.95 (vacuous only when the corpus has no UniqueGlobal
  edge at all);
* zero AmbiguousGlobal edges (S2 made AmbiguousGlobal ledger-only).

Each of them, and every labelled gate, is *unmeasured* — and fails — when the
number it needs is missing: a corpus without labels is gated as well, not skipped.
The runner also refuses to measure with a DevMap that does not contain every
commit in `record_must_include` (S2, d0552ae1, and each language lane's merge),
and stamps that list into each measurement as `includes_commits`; a row without it
is listed in `open_gates` as stale.

The runner also refuses a row measured on a degraded build. The load guard is
code (`check_build`), not a habit; each refusal names its cause and ends with the
guarded retry, `RAYON_NUM_THREADS=4 DEVMAP_CORPUS_<NAME>=<checkout> cargo test
--release -j 4 -p devmap-analyze --test real_corpus_accuracy -- --ignored
--nocapture`, run on an idle machine:

* **budget refusal** - any file still refused for the parse budget after the
  serial retry (the `budget_refused.total` of `devmap status`, counted by
  `Extraction::is_budget_refusal`). The refusal names up to 50 paths and carries
  the total.
* **parse failure** - more files failed to parse (budget refusals excluded) than
  the corpus's `parse_failed` baseline in `corpora.json`. A count below the
  baseline is allowed but printed, so the baseline can be tightened.
* **unverifiable** - the build's status could not be read, or the corpus has no
  `parse_failed` baseline (add one), or it is not a non-negative integer.

`parse_failed` lives in `corpora.json`, beside the pin it describes, because it
is a property of the pinned commit that a reviewer changes with it; `record.json`
holds only measurements. Every pin carries the key (CI checks it): an integer
from 0 to 100000, or `"unmeasured"` for a corpus whose idle count was never
taken, which refuses at run time until one is measured and added. Measured:
scholarlm 8, Lappi-decision 0, GitPulse 0, DevType 0, ChronosFlow 3. Unmeasured:
LiquiTask, SalEdge, AcademiaTrack, Chronicle, DevPrism. Duplicate corpus names
refuse at load. Paths and messages in refusal text are escaped and capped (512
bytes each, 50 paths), and the retry command names `DEVMAP_CORPUS_<NAME>_LABELS`
when the run used it. `record.json` is replaced atomically (temp file, fsync,
rename).

**Deferred.** The baseline is a count, so a different file failing at the same
count is invisible (`characterisation_a_swapped_failing_file_...`). Recording
the failing set would leak private paths unless hashed as `record_identity`
does; that is a design question for the owner.

A refused run writes nothing: `record.json`, `open_gates` included, stays as
committed. The refusal text lists the gate each committed row fails as while
stamped `unverifiable` with the cause, the same stamp a missing labels file gets.

Run the runner before any DevMap release and after a change to
`treesitter.rs`, `langcalls/`, `langdecl/`, `resolver.rs` or `liveness.rs` that
touches the language.

### Lappi Rust call-resolution bar (`ft-5ec7b111`, closed)

Standing rule: any "no callers" claim in a language whose measured net
call-resolution rate sits below full coverage requires a second signal (such as
`rg` or `devmap search`) before acting on absence. For Rust on `Lappi-decision`,
the measured bar is **52.8% net (528 permille)** (measured on CLI `0.2.4`, store
schema `27`, up from `28.9%` at generation `3460`), and the struct-literal
reference miss (`FileRecord { .. }` / `Self { .. }`) is already fixed in
`ec243008` (extraction schema `73`). Neither `ft-5ec7b111` nor `ec243008` is
still open.

## The labelled dead record

`record.json`'s `corpora` holds the labelled dead record (2026-10-10): 20
local repositories, each a `git archive` of the commit it names, built with the
binary `built_from` names.
Every corpus built is listed, with every listed-or-measured language it holds
dead candidates or exempt symbols of; `rows: 0` means the language was measured
there and its confident branch was empty, which is not the same as never run.
Every dead row whose evidence reached the confident branch — published at 0.9,
coverage-capped below it, or capped `confident_tier_unproven` — is labelled
from source (`rg -uu -w` and reading) with its evidence: `dead_true`,
`dead_false` with the `path:line` that reaches it, or `unsure` (listed, kept out
of `rows`). Labels were made by one pass per language and spot-checked; three
were corrected and say so in their evidence. The eligibility test binds each
listed language to it: at least one labelled row, and at most 5% false on every
corpus; a missing record, or one missing `corpora`/`name`/`languages`, fails.
Measured at that date: Go 0/17 (one corpus of six), TypeScript 0/29, TSX 0/14,
Rust 0/3 (two corpora of twelve), Kotlin 0/9 — all nine coverage-capped at 0.66,
and its two rows published at 0.9 are `unsure` — Python 17/58 (off the list),
Swift no row on ten corpora (off the list). Kotlin was delisted on 2026-10-16
(`88902fe4`) when its nine rows lost their dead labels, and Rust on 2026-12-19
when GitPulse put 37 of its 38 0.9-tier rows false (see "Known Rust dead-row
gaps" below); the list today is Go and TypeScript/TSX for every unexported
symbol, and Java, JavaScript, Python and Swift for file-private functions
(`CONFIDENT_TIER_ELIGIBLE`). The coverage-capped rows count because
their evidence is the confident branch's; the fixtures have no coverage loss,
so the two definitions agree there.

Identity is not committed. In every corpus but DevCouncil's own, a
`labelled_rows[]` row's `symbol` is `h:` plus the first twelve hex digits of the
SHA-256 of the original id, and its `evidence` is one category token; the
`verdict` and `published` fields are unchanged, and no row was dropped. The
labeller's prose lives beside the corpus with the labels. The tokens:

* `rg_declaration_only` - `rg -uu -w` finds the declaration as the only code
  reference (other hits are comments, docs, re-exports or unrelated namesakes).
* `direct_reference` - a call or use at a `path:line` reaches it (`dead_false`).
* `framework_hook` - a framework or import-system hook calls it (`dead_false`).
* `runtime_import_by_name` - imported by module name at run time (`dead_false`).
* `spot_check_upstream_shadow` - the verdict rests on upstream library source
  outside the corpus (`unsure`).
* `spot_check_comment_only` - the only use sits inside a comment.

`devmap-cli/tests/record_names_no_private_identity.rs` fails on a path-like or
`::`-qualified `symbol`/`evidence`, a `symbol` that is not a hash token, a prose
`evidence`, or a row missing either field.

The eligibility test binds each listed language to its corpus 0.9-tier
false-positive rate through `corpora[].languages.<lang>.dead_fp_by_tier`. The
shape it reads — anything else in the file is ignored, and a listed
corpus/language missing these fields fails the test rather than passing it:

```json
{
  "corpora": [
    {
      "name": "scholarlm",
      "languages": {
        "go": { "dead_fp_by_tier": { "0.9": { "false_positive": 0, "rows": 21 } } }
      }
    }
  ]
}
```

A listed language must have `false_positive * 20 <= rows` (at most 5%) on
every corpus that measured it, and `rows` summing to at least one across them.

Some listings rested on few rows: Rust was listed on 3 corpus rows until its
first large labelled corpus disproved it (below), and Kotlin on 9, all
coverage-capped (see `CONFIDENT_TIER_ELIGIBLE`'s documentation). The record is re-measured by hand:
re-label any new confident-branch row when a change moves the corpora.

## Known Rust dead-row gaps

GitPulse (pinned `f1854185`, rust, measured 2026-12-19 against `rustlabel` edge
labels and 38 hand dead labels) put 37 of 38 0.9-tier rust dead rows false, so
Rust left `CONFIDENT_TIER_ELIGIBLE`; its confident branch publishes at 0.4 with
`confident_tier_unproven`. The false rows, by cause, each a resolver or
extractor gap that stays open until a change fixes it with a fixture row that
fails first:

* **Field reads (26 rows).** A struct or enum-variant field read as `x.field`,
  or bound by a destructuring pattern (`let S { a, .. } = s`,
  `match e { E::V { a, .. } => .. }`), gets no inbound reference, so the field
  is reported dead. Seven of the 26 are `#[repr(C)]` FFI layout fields that the
  OS writes through a pointer; removing one changes the ABI, so they are live
  whether or not Rust code reads them.
* **Inline format arguments (6 rows).** A constant read only as an implicit
  format capture (`format!("{NAME}")`, `format!("SELECT {COLS} FROM t")`) gets no
  reference; the macro probe recovers calls in macro bodies, not names inside
  string literals.
* **`#[cfg(test)]` helpers (5 rows).** Helpers inside a `#[cfg(test)]` module
  called by that module's tests (including `#[ignore]`d timing tests) are
  reported dead. One is a non-test function only tests call; it was labelled
  live.
* **One missed method call (1 row).** A method called through a `&T`
  parameter of a crate-private struct (`param.method(arg)`) did not bind.

The one true row is a field that is written and never read. Rust returns to
the list when a re-measured record shows its confident branch clean on every
corpus (`promotion_readiness_gate_tracks_all_call_capable_languages`).

## Swift member properties: build cost

Making Swift member properties symbols (ft-6a46dddd) is measured with `devmap build`, release, interleaved base/head x5, min of 5 instructions retired, against 9030d08c. The Swift fixture costs +2.0%; 2000 types sharing `id`/`name` costs 1.26x (no worse than unique names, 1.28x); one type with 30,000 properties costs 1.63x instructions and 395 MB against 189 MB max RSS. The last was accepted because the ratio measures symbols the base never created: it stored 4 symbols for that file, and persisting 30,000 of them is about 30% of the head profile and grows linearly. The store-insert cost is the follow-up, ft-f6abefd9. The quadratic paths the shape exposed (the per-symbol export scan and the same-name lexical scan) are fixed.

## C labels (`rust/tools/clabel`)

**C labels** come from `rust/tools/clabel` (workspace member `devmap-clabel`,
`publish = false`, `dist = false`). It reads `compile_commands.json` when
present (or `-compile-commands <path>`) and falls back to discovering header
directories under `-root` (passed via `-idirafter` so stub/freestanding headers
never shadow system headers). For each `.c` translation unit DevMap indexes, it
invokes `clang -Xclang -ast-dump=json -fsyntax-only -Wno-everything` offline,
resolves direct calls (`CallExpr`) and function-pointer value references
(`DeclRefExpr` to a `FunctionDecl`) to same-TU `static` definitions or unique
in-repo external-linkage definitions, names every position with DevMap's own
extractor through `rustlabel::namer::Namer`, and writes the C half of the
labels file.

```text
cargo run --release -p devmap-clabel --manifest-path rust/Cargo.toml -- \
  -root <checkout> [-compile-commands <compile_commands.json>] [-I <dir>...] \
  [-dead <dead.json>] \
  -o <checkout>/.devmap-accuracy/labels.json \
  -report <checkout>/.devmap-accuracy/clabel-report.json \
  -trace <checkout>/.devmap-accuracy/clabel-trace.txt
```

`c.labels.json` beside this README is its output on the C fixture (with the
fixture's `dead.tsv` merged via `-dead`). `the_c_oracle_labels_name_the_fixture_build_and_score_it`
in `real_corpus_accuracy.rs` scores DevMap against it in CI. Exit codes match
`rustlabel` and `tslabel`: 0 complete, 1 could not label, 2 usage, 3 partial
run (`-deadline-secs` or `-max-sites`). Any site whose target cannot be named
or has an ambiguous external definition is recorded as `unknown` and uncovers
its caller so DevMap's edges from that caller are left unjudged.

## Java labels (`rust/tools/javalabel`)

**Java labels** come from `rust/tools/javalabel` (workspace member
`devmap-javalabel`, `publish = false`, `dist = false`). It compiles and runs a
self-contained JDK `jdk.compiler` (`JavacTask` + `Trees` + `SourcePositions`)
shim (`shim/JavaLabelShim.java`, zero external JARs, `-proc:none`, offline,
read-only on the checkout) over every `.java` file DevMap indexes. It resolves
method invocations, constructor calls (accepting both `Class.Class` and `Class`,
matching `tslabel`), and method references (`::`), collects in-repo overriding
implementations (`Elements.overrides`) into `impls` / `truth`, names every
position through `rustlabel::namer::Namer`, and writes the Java half of the
labels file.

```text
cargo run --release -p devmap-javalabel --manifest-path rust/Cargo.toml -- \
  -root <checkout> [-classpath <cp>] [-dead <dead.json>] \
  -o <checkout>/.devmap-accuracy/labels.json \
  -report <checkout>/.devmap-accuracy/javalabel-report.json \
  -trace <checkout>/.devmap-accuracy/javalabel-trace.txt
```

`java.labels.json` beside this README is its output on the Java fixture.
`the_java_oracle_labels_name_the_fixture_build_and_score_it` in
`real_corpus_accuracy.rs` scores DevMap against it in CI.

## Public companion corpora and re-measuring private corpora

Alongside the pinned public C (`lz4`, `dbf3c319`) and Java (`gson`, `e44a74aa`)
corpora, `corpora.json` pins three public open-source companion corpora so
contributors without access to the private repositories can reproducibly
measure Python, Swift, and Kotlin after resolver changes:

* `click` (`https://github.com/pallets/click`, `fb0a8e1a`, Python)
* `swift-argument-parser` (`https://github.com/apple/swift-argument-parser`, `56a2bc5f`, Swift)
* `kotlinx-datetime` (`https://github.com/Kotlin/kotlinx-datetime`, `6cffd79d`, Kotlin)

The existing private pins (`Lappi-decision`, `DevType`, `ChronosFlow`) remain
in `corpora.json` untouched. To re-measure those private corpora on a
maintainer machine and move their October 2026 rows into `record.superseded`
via an additive run:

```text
DEVMAP_CORPUS_LAPPI_DECISION=~/src/Lappi-decision \
DEVMAP_CORPUS_DEVTYPE=~/src/DevType \
DEVMAP_CORPUS_CHRONOSFLOW=~/src/ChronosFlow \
  cargo test --release --manifest-path rust/Cargo.toml \
  -p devmap-analyze --test real_corpus_accuracy \
  score_the_pinned_corpora_and_write_the_record -- --ignored --nocapture
```

Each checkout must be clean and at its pinned commit in `corpora.json`, with
its labels at `<checkout>/.devmap-accuracy/labels.json` (or pointed to via
`DEVMAP_CORPUS_<NAME>_LABELS`). The runner writes the additive `measurements`
and `corpora` rows, moves the replaced October 2026 rows to `record.superseded`,
and refreshes `record.open_gates` automatically.

