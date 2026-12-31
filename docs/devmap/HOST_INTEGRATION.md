# Dev Map host integration contract

Dev Map is one DevCouncil **module**. A host takes it without taking the rest of
the suite, and can update it independently of Manvi or of `dcstore` / `dcverify`.

Dev Map has two supported host seams. Rust programs can link the read-only
query crate. Programs in other languages can invoke `devmap` and consume its
JSON contract. A host chooses the seam in configuration; neither requires a Python runtime.

## Rust module

Add one dependency and construct `StoreQueryEngine` around a checked store:

```toml
devmap-query = { path = "../DevCouncil/rust/devmap-query", default-features = false }
```

```rust
use devmap_query::{paths, StoreQueryEngine};
use devmap_query::devmap_store::Store;

let repository_root = std::path::Path::new("/path/to/repository");
let store_path = paths::store_path(repository_root);
let store = Store::open_read_only(store_path)?;
let queries = StoreQueryEngine::new(&store);
```

`default-features = false` removes the parser and grammar frontend. A host that
also builds maps enables the default `parse` feature. `devmap-query` owns its
HTML renderer asset, so vendoring the crate does not require copying or
rewriting paths into another language tree. Always use
`paths::store_path(repository_root)` instead of appending `.devmap` or
`.devcouncil`: the resolver honors `DEVMAP_HOME`, an existing standalone
layout, and the legacy DevCouncil layout in their documented precedence.

`open_read_only` requires an existing current-schema store and never creates,
migrates, or heals it. Writer processes continue to own schema migration.

Hosts embedding the daemon or MCP transport must preserve panic unwinding if
they depend on worker recovery. Tokio returns unwinding worker panics through
`JoinError`; `panic = "abort"` terminates the whole host before that error
handling or cleanup can run. Cargo selects profiles from the host workspace,
so DevMap's release setting cannot enforce this for an embedding application.
The standalone workspace verifies its shipped profile with
`cargo run --release -p devmap-serve --example worker_recovery_probe`.
`cargo test --release` does not establish this property because test builds
force unwinding.


Query `Response<T>` envelopes carry a `source_freshness` object. `fresh` is
`true`/`false` when verified against the working tree for the answered
generation, or `null` with an explicit `reason` when whole-tree freshness was
not checked. Snapshot completeness (`walk_incomplete`, counts,
and truncation) does not prove that the working tree still matches the map.
`Store::status` and executable status expose independent nullable
`source_freshness` and `analyzer_freshness` checks. True means verified current,
false means a mismatch, and null (or an absent additive field in an older
reader) means unverified. A parser-free library verifies current source bytes
while leaving parser/analyzer compatibility unverified. Aggregate `is_fresh`
requires both checks to pass, a committed generation, and no pending work or
store degradation. Keep the reason even when persisted navigation is usable.

`edge_confidence_mismatches` is owned by `Store::edge_confidence_mismatches`
(SQL); CLI and IPC status both call that single owner.

Search reads verify each returned file against the content hash in the symbol's
own generation. Changed or unreadable bytes leave the stored hit present with
an empty `source_span` and an explicit `source_unavailable_reason`. Preserve
that reason in host adapters. Reads are bounded to 1 MiB per source file;
preview source files, candidate strings/stdin, and PDG input use the same
ceiling. Preview content paths must be regular files.

Hosts that read the JSON artifacts directly should use the checked provider
rather than open-coding a file read:

```rust
use devmap_query::host::{ArtifactProvider, FilesystemArtifactProvider};
use devmap_query::viz::VizOptions;

let artifacts = FilesystemArtifactProvider::for_repo(repository_root);
let graph = artifacts.read_code_graph()?; // validated Value for a native canvas
let html = artifacts.code_graph_html(&VizOptions::default())?;
```

The same provider exposes `read_repo_map`, `repo_map_payload`, and
`repo_map_html`. It resolves `.devmap` versus `.devcouncil` through
`devmap_query::paths`, rejects missing, non-regular, malformed, oversized, or
incomplete artifacts, and accepts the older versionless graph shape. The
128 MiB ceiling can be lowered with `with_max_bytes`; zero or a value above the
ceiling is an explicit configuration error. `ArtifactProvider` is the narrow
replacement seam for a cache or IPC-backed module: implement `load_artifact`,
and its checked default helpers apply schema and shape validation. A custom
override of those helpers must preserve the same contract.

