//! The `devmap` argument surface: global flags, the subcommand enum, and the
//! limits every subcommand's arguments are validated against before it runs.

use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand, ValueEnum};
use devmap_query::freshness::InventoryLimits;
use devmap_query::StampedFreshness;
// The token-budget and traversal-depth ceilings are `devmap_query`'s — the
// engine applies them — and both transports import them, so a bound that
// holds over the socket also holds over argv without a second spelling.
use devmap_query::{MAX_TOKEN_BUDGET, MAX_TRAVERSAL_DEPTH};

use crate::commands;

/// `Some(value)` for a non-blank flag, `None` otherwise.
///
/// A flag passed as the empty string is a caller whose own computation failed,
/// not a caller reporting an empty digest. Treating the two the same would
/// stamp `""` into the artifact as if it were an answer.
fn non_empty(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// `devmap 0.1.0 (store schema 13, code graph schema 2)` — package identity
/// plus both compatibility numbers, each said to be the one it is.
///
/// K3: every build of this workspace reports `devmap 0.1.0`, so the package
/// version alone cannot tell a caller whether the binary in hand can open the
/// store in hand. The schema number is the part that answers that, and the only
/// other way to read it is to open a store — which is exactly what a caller
/// checking compatibility has not yet established it may do.
///
/// There are *two* numbers called "schema" in this system and they are not
/// related: `devmap_store::CURRENT_SCHEMA_VERSION` is the SQLite
/// `user_version` that decides whether this binary can open a store, and
/// `CODE_GRAPH_SCHEMA_VERSION` is the `schema_version` field of the
/// `code_graph.json` this binary writes, which decides whether a Python
/// consumer can read the artifact. An unqualified "schema 13" beside an
/// artifact declaring `"schema_version": 2` reads as a contradiction, and the
/// only way to tell which was meant was to know the codebase.
///
/// A third, `devmap_extract::cache::EXTRACTION_SCHEMA_VERSION`, versions the
/// per-file extraction rows: a bump makes every cached extraction stale. It is
/// printed as `extract schema N` because a reader that only has the binary on
/// `PATH` cannot otherwise tell which extractor it carries; GitPulse's schema
/// parity check (`check-vendor-schema.mjs`) reads exactly that phrase and
/// reports a build without it as unverifiable.
///
/// `stack lease format N` follows the extraction schema: it is
/// `devmap_query::STACK_FORMAT_VERSION`, the on-disk format of a stacked
/// worktree's lease, and a reader that only has the binary cannot otherwise
/// tell which lease format it reads or writes. GitPulse's parity check reads
/// `/stack lease format (\d+)/` and reports a build without it as
/// unverifiable.
///
/// `resolution reuse epoch N` follows the lease format so a parity check
/// can verify an installed binary's resolver epoch; every reader of this line
/// matches a labelled, standalone number (or the first `schema`), so the new
/// item sits before `build` without moving any of them.
///
/// The store number stays first. Readers that split this line on the first
/// `"schema"` and take the first integer after it (GitPulse's
/// `scrape_schema` does) need the store schema to remain the first one named,
/// or they silently start reporting the artifact version as the store's.
///
/// Built once into a process-lifetime `OnceLock` rather than formatted per
/// call: clap's `version` takes a `&'static str`, and the schema number is only
/// known at runtime because it lives in another crate's constant.
pub(crate) fn version_line() -> &'static str {
    static LINE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    LINE.get_or_init(|| {
        format!(
            "{} (store schema {}, code graph schema {}, extract schema {}, stack lease format {}, resolution reuse epoch {}, build {})",
            env!("CARGO_PKG_VERSION"),
            devmap_store::CURRENT_SCHEMA_VERSION,
            devmap_query::CODE_GRAPH_SCHEMA_VERSION,
            devmap_extract::cache::EXTRACTION_SCHEMA_VERSION,
            devmap_query::STACK_FORMAT_VERSION,
            devmap_resolve::resolver::RESOLUTION_REUSE_EPOCH,
            env!("DEVMAP_BUILD_ID")
        )
    })
    .as_str()
}

#[derive(Parser)]
#[command(
    name = "devmap",
    author,
    version = version_line(),
    about = "DevCouncil code-intelligence system (Rust kernel)"
)]
pub(crate) struct Cli {
    /// Store this kernel reads and writes.
    ///
    /// `devmap.sqlite`, not `index.sqlite`. The latter is the *Python* engine's
    /// store — `user_version = 2`, a schema this binary has no migration for —
    /// so an un-flagged invocation must never aim at it.
    ///
    /// Unset, it is resolved by [`Cli::db`] rather than fixed to a literal:
    /// which state directory a repository uses is a property of the repository,
    /// not of this binary. See `devmap_extract::paths`.
    ///
    /// `global`, so it is accepted on either side of the subcommand. A flag that
    /// parses as `devmap --db X status` and fails as `devmap status --db X` is a
    /// papercut every caller hits once, and the generated agent guide hit it in
    /// writing: it told agents to run `devmap dead --json`, which did not parse.
    /// Anchored at parse, the same way `--root` is. A relative store then names
    /// one absolute file for every command and for every tool that command
    /// starts in another directory. An absolute path is only cleaned of `.`
    /// and `..`; symlinks stay as spelled.
    #[arg(short, long, global = true, value_parser = root_parser())]
    pub(crate) db: Option<PathBuf>,

    /// The repository this invocation is about, when the working directory is
    /// not it.
    ///
    /// Resolves the store the same way every other command does — through
    /// `devmap_extract::paths` against this root — rather than naming a store
    /// path. That is the difference a host hook needs: a hook runs in the
    /// agent's current directory, which after a `cd` or a worktree entry is not
    /// the repository the index belongs to, and baking
    /// `--db ${CLAUDE_PROJECT_DIR}/.devcouncil/codeintel/devmap.sqlite` into a
    /// hook fixes the state layout at the moment the hook was written. Which
    /// state directory a repository uses is a property of the repository.
    ///
    /// `--db` still wins where both are given: it names a store outright.
    #[arg(long, global = true, value_parser = root_parser())]
    pub(crate) root: Option<PathBuf>,

    /// Machine-readable output. Global; see `--db`.
    #[arg(long, global = true, default_value_t = false)]
    pub(crate) json: bool,

    /// Maximum byte size of a `--json` response on stdout. Arrays are trimmed
    /// with `result_truncation` metadata when a payload exceeds this ceiling.
    #[arg(long, global = true, default_value_t = devmap_wire_budget::DEFAULT_CLI_JSON_BYTES)]
    pub(crate) max_json_bytes: usize,

    /// Command progress policy. Auto animates work on interactive stderr;
    /// always also emits plain progress in logs. JSON stdout stays clean.
    #[arg(long, value_enum, global = true, default_value_t = ProgressMode::Auto)]
    pub(crate) progress: ProgressMode,

    /// Include build phase timings, reclaim details and resolution breakdowns,
    /// and print the full walk_incomplete detail instead of its one-line form.
    #[arg(long, short, global = true)]
    pub(crate) verbose: bool,

    /// Skip the bounded CLI source-freshness walk on read queries (also
    /// disabled by `DEVMAP_NO_CLI_FRESHNESS=1` or `true`).
    #[arg(long, global = true, default_value_t = false)]
    pub(crate) no_freshness_walk: bool,

    /// Bypass the resident `devmap serve` daemon socket and read the store
    /// directly in this process (also disabled by `DEVMAP_NO_DAEMON=1` or `true`).
    #[arg(long, global = true, default_value_t = false)]
    pub(crate) no_daemon: bool,

    #[command(subcommand)]
    pub(crate) command: Commands,
}

pub(crate) const NO_CLI_FRESHNESS_ENV: &str = "DEVMAP_NO_CLI_FRESHNESS";
pub(crate) const CLI_FRESHNESS_BUDGET_MS_ENV: &str = "DEVMAP_CLI_FRESHNESS_BUDGET_MS";
pub(crate) const NO_DAEMON_ENV: &str = "DEVMAP_NO_DAEMON";
pub(crate) const AUTOSPAWN_ENV: &str = "DEVMAP_AUTOSPAWN";