The filesystem provider rejects a stable symlink, directory, or FIFO before it
opens the path and rechecks the opened handle and byte count. Standard Rust has
no portable atomic no-follow plus nonblocking open, so this does not claim to
close a hostile path-swap race when another process can rewrite the state
directory concurrently.

## Process module

The host supplies three values: binary path, repository root, and per-command
budget. Probe the binary and store before every new process lifetime:

```text
(cd <root> && devmap --json status)
```

Running with the repository root as the working directory and omitting `--db`
uses the same canonical resolver as the Rust module. A host that supplies an
explicit database path must obtain it from `paths::store_path(root)` through
its Rust adapter or configuration; it must not reconstruct the state directory
name itself.

`host_contract_version` is `4` (`rust/devmap-query/src/contract.rs`). Version 2
replaced version 1 when status `source_freshness` became the same object query
envelopes carry; version 3 (`protocols/devmap/stdio.v3.json`) retyped
`walk_incomplete` on `access_result` and `writers_result` from a boolean to a
nullable string; version 4 (`protocols/devmap/stdio.v4.json`) added
`repo_map_result` and `lean_tcb_result` and unified `walk_incomplete` to
`["string", "null"]` across all `devmap --json` structs and
`DevMapCompletenessEnvelope` v2. A v4 status retains these compatibility fields:

| Field | Meaning |
|---|---|
| `binary_version` | Executable package version. |
| `schema_version` | Store schema, or `null` when no store exists. |
| `expected_schema_version` | Store schema this executable reads. |
| `schema_relation` | `missing`, `current`, `foreign`, `newer`, `upgradeable`, or `unsupported`. |
| `reader_ready` | The executable can safely open the store for reads. |
| `query_ready` | `reader_ready` and a committed generation exists. |
| `generation_id` | Latest committed generation, or `null`; a query host requires a positive integer. |
| `db_path` | Resolved store path; a query host requires a nonblank value. |
| `is_fresh` | A committed generation has no pending work and current source inventory, content hashes, and analyzer payload identity were verified. Independent of schema readiness and extraction completeness. |
| `source_freshness` | Current source inventory/bytes vs stored generation, as an object: `{fresh, generation_id?, reason?, verified_age_ms?}` on status and on query envelopes. `fresh: null` means unverified. |
| `source_freshness_verified` | Status only, optional: the v1 boolean, kept as a compatibility alias during the deprecation window. |
| `analyzer_freshness` | Stored parser/analyzer identity matches this binary; `null` for a reader unable to compare it. |
| `degraded_reason` | Coverage, freshness, or compatibility problem; `null` only when none is known. |
| `index_origin` | Where the store's index was made: `{kind, repo_root, donor}`. `kind` is `built` (from this checkout's files), `seeded` (copied from the main checkout's own index, the store `donor` names), `imported` (from anywhere else) or `unrecorded` (the store predates the record). It says nothing about freshness and does not affect `query_ready`. |
| `capabilities` | Operations and flags derived from the executable's command parser. |
| `content_bearing_keys` | Additive v1 array of JSON keys (`devmap_query::model::CONTENT_BEARING_KEYS`) whose string values carry repository file text. |
| `path_keys` | Additive v1 array of JSON keys (`devmap_query::model::PATH_KEYS`) under which content-bearing objects name their repository-relative file path locally. |
| `snapshot_files` | Additive v1 array of flat file names (`devmap_store::snapshot_files`) a cache must copy together to restore a warm store: the store, its SQLite and store sidecars, and the resolver snapshot. A listed file may be absent. |

Proceed only when `host_contract_version == 4`, `reader_ready == true`, the
required capability is `true`, and `query_ready == true` for a query. Treat an
unknown contract version, missing field, `null`, and `false` as unavailable.
When `query_ready` is true, also require a positive integer `generation_id` and
a nonblank `db_path`; this keeps a malformed status response from reaching the
query path merely because its readiness bit was set.
`schema_relation == "upgradeable"` means an explicit `devmap build` can migrate
the store. The build asks for free disk space first, the size of the store and
twice that again (2 GiB at most) as a reserve, and leaves the store at its old
schema when there is less. `foreign`, `newer`, and `unsupported` must not be
opened or rewritten by that executable.

Supported query invocations:

```text
devmap --json --db <db> search <query> --budget <tokens>
devmap --json --db <db> explore <query> --limit <n> --budget <tokens> --depth <n> --min-confidence <0..1>
devmap --json --db <db> impact <target> --budget <tokens> --depth <n>
devmap --json --db <db> trace <from> [to] --budget <tokens> --depth <n>
devmap --json --db <db> affected <target>... --budget <tokens> --depth <n> --min-confidence <0..1>
```

The host must preserve `shown`, `total`, `hidden`, `truncated`, `tokens_used`,
`resolution`, and `walk_incomplete` instead of reducing a response to its item
list. Their absence is not proof of complete coverage.

`--json` writes exactly one JSON line to stdout. An operational failure exits
nonzero and writes `{"error":"..."}` on stdout plus a diagnostic on stderr.
`status` exits successfully for a missing or incompatible store because its
structured fields are the compatibility result. Hosts must check readiness,
not process status alone.

The executable has no wall-clock timeout flag. A process host must impose a
killable deadline and bounded stdout/stderr capture. Kernel `--budget`,
`--depth`, `--limit`, and target-count ceilings bound result and traversal work;
they do not replace a process deadline. Configuration should expose the binary,
root, database path, budget, depth, timeout, and output-byte ceiling so an app
can replace or tune the module without source edits.

## HTML module

Render a self-contained offline graph page:

```text
devmap --json --db <db> html <root> --out <path> --level files --max-nodes <n>
```

Use `--level symbols` for symbol relationships. The JSON result reports
`output`, `bytes`, `level`, and payload `counts`; the page embeds its renderer
and makes no network request. Retain shown and total node/link counts in the
host UI so a cap cannot become a coverage claim.

## Served pages

`devmap mcp --http <ADDR>` (a bare port binds `127.0.0.1`) answers two
read-only `GET` paths besides its POST-only MCP endpoint:

| Path | Page |
| --- | --- |
| `/map_preview.html` | The repo map, rendered from the built `repo_map.json` |
| `/code_graph.html` | The file-level code graph, rendered from `code_graph.json` |

Both are the same pages `devmap map-html` and `devmap html` write, for the one
repository the server already resolves for MCP calls. The path is matched
exactly and no query parameter is read, so a request cannot choose a
repository. A repository without the built artifact gets a `404` that names
`devmap build --manifest`, never an empty page. Every other path and verb stays
`405` with `Allow: POST`.

The pages go through the transport's existing `Origin` and `Host` checks (any
site `Origin` is refused, and so is a loopback listener reached under a public
name), carry no CORS headers, and are served with a Content-Security-Policy that
forbids all network access and framing, plus `X-Frame-Options: DENY`,
`nosniff`, `no-store` and `no-referrer`. Because a `GET` needs no preflight,
those checks and headers are what keep another site from reading a page; do not
bind a routable address unless the repository map may be published there.

The Antigravity sidecar (`antigravity/sidecars/devmap/sidecar.json`) launches
`devmap mcp --http 127.0.0.1:9095` and points its aux pane at
`/map_preview.html`. A test pins the manifest's flags and path to the real CLI
and route.

`devmap integrate antigravity` installs that manifest in two forms:

| File | Written by | Command |
| --- | --- | --- |
| `<project>/.agents/sidecars/devmap/sidecar.json` | `--scope project`, `--scope all` | `devmap --root <project> mcp --http 127.0.0.1:9095` |
| `~/.gemini/antigravity/sidecars/devmap/sidecar.json` | `--scope user`, `--scope all` | `devmap mcp --http 127.0.0.1:9095` |

The project form names its repository by absolute path, so it serves that one
wherever Antigravity starts it. The user form names none and resolves the
repository from the directory it is started in.

`--scope user` writes the DevMap entry in `~/.gemini/config/mcp_config.json`, the
user sidecar, and the DevMap skills under `~/.gemini/antigravity/skills`. With
`--servers-only` it writes neither the sidecar nor the skills. A sidecar DevMap
did not generate is left alone and reported; `--force` saves it beside itself and
replaces it. A skill there that DevMap did not install, that was edited since,
or that is reached through a symlink is also left alone, with `--force` too: the
report names it under `kept_foreign` and in a note, `--check` fails, and the
other skills and the caller's servers are still installed. Move the file or the
symlink aside to install DevMap's copy. If an apply fails after its first write,
the error lists the files already written. Sidecars installed before the project
form named its repository read as out of date under `--check` until `integrate`
runs again.