fn env_flag_enabled(name: &str) -> bool {
    std::env::var(name).ok().is_some_and(|raw| {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

impl Cli {
    /// Declarative wire-budget descriptor for this CLI invocation, owned by
    /// `Commands` so `result_truncation.retry_guidance` cites real CLI flags.
    ///
    /// Intentionally exhaustive across [`Commands`],
    /// [`commands::federate::FederateAction`], and
    /// [`commands::workspace::WorkspaceAction`] with no catch-all arm: adding a
    /// new subcommand fails compilation until its narrowing flags are declared
    /// here.
    pub(crate) fn command_budget_spec(&self) -> devmap_wire_budget::ToolBudgetSpec {
        const fn spec(
            name: &'static str,
            narrowing_params: &'static [&'static str],
        ) -> devmap_wire_budget::ToolBudgetSpec {
            devmap_wire_budget::ToolBudgetSpec {
                name,
                narrowing_params,
                note: None,
            }
        }

        match &self.command {
            Commands::Status(_) => spec("status", &["--summary", "--max-json-bytes"]),
            Commands::Routes(_) => spec("routes", &["--filter", "--max-json-bytes"]),
            Commands::ApiImpact(_) => spec("api-impact", &["--max-json-bytes"]),
            Commands::Workspace(args) => match &args.action {
                commands::workspace::WorkspaceAction::Add { .. } => {
                    spec("workspace add", &["--max-json-bytes"])
                }
                commands::workspace::WorkspaceAction::Remove { .. } => {
                    spec("workspace remove", &["--max-json-bytes"])
                }
                commands::workspace::WorkspaceAction::List { .. } => {
                    spec("workspace list", &["--max-json-bytes"])
                }
                commands::workspace::WorkspaceAction::Sync { .. } => {
                    spec("workspace sync", &["--max-json-bytes"])
                }
                commands::workspace::WorkspaceAction::Search { .. } => {
                    spec("workspace search", &["--budget", "--max-json-bytes"])
                }
                commands::workspace::WorkspaceAction::Links { .. } => {
                    spec("workspace links", &["--max-json-bytes"])
                }
            },
            Commands::Federate(args) => match &args.action {
                commands::federate::FederateAction::Status { .. } => {
                    spec("federate status", &["--max-json-bytes"])
                }
                commands::federate::FederateAction::Impact { .. } => spec(
                    "federate impact",
                    &["--limit", "--source-repo", "--max-json-bytes"],
                ),
                commands::federate::FederateAction::Clones { .. } => spec(
                    "federate clones",
                    &[
                        "--limit",
                        "--min-nodes",
                        "--kind",
                        "--cross-repo-only",
                        "--max-json-bytes",
                    ],
                ),
                commands::federate::FederateAction::Dead { .. } => spec(
                    "federate dead",
                    &["--limit", "--source-repo", "--max-json-bytes"],
                ),
            },
            Commands::Blast(_) => spec(
                "blast",
                &["--budget", "--cursor", "--depth", "--max-json-bytes"],
            ),
            Commands::Suspects(_) => spec("suspects", &["--depth", "--max-json-bytes"]),
            Commands::Search(_) => spec(
                "search",
                &[
                    "--budget",
                    "--path",
                    "--language",
                    "--kind",
                    "--max-json-bytes",
                ],
            ),
            Commands::Explore(_) => spec(
                "explore",
                &[
                    "--budget",
                    "--limit",
                    "--depth",
                    "--path",
                    "--language",
                    "--kind",
                    "--cursor",
                    "--max-json-bytes",
                ],
            ),
            Commands::Cypher(_) => spec("cypher", &["--limit", "--max-json-bytes"]),
            Commands::Impact(_) => spec(
                "impact",
                &[
                    "--budget",
                    "--depth",
                    "--min-rung",
                    "--no-tests",
                    "--cursor",
                    "--max-json-bytes",
                ],
            ),
            Commands::Deps(_) => spec("dependencies", &["--budget", "--max-json-bytes"]),
            Commands::Trace(_) => spec("trace", &["--budget", "--depth", "--max-json-bytes"]),
            Commands::Neighbors(_) => spec(
                "neighbors",
                &[
                    "--budget",
                    "--depth",
                    "--min-confidence",
                    "--max-json-bytes",
                ],
            ),
            Commands::Dead(_) => spec(
                "dead",
                &[
                    "--budget",
                    "--path",
                    "--language",
                    "--kind",
                    "--min-confidence",
                    "--max-json-bytes",
                ],
            ),
            Commands::Clones(_) => spec(
                "clones",
                &[
                    "--budget",
                    "--kind",
                    "--min-nodes",
                    "--path",
                    "--max-json-bytes",
                ],
            ),
            Commands::Preview(_) => spec(
                "preview",
                &["--budget", "--min-confidence", "--max-json-bytes"],
            ),
            Commands::PrgateBundle(_) => spec(
                "prgate-bundle",
                &[
                    "--depth",
                    "--diagnostics-budget",
                    "--access-max-seeds",
                    "--max-json-bytes",
                ],
            ),
            Commands::Access(_) => spec(
                "access",
                &["--depth", "--budget", "--limit", "--max-json-bytes"],
            ),
            Commands::Writers(_) => spec(
                "writers",
                &["--depth", "--budget", "--limit", "--max-json-bytes"],
            ),
            Commands::Literals(_) => spec("literals", &["--budget", "--exact", "--max-json-bytes"]),
            Commands::DocDrift(_) => {
                spec("doc-drift", &["--budget", "--exclude", "--max-json-bytes"])
            }
            Commands::Affected(_) => spec(
                "affected-tests",
                &[
                    "--budget",
                    "--depth",
                    "--min-confidence",
                    "--cursor",
                    "--max-json-bytes",
                ],
            ),
            Commands::Ask(_) => spec(
                "ask",
                &[
                    "--budget",
                    "--path",
                    "--language",
                    "--min-confidence",
                    "--max-json-bytes",
                ],
            ),
            Commands::AskEvidence(_) => spec(
                "ask-evidence",
                &[
                    "--budget",
                    "--path",
                    "--language",
                    "--min-confidence",
                    "--max-json-bytes",
                ],
            ),
            Commands::Skeleton(_) => spec("skeleton", &["--budget", "--max-json-bytes"]),
            Commands::RepoMap(_) => spec(
                "repo-map",
                &[
                    "--budget",
                    "--focus-path",
                    "--language",
                    "--min-confidence",
                    "--max-json-bytes",
                ],
            ),
            Commands::ArchCheck(_) => spec(
                "arch-check",
                &["--limit", "--min-confidence", "--max-json-bytes"],
            ),
            Commands::Architecture(_) => spec(
                "architecture",
                &[
                    "--budget",
                    "--subsystem",
                    "--layer",
                    "--depth",
                    "--max-json-bytes",
                ],
            ),
            Commands::Bloat(_) => spec(
                "bloat",
                &[
                    "--budget",
                    "--min-nodes",
                    "--min-bytes",
                    "--path",
                    "--max-json-bytes",
                ],
            ),
            Commands::BreakingCheck(_) => spec(
                "breaking-check",
                &[
                    "--max-depth",
                    "--min-confidence",
                    "--no-routes",
                    "--max-json-bytes",
                ],
            ),
            Commands::Diagnostics(_) => spec(
                "diagnostics",
                &["--budget", "--path", "--no-churn", "--max-json-bytes"],
            ),
            Commands::DiffCheck(_) => spec(
                "diff-check",
                &[
                    "--min-confidence",
                    "--max-files",
                    "--max-file-bytes",
                    "--max-json-bytes",
                ],
            ),
            Commands::DiffFingerprint(_) => spec(
                "diff-fingerprint",
                &[
                    "--base",
                    "--head",
                    "--working-tree",
                    "--extra-file",
                    "--max-json-bytes",
                ],
            ),
            Commands::Intel(_) => spec(
                "intel",
                &["--budget", "--kind", "--path", "--max-json-bytes"],
            ),
            Commands::SlicePr(_) => spec(
                "slice-pr",
                &["--budget", "--depth", "--max-hunks", "--max-json-bytes"],
            ),
            Commands::Savings(_) => spec("savings", &["--budget", "--max-json-bytes"]),
            Commands::History(_) => spec("history", &["--last", "--max-json-bytes"]),
            Commands::Snapshots(_) => spec("snapshots", &["--budget", "--max-json-bytes"]),
            Commands::Ast(_) => spec(
                "ast",
                &["--limit", "--kind", "--language", "--max-json-bytes"],
            ),
            Commands::Signatures(_) => spec("signatures", &["--path", "--rev", "--max-json-bytes"]),
            Commands::ShapeCheck(_) => spec(
                "shape-check",
                &[
                    "--filter",
                    "--max-files",
                    "--max-file-bytes",
                    "--max-json-bytes",
                ],
            ),
            Commands::LeanTcb(_) => spec("lean-tcb", &["--max-files", "--max-json-bytes"]),
            Commands::Logs(_) => spec("logs", &["--tail", "--max-json-bytes"]),
            Commands::Build(_) => spec("build", &["--max-json-bytes"]),
            Commands::Cache(_) => spec("cache", &["--max-json-bytes"]),
            Commands::Seed(_) => spec("seed", &["--max-json-bytes"]),
            Commands::Manifest(_) => spec("manifest", &["--max-json-bytes"]),
            Commands::MapHtml(_) => spec("map-html", &["--max-json-bytes"]),
            Commands::Freshness(_) => spec("freshness", &["--max-json-bytes"]),
            Commands::Doctor(_) => spec("doctor", &["--max-json-bytes"]),
            Commands::SessionReport(_) => spec("session-report", &["--max-json-bytes"]),
            Commands::GapRecord(_) => spec("gap-record", &["--max-json-bytes"]),
            Commands::Paths(_) => spec("paths", &["--max-json-bytes"]),
            Commands::Repair(_) => spec("repair", &["--max-json-bytes"]),
            Commands::Serve(_) => spec("serve", &["--max-json-bytes"]),
            Commands::Mcp(_) => spec("mcp", &["--max-json-bytes"]),
            Commands::Pdg(_) => spec("pdg", &["--max-json-bytes"]),
            Commands::Export(_) => spec("export", &["--max-json-bytes"]),
            Commands::Html(_) => spec("html", &["--max-json-bytes"]),
            Commands::Hook(_) => spec("hook", &["--max-json-bytes"]),
            Commands::Claude(_) => spec("claude", &["--max-json-bytes"]),
            Commands::Agents(_) => spec("agents", &["--max-json-bytes"]),
            Commands::Skills(_) => spec("skills", &["--max-json-bytes"]),
            Commands::Integrate(_) => spec("integrate", &["--max-json-bytes"]),
            Commands::Version(_) => spec("version", &["--max-json-bytes"]),
            Commands::SemanticConflicts(_) => {
                spec("semantic-conflicts", &["--limit", "--max-json-bytes"])
            }
            Commands::MergeQueuePlan(_) => spec(
                "merge-queue-plan",
                &["--limit", "--max-targets", "--max-json-bytes"],
            ),
            Commands::MergeQueueTrain(_) => spec(
                "merge-queue-train",
                &["--max-speculative-batches", "--pfd", "--max-json-bytes"],
            ),
        }
    }
}

impl Cli {
    /// Whether the bounded CLI lazy freshness walk was opted out via
    /// `--no-freshness-walk` or `DEVMAP_NO_CLI_FRESHNESS`.
    pub(crate) fn freshness_walk_disabled(&self) -> bool {
        self.no_freshness_walk || env_flag_enabled(NO_CLI_FRESHNESS_ENV)
    }

    /// Whether routing read commands through a resident `devmap serve` daemon
    /// was opted out via `--no-daemon` or `DEVMAP_NO_DAEMON`.
    pub(crate) fn daemon_disabled(&self) -> bool {
        self.no_daemon || env_flag_enabled(NO_DAEMON_ENV)
    }

    /// Whether optional background auto-start of `devmap serve` on a CLI
    /// socket miss was enabled via `DEVMAP_AUTOSPAWN=1|true|yes|on`.
    pub(crate) fn daemon_autospawn_enabled(&self) -> bool {
        !self.daemon_disabled() && env_flag_enabled(AUTOSPAWN_ENV)
    }

    pub(crate) fn cli_freshness_walk_budget(&self) -> std::time::Duration {
        std::env::var(CLI_FRESHNESS_BUDGET_MS_ENV)
            .ok()
            .and_then(|raw| raw.trim().parse::<u64>().ok())
            .map(std::time::Duration::from_millis)
            .unwrap_or(devmap_store::db::CLI_SOURCE_FRESHNESS_WALK_BUDGET)
    }
    /// The tree this invocation is about.
    ///
    /// Only the subcommands that actually name a repository root contribute
    /// one. `claude validate <path>` is deliberately absent: its argument is a
    /// *file* to check, and treating it as a root would resolve the store
    /// relative to a hooks manifest.
    pub(crate) fn root_hint(&self) -> PathBuf {
        // An explicit `--root` is the caller stating which repository this is
        // about, and it outranks every per-subcommand inference below.
        if let Some(root) = &self.root {
            return root.clone();
        }
        match &self.command {
            Commands::Build(commands::build::Args { path, .. })
            | Commands::Seed(commands::seed::Args { path, .. })
            | Commands::Manifest(commands::manifest::Args { path, .. })
            | Commands::MapHtml(commands::map_html::Args { path, .. })
            | Commands::Freshness(commands::freshness::Args { path, .. })
            | Commands::Html(commands::html::Args { path, .. })
            | Commands::Export(commands::export::Args { path, .. })
            | Commands::Routes(commands::routes::Args { path, .. })
            | Commands::ShapeCheck(commands::shape_check::Args { path, .. })
            | Commands::ApiImpact(commands::api_impact::Args { path, .. })
            | Commands::BreakingCheck(commands::breaking_check::Args { path, .. })
            | Commands::Paths(commands::paths::Args { path }) => path.clone(),
            // The positional is optional here so `run` can tell a spelled path
            // from the default and refuse one that names another repository
            // than `--root`.
            Commands::Serve(commands::serve::Args { path, .. }) => {
                path.clone().unwrap_or_else(default_root_hint)
            }
            // Hook templates retain project-relative paths for the host that
            // will execute them; they are not a query against this checkout.
            Commands::Claude(_) | Commands::Hook(_) => PathBuf::from("."),
            Commands::Skills(commands::skills::Args { action }) => match action {
                commands::skills::SkillsAction::Install { project_root, .. } => {
                    project_root.clone()
                }
            },
            Commands::Integrate(commands::integrate::Args { project_root, .. }) => {
                project_root.clone()
            }
            Commands::Agents(commands::agents::Args { action }) => match action {
                commands::agents::AgentsAction::Install { project_root, .. } => {
                    project_root.clone()
                }
            },
            _ => default_root_hint(),
        }
    }

    /// The store this invocation reads and writes.
    ///
    /// An explicit `--db` was anchored when the flag was parsed. An absolute
    /// path the caller passed, which is what the Python seam passes, stays
    /// that path apart from a lexical clean. When the flag is omitted the
    /// store is resolved against [`Self::root_hint`] and keeps that root's
    /// spelling, which is what makes `devmap build /other/repo` index into
    /// *that* repository instead of creating a state directory under whatever
    /// the shell's working directory happened to be.
    pub(crate) fn db(&self) -> PathBuf {
        match &self.db {
            Some(explicit) => explicit.clone(),
            None => devmap_extract::paths::store_path(self.root_hint()),
        }
    }
}

/// Parses a repository-root argument into the one absolute form every later
/// path is derived from.
///
/// A relative root used to travel as spelled: the state directory derived from
/// it (`tmp/rel/.devmap/...`) was already cwd-relative, and the manifest writer
/// then joined that onto the store's absolute repo root again, so
/// `devmap build --manifest tmp/rel` wrote `tmp/rel/tmp/rel/.devmap/`. Anchoring
/// it to the working directory once, at the boundary, leaves nothing downstream
/// to join twice. Symlinks are deliberately not resolved (`/tmp` and `/var` are
/// links on macOS, and callers compare against the path they spelled); an
/// absolute root is returned untouched, and a missing one stays missing so
/// `validate_root` reports it.
pub(crate) fn root_parser() -> impl clap::builder::TypedValueParser<Value = PathBuf> {
    use clap::builder::TypedValueParser as _;
    clap::builder::OsStringValueParser::new().map(|raw| {
        let path = PathBuf::from(raw);
        let anchored = if path.is_absolute() {
            path
        } else {
            match std::path::absolute(&path) {
                Ok(absolute) => absolute,
                Err(_) => return path,
            }
        };
        lexically_clean(&anchored)
    })
}

/// Drops `.` and folds `..` into the component before it, without touching the
/// filesystem, so `x/../x` and `x` yield one `db_path`. A `..` at the root stays
/// at the root, as the OS resolves it.
fn lexically_clean(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => out.push(".."),
            },
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Omitted roots agree with rootless queries. An explicit `.` still scopes a
/// build to the current directory; no other worktree's store is inherited.
pub(crate) fn default_root_hint() -> PathBuf {
    devmap_extract::git_worktree_root(Path::new(".")).unwrap_or_else(|| PathBuf::from("."))
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum ProgressMode {
    Auto,
    Always,
    Never,
}

/// Caller-computed freshness digests to stamp into both artifacts.
///
/// The kernel computes these itself now (see `devmap_query::freshness`), so
/// these flags are no longer how the values normally arrive. They stay because a
/// caller with its own inventory rules — a monorepo tool that indexes a subtree,
/// a test that wants a fixed stamp — is entitled to say what the digests are,
/// and because a value supplied here is used verbatim rather than recomputed.
///
/// Supplying *any* of the three switches the whole set to caller-supplied: a run
/// that mixed one caller digest with two of its own would stamp an identity no
/// single snapshot of the tree ever had.
#[derive(Debug, Clone, Default, clap::Args)]
pub(crate) struct StampFlags {
    /// Caller-computed `generated_head` (`git rev-parse HEAD`).
    #[arg(long)]
    generated_head: Option<String>,
    /// Caller-computed `indexed_hash` (SHA-1 over the git file list).
    #[arg(long)]
    indexed_hash: Option<String>,
    /// Caller-computed `content_fingerprint` (scheme-prefixed SHA-1 over file bytes).
    #[arg(long)]
    content_fingerprint: Option<String>,
}

impl StampFlags {
    pub(crate) fn supplied(&self) -> Option<StampedFreshness> {
        let stamped = StampedFreshness {
            generated_head: non_empty(&self.generated_head),
            indexed_hash: non_empty(&self.indexed_hash),
            content_fingerprint: non_empty(&self.content_fingerprint),
        };
        let any = stamped.generated_head.is_some()
            || stamped.indexed_hash.is_some()
            || stamped.content_fingerprint.is_some();
        any.then_some(stamped)
    }
}

/// The two inventory rules `RepoMapper._inventory_limits` reads out of
/// `.devcouncil/config.yaml`.
///
/// Passed in rather than parsed here: they live in a YAML document holding the
/// whole project configuration, and a second reader for two scalars would
/// disagree with the real one in ways that surface as a silently different file
/// set — which is a *wrong digest*, not a missing one. The defaults match the
/// defaults `_inventory_limits` falls back to.
#[derive(Debug, Clone, Copy, clap::Args)]
pub(crate) struct InventoryFlags {
    /// Fingerprint tracked files only (`indexing.include_untracked: false`).
    #[arg(long)]
    no_untracked: bool,
    /// Inventory ceiling (`indexing.max_indexed_files`).
    #[arg(long, default_value_t = DEFAULT_MAX_INDEXED_FILES)]
    max_indexed_files: usize,
}

const DEFAULT_MAX_INDEXED_FILES: usize = 50_000;

impl Default for InventoryFlags {
    /// The flags as clap fills them when none is given.
    fn default() -> Self {
        Self {
            no_untracked: false,
            max_indexed_files: DEFAULT_MAX_INDEXED_FILES,
        }
    }
}

impl From<InventoryFlags> for InventoryLimits {
    fn from(flags: InventoryFlags) -> Self {
        Self {
            include_untracked: !flags.no_untracked,
            max_indexed_files: flags.max_indexed_files,
        }
    }
}

/// The resolution budgets `devmap build` runs under.
///
/// The defaults are `devmap_resolve::ResolutionLimits::default()`; naming one
/// here is how a tree that legitimately needs more room asks for it. Exceeding
/// a budget degrades the affected candidate lists and records a
/// `coverage_gaps.resolution_budget` row saying what was capped, unless
/// `--refuse-on-resolve-limit` asks for the old refusal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::Args)]
pub(crate) struct ResolveLimitFlags {
    /// Most candidate-table entries resolution may visit looking up bare names.
    #[arg(long, value_name = "N")]
    resolve_candidate_visits: Option<u64>,
    /// Most bytes of candidate lists resolution may retain.
    #[arg(long, value_name = "BYTES")]
    resolve_retained_candidate_bytes: Option<u64>,
    /// Most bytes of ambiguity evidence, charged once per distinct candidate
    /// list however many call sites share it.
    #[arg(long, value_name = "BYTES")]
    resolve_ambiguity_evidence_bytes: Option<u64>,
    /// Candidates a capped ambiguous list keeps when a budget cuts it short.
    #[arg(long, value_name = "N")]
    resolve_degraded_candidates: Option<usize>,
    /// Refuse the whole build when a resolution budget is exceeded, instead of
    /// degrading the affected lists and recording a coverage gap.
    #[arg(long)]
    refuse_on_resolve_limit: bool,
}

impl From<ResolveLimitFlags> for devmap_resolve::ResolutionLimits {
    fn from(flags: ResolveLimitFlags) -> Self {
        let default = Self::default();
        Self {
            candidate_visits: flags
                .resolve_candidate_visits
                .unwrap_or(default.candidate_visits),
            retained_candidate_bytes: flags
                .resolve_retained_candidate_bytes
                .unwrap_or(default.retained_candidate_bytes),
            ambiguity_evidence_bytes: flags
                .resolve_ambiguity_evidence_bytes
                .unwrap_or(default.ambiguity_evidence_bytes),
            degraded_candidates: flags
                .resolve_degraded_candidates
                .unwrap_or(default.degraded_candidates),
            on_exceed: if flags.refuse_on_resolve_limit {
                devmap_resolve::LimitPolicy::Refuse
            } else {
                devmap_resolve::LimitPolicy::Degrade
            },
        }
    }
}

#[derive(Subcommand)]
pub(crate) enum Commands {
    /// Cold or incremental build of the code-intelligence graph
    Build(commands::build::Args),
    /// Pack, unpack, inspect, push, or pull remote devmap store/CSR caches
    Cache(commands::cache::Args),
    /// Seed or stack a linked worktree's index from a registered checkout
    Seed(commands::seed::Args),
    /// Find symbols by name (FTS5 prefix or `--semantic` TF-IDF).
    Search(commands::search::Args),
    /// Plain-language find over names, docstrings, and the call graph.
    ///
    /// Seeds with TF-IDF over symbol names plus docstrings when present, then
    /// re-ranks with personalized PageRank over stored call edges. Distinct
    /// from `--semantic` search, which ranks names only.
    Ask(commands::ask::Args),
    /// Alias for `ask --evidence` matching MCP `devmap_ask_evidence`.
    #[command(name = "ask-evidence")]
    AskEvidence(commands::ask::Args),
    /// Outbound dependencies of a file or symbol.
    #[command(alias = "dependencies")]
    Deps(commands::deps::Args),
    /// Inbound callers and blast radius of a file or symbol.
    Impact(commands::impact::Args),
    /// Callers and callees for several targets in one invocation.
    ///
    /// Exists because the composed views above it were paying a process spawn
    /// per direction per target: a five-definition `graph_query` cost eleven
    /// `devmap` invocations, and the spawn — not the query — was the wall
    /// clock. More than `MAX_NEIGHBOR_TARGETS` targets is refused rather than
    /// trimmed, so a short answer is never mistaken for a complete one.
    Neighbors(commands::neighbors::Args),
    /// Call graph reachable from a symbol, or a path between two symbols.
    Trace(commands::trace::Args),
    /// Dead-symbol candidates with per-row confidence — not one flat delete list.
    ///
    /// High confidence (above the degraded ceiling) means no inbound evidence
    /// after the call walk; `only_ambiguous_callers` and unresolved-namesake
    /// rows sit at 0.4 (unconfirmed). Sites classified `NoNamesake` are
    /// explained gaps in the unresolved ledger, not dead findings — they do
    /// not appear here. Read `walk_incomplete` before treating an empty or
    /// short list as complete coverage.
    #[command(alias = "dead-symbols")]
    Dead(commands::dead::Args),
    /// Definitions in one file as signature plus span — never the body.
    ///
    /// When a signature was not extracted the span is still returned and the
    /// row says so. An empty file and a path the index does not contain are
    /// different envelopes (`presence`), so "nothing here" is never confused
    /// with "not examined".
    Skeleton(commands::skeleton::Args),
    /// Extract stateless comment-immune AST declaration and exact body signatures for files.
    Signatures(commands::signatures::Args),
    /// Token-budgeted, PageRank-ranked whole-repository symbol map.
    RepoMap(commands::repo_map::Args),
    /// Which commits since `--since` could have caused a symptom.
    ///
    /// Runs the graph first and git second: the symptom names a symbol, the
    /// code graph names everything that symbol transitively *depends on*, and
    /// only the byte spans of those symbols are blamed. A file's other lines
    /// cannot have caused this failure, so blaming them is noise — which is
    /// what a blame-first tool spends most of its output on.
    ///
    /// The direction is deliberate: a symptom is caused by its own body or by
    /// something it calls. Its callers sit downstream of the failure.
    ///
    /// The answer distinguishes "nothing in the window touched the cone" from
    /// "something could not be examined": an empty list with `complete: true`
    /// is a finding, an empty list with `complete: false` is not.
    Suspects(commands::suspects::Args),
    /// What a change affects: the symbols, files, modules and tests downstream
    /// of the lines it touched.
    ///
    /// The mirror of `suspects`. That command runs from a symptom back to the
    /// commits that could have caused it, walking outbound call edges. This
    /// runs from a change forward to what depends on it, walking **inbound**
    /// ones — a change breaks what calls it, never what it calls.
    ///
    /// The post-image is always the revision the index was built at, because
    /// that is the only content the graph's byte offsets describe. A diff
    /// against any other revision would pair spans from one revision with
    /// lines from another, which the join refuses rather than clamping past.
    ///
    /// Changed lines that land in no symbol — imports, top-level constants,
    /// attributes, macro invocations — are reported as unattributed rather
    /// than dropped, and make the report incomplete. A change to a module's
    /// central constant must never read as a change that affects nothing.
    ///
    /// For an *uncommitted* buffer, use `preview`: it diffs candidate content
    /// against the index and reports what a removal or re-declaration would
    /// break. This command needs a committed post-image so the basis is a real
    /// blob rather than a worktree read that nothing can be compared against.
    Blast(commands::blast::Args),
    /// Range-level breaking-change check over `<since>..HEAD` in one store session.
    DiffCheck(commands::diff_check::Args),
    /// Deterministic AST diff fingerprint over `<base>..<head>` (Type-1, Type-2, and MinHash sketch).
    #[command(name = "diff-fingerprint")]
    DiffFingerprint(commands::diff_fingerprint::Args),
    /// Budgeted pull-request context slice: diff hunks, touched symbol bodies,
    /// and distance-ranked callers and callees packed within a token cap.
    SlicePr(commands::slice_pr::Args),
    /// Definitions matching a query, with source, callers, callees and a
    /// layered blast radius — the whole neighbourhood in one invocation.
    ///
    /// Replaces the Python `CodeIntelQueryEngine.explore`, which loaded the
    /// entire graph into process memory to answer. The budget is divided across
    /// the four parts and the division is reported in `budget`, so a thin edge
    /// list is attributable to the allowance rather than mistaken for a symbol
    /// nothing calls.
    Explore(commands::explore::Args),
    /// Where a string constant is written.
    ///
    /// Matches the literal text, not a symbol name. By default the value
    /// contains the query anywhere (`sky-time` matches `--sky-time`,
    /// `session.` matches `session.spawn`); `--exact` requires equality. The
    /// comparison is case-sensitive.
    /// Each site names the file, line and enclosing symbol. A Rust
    /// module-level const's value is also reported at each use of that const.
    Literals(commands::literals::Args),
    /// Markdown references to code that is gone or has moved.
    ///
    /// Deterministic, no model. Resolves links, backticked paths
    /// (`src/lib.rs:12`) and symbol-shaped names in the Markdown files of the
    /// latest generation against the store and the working tree. Reports
    /// `missing_file`, `line_out_of_range`, `missing_anchor`, `symbol_moved`
    /// and `missing_symbol`. Ambiguous spans (plain words, ALL_CAPS, flags) are
    /// counted under `skipped`, never checked. PATHs are Markdown files or
    /// directory prefixes. An empty list is clean only when `walk_incomplete`
    /// is absent. Exit status is 0 even with findings.
    DocDrift(commands::doc_drift::Args),
    /// Detect subsystem-level dependency cycles, enforce declarative boundary
    /// rules (`.devcouncil/boundaries.toml`), and diff structural coupling
    /// across retained generations.
    ArchCheck(commands::arch_check::Args),
    /// Test files reachable through the inbound blast radius of some targets.
    ///
    /// Ranked nearest-first: a budget-trimmed list keeps the tests closest to
    /// the change. Targets that match nothing are named rather than dropped.
    #[command(alias = "affected-tests")]
    Affected(commands::affected::Args),
    /// Ask what an unsaved edit would do to the graph, without writing it.
    ///
    /// Reads the candidate content from `--content` (a file, or `-` for stdin)
    /// and diffs it against the indexed version of `--file`, reporting symbols
    /// added, removed and re-declared, plus the calls from other files that a
    /// removal or re-declaration would break.
    Preview(commands::preview::Args),
    /// Run all PR gate analyses (blast, diff-check, breaking-check, diagnostics,
    /// previews, shape-check, and batched access provenance) in one pinned store session.
    #[command(name = "prgate-bundle")]
    PrgateBundle(commands::prgate_bundle::Args),
    /// Read and write access provenance for a symbol, field, or file.
    Access(commands::access::Args),
    /// Writer set for a symbol, field, global, or file.
    Writers(commands::writers::Args),
    /// Manage the workspace registry and query across every repository in it.
    ///
    /// `devmap serve` indexes one root, which is the right unit for a build and
    /// the wrong one for a question: "who calls this" does not stop at a
    /// repository boundary when the caller is a sibling service.
    Workspace(commands::workspace::Args),
    /// Cross-repo org graph federation across a multi-repo workspace manifest
    Federate(commands::federate::Args),
    /// Report what the map cost against what reading files would have.
    ///
    /// Every figure is bytes divided by 4, which is an estimate and is labelled
    /// one. With `--query`, also reports one search's actual token spend beside
    /// the size of the files that search pointed into.
    Savings(commands::savings::Args),
    /// Report duplicated symbol bodies in the latest generation.
    ///
    /// `exact` groups are the same code modulo formatting and comments;
    /// `structural` groups are the same shape under renaming, and are limited
    /// to callables.
    Clones(commands::clones::Args),
    /// Query architectural layers, subsystem boundaries, entry points, and
    /// cross-subsystem edges from normalized store tables (merged with live
    /// worktree delta overlays).
    Architecture(commands::architecture::Args),

    /// Oversized symbols and god files measured from persisted symbol spans and `body_nodes`.
    Bloat(commands::bloat::Args),

    /// Structural graph intelligence: god nodes, circular imports, and churn hotspots.
    Intel(commands::intel::Args),
    /// Unified, diff-scoped structural diagnostics over a single index
    /// generation: dead symbols (with clusters and exclusions), unwired
    /// candidates, clones, and graph intelligence (`god_nodes`, `hotspots`,
    /// `circular_imports`).
    Diagnostics(commands::diagnostics::Args),
    /// Write the consumer artifacts: `repo_map.json` and its symbol-level
    /// companion `code_graph.json`.
    ///
    /// Both come from one invocation because that is how consumers get them
    /// from `dev map`: eleven modules under `src/devcouncil/` read the graph,
    /// and a second subcommand would let a repository sit with a fresh map
    /// beside a stale graph built from a different generation.
    Manifest(commands::manifest::Args),
    /// Render the repo map as one self-contained, offline HTML page.
    ///
    /// Reads the `repo_map.json` `manifest` writes — no store, so it answers
    /// for any checkout that has a map, and never blocks on an indexing run.
    ///
    /// Supersedes the Python renderer at `src/devcouncil/indexing/map_viz.py`,
    /// which coloured nodes by hashing the area name and dropped the file
    /// inventory before it could say anything about language or coverage.
    MapHtml(commands::map_html::Args),

    /// The three freshness digests for a working tree, and — with the
    /// `--expect-*` flags — whether a map stamped with given values is stale.
    ///
    /// This is `RepoMapper.map_is_stale`'s expensive half moved off Python: two
    /// `git ls-files` passes and a stat walk over the whole inventory, which
    /// cost ~150 ms per call in the interpreter and are asked on every
    /// `--if-stale`, every watch tick and every verify. It needs no store, so it
    /// answers for a repository that has never been indexed.
    ///
    /// The comparison is reported field by field: a caller is told *which* of
    /// head, inventory and content moved, not merely that something did.
    Freshness(commands::freshness::Args),
    /// Index health. With `--auto-rebuild`, SessionStart hooks rebuild when
    /// `rebuild_required` is set (payload-obsolete or schema-behind) instead of
    /// only reporting stale — bounded by the hook's own timeout.
    Status(commands::status::Args),
    /// Binary and store health for hosts that install or verify `devmap`.
    ///
    /// Emits the store schema on disk (if any), the schema this binary speaks,
    /// the code-graph artifact schema, how many tree-sitter grammars are linked
    /// into this build, the resolved store path, and every `devmap` found on
    /// `PATH` plus common host configs (with version), so binary skew is visible
    /// before a hook or MCP entry points at the wrong one.
    Doctor(commands::doctor::Args),
    /// Write a session insights report from the MCP query log.
    ///
    /// SessionEnd hooks share a short budget, so this only reads the live log
    /// and never builds an index. `--last` prints the previous report (for
    /// SessionStart context) and writes nothing.
    SessionReport(commands::session_report::Args),
    /// Record a DevMap gap — a question the index could not answer — in the
    /// ledger `session-report` reads.
    ///
    /// The agent guide has told every agent to write
    /// `.devcouncil/codeintel/sessions/gaps.jsonl` since it was written, and
    /// nothing could: the kernel named and read that file but never appended to
    /// it, and a harness that protects the state directory refuses the shell
    /// redirect an agent reaches for instead — correctly, since the store
    /// beside it is what every later answer comes from. This is the writer that
    /// was missing, so the instruction is one a tool carries out rather than one
    /// an agent works around.
    GapRecord(commands::gap_record::Args),
    /// Where this repository's state lives — the state directory, the store, the
    /// artifacts, the workspace registry — resolved exactly as every other
    /// command resolves them, and reported without opening anything.
    ///
    /// The Python seam's state-directory resolver asked `status` for `db_path`
    /// once per process; `status` opens the store to count nodes, so that cost
    /// 29 ms against a 168 MB store to answer a question the kernel settles
    /// before it opens anything, and could not be answered at all for a store
    /// `status` cannot open. Existence is reported, never inferred: a resolved
    /// directory that is on disk is where the state actually is.
    Paths(commands::paths::Args),
    /// Longitudinal view: how the map has moved across recent builds.
    ///
    /// `build_ms` is the time a build held the store's writer lock. A CLI
    /// build counts from acquiring the lock to the end of the vacuum. A daemon
    /// resync counts from just after it takes the lock and claims its batch to
    /// the end of the extraction prune; the daemon leaves vacuuming to its
    /// maintenance loop. Rows written by older builds differ: they stop before the commit, the
    /// prunes and the vacuum, and a CLI build's row also counts the time it
    /// waited for the lock. Compare `build_ms` only within one era.
    History(commands::history::Args),
    /// Repair store schema, full-text index, pending queue, or page size.
    Repair(commands::repair::Args),
    /// Semantic snapshots of symbols in the latest generation.
    Snapshots(commands::snapshots::Args),
    /// Serve queries over IPC, watching the tree for changes.
    ///
    /// The daemon retires itself after 30 minutes with no IPC request, no
    /// pending work and no watcher event; the next client respawns it against
    /// the current kernel. Set DEVMAP_MAX_IDLE_SECS (seconds) to change the
    /// bound, or to 0 to keep serving forever.
    Serve(commands::serve::Args),

    /// Speak the Model Context Protocol on stdin/stdout, for an agent host.
    ///
    /// This is the connection an agent actually makes. It answers `tools/call`
    /// from the store held open in this process, where the Python seam spawned
    /// a fresh `devmap` per request whenever no daemon socket was live.
    ///
    /// The store is opened on first use, not here: an agent host starts this
    /// server when its session begins, which on a fresh clone is before any
    /// index exists. Starting anyway means the agent sees the tools and a
    /// message naming the build command, rather than seeing no server at all.
    Mcp(commands::mcp::Args),

    /// Control and data dependency graphs for the functions in a file.
    ///
    /// Intra-procedural: a closure's body is its own PDG, not part of its
    /// enclosing function's control flow.
    ///
    /// Python only. That is the language the analysis this ports covered, and
    /// claiming a language whose statement tree nothing produces would return an
    /// empty result that reads as "this file has no control flow".
    Pdg(commands::pdg::Args),

    /// Run a small openCypher subset over the graph.
    ///
    /// Supported: `MATCH (a)-[r:calls|imports|…]->(b) WHERE … RETURN a, b
    /// LIMIT n`, with `contains(a.name, '…')` and `starts with(b.path, '…')`
    /// joined by `AND`.
    ///
    /// Anything outside that is **refused**, never silently widened: a `WHERE`
    /// term this cannot evaluate would otherwise return every row in the graph
    /// under a successful status.
    Cypher(commands::cypher::Args),

    /// Find symbols by kind, language and name, from the parsed index.
    ///
    /// The structural counterpart to `search`: `search` ranks by name relevance
    /// and budgets its answer; this enumerates everything matching a filter and
    /// reports the exact total.
    Ast(commands::ast::Args),

    /// Write the graph as GraphML, for Gephi, yEd, Cytoscape or networkx.
    ///
    /// Attributed: every node carries its kind, path, area, community and its
    /// dead/unwired/unreachable flags; every edge its kind and confidence.
    Export(commands::export::Args),

    /// HTTP routes, their handlers, and the clients that call them.
    ///
    /// Routes come from `routes_to` edges, whose source the resolver writes as
    /// `"VERB /path"`. Client call sites are found by pattern, over a bounded
    /// walk of the files the graph names — so every answer carries what the
    /// scan read and whether it finished.
    Routes(commands::routes::Args),

    /// Compare what a handler returns against what its callers read.
    #[command(name = "shape-check")]
    ShapeCheck(commands::shape_check::Args),

    /// What changing one route reaches: callers, shape, and a risk band.
    #[command(name = "api-impact")]
    ApiImpact(commands::api_impact::Args),

    /// Evaluate breaking changes (symbol deltas, transitive callers, route contracts) over a git range.
    #[command(name = "breaking-check")]
    BreakingCheck(commands::breaking_check::Args),

    /// Compare two git branches/revisions or worktrees for semantic conflicts.
    #[command(name = "semantic-conflicts")]
    SemanticConflicts(commands::semantic_conflicts::Args),

    /// Plan an N-by-N merge queue across branches/revisions or worktrees. A
    /// repository whose path contains `:` (`;` on Windows) gets a degraded plan:
    /// its merges are not checked with `git merge-tree`.
    #[command(name = "merge-queue-plan")]
    MergeQueuePlan(commands::merge_queue_plan::Args),

    /// Run or simulate the deterministic speculative batch and bisection merge-queue train.
    #[command(name = "merge-queue-train")]
    MergeQueueTrain(commands::merge_queue_train::Args),

    /// Audit Lean 4 (`.lean`) Trusted Computing Base (TCB) boundaries and soundness holes.
    #[command(name = "lean-tcb")]
    LeanTcb(commands::lean_tcb::Args),

    /// Render the graph as one self-contained HTML file.
    ///
    /// No network: the page script and styles are embedded, so the page opens
    /// from a `file://` URL on a machine that has never seen a package
    /// manager. It draws with the same renderer as GitPulse's Map section. Capped by node count and honest about it — see `--max-nodes`.
    Html(commands::html::Args),

    /// Host-neutral hook entry point for Claude Code, Cursor, and Codex.
    ///
    /// Reads one JSON object from stdin (bounded to 1 MiB). Exit 0 on success
    /// or no-op, 1 on failure — never 2 (hosts treat exit 2 as "block").
    Hook(commands::hook::Args),

    /// Where the background modes' durable log lives, and what is in it.
    ///
    /// `devmap mcp`, `devmap serve` and `devmap hook` run where the host
    /// usually discards stderr, so each also appends to a per-user log file
    /// kept for 7 days. This lists the files and prints a tail of them, which
    /// is what to paste into an issue or hand to an agent. `--path` prints the
    /// directory alone; `--json` is the machine form. Reads only.
    Logs(commands::logs::Args),

    /// Emit and check Dev Map's own Claude Code integration.
    ///
    /// Hook specs and a plugin manifest, built and validated here rather than
    /// by a generator living somewhere else: Claude Code drops configuration it
    /// cannot make sense of *quietly* — an unknown event name is ignored at
    /// runtime, a matcher on an event without matcher support is ignored, an
    /// `if` outside a tool event means the handler never runs — so a writer
    /// that only serializes reports the same success for a dead install as for
    /// a working one.
    Claude(commands::claude::Args),

    /// Install Antigravity agents and rules from a caller document on stdin.
    ///
    /// `{"agents": [{"name", "content"}], "rules": [{"name", "content"}]}`.
    /// Writes `.agents/agents/<name>/agent.md` and `.agents/rules/<name>.md`
    /// only, with the receipt `.devcouncil-agents.json`. DevCouncil passes its
    /// embedded library this way. There is no embedded default: without
    /// `--agents-stdin` the command refuses.
    Agents(commands::agents::Args),

    /// Install the five embedded DevMap skills into a host skill directory.
    ///
    /// Receipt-guarded: identical files are adopted, unmanaged edits are
    /// refused, concurrent installers serialize through a directory lock with
    /// a five-second timeout. Bounds match the Python scaffolder (256 KiB per
    /// skill, 8 MiB batch, 4,096 receipt entries).
    Skills(commands::skills::Args),

    /// Register DevMap with a host: guides, Cursor rule, skills, global MCP.
    ///
    /// Global Cursor/Claude MCP entries are `devmap mcp` without `--db` so one
    /// registration serves every repository. Stale per-project `--db` entries
    /// this installer owns are rewritten. Unrelated MCP servers are preserved.
    Integrate(commands::integrate::Args),

    /// Report build and schema versions.
    Version(commands::version::Args),
}

/// Reject a numeric argument the engine cannot honour, before it reaches the
/// engine.
///
/// S-1 follow-up. `validate_request` bounds every one of these over the IPC
/// transport — finite confidence inside `[0, 1]`, a budget and a depth under
/// the ceilings — while argv reached `StoreQueryEngine` unchecked. The
/// asymmetry is not cosmetic: `--min-confidence nan` makes every `>=` comparison
/// in the edge filter false, so the answer is an empty edge list that reads
/// exactly like "this symbol has no callers"; `--budget 0` returns an empty
/// result with `truncated` unset for the same reason; and a depth past the
/// engine's clamp is silently rewritten.
///
/// Refused, never clamped. Clamping is what makes a capped answer
/// indistinguishable from a complete one, which is the failure this codebase
/// treats as worse than an error.
pub(crate) fn validate_limits(command: &Commands) -> Result<(), String> {
    let check_budget = |budget: u32| -> Result<(), String> {
        if budget == 0 {
            return Err(
                "--budget must be at least 1: a zero token budget returns an empty result \
                 that cannot be told apart from a complete one"
                    .to_string(),
            );
        }
        if budget > MAX_TOKEN_BUDGET {
            return Err(format!(
                "--budget must be at most {MAX_TOKEN_BUDGET}, got {budget}"
            ));
        }
        Ok(())
    };
    let check_depth = |depth: usize| -> Result<(), String> {
        if depth == 0 {
            return Err("--depth must be at least 1: depth 0 walks nothing".to_string());
        }
        if depth > MAX_TRAVERSAL_DEPTH {
            return Err(format!(
                "--depth must be at most {MAX_TRAVERSAL_DEPTH}, got {depth} — the engine \
                 clamps past that and would answer a question you did not ask"
            ));
        }
        Ok(())
    };
    let check_confidence = |value: f32| -> Result<(), String> {
        if !value.is_finite() || !(0.0..=1.0).contains(&value) {
            return Err(format!(
                "--min-confidence must be finite and within [0, 1], got {value}"
            ));
        }
        Ok(())
    };
    // Refused, never defaulted. A typo silently answered at full breadth is a
    // filtered answer the caller believes is narrow — worse than an error,
    // because they will act on the short list.
    let check_rung = |value: &Option<String>| -> Result<(), String> {
        match value.as_deref() {
            None => Ok(()),
            Some(name) if devmap_query::Rung::parse(name).is_some() => Ok(()),
            Some(name) => Err(format!(
                "--min-rung must be one of deterministic, high, speculative; got {name:?}"
            )),
        }
    };
    let check_access_modes = |values: &[String]| -> Result<(), String> {
        if values.is_empty() {
            return Ok(());
        }
        devmap_query::parse_access_modes(values).map(|_| ())
    };

    match command {
        Commands::Search(commands::search::Args { budget, .. })
        | Commands::Literals(commands::literals::Args { budget, .. })
        | Commands::DocDrift(commands::doc_drift::Args { budget, .. })
        | Commands::Snapshots(commands::snapshots::Args { budget, .. })
        | Commands::Savings(commands::savings::Args { budget, .. }) => check_budget(*budget),
        Commands::Ask(commands::ask::Args {
            budget,
            min_confidence,
            ..
        })
        | Commands::AskEvidence(commands::ask::Args {
            budget,
            min_confidence,
            ..
        }) => {
            check_budget(*budget)?;
            check_confidence(*min_confidence)
        }
        Commands::Dead(commands::dead::Args {
            budget,
            min_confidence,
            ..
        }) => {
            check_budget(*budget)?;
            check_confidence(*min_confidence)
        }
        Commands::Skeleton(commands::skeleton::Args { budget, .. }) => check_budget(*budget),
        Commands::RepoMap(commands::repo_map::Args {
            budget,
            min_confidence,
            ..
        }) => {
            check_budget(*budget)?;
            check_confidence(*min_confidence)
        }
        Commands::Suspects(commands::suspects::Args { since, depth, .. }) => {
            // A blank revision would make the window `..HEAD`, which git reads
            // as every commit ever — the opposite of the bounded question this
            // command exists to ask.
            if since.trim().is_empty() {
                return Err(
                    "--since must name a revision: it is the last known-good point, and \
                     an empty one asks about the whole history rather than a window"
                        .to_string(),
                );
            }
            check_depth(*depth as usize)
        }
        Commands::DiffCheck(commands::diff_check::Args {
            since,
            head: _,
            min_confidence,
            max_files: _,
            max_file_bytes: _,
            strict: _,
        }) => {
            if since.trim().is_empty() {
                return Err(
                    "--since must name a revision: an empty one asks about the whole \
                     history rather than a change"
                        .to_string(),
                );
            }
            if !min_confidence.is_finite() || *min_confidence < 0.0 || *min_confidence > 1.0 {
                return Err("--min-confidence must be a finite number in [0.0, 1.0]".to_string());
            }
            Ok(())
        }
        Commands::DiffFingerprint(commands::diff_fingerprint::Args { base, head, .. }) => {
            if base.trim().is_empty() {
                return Err("--base must name a revision".to_string());
            }
            if head.trim().is_empty() {
                return Err("--head must name a revision".to_string());
            }
            Ok(())
        }
        Commands::Blast(commands::blast::Args {
            since,
            at,
            depth,
            budget,
            format: _,
            cursor,
        }) => {
            match (since.as_deref(), at.as_deref()) {
                (None, None) => {
                    return Err(
                        "blast needs a starting point: --since <rev> for what a range of \
                         commits affects, or --at <path>:<start>-<end> for what a specific \
                         range of lines affects"
                            .to_string(),
                    )
                }
                (Some(since), None) if since.trim().is_empty() => {
                    return Err(
                        "--since must name a revision: an empty one asks about the whole \
                         history rather than a change"
                            .to_string(),
                    )
                }
                // `conflicts_with` already refuses both; this arm exists so the
                // match is exhaustive over what clap can hand back rather than
                // relying on a guarantee stated elsewhere.
                (Some(_), Some(_)) => {
                    return Err("--since and --at are alternatives; pass one".to_string())
                }
                (None, Some(at)) => {
                    // Parsed twice — here for the message, and again at
                    // dispatch. The duplication buys a refusal the user sees
                    // before any store is opened, and the parser is one
                    // function in `dc-regress` so the two calls, and the
                    // daemon's, cannot disagree about what is valid.
                    dc_regress::change::parse_location(at)?;
                }
                (Some(_), None) => {}
            }
            if let Some(tokens) = budget {
                check_budget(*tokens)?;
            }
            cursor.parse()?;
            check_depth(*depth as usize)
        }
        Commands::SlicePr(commands::slice_pr::Args {
            since,
            budget,
            depth,
            max_hunks,
        }) => {
            if since.trim().is_empty() {
                return Err(
                    "--since must name a revision: an empty one asks about the whole \
                     history rather than a pull request diff"
                        .to_string(),
                );
            }
            check_budget(*budget)?;
            check_depth(*depth as usize)?;
            if *max_hunks == 0 || *max_hunks > dc_regress::MAX_SLICE_HUNKS {
                return Err(format!(
                    "--max-hunks must be between 1 and {}, got {max_hunks}",
                    dc_regress::MAX_SLICE_HUNKS
                ));
            }
            Ok(())
        }
        Commands::Deps(commands::deps::Args {
            budget,
            min_confidence,
            min_rung,
            access_modes,
            ..
        }) => {
            check_budget(*budget)?;
            check_rung(min_rung)?;
            check_access_modes(access_modes)?;
            check_confidence(*min_confidence)
        }
        Commands::Impact(commands::impact::Args {
            budget,
            depth,
            min_rung,
            access_modes,
            layers,
            no_tests,
            cursor,
            ..
        }) => {
            check_rung(min_rung)?;
            check_access_modes(access_modes)?;
            check_budget(*budget)?;
            // Refused rather than half-applied. The band walk filters on
            // confidence and knows nothing of rungs or access modes, so a
            // request for both would return edges cut to the filter beside
            // bands that were not — one answer whose two halves disagree about
            // the question.
            if *layers && min_rung.is_some() {
                return Err(
                    "--layers cannot be combined with --min-rung: the distance bands are \
                     walked without a rung floor, so the two halves of the answer would \
                     describe different graphs"
                        .to_string(),
                );
            }
            if *layers && !access_modes.is_empty() {
                return Err(
                    "--layers cannot be combined with --access-mode: the distance bands are \
                     walked without an access-mode filter, so the two halves of the answer \
                     would describe different graphs"
                        .to_string(),
                );
            }
            if cursor.is_some() && !*layers {
                return Err(
                    "--cursor requires --layers: pagination applies to blast_radius depth bands"
                        .to_string(),
                );
            }
            if cursor.is_some() && *no_tests {
                return Err(
                    "--cursor cannot be combined with --no-tests: client-side test filtering \
                     invalidates blast_radius pagination cursors"
                        .to_string(),
                );
            }
            cursor.parse()?;
            check_depth(*depth)
        }
        Commands::Trace(commands::trace::Args {
            budget,
            depth,
            min_rung,
            ..
        }) => {
            check_rung(min_rung)?;
            check_budget(*budget)?;
            check_depth(*depth)
        }
        Commands::Neighbors(commands::neighbors::Args {
            targets,
            budget,
            depth,
            min_confidence,
            min_rung,
            access_modes,
        }) => {
            check_rung(min_rung)?;
            check_access_modes(access_modes)?;
            // Refused, not trimmed, exactly as `validate_request` does over the
            // socket: answering the first sixteen of twenty hands back a short
            // list that reads like a complete one.
            if targets.len() > devmap_query::MAX_NEIGHBOR_TARGETS {
                return Err(format!(
                    "neighbors accepts at most {} targets, got {}",
                    devmap_query::MAX_NEIGHBOR_TARGETS,
                    targets.len()
                ));
            }
            check_budget(*budget)?;
            check_depth(*depth)?;
            check_confidence(*min_confidence)
        }
        Commands::Explore(commands::explore::Args {
            limit,
            budget,
            depth,
            min_confidence,
            cursor,
            ..
        }) => {
            if *limit == 0 {
                return Err("--limit must be at least 1".to_string());
            }
            check_budget(*budget)?;
            check_depth(*depth)?;
            check_confidence(*min_confidence)?;
            cursor.parse().map(|_| ())
        }
        Commands::Affected(commands::affected::Args {
            budget,
            depth,
            min_confidence,
            cursor,
            ..
        }) => {
            check_budget(*budget)?;
            check_depth(*depth)?;
            check_confidence(*min_confidence)?;
            cursor.parse().map(|_| ())
        }
        Commands::Preview(commands::preview::Args {
            budget,
            min_confidence,
            ..
        }) => {
            check_budget(*budget)?;
            check_confidence(*min_confidence)
        }
        Commands::PrgateBundle(commands::prgate_bundle::Args {
            since,
            depth,
            diagnostics_budget,
            preview_max_file_bytes,
            ..
        }) => {
            if since.trim().is_empty() {
                return Err(
                    "--since must name a revision: an empty one asks about the whole \
                     history rather than a pull request range"
                        .to_string(),
                );
            }
            check_depth(*depth as usize)?;
            check_budget(*diagnostics_budget)?;
            if *preview_max_file_bytes == 0
                || *preview_max_file_bytes > devmap_extract::MAX_SOURCE_BYTES
            {
                return Err(format!(
                    "--preview-max-file-bytes must be between 1 and {}, got {preview_max_file_bytes}",
                    devmap_extract::MAX_SOURCE_BYTES
                ));
            }
            Ok(())
        }
        Commands::Access(commands::access::Args {
            depth,
            budget,
            limit,
            ..
        }) => {
            if *limit == 0 {
                return Err("--limit must be at least 1".to_string());
            }
            check_budget(*budget)?;
            check_depth(*depth)
        }
        Commands::Writers(commands::writers::Args {
            depth,
            budget,
            limit,
            ..
        }) => {
            if *limit == 0 {
                return Err("--limit must be at least 1".to_string());
            }
            check_budget(*budget)?;
            check_depth(*depth)
        }
        Commands::Clones(commands::clones::Args { budget, .. }) => check_budget(*budget),
        Commands::Architecture(commands::architecture::Args { budget, depth, .. }) => {
            check_budget(*budget)?;
            if let Some(d) = depth {
                if *d as usize > MAX_TRAVERSAL_DEPTH {
                    return Err(format!("--depth must be at most {MAX_TRAVERSAL_DEPTH}"));
                }
            }
            Ok(())
        }
        Commands::Bloat(commands::bloat::Args {
            budget,
            min_nodes,
            min_bytes,
            ..
        }) => {
            check_budget(*budget)?;
            if *min_nodes == Some(0) {
                return Err("--min-nodes must be at least 1".to_string());
            }
            if *min_bytes == Some(0) {
                return Err("--min-bytes must be at least 1".to_string());
            }
            Ok(())
        }
        Commands::Intel(commands::intel::Args { budget, .. }) => check_budget(*budget),
        Commands::Diagnostics(commands::diagnostics::Args { budget, .. }) => check_budget(*budget),
        Commands::History(commands::history::Args { last }) => {
            if *last == 0 {
                return Err("--last must be at least 1".to_string());
            }
            Ok(())
        }
        Commands::LeanTcb(commands::lean_tcb::Args { max_files, .. }) => {
            if *max_files == 0 {
                return Err("--max-files must be at least 1".to_string());
            }
            Ok(())
        }
        // No numeric query arguments reach the engine from these.
        Commands::Build(_)
        | Commands::Cache(_)
        | Commands::Seed(_)
        | Commands::Status(_)
        | Commands::Doctor(_)
        | Commands::SessionReport(_)
        // Its arguments are validated by `session::record_gap`, which refuses
        // before it writes. Checking them here as well would put the same rule
        // in two places, and the one that has to hold is the one guarding the
        // write — the MCP surface can reach it without passing through here.
        | Commands::GapRecord(_)
        | Commands::Paths(_)
        | Commands::Manifest(_)
        | Commands::MapHtml(_)
        | Commands::Freshness(_)
        | Commands::Repair(_)
        | Commands::Workspace(_)
        | Commands::Federate(_)
        | Commands::Serve(_)
        | Commands::Mcp(_)
        | Commands::Html(_)
        | Commands::Cypher(_)
        | Commands::Pdg(_)
        | Commands::Ast(_)
        | Commands::Signatures(_)
        | Commands::Export(_)
        | Commands::Routes(_)
        | Commands::ShapeCheck(_)
        | Commands::ApiImpact(_)
        | Commands::BreakingCheck(_)
        | Commands::Claude(_)
        | Commands::Skills(_)
        | Commands::Agents(_)
        | Commands::Integrate(_)
        | Commands::Version(_)
        | Commands::Logs(_)
        | Commands::Hook(_) => Ok(()),
        Commands::ArchCheck(commands::arch_check::Args {
            min_confidence,
            limit,
            ..
        }) => {
            if let Some(conf) = min_confidence {
                if !conf.is_finite() || !(0.0..=1.0).contains(conf) {
                    return Err(format!(
                        "--min-confidence must be a finite number in 0.0..=1.0, got {conf}"
                    ));
                }
            }
            if *limit == Some(0) {
                return Err("--limit must be at least 1, got 0".to_string());
            }
            Ok(())
        }
        Commands::SemanticConflicts(commands::semantic_conflicts::Args {
            target_a,
            target_b,
            limit,
            ..
        }) => devmap_query::contract::validate_semantic_conflicts_inputs(target_a, target_b, *limit),
        Commands::MergeQueuePlan(commands::merge_queue_plan::Args {
            targets,
            limit,
            max_targets,
            budget_ms,
            ..
        }) => devmap_query::contract::validate_merge_queue_plan_inputs(
            targets,
            *max_targets,
            *limit,
            *budget_ms,
            devmap_query::MAX_MERGE_QUEUE_BUDGET_MS,
        ),
        Commands::MergeQueueTrain(commands::merge_queue_train::Args {
            max_speculative_batches,
            pfd,
            ..
        }) => {
            if *max_speculative_batches == 0
                || *max_speculative_batches
                    > commands::merge_queue_train::MAX_SPECULATIVE_BATCHES
            {
                return Err(format!(
                    "--max-speculative-batches must be in 1..={}, got {max_speculative_batches}",
                    commands::merge_queue_train::MAX_SPECULATIVE_BATCHES
                ));
            }
            if *pfd > commands::merge_queue_train::MAX_PENDING_FAILURE_DEPTH {
                return Err(format!(
                    "--pfd must be in 0..={}, got {pfd}",
                    commands::merge_queue_train::MAX_PENDING_FAILURE_DEPTH
                ));
            }
            Ok(())
        }
    }
}

impl Commands {
    /// Whether this command stays up to answer other processes.
    ///
    /// The daemon and the MCP servers write to sockets and pipes whose peers
    /// come and go; for them a closed peer is an `EPIPE` to handle, not a
    /// reason to exit, and the ignored-`SIGPIPE` disposition Rust's runtime
    /// installs is the right one. Everything else is a one-shot command.
    pub(crate) fn serves(&self) -> bool {
        matches!(self, Commands::Serve(_) | Commands::Mcp(_))
    }

    /// The durable-log role of a background run, and the subcommand name the
    /// session markers carry. `None` for a one-shot command, and for the two
    /// introspection forms of `mcp` and `serve` that start nothing.
    pub(crate) fn log_role(&self) -> Option<(crate::filelog::Role, &'static str)> {
        use crate::filelog::Role;
        match self {
            Commands::Mcp(args) if !args.print_config => Some((Role::Serving, "mcp")),
            Commands::Serve(args) if !args.print_socket_path => Some((Role::Serving, "serve")),
            Commands::Hook(_) => Some((Role::Hook, "hook")),
            _ => None,
        }
    }

    /// The command tag of the MCP tool this command is the twin of, for the
    /// commands an agent uses to *ask the index*. `None` for everything a hook
    /// or host runs on its own behalf (status, paths, hook, build, doctor,
    /// serve, mcp, gap-record, session-report, integrate, ...): those must
    /// never stand in for the agent having queried, so they are not listed by
    /// default. Adding a query command means adding it here.
    pub(crate) fn query_tag(&self) -> Option<&'static str> {
        Some(match self {
            Commands::Search(_) => "search",
            Commands::Ask(args) if args.evidence => "ask_evidence",
            Commands::AskEvidence(_) => "ask_evidence",
            Commands::Ask(_) => "ask",
            Commands::Deps(_) => "deps",
            Commands::Impact(_) => "impact",
            Commands::Neighbors(_) => "neighbors",
            Commands::Trace(_) => "trace",
            Commands::Dead(_) => "dead",
            Commands::Skeleton(_) => "skeleton",
            Commands::RepoMap(_) => "repo_map",
            Commands::Suspects(_) => "suspects",
            Commands::Blast(_) => "blast",
            Commands::DiffCheck(_) => "diff_check",
            Commands::DiffFingerprint(_) => "diff_fingerprint",
            Commands::SlicePr(_) => "slice_pr",
            Commands::Explore(_) => "explore",
            Commands::Literals(_) => "literals",
            Commands::DocDrift(_) => "doc_drift",
            Commands::ArchCheck(_) => "arch_check",
            Commands::Affected(_) => "affected",
            Commands::Preview(_) => "preview",
            Commands::PrgateBundle(_) => "prgate_bundle",
            Commands::Access(_) => "access",
            Commands::Writers(_) => "writers",
            Commands::Clones(_) => "clones",
            Commands::Architecture(_) => "architecture",
            Commands::Bloat(_) => "bloat",
            Commands::Intel(_) => "intel",
            Commands::Diagnostics(_) => "diagnostics",
            Commands::Cypher(_) => "cypher",
            Commands::Routes(_) => "routes",
            Commands::ApiImpact(_) => "api_impact",
            Commands::SemanticConflicts(_) => "semantic_conflicts",
            Commands::MergeQueuePlan(_) => "merge_queue_plan",
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrate;
    use clap::CommandFactory;

    /// `devmap integrate --help` offers exactly the hosts the integrator takes.
    ///
    /// The help used to be a doc comment reading "`cursor`, `claude`, or
    /// `codex`" over a bare `String`, while `Host::parse` had accepted six for
    /// some time: the text was a claim about another file that nothing checked,
    /// and it told users that half the supported hosts were unsupported. Typing
    /// the positional moved the list into clap's hands; this asserts it stayed
    /// there, and fails if anyone reintroduces a hand-written set.
    #[test]
    fn integrate_advertises_every_host_the_integrator_accepts() {
        let command = Cli::command();
        let integrate = command
            .get_subcommands()
            .find(|candidate| candidate.get_name() == "integrate")
            .expect("`integrate` is a subcommand");
        let host = integrate
            .get_arguments()
            .find(|argument| argument.get_id() == "host")
            .expect("`integrate` takes a host");

        let advertised: Vec<String> = host
            .get_possible_values()
            .iter()
            .map(|value| value.get_name().to_string())
            .collect();
        let accepted: Vec<String> = <integrate::Host as ValueEnum>::value_variants()
            .iter()
            .map(|value| value.as_str().to_string())
            .collect();

        // Not `is_empty`-tolerant on purpose: an untyped positional advertises
        // nothing, which is the state this replaced.
        assert_eq!(
            advertised, accepted,
            "the help offers a different set of hosts than `Host` accepts"
        );

        // The name each is offered under is the name that parses, so a user can
        // copy one out of `--help` and have it work.
        for name in &advertised {
            assert!(
                integrate::Host::parse(name).is_ok(),
                "`--help` offers {name:?}, which the integrator refuses"
            );
        }
    }

    #[test]
    fn every_query_tag_resolves_to_a_devmap_label_and_unmapped_tags_keep_prefix() {
        let query_invocations: &[(&[&str], &str, &str)] = &[
            (&["devmap", "search", "foo"], "search", "devmap_search"),
            (&["devmap", "ask", "foo"], "ask", "devmap_ask"),
            (
                &["devmap", "ask", "--evidence", "foo"],
                "ask_evidence",
                "devmap_ask_evidence",
            ),
            (&["devmap", "deps", "foo"], "deps", "devmap_dependencies"),
            (&["devmap", "impact", "foo"], "impact", "devmap_impact"),
            (
                &["devmap", "neighbors", "foo"],
                "neighbors",
                "devmap_neighbors",
            ),
            (&["devmap", "trace", "a", "b"], "trace", "devmap_trace"),
            (&["devmap", "dead"], "dead", "devmap_dead_symbols"),
            (
                &["devmap", "skeleton", "src/lib.rs"],
                "skeleton",
                "devmap_skeleton",
            ),
            (
                &["devmap", "suspects", "foo", "--since", "HEAD~1"],
                "suspects",
                "devmap_suspects",
            ),
            (
                &["devmap", "blast", "--since", "HEAD~1"],
                "blast",
                "devmap_blast",
            ),
            (&["devmap", "explore", "foo"], "explore", "devmap_explore"),
            (
                &["devmap", "literals", "foo"],
                "literals",
                "devmap_literals",
            ),
            (&["devmap", "doc-drift"], "doc_drift", "devmap_doc_drift"),
            (&["devmap", "arch-check"], "arch_check", "devmap_arch_check"),
            (
                &["devmap", "affected", "foo"],
                "affected",
                "devmap_affected_tests",
            ),
            (
                &[
                    "devmap",
                    "preview",
                    "--file",
                    "src/lib.rs",
                    "--content",
                    "-",
                ],
                "preview",
                "devmap_preview",
            ),
            (&["devmap", "clones"], "clones", "devmap_clones"),
            (&["devmap", "bloat"], "bloat", "devmap_bloat"),
            (&["devmap", "intel"], "intel", "devmap_intel"),
            (
                &["devmap", "architecture"],
                "architecture",
                "devmap_architecture",
            ),
            (
                &["devmap", "cypher", "MATCH (a)-[r]->(b) RETURN a, b LIMIT 1"],
                "cypher",
                "devmap_cypher",
            ),
            (&["devmap", "routes"], "routes", "devmap_routes"),
            (
                &["devmap", "api-impact", "GET /health"],
                "api_impact",
                "devmap_api_impact",
            ),
            (&["devmap", "access", "foo"], "access", "devmap_access"),
            (&["devmap", "writers", "foo"], "writers", "devmap_writers"),
            (
                &["devmap", "semantic-conflicts", "branch-a", "branch-b"],
                "semantic_conflicts",
                "devmap_semantic_conflicts",
            ),
            (
                &["devmap", "merge-queue-plan", "branch-a", "branch-b"],
                "merge_queue_plan",
                "devmap_merge_queue_plan",
            ),
        ];

        for (argv, expected_tag, expected_tool) in query_invocations {
            let parsed = Cli::try_parse_from(*argv)
                .unwrap_or_else(|e| panic!("failed to parse {argv:?}: {e}"));
            let tag = parsed
                .command
                .query_tag()
                .unwrap_or_else(|| panic!("{argv:?} should return a query_tag"));
            assert_eq!(tag, *expected_tag, "{argv:?}");
            let label = commands::tool_label_for_tag(tag);
            assert!(
                label.starts_with("devmap_") && label.len() > "devmap_".len(),
                "{argv:?} -> {label:?}"
            );
            assert_eq!(label, *expected_tool, "{argv:?}");
        }

        // Non-query commands must not return a query_tag.
        for argv in [
            &["devmap", "status"][..],
            &["devmap", "doctor"][..],
            &["devmap", "paths"][..],
            &["devmap", "build"][..],
            &["devmap", "session-report"][..],
            &[
                "devmap",
                "gap-record",
                "--tool",
                "t",
                "--gap-id",
                "g",
                "--reason",
                "r",
            ][..],
        ] {
            let parsed = Cli::try_parse_from(argv)
                .unwrap_or_else(|e| panic!("failed to parse {argv:?}: {e}"));
            assert!(
                parsed.command.query_tag().is_none(),
                "{argv:?} should not carry a query_tag"
            );
        }

        // A CLI-only tag without an MCP twin resolves to devmap_<tag> instead of being dropped.
        assert_eq!(devmap_serve::tool_for_command("cli_only_probe"), None);
        assert_eq!(
            commands::tool_label_for_tag("cli_only_probe"),
            "devmap_cli_only_probe"
        );
    }

    #[test]
    fn neighbors_defaults_match_devmap_query_params() {
        let parsed = Cli::try_parse_from(["devmap", "neighbors", "foo"]).expect("parse neighbors");
        match parsed.command {
            Commands::Neighbors(args) => {
                assert_eq!(args.depth, devmap_query::params::DEFAULT_WALK_DEPTH);
                assert_eq!(args.budget, devmap_query::params::DEFAULT_TOKEN_BUDGET);
            }
            _ => panic!("expected Neighbors command"),
        }
    }

    #[test]
    fn mcp_aligned_aliases_and_short_names_both_parse() {
        for (argv, expected_tag) in [
            (&["devmap", "deps", "foo"][..], "deps"),
            (&["devmap", "dependencies", "foo"][..], "deps"),
            (&["devmap", "dead"][..], "dead"),
            (&["devmap", "dead-symbols"][..], "dead"),
            (&["devmap", "affected", "foo"][..], "affected"),
            (&["devmap", "affected-tests", "foo"][..], "affected"),
            (
                &["devmap", "ask", "--evidence", "where is auth"][..],
                "ask_evidence",
            ),
            (
                &["devmap", "ask-evidence", "where is auth"][..],
                "ask_evidence",
            ),
        ] {
            let parsed = Cli::try_parse_from(argv)
                .unwrap_or_else(|e| panic!("failed to parse {argv:?}: {e}"));
            assert_eq!(
                parsed.command.query_tag(),
                Some(expected_tag),
                "{argv:?} query_tag"
            );
        }
    }

    #[test]
    fn access_mode_flag_parses_on_deps_impact_and_neighbors() {
        let deps = Cli::try_parse_from(["devmap", "deps", "hub", "--access-mode", "read,write"])
            .expect("parse deps --access-mode");
        match deps.command {
            Commands::Deps(args) => assert_eq!(args.access_modes, vec!["read", "write"]),
            _ => panic!("expected Commands::Deps"),
        }

        let impact = Cli::try_parse_from([
            "devmap",
            "impact",
            "hub",
            "--access-mode",
            "write",
            "--access-mode",
            "read_write",
        ])
        .expect("parse impact --access-mode");
        match impact.command {
            Commands::Impact(args) => {
                assert_eq!(args.access_modes, vec!["write", "read_write"])
            }
            _ => panic!("expected Commands::Impact"),
        }

        let neighbors =
            Cli::try_parse_from(["devmap", "neighbors", "hub", "--access-mode", "unrecorded"])
                .expect("parse neighbors --access-mode");
        match neighbors.command {
            Commands::Neighbors(args) => {
                assert_eq!(args.access_modes, vec!["unrecorded"])
            }
            _ => panic!("expected Commands::Neighbors"),
        }
    }

    #[test]
    fn command_budget_specs_only_cite_real_clap_flags() {
        let root_cmd = Cli::command();
        let global_flags: std::collections::BTreeSet<String> = root_cmd
            .get_arguments()
            .filter_map(|arg| arg.get_long().map(|long| format!("--{long}")))
            .collect();

        let sample_invocations: &[&[&str]] = &[
            &["devmap", "status"],
            &["devmap", "routes"],
            &["devmap", "api-impact", "/api/users"],
            &["devmap", "workspace", "links"],
            &["devmap", "workspace", "search", "foo"],
            &["devmap", "workspace", "list"],
            &["devmap", "workspace", "sync"],
            &["devmap", "workspace", "add", "."],
            &["devmap", "workspace", "remove", "repo"],
            &["devmap", "federate", "status"],
            &["devmap", "federate", "impact", "Foo"],
            &["devmap", "federate", "clones"],
            &["devmap", "federate", "dead"],
            &["devmap", "blast", "--since", "HEAD~1"],
            &["devmap", "suspects", "foo", "--since", "HEAD~1"],
            &["devmap", "search", "foo"],
            &["devmap", "explore", "foo"],
            &["devmap", "cypher", "MATCH (a)->(b) RETURN a, b"],
            &["devmap", "impact", "foo"],
            &["devmap", "deps", "foo"],
            &["devmap", "trace", "foo"],
            &["devmap", "neighbors", "foo"],
            &["devmap", "dead"],
            &["devmap", "clones"],
            &["devmap", "preview", "--file", "a.rs", "--content", "a.rs"],
            &["devmap", "access", "foo"],
            &["devmap", "writers", "foo"],
            &["devmap", "literals", "foo"],
            &["devmap", "doc-drift"],
            &["devmap", "affected", "foo"],
            &["devmap", "ask", "where is auth"],
            &["devmap", "ask-evidence", "where is auth"],
            &["devmap", "skeleton", "a.rs"],
            &["devmap", "arch-check"],
            &["devmap", "architecture"],
            &["devmap", "bloat"],
            &["devmap", "breaking-check", "--base", "HEAD~1"],
            &["devmap", "diagnostics"],
            &["devmap", "diff-check", "--since", "HEAD~1"],
            &["devmap", "intel"],
            &["devmap", "slice-pr", "--since", "HEAD~1"],
            &["devmap", "savings"],
            &["devmap", "history"],
            &["devmap", "snapshots"],
            &["devmap", "ast"],
            &["devmap", "shape-check"],
            &["devmap", "lean-tcb"],
            &["devmap", "logs"],
        ];

        for argv in sample_invocations {
            let parsed = Cli::try_parse_from(*argv)
                .unwrap_or_else(|e| panic!("failed to parse {argv:?}: {e}"));
            let spec = parsed.command_budget_spec();
            assert!(
                !spec.narrowing_params.is_empty(),
                "{argv:?} must declare at least one narrowing flag"
            );
            assert_ne!(spec.name, "devmap", "{argv:?} must not fall back to devmap");

            // Resolve the matching clap subcommand (supporting 1- and 2-level subcommands).
            let sub = root_cmd
                .find_subcommand(argv[1])
                .unwrap_or_else(|| panic!("subcommand {} not found", argv[1]));
            let leaf = if argv.len() >= 3 {
                sub.find_subcommand(argv[2]).unwrap_or(sub)
            } else {
                sub
            };
            let local_flags: std::collections::BTreeSet<String> = leaf
                .get_arguments()
                .filter_map(|arg| arg.get_long().map(|long| format!("--{long}")))
                .collect();

            for flag in spec.narrowing_params {
                assert!(
                    local_flags.contains(*flag) || global_flags.contains(*flag),
                    "command {:?} (spec {}) cites unknown flag {flag}; local={local_flags:?}",
                    argv,
                    spec.name
                );
            }
        }

        // Verify distinct FederateAction specs: status must not cite --limit.
        let fed_status = Cli::try_parse_from(["devmap", "federate", "status"])
            .unwrap()
            .command_budget_spec();
        assert_eq!(fed_status.name, "federate status");
        assert!(!fed_status.narrowing_params.contains(&"--limit"));

        let fed_clones = Cli::try_parse_from(["devmap", "federate", "clones"])
            .unwrap()
            .command_budget_spec();
        assert_eq!(fed_clones.name, "federate clones");
        assert!(fed_clones.narrowing_params.contains(&"--min-nodes"));
        assert!(fed_clones.narrowing_params.contains(&"--cross-repo-only"));

        let fed_dead = Cli::try_parse_from(["devmap", "federate", "dead"])
            .unwrap()
            .command_budget_spec();
        assert_eq!(fed_dead.name, "federate dead");
        assert!(fed_dead.narrowing_params.contains(&"--source-repo"));

        // Verify arch-check --limit 0 is rejected.
        let zero_limit = Cli::try_parse_from(["devmap", "arch-check", "--limit", "0"]).unwrap();
        assert!(validate_limits(&zero_limit.command).is_err());
    }

    #[test]
    fn generated_cli_reference_covers_every_clap_subcommand() {
        use clap::CommandFactory;
        let doc_path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/cli-reference.md");
        let doc = std::fs::read_to_string(&doc_path)
            .unwrap_or_else(|e| panic!("read {}: {e}", doc_path.display()));
        let cmd = Cli::command();
        let mut count = 0usize;
        for sub in cmd.get_subcommands() {
            let name = sub.get_name();
            if name == "help" {
                continue;
            }
            count += 1;
            let needle = format!("`devmap {name}`");
            assert!(
                doc.contains(&needle),
                "docs/cli-reference.md missing live clap subcommand {needle} (run `npm run gen:docs`)"
            );
        }
        assert!(
            count >= 62,
            "expected at least 62 devmap subcommands, got {count}"
        );
    }

    #[test]
    fn cli_validates_merge_queue_plan_and_semantic_conflicts_limits() {
        // merge-queue-plan rejects > 32 targets, out-of-range max-targets, and out-of-range limit.
        let mut argv_33 = vec!["devmap".to_string(), "merge-queue-plan".to_string()];
        for i in 0..=devmap_query::MAX_MERGE_QUEUE_TARGETS {
            argv_33.push(format!("branch-{i}"));
        }
        let parsed_33 = Cli::try_parse_from(&argv_33).unwrap();
        assert!(
            validate_limits(&parsed_33.command).is_err(),
            "merge-queue-plan must reject > 32 targets"
        );

        let parsed_32 = Cli::try_parse_from(&argv_33[..argv_33.len() - 1]).unwrap();
        assert!(
            validate_limits(&parsed_32.command).is_ok(),
            "merge-queue-plan must accept 32 targets"
        );

        let max_budget_str = devmap_query::MAX_MERGE_QUEUE_BUDGET_MS.to_string();
        let over_budget_str = (devmap_query::MAX_MERGE_QUEUE_BUDGET_MS + 1).to_string();

        for good_args in [
            vec!["devmap", "merge-queue-plan", "--block-on-1hop", "HEAD"],
            vec!["devmap", "merge-queue-plan", "--budget-ms", "1", "HEAD"],
            vec![
                "devmap",
                "merge-queue-plan",
                "--budget-ms",
                max_budget_str.as_str(),
                "--block-on-1hop",
                "HEAD",
            ],
        ] {
            let parsed = Cli::try_parse_from(&good_args).unwrap();
            assert!(
                validate_limits(&parsed.command).is_ok(),
                "expected validation success for {good_args:?}"
            );
        }

        for bad_args in [
            vec!["devmap", "merge-queue-plan", "--max-targets", "0", "HEAD"],
            vec!["devmap", "merge-queue-plan", "--max-targets", "33", "HEAD"],
            vec!["devmap", "merge-queue-plan", "--limit", "0", "HEAD"],
            vec!["devmap", "merge-queue-plan", "--limit", "129", "HEAD"],
            vec!["devmap", "merge-queue-plan", "--budget-ms", "0", "HEAD"],
            vec![
                "devmap",
                "merge-queue-plan",
                "--budget-ms",
                over_budget_str.as_str(),
                "HEAD",
            ],
            vec![
                "devmap",
                "semantic-conflicts",
                "--limit",
                "0",
                "main",
                "HEAD",
            ],
            vec![
                "devmap",
                "semantic-conflicts",
                "--limit",
                "129",
                "main",
                "HEAD",
            ],
        ] {
            let parsed = Cli::try_parse_from(&bad_args).unwrap();
            assert!(
                validate_limits(&parsed.command).is_err(),
                "expected validation failure for {bad_args:?}"
            );
        }
    }

    /// Splits a command span on `|` outside `<...>` angle brackets so
    /// pipe-delimited alternatives like `devmap diagnostics | devmap dead`
    /// split into separate commands while `<path|->` stays intact.
    fn split_pipe_alternatives(span: &str) -> Vec<&str> {
        let mut out = Vec::new();
        let mut angle_depth = 0usize;
        let mut start = 0usize;
        for (idx, ch) in span.char_indices() {
            match ch {
                '<' => angle_depth += 1,
                '>' => angle_depth = angle_depth.saturating_sub(1),
                '|' if angle_depth == 0 => {
                    out.push(span[start..idx].trim());
                    start = idx + 1;
                }
                _ => {}
            }
        }
        out.push(span[start..].trim());
        out
    }

    /// Tokenizes a shell-like devmap invocation, keeping quoted strings and
    /// `<...>` placeholders (which may contain spaces) as single tokens, and
    /// substituting placeholder tokens with concrete dummy values.
    fn tokenize_and_substitute_devmap_invocation(cmd: &str) -> Option<Vec<String>> {
        let mut raw_tokens = Vec::new();
        let mut current = String::new();
        let mut in_quotes = false;
        let mut angle_depth = 0usize;
        for ch in cmd.chars() {
            match ch {
                '"' if angle_depth == 0 => {
                    in_quotes = !in_quotes;
                }
                '<' if !in_quotes => {
                    angle_depth += 1;
                    current.push(ch);
                }
                '>' if !in_quotes && angle_depth > 0 => {
                    angle_depth -= 1;
                    current.push(ch);
                }
                c if c.is_whitespace() && !in_quotes && angle_depth == 0 => {
                    if !current.is_empty() {
                        raw_tokens.push(std::mem::take(&mut current));
                    }
                }
                _ => current.push(ch),
            }
        }
        if !current.is_empty() {
            raw_tokens.push(current);
        }
        if raw_tokens.first().map(String::as_str) != Some("devmap") {
            return None;
        }
        // Skip generic template spans like `devmap <cmd> … --json --root <path>`.
        if raw_tokens
            .get(1)
            .is_some_and(|tok| tok.starts_with('<') || tok.starts_with('$') || tok == "…")
        {
            return None;
        }
        let substituted = raw_tokens
            .into_iter()
            .filter(|tok| tok != "…" && tok != "...")
            .map(|tok| {
                if tok.contains('<') && tok.contains('>') {
                    "placeholder".to_string()
                } else {
                    tok
                }
            })
            .collect();
        Some(substituted)
    }

    #[test]
    fn stdio_contract_names_every_merge_queue_plan_flag() {
        use clap::CommandFactory;

        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../protocols/devmap/stdio.v4.json");
        let raw = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        let contract: serde_json::Value =
            serde_json::from_str(&raw).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()));
        let usage = find_key(&contract, "merge_queue_plan_result")
            .and_then(|entry| entry["command"].as_str())
            .expect("merge_queue_plan_result command");

        let cli = Cli::command();
        let missing: Vec<String> = cli
            .find_subcommand("merge-queue-plan")
            .expect("merge-queue-plan subcommand")
            .get_arguments()
            .filter_map(|arg| arg.get_long())
            .map(|long| format!("--{long}"))
            .filter(|flag| !usage.split(['[', ']', ' ']).any(|word| word == flag))
            .collect();
        assert!(missing.is_empty(), "{missing:?} missing from {usage:?}");
    }

    fn find_key<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
        let object = value.as_object()?;
        object
            .get(key)
            .or_else(|| object.values().find_map(|child| find_key(child, key)))
    }

    #[test]
    fn skill_and_manifest_devmap_invocations_parse_with_clap() {
        let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut invocations: Vec<(String, String)> = Vec::new();

        // 1. Every `cli` entry in protocols/devmap/tools.v1.json.
        let manifest_path = repo_root.join("protocols/devmap/tools.v1.json");
        let manifest_raw = std::fs::read_to_string(&manifest_path)
            .unwrap_or_else(|e| panic!("read {}: {e}", manifest_path.display()));
        let manifest: serde_json::Value = serde_json::from_str(&manifest_raw)
            .unwrap_or_else(|e| panic!("parse {}: {e}", manifest_path.display()));
        let tools = manifest["tools"]
            .as_array()
            .expect("tools.v1.json tools array");
        assert!(tools.len() >= 30, "expected >= 30 tools in tools.v1.json");
        for entry in tools {
            let name = entry["name"].as_str().unwrap_or("<unnamed>");
            let cli_str = entry["cli"]
                .as_str()
                .unwrap_or_else(|| panic!("tools.v1.json entry {name} missing cli string"));
            invocations.push((format!("tools.v1.json:{name}"), cli_str.to_string()));
        }

        // 2. Every inline code span in rust/devmap-cli/skills/*/SKILL.md.
        let skills_dir = repo_root.join("rust/devmap-cli/skills");
        let mut skill_count = 0usize;
        for entry in std::fs::read_dir(&skills_dir)
            .unwrap_or_else(|e| panic!("read {}: {e}", skills_dir.display()))
        {
            let skill_path = entry.expect("dir entry").path().join("SKILL.md");
            if !skill_path.is_file() {
                continue;
            }
            skill_count += 1;
            let label = skill_path
                .strip_prefix(&repo_root)
                .unwrap_or(&skill_path)
                .display()
                .to_string();
            let text = std::fs::read_to_string(&skill_path)
                .unwrap_or_else(|e| panic!("read {}: {e}", skill_path.display()));
            let mut in_fence = false;
            for line in text.lines() {
                let trimmed = line.trim_start();
                if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                    in_fence = !in_fence;
                    continue;
                }
                if in_fence {
                    continue;
                }
                let mut parts = line.split('`');
                parts.next();
                while let (Some(inside), Some(_)) = (parts.next(), parts.next()) {
                    invocations.push((label.clone(), inside.to_string()));
                }
            }
        }
        assert_eq!(
            skill_count, 5,
            "expected 5 DevMap skills under rust/devmap-cli/skills"
        );

        let mut checked = 0usize;
        for (label, span) in invocations {
            for segment in split_pipe_alternatives(&span) {
                let Some(argv) = tokenize_and_substitute_devmap_invocation(segment) else {
                    continue;
                };
                checked += 1;
                match Cli::try_parse_from(&argv) {
                    Ok(_) => {}
                    Err(err)
                        if matches!(
                            err.kind(),
                            clap::error::ErrorKind::DisplayHelp
                                | clap::error::ErrorKind::DisplayVersion
                        ) => {}
                    Err(err) => {
                        panic!(
                            "{label}: devmap invocation `{segment}` (parsed as {argv:?}) failed clap parsing: {err}"
                        );
                    }
                }
            }
        }
        assert!(
            checked >= 40,
            "expected at least 40 devmap invocations across manifest and skills, checked {checked}"
        );
    }

    #[test]
    fn blast_cursor_args_parse_and_validate() {
        let none = commands::BlastCursorArgs { cursor: None };
        assert_eq!(none.parse(), Ok(None));

        let valid = commands::BlastCursorArgs {
            cursor: Some(
                r#"{"depth":2,"after_symbol":"src/a.rs::foo","page_limit":10,"generation_id":3}"#
                    .to_string(),
            ),
        };
        let parsed = valid
            .parse()
            .expect("valid cursor JSON")
            .expect("Some cursor");
        assert_eq!(parsed.depth, 2);
        assert_eq!(parsed.after_symbol.as_deref(), Some("src/a.rs::foo"));
        assert_eq!(parsed.page_limit, Some(10));
        assert_eq!(parsed.generation_id, Some(3));

        let malformed = commands::BlastCursorArgs {
            cursor: Some("{not-json".to_string()),
        };
        assert!(malformed
            .parse()
            .unwrap_err()
            .contains("invalid --cursor JSON"));

        let zero_depth = commands::BlastCursorArgs {
            cursor: Some(r#"{"depth":0}"#.to_string()),
        };
        assert!(zero_depth
            .parse()
            .unwrap_err()
            .contains("depth must be at least 1"));

        let zero_page_limit = commands::BlastCursorArgs {
            cursor: Some(r#"{"depth":1,"page_limit":0}"#.to_string()),
        };
        assert!(zero_page_limit
            .parse()
            .unwrap_err()
            .contains("page_limit must be at least 1"));
    }

    #[test]
    fn cli_validate_refuses_invalid_cursor_and_blast_budget() {
        // impact --cursor without --layers is refused before opening any store.
        let cli = Cli::try_parse_from(["devmap", "impact", "target", "--cursor", r#"{"depth":1}"#])
            .expect("clap parses impact --cursor");
        let err = validate_limits(&cli.command).unwrap_err();
        assert!(err.contains("--cursor requires --layers"), "{err}");

        // impact --layers --no-tests --cursor is refused.
        let cli = Cli::try_parse_from([
            "devmap",
            "impact",
            "target",
            "--layers",
            "--no-tests",
            "--cursor",
            r#"{"depth":1}"#,
        ])
        .expect("clap parses impact --layers --no-tests --cursor");
        let err = validate_limits(&cli.command).unwrap_err();
        assert!(
            err.contains("--cursor cannot be combined with --no-tests"),
            "{err}"
        );

        // explore and affected refuse invalid cursor JSON / bounds.
        let cli =
            Cli::try_parse_from(["devmap", "explore", "target", "--cursor", r#"{"depth":0}"#])
                .expect("clap parses explore --cursor");
        let err = validate_limits(&cli.command).unwrap_err();
        assert!(err.contains("depth must be at least 1"), "{err}");

        let cli = Cli::try_parse_from([
            "devmap",
            "affected",
            "target",
            "--cursor",
            r#"{"depth":1,"page_limit":0}"#,
        ])
        .expect("clap parses affected --cursor");
        let err = validate_limits(&cli.command).unwrap_err();
        assert!(err.contains("page_limit must be at least 1"), "{err}");

        // blast refuses --budget 0 and oversized --budget.
        let cli = Cli::try_parse_from(["devmap", "blast", "--since", "HEAD~1", "--budget", "0"])
            .expect("clap parses blast --budget 0");
        let err = validate_limits(&cli.command).unwrap_err();
        assert!(err.contains("--budget must be at least 1"), "{err}");

        let cli = Cli::try_parse_from([
            "devmap", "blast", "--since", "HEAD~1", "--budget", "9999999",
        ])
        .expect("clap parses blast --budget huge");
        let err = validate_limits(&cli.command).unwrap_err();
        assert!(err.contains("--budget must be at most"), "{err}");

        // blast refusal order: missing --since/--at fails before --budget / --cursor.
        let cli = Cli::try_parse_from(["devmap", "blast", "--budget", "0", "--cursor", "{bad"])
            .expect("clap parses blast without selector");
        let err = validate_limits(&cli.command).unwrap_err();
        assert!(err.contains("blast needs a starting point"), "{err}");

        // command_budget_spec exposes --budget and --cursor on blast, and --cursor on impact/explore/affected.
        let blast_cli =
            Cli::try_parse_from(["devmap", "blast", "--since", "HEAD~1"]).expect("blast cli");
        let blast_spec = blast_cli.command_budget_spec();
        assert!(blast_spec.narrowing_params.contains(&"--budget"));
        assert!(blast_spec.narrowing_params.contains(&"--cursor"));

        for argv in [
            vec!["devmap", "impact", "target", "--layers"],
            vec!["devmap", "explore", "target"],
            vec!["devmap", "affected", "target"],
        ] {
            let parsed = Cli::try_parse_from(argv).expect("cli parses");
            let spec = parsed.command_budget_spec();
            assert!(
                spec.narrowing_params.contains(&"--cursor"),
                "expected --cursor in narrowing_params for {}",
                spec.name
            );
        }
    }
}