## Content-bearing JSON keys

A host that gates what an agent may read (Manvi's read gate) needs to know which
strings in a `--json` answer are text copied out of a repository file. The
list is `devmap_query::model::CONTENT_BEARING_KEYS`:

| Key | Appears in | Value |
|---|---|---|
| `source` | `explore` definitions | The symbol's text. |
| `source_span` | `ask --evidence` units, `search` and `ask` hits | The symbol's text. |
| `source_indent` | the same hits | Whitespace the span lost on its first line. |
| `signature` | `skeleton` items | Declaration text. |
| `value` | `literals` sites | The constant as the file writes it. |
| `receiver` | `impact` `unresolved_namesakes.sites` | The expression an unresolved call was made on, as the file writes it (at most 64 characters, one line). |
| `was` | `preview` symbols | On-disk declaration text being diffed against (caller-supplied `now` is not on-disk content). |

Receiver text is published only under `receiver`. No prose field (`walk_incomplete`,
`coverage_gap`, `note`, `notes`) embeds it: the unresolved-call samples there name
the callee only. A site in a secret path keeps `receiver` as `""` and carries
`"withheld": "secret_path"`, like every other content key.

Every object carrying a key from `CONTENT_BEARING_KEYS` also carries a local
path key from `devmap_query::model::PATH_KEYS` (`file_path`, `path`,
`source_file`, `file`) on the same object, so a host read gate can attribute
and judge each item locally without traversing parent objects. `devmap --json
status` publishes both `content_bearing_keys` and `path_keys` as additive v1
fields so hosts stay synchronized across binary upgrades.

Every other string is metadata: names, paths, reasons, and provenance. Match on
the path, not the bare key name: `devmap_query::model::is_content_bearing_path`
is the one rule. An edge's `evidence.source` shares the name `source` and is
not content; it is `Resolver`, `Stored` or `Reconstructed`, where the edge
came from and never file text. And `impact`, `trace` and
`affected` carry no content-bearing key at all. A new field that carries file
text is added to the list in the same change; the contract test
`rust/devmap-cli/tests/content_bearing_keys_are_published.rs` walks real
`explore`, `impact`, `trace`, `affected`, `ask --evidence`, `search`,
`skeleton`, `literals` and `preview` output and fails when file text shows up
under any other key or without an attributable file path.

A file under a secret path is located but not read out. The content key stays
and its value is empty, and a sibling `"withheld": "secret_path"` says that
the emptiness is a withholding. An empty content value *without* `withheld`
is a genuinely empty span, or one whose file could not be read
(`source_unavailable_reason`). A host must treat `withheld` as "content
exists and was refused", never as an empty function. The key is absent on every
other file.

## Marker inventory coverage

The repository map keeps marker coverage separate from extraction and graph
coverage. `package_managers_computed` and `test_commands_computed` say whether
an inventory ran; also require `inventory_complete` before treating either
list as complete within the documented marker policy.

`inventory_source` names `git` or `filesystem`. Git lists tracked and unignored
paths at any depth, bounded by the existing 30-second/64-MiB subprocess limits,
then examines at most 50,000 eligible paths with a cooperative five-second
metadata deadline. `inventory_files_total` is the pre-cap eligible path count;
`inventory_entries_examined` counts paths actually examined. Non-Git fallback
has an eight-level depth ceiling, 20,000 opened/pending directories, 200,000
entries and the same cooperative deadline; its total is unknown (`null`).
Neither cooperative deadline can interrupt an OS filesystem call in progress.

Both apply the existing marker exclusions: dot-directories, dependency/build
output directories, and root-only output names. An excluded tree is outside
this inventory's scope. `inventory_walk_truncated` reports a bound hit.
`inventory_unreadable` holds at most 64 observed failures and
`inventory_unreadable_count` retains their count. Unreadable directories,
malformed JSON, and unreadable manifest bytes cannot claim completeness.
`inventory_refused_oversize` names manifests beyond the 256-KiB read limit.
No marker completeness verdict certifies arbitrary language semantics or an
atomic snapshot of a concurrently changing filesystem.
