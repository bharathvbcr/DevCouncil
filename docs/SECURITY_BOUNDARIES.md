# Repository input and verification boundaries

Repository contents are input to analysis. They do not authorize executing a
discovered program, writing through a link, reading outside the selected root,
or treating an unexamined check as a pass. These contracts apply to the source
tree; distributing them requires rebuilding and releasing the affected binaries.

## Program selection and verification

`devmap paths` and `doctor` inspect discovered executable identities without
running them. The current process can report its own compiled version; an
external executable reports that execution was skipped. A version comparison
that could not run is not a matching-version assertion.

The Go navigation adapter no longer selects repository-local build outputs
automatically. An explicit `DEVMAP_BINARY` or adapter binary selection still
allows an operator to choose a local build. PATH discovery rejects candidates
whose canonical location is inside the repository, including aliases and
relative PATH entries.

That rejection has one owner, `proc.LookPathOutside`. The host's component
clients — `dcstore`, `devmap` (the `dev map` passthrough, `integrate` and skill
scaffolding), `dcverify` and `dcgrep` — find their program through one
resolver over it, `proc.ResolveComponent`: an explicit override is used or
refused, never replaced; otherwise PATH, then `~/.local/bin` only when PATH has
no candidate at all. A refused PATH candidate is not passed over for the
fallback, and the fallback is held to the same canonical outside-root check.
The resolved path is what runs; a client is never left holding a bare name for
exec to search PATH again. "Inside the repository" means inside its top, not
inside the root a command was handed: run from `repo/backend`, a planted
`repo/tools/bin/devmap` is still refused. The top is found without running
git — the nearest directory above the root holding a `.git` (directory or
file), else the nearest holding a `.devcouncil` directory, else the root — and
the walk stops at the nearest `.git`, so a home directory that is itself a
repository does not swallow `~/.local/bin` for the checkouts beneath it. For
the same reason the `.devcouncil` an installation leaves in the user's home
makes no project of the directories under it, only of the home itself; the Rust
tools' `dc_proc::repository_top` is the same rule. The other checkouts of the
repository, which its worktree records name, are inside as well. When a record
cannot be read, even a moment later, the host takes only a program that the user
can change neither itself nor through a directory or link on the way to it, or
one named explicitly; the refusal names the record and how to mend it. On Windows
the host does not ask who can change a program, and an account that can change
every file, root's, has none it cannot: there one such record stops every search
by name, git's included, until it is mended. The policy gate can refuse the
repair to an agent for the same record, so the user runs it. The host's git
runners (`get_diff`, repository probing and verification's diff) resolve `git`
through `proc.SearchOutside`, which has the same boundary and goes on past what
it refuses.

Containment is decided by identity, not spelling: directories are compared by
file identity, because a filesystem that folds case or Unicode normalization
(APFS, NTFS) gives one directory many names. Every link on the way to a
program is checked, not only where the chain ends: a link the repository
carries, such as `bin/git -> /usr/bin/true`, chooses the program even though
the bytes live outside, and a `true` standing in for git reads as "nothing
changed". A root that does not exist contains nothing, so the command run
against it reports the missing root itself. For every `git` they run, the Rust
kernels refuse what lies inside the repository's top, in
`dc_proc::resolve_outside`, which also refuses a relative or empty PATH entry
(Go's `os/exec` already does; Rust's standard library does not). What it returns is a `dc_proc::Resolved`: the file the link
chain reached, which is the file the boundary check examined and the only
file that runs, together with the name the program was asked for. The name is
kept because a program can decide what it is from its `argv[0]` — rustup's
`~/.cargo/bin/rust-analyzer` is a link to `rustup`, which started as `rustup`
prints its usage and exits — and `Resolved::command` starts the file under
that name. Preserving the name changes nothing about which file executes.


A trusted `git` can still be told to run programs by the repository's own
`.git/config`, which can arrive with the repository. Every git read the host
(`proc.GitCommand`) and the kernels (`dc_proc::git_with_program`) run carries
the same guards, set on the command line where they outrank every config file:
`core.fsmonitor=false`, `core.hooksPath` at the null device and
`log.showSignature=false` before the subcommand, `--no-ext-diff --no-textconv
--no-color` after `diff`, `log` and `show`, and `--no-textconv` after `blame`.
A planted fsmonitor that answers "nothing changed" could otherwise hide a
change as well as run, and `color.ui`/`color.diff=always` colors output even
into a pipe, which hides every section header from a reader parsing it. Filter drivers (`filter.<name>.clean`, which `diff` runs and no flag
disables) are handled by reading the repository's filter config first: every
setting the repository's own scope gives a driver (local or worktree, which
includes files pulled in through `include.path`) is set again on the command
line to the operator's value from system, global or command scope, or to
empty, and the driver's `required` to the operator's value or `false`. Filters
only the operator defines, such as a global git-lfs install, keep running. A
driver name a `-c` argument cannot spell is refused. The same listing also
says whether the repository is a partial clone. It is read once per operation
(`proc.GitSession` in the host): an operation's reads share it, and it is read
again only when the repository's own config files change. It is skipped for
`rev-parse`, `rev-list` and `log`, which never pass working-tree files through
a filter, on a git that honours `GIT_NO_LAZY_FETCH`.

Two more ways a read could run what the repository names are closed the same
way. A partial clone fetches a missing object from its promisor remote on
demand, and the fetch runs `core.sshCommand`, credential helpers and remote
helpers; every git DevCouncil runs gets `GIT_NO_LAZY_FETCH=1`, so a missing
object fails the read loudly — never an empty diff. git honours that variable
from 2.45.0 and in the CVE-2024-32465 maintenance releases (2.39.4, 2.40.2,
2.41.1, 2.42.2, 2.43.4, 2.44.1); 2.44.0 does not. A git that does not honour
it, or whose version cannot be read, still reads an ordinary clone but refuses
a partial clone's read with an error naming its version; `devmap doctor`
prints the git version. And asked whether a submodule is dirty, git runs a
status inside it that runs the submodule's own filters, which the
superproject's listing never sees: `diff` and `status` carry
`--ignore-submodules=dirty`, and the host reports dirty submodules with a
guarded read of each (`proc.GitSession.DirtySubmodules`), its own filters
neutralized, run by the superproject's git.

A revision a caller supplies is never an option to git. dc-regress resolves
every revision with `rev-parse --verify --end-of-options <rev>^{commit}` and
refuses a leading `-` before anything runs, so only an object id reaches
`diff`, `log`, `show` or `blame`; `devmap_blast` and `devmap_suspects` refuse a
`since` beginning with `-` before opening the store. Programs DevMap itself
starts by name — language servers for `--lsp`, `ps` for the stale-server
check, `rm` in the hook's detached build — are resolved outside the repository
or run by absolute path, as is the git `dcrelease` and the golden replay run.

The write
gate already refuses writes under `.git/` in enforce mode; these guards cover a
`.git/config` that arrived with the repository, advisory and off modes, and
agents not routed through the gate. Integration separates the two questions
it used to conflate: the name written into a host config is resolved later by
the host, while the program this process spawns must come from outside the
repository. When no such program is found, DevMap asset composition is skipped
with a note instead of falling back to a bare name. Composed invocations run
under a bounded deadline in their own process group.

Required verification commands use process outcomes. Text such as `no tests
ran`, `SyntaxError`, or `command not found` cannot change a failed process into
a skipped check. A required command that was skipped, could not launch, or had
no runner blocks both enforce and advisory verification. Disabling verification
continues to produce an explicit skipped result. An ordinary test failure keeps
the configured gate policy.

Verification rigor enforces strict information-leak and coverage boundaries:
- **No secret echo in errors:** Verification error reporting never echoes raw
  diff lines, preventing secrets or token fragments present in diffs from leaking
  into error output.
- **Payload-free panic hooks:** Rust and Go panic hooks omit panic payload backtrace
  text, printing only the source file and line to prevent leaking sensitive values.
- **Deep scan coverage:** Secret and stub scanning extends to untracked and recreated
  files, streamed index entries, binary-marked source, and submodule commit-range bytes
  when gitlink pointers move (`proc/gitsubmodules.go`).
- **Opaque stub detection:** The AST stub scanner identifies opaque stubs, stub-scanned
  binary source, and lexer comments using whole-name path matching.
- **Unified walk budget & bounded input:** A single walk deadline bounds all verification
  traversal, and diff/input sizes are bounded (`bounded.rs`).
- **Nested repository refusal:** Verification explicitly refuses nested git repositories
  to prevent submodule escapes.

Lease renewal updates and returns the row authenticated by the supplied lease
identity and token. A concurrent replacement or expiry refuses the renewal;
renewal does not return a new holder's token. Secret detection and redaction
consider every validated occurrence, including a valid token after an invalid
prefix and multiple token families in one string.

## Repository configuration and safety flags

The write gate's own switches — `harness.posture`, `policy.file.mode`,
`policy.command.mode`, `policy.hard_rules.enabled`, the agent-grant flags and
`log.model_visible_assert` — are safety flags in the `flags` catalogue. The
repository's `.devcouncil/config.yaml` is one of the places they are read from,
and it is a file a clone ships and an agent can write, so from that file a
safety flag may only be **tightened**. Each flag declares the order of its
values (`Def.Ladder`: `strict` < `dev` < `yolo`; `enforce` < `advisory` <
`off`; for a bool, its safe value first; for a duration ceiling, shorter is
stricter). A repository value at or before the value it would replace — the
default, or a value an operator-scope layer already set — applies. One after it
refuses the whole file with an error naming the file, each offending line and
key, and the environment variable to use instead; the MCP host then serves
without a write gate and `devcouncil_policy_check_write` answers
`not_initialized` rather than a verdict.

Operator scope keeps full authority: the environment (`MANVI_*`), an operator
config layer a host reads from outside the repository and labels
`ScopeOperator`, and a human `flags set`. A layer that names no scope is held to
the repository rule. Every safety flag away from its safest value is still
listed by `Weakened()` with the layer that set it.

The DevCouncil MCP host rebuilds the write gate whenever
`.devcouncil/config.yaml` changes (`gatescfg.ConfigKey` via `reg.OpenGate` ->
`openAnnouncedGate` in `backend/go_orchestrator/cmd/devcouncil/main.go`), so a
corrected `config.yaml` recovers without a restart, a broken or weakening edit
fails closed (`not_initialized`), and every build/reload prints `WeakenedFlags`
to stderr.

### PR writes and approval tickets (`policy/approval_ticket.go`)

In the strict and dev postures the command gate refuses
`gh pr merge|close|ready|reopen` and mutating `gh api` calls on pull requests;
yolo allows them. It does not refuse `gh pr create`, `review`, `edit` or
`comment` once a task allows the command.

The gate does not read tickets. `policy/approval_ticket.go` is a library with
which a host can check a v1 Ed25519-signed, single-use `ApprovalTicket` before
it runs `create`, `review`, `ready`, `merge`, `close` or `reopen` itself. A
ticket is bound to its `repo` and, through the `plan_digest` SHA-256, to the
action, PR number, `head_oid`, `method` and `delete_branch`
(`DefaultMaxTicketTTL = 1h`, `DefaultClockSkew = 30s`). The `comment` text is
carried but neither signed nor compared, and for actions other than `merge` the
head is compared only when the caller supplies the current one.

## Filesystem operations

Managed guide, graph, session, IPC-lock and writer-lock paths use
`devmap-extract::safe_fs`. Directory traversal and leaf opens refuse symlinks
and Windows reparse points. Writes require regular files with one hard link;
Unix writes also require current-user ownership. Existing guide markers retain
their ownership semantics. Explicit ordinary output paths outside the
repository remain supported.

The final database filename may be a file alias, preserving one canonical
database and writer lock for its spellings. Linked database ancestors are
refused before canonicalization, including MCP repository selection and cache
lookup. WAL/SHM files are checked separately. Permission repair opens and
checks the database and sidecars first, recognizes the database schema, and
adds only the owner's write bit through an owned file handle. Unsupported or
unrecognized stores cannot authorize repair.

Atomic graph publication uses exclusive temporary-file creation and bounded
collision/replacement retries. A preexisting temporary name is neither written
nor removed. IPC runtime ownership is established before making the directory
private or opening its lock. Explicit IPC parent directories retain their
permissions. Session logging failures warn without failing the MCP query;
session reads and rotation return errors for unsafe or unreadable state.

Source reads are separate from managed writes. An in-repository source alias
is supported when its canonical target remains inside the selected repository.
Reads then open that target without following links, require a regular file,
and check identity and metadata around a bounded read. Parent traversal and
outside targets are refused. Stored source spans and graph line coordinates
also require the indexed content hash; changed or unreadable source produces
unavailable evidence and unknown line coordinates.

Go untracked diff collection uses rooted descriptor access and the existing
read policy, preserves native filenames, and refuses links, special files,
secret paths, or a collection exceeding 4096 files / 8 MiB. A refusal is an
explicit diff failure, not an empty successful diff.

Rooted leaf file reads via `safefile.OpenNoFollow` under an `os.Root` sample
the file's identity after open. To accommodate atomic publishers that swap a new
regular file onto the target path between the `Open` and `Lstat` calls, it retries
the open up to 16 attempts, provided both the named entry and opened handle are
regular files. If a symlink, FIFO, or non-regular entry is swapped in during the
race window, it is refused immediately without retrying, and no file descriptor
outlives the refusal.

`devcouncil integrate` reads and writes host configs (`.mcp.json`,
`.cursor/`, `.codex/`) by repository-relative name inside an `os.Root`, using
the same no-follow reader and exclusive writer as `integrate uninstall`: a
symlink at any component is refused rather than followed, and the read is
bounded at 1 MiB. A link at one of those names is left as found, so an outside
file's contents can no longer be merged into a repository config.
`safefile.WriteAtomic` is not a containment boundary: it resolves its parent
through the operating system and guarantees no-follow for the leaf only, so
callers whose path
components come from repository content validate ancestors themselves or hold a
root. The DevMap CLI bounds every host config it inspects at 1 MiB and requires
a regular file, and publishes the Codex `config.toml` through the same atomic
`safe_fs` writer as its JSON siblings. In `devmap-cli`, `installation.rs` reads
`PostToolUse` host settings via `integrate::read_host_config` so `doctor` never blocks
on a symlink to a FIFO, and `write_codex_plugin_assets` runs `preflight_write`
to refuse symlinks before emitting Codex plugin assets.

### `secret_read` program-operand evaluation and relay tokens

The Go policy gate's `command.secret_read` rule (`policy/command_programoperand.go`,
`policy/command_secretread.go`) exempts a search/filter tool's program operand
(`grep -o 'gh:.*'`, `jq .env`) from wildcard-expanded file checks only when the
tool's option table recognizes every option in the clause, the word is not
shell-expanded, and the tool is not `sed` or `awk` (whose program scripts can
open files via `r`/`R`/`w`/`e` or `getline <`, so `sed` and `awk` program operands
are judged as literal paths without wildcard expansion). For `rg` (without
`--no-config`) and the `grep` family, the first operand is also judged as a
literal path without wildcard expansion so `GREP_OPTIONS` / `RIPGREP_CONFIG_PATH`
cannot slip a literal credential file through. In `devmap cache push|pull`,
`GITPULSE_RELAY_TOKEN` is read exclusively from the environment (never argv)
and passed to `curl` via a mode-0600 temporary `--config` file deleted on drop.

### Hosted PR Gate relay egress (`devcouncil-app`)

With `--enable-autofix-intents` (`DEVCOUNCIL_ENABLE_AUTOFIX_INTENTS`), which is off by default and refuses to start
without `--relay-url` (`DEVCOUNCIL_RELAY_URL`) and a relay secret
(`GITPULSE_PR_GATE_APP_SECRET`, or `DEVCOUNCIL_RELAY_TOKEN` when that is unset),
every `pull_request` gate that concludes `failure` POSTs an
HMAC-signed auto-fix intent to the relay's `/v1/pr-gate/autofix-intent`. A
deployment that configured the relay only for entitlements sends none. Merge-group runs and runs short-circuited by deduplication send nothing,
and neither does an app without the flag. A gate that fails for an
infrastructure reason (clone refused, timeout, a tool that could not run) sends
an intent too, with no findings and `blocking_findings` 0; a receiver should not
start a fix from one. The body holds the owner,
repository, PR number, head ref, base and head SHAs, conclusion, and up to 20
blocking or hard-safety findings (path, line, gap type, severity, message). It is
scrubbed fail-closed before it is signed; an intent that cannot be scrubbed is
not sent. The POST starts after the gate's Check Runs are published, is bounded
at 10 seconds inside the job's own `--timeout` deadline, and its errors are
dropped, so the relay cannot change a verdict. It does run before the optional
Manvi review dispatch, which an unresponsive relay can delay by that bound.

### Hosted PR Gate checks (`devcouncil-app`)

**Live progress.** The `devcouncil/pr-gate` and `devcouncil/manvi-review` checks show
the same progress text as the action (described below) while they are
`in_progress`, always in the `animated` style. It needs no permission beyond
`checks: write`. Each progress update is tried once and cannot change the result,
and the result is written only after the last one has ended. If a progress update cannot
be scrubbed it is dropped; a *result* that cannot be scrubbed still becomes a failed
check.

**Newer pushes.** A push to a pull request stops the queued or running gate of the
commit it replaced. If that gate had started, its `devcouncil/pr-gate` check
ends as `cancelled`, which does not satisfy a required check, and none of its findings
are cached, published or sent to the relay. Which push is newer is decided by the
pull request's `updated_at`, not by the order of delivery; if that does not say,
both run. Merge-group runs are never stopped this way.

**Paid reviews.** Just before a Manvi review is dispatched the pull request's live head
is read, and a commit that is no longer the head is not sent. If GitHub cannot be asked, the
review is sent. The same pull request, base and head are dispatched once per 24 hours
and process unless the attempt failed. An entitled review that could not be started
gets a failed `devcouncil/manvi-review` check with a fixed reason; a repository
without the entitlement gets no such check. A draft is gated but not sent for a paid
review: its `devcouncil/manvi-review` check is `action_required`, which does not
satisfy a required check, until marking it ready (`ready_for_review`) starts the review.
A pull request turned back into a draft while its gate runs is still reviewed. A review with no result after
`--review-deadline` (`DEVCOUNCIL_REVIEW_DEADLINE`, default `60m`) is completed as
a failure; a valid result that arrives later replaces it. The deadline is tracked in
memory, so a review that is pending across a restart is not timed out.

**Review results.** A signed record is accepted only if its signature is trusted *and*
its `subject_hash` and `criterion_sha256` match the head and base commits in the
callback (HTTP 422 otherwise), so a review of one change cannot be presented for
another. A callback that names a check opened for a different repository or commit
is refused as well. The check passes only if the isolation probe passed and at least two
reviewers completed. The triage model is not a reviewer, so a review by it alone fails. A
review that does not meet this resolves no thread, and the next push is reviewed in full.
A reviewer that failed beside two that completed does not fail the check, but it shows in
the count (`2 of 3`), no thread is resolved and the next review does not start from that commit.
A failed triage beside two that completed does the same, but is not in the count.
Open findings that name a line become annotations, blockers first,
at most 50, and the check says how many were left out. With
`--enable-inline-review-comments` (which requests `pull_requests: write`) they are
posted as review comments instead, without those already open, if the reviewed commit
is still the head; when GitHub refuses them they are annotations again. A finding
counts as already open only if the earlier comment is at least as severe. All text by
the reviewers is redacted and stripped of active Markdown (mentions, images, HTML,
hidden comments), in turns until neither step changes it, before it is published.
Text that does not settle is withheld. A finding that would come out empty on one
line, as one that starts with a code block can, shows its first readable line, picked
after redaction. The free-form summary
is not covered by the signature, so it comes last in the check.

Once a check shows a verified review, an unsigned error callback for it is answered
with `already_completed` and changes nothing, also when both arrive together. GitHub
adds annotations to those a check already has, so they are sent in one separate
request that is not repeated: if it fails, the check still has its result and lists the
findings, but the annotations may be missing. Both are remembered in memory, for 24
hours and until a restart.

### PR Gate GitHub egress and live progress (`devcouncil pr-gate action`)

Every report and review the PR Gate posts to GitHub passes `dcredact` first and is
not posted if the scrub fails, with **one deliberate exception**: live progress text. That
text is built only from constants in the binary, closed enums (stage, agent
phase), small bounded integers (reviewers, findings), the validated 40-hex head
SHA, and a run URL assembled from validated parts. The state it is rendered from
has no field for a title, branch, path or model output, and any value outside its
set makes rendering fail, so there is nothing to scrub. When the finished static
report is shown under the progress block, that report has already been scrubbed.

What the comment says about the agent review is built the same way, from one enum and
counts. It says how many reviewers finished, counts a reviewer as finished only if the
review says `completed`, and marks the review as degraded when one did not or
when findings were left out over Manvi's limit. A review by the triage model alone is
shown as having no reviewers. Manvi's findings are only in the pull request review.
One that could not be placed on a changed line is listed at the start of the review's
body with its severity, file and first line of text, worst first and at most 50, through the
same redaction and Markdown stripping as the comments. A review body over 60,000
bytes loses its end.

The action input `progress` (`animated`, `text` or `off`; environment variable
`DEVCOUNCIL_PR_GATE_PROGRESS`) selects it. The action defaults to `animated` and
the binary to off. It has an effect only with `post-comment: true`, and only when
the head repository is the base repository: a fork's run still sends GitHub no
request at all. The rules it follows:

- **It cannot change the result.** Every progress request is tried once, from its
  own goroutine; errors are logged and dropped. A GitHub that hangs delays the
  result by less than 10 seconds.
- **It never outlives the result.** The last progress write has ended, or been
  cancelled after its time limit, before the result is written to the same
  comment. The commit status is still posted last.
- **It never overwrites a newer commit's comment.** Each write first reads the pull
  request's live head. If that has moved, neither progress nor the result is
  written to the comment; the status still goes on the commit that was checked.
- **It leaves another run's comment alone.** Two runs can check the same commit.
  Progress is not written over the progress or result of a later run, nor over a
  result that another run posted in the meantime. Each result ends with a hidden
  line that names its commit and run. A run's own result is always written.
- **It never reads as a pass.** If the run ends early, by an error or by SIGINT or
  SIGTERM, the comment says that the review did not finish. A run that is killed
  outright cannot say so, which is why every progress comment carries a footnote.

The `animated` style embeds images from `docs/assets/pr-review/v1/` in this public
repository through `raw.githubusercontent.com`. Their URLs are constants and say
nothing about the pull request.

In `review-mode: manvi-review` the action also passes Manvi, if that version has
the options, the repository, the pull request number and, from the event file at
`GITHUB_EVENT_PATH`, the title (at most 512 bytes) and description (at most 8
KiB). Both are untrusted text by the pull request's author. They are passed as
process arguments, never through a shell, with control characters removed, and
DevCouncil never posts them. Manvi redacts them before sending them to a model,
under the same egress consent as the diff. The review has its own timeout, `review-timeout`
(`DEVCOUNCIL_PR_GATE_REVIEW_TIMEOUT`, default `15m`).

Every review that DevCouncil posts on GitHub is a `COMMENT`, in `advisory` and
`enforce` mode and from the `pr-gate post` job. The commit status carries the
verdict. A `REQUEST_CHANGES` review could block the merge after its findings are
fixed, because nothing withdraws it, and DevCouncil never approves a pull
request. The `event` in the `pr-review.json` artifact can still be
`REQUEST_CHANGES`; one that asks for `APPROVE` is refused.

Manvi reports how far it has got by appending to a file
(`MANVI_REVIEW_PROGRESS_FILE`) that DevCouncil creates in a new private directory
outside the repository. Its content is not trusted. DevCouncil reads at most 64
KiB through the handle it created the file with, ignores any line that is over 512
bytes, of another schema, with an unknown phase or with a count out of range, and
uses the rest only for the progress text above.

Released Manvi versions exit 1 on a flag or a `MANVI_*` variable that they do not
know, so DevCouncil first runs `manvi review --help`, once. It uses
`MANVI_REVIEW_PROGRESS_FILE`, `--timeout`, `--repo`, `--pr`, `--title` and
`--description` only if the help lists them. The help runs in a new empty directory
outside the repository, with the same environment as the review (no GitHub token),
for at most 5 seconds and 64 KiB of output. If it fails, the review runs without
any of them, and the comment shows no reviewer counts.

### Remote DevMap Cache Encryption (`DMC1`)

Remote cache artifacts (`devmap cache pack|unpack|push|pull` in `rust/devmap-cli/src/cache_archive.rs` and `commands/cache.rs`) encrypt `.tar.gz` bundles in authenticated `DMC1` containers:

- **Wire format & cipher:** Fixed 17-byte header (`b"DMC1"` || `1u8` version || 12-byte CSPRNG nonce) followed by RFC 8439 ChaCha20-Poly1305 ciphertext and 16-byte authentication tag.
- **Key derivation & AAD binding:** Per-repo subkey derived via RFC 5869 HKDF-SHA256 (`devmap-cache-hkdf-v1` salt from `DEVMAP_CACHE_ENCRYPTION_KEY`), with AAD authenticating `devmap-cache/v1\0` || `repo_root_hash`.
- **Fail-closed remote operations:** Both `devmap cache push` and `devmap cache pull` refuse plaintext `.tar.gz` archives (`missing DMC1 header` / `must start with DMC1`), missing keys, unsupported container versions, truncated inputs, or tag mismatches (`--allow-plaintext` applies strictly to local offline pack/unpack archives).
- **Default literal stripping & memory hygiene:** Packed cache stores strip source literals unless `--include-literals` is explicitly passed. What a program is called and wired by stays, less any credential shape in it: names (also one computed from a literal), file paths, import paths, route patterns. Every table is listed with what becomes of it (`devmap-store/src/strip.rs`), an unlisted table refuses the export, and the finished file is gone through a second time before it is packed. The next build on an unpacked store reads every file again. Read-side secret-path redaction (`dc_glob::secret_paths`, `dc-redact`) still applies. Key material is zeroized after derivation/use.

These checks protect against hostile repository paths and files. They are not
an operating-system sandbox against a privileged actor or another process
already running with the same user's authority. Cross-platform runtime
qualification must be recorded separately from compilation or macOS tests.

### Git in another session's worktree

A `git -C <path>` command that resolves to a different registered worktree of
the same repository is attributed to that worktree, and the gate refuses it
unless git can only read it or record into it. The allowed subcommands are
`status`, `diff`, `log`, `show`, `whatchanged`, `rev-parse`, `rev-list`,
`merge-base`, `ls-files`, `ls-tree`, `cat-file`, `blame`, `describe`,
`for-each-ref`, `show-ref`, `shortlog`, listing forms of `branch`, `worktree
list`, `stash list` and `stash show`, `apply --check`, `fetch`, `add`, and
`commit` without `--amend`. Every other subcommand is refused with the reason
"in another session's worktree", for a task with or without a declared scope.

The rule is a closed allowlist because the alternatives cannot be complete. The
sibling is judged against the hard rules (secret and restricted paths) and
nothing else: not the caller's plan, not the no-task rule, not the lease holder
of that worktree. The modelled writes (`checkout`, `restore`, `rm`, `mv`,
`clean`) name files that pass those rules, and no write rule models `reset`,
`stash`, `switch`, `merge`, `rebase`, `pull`, `am`, `read-tree`, `update-ref`,
`branch -D` or `worktree remove`, so an allowed `git *` would otherwise match
every one of them through `git -C`. `git apply` names its files inside the
patch, so it is refused as an unjudged write.

What this does not do: `add` and `commit` still write into another session's
index and current branch, `fetch` updates its remote-tracking refs, and the
task model has no worktree field, so a caller's lease cannot be required to
cover the sibling. Those residual permissions are an owner decision recorded on
the task board, not a property this rule establishes. A worktree that is not
registered, or a path that escapes the repository, is refused as before.
The tests are in `gate/git_worktree_gate_test.go`.

## Resource and result contracts

| Surface | Bound and refusal behavior |
|---|---|
| Query source | At most 1 MiB per source; special files cannot block an open |
| API route scan | At most 5000 attempted files, 1 MiB per file, 64 MiB aggregate source, and 2000 retained sites; caller budgets may reduce these limits |
| Handler source analysis | Reuses the route scan's source cache; at most 64 MiB of source charged to distinct handler analyses |
| Session state | Reads capped at 8 MiB; appends check the current log size and a 16 KiB record limit; report directory inventory capped at 4096 entries |
| Resolver ambiguity | Defaults: 4,000,000 candidate visits, 32 MiB retained candidate bytes, 128 MiB conservative repeated JSON evidence bytes |
| Cache directory marker | Only the required 43-byte signature is read; trailing comments remain valid; unreadable/special markers report unexamined coverage |
| Nested parsing | Heritage names, unary callee unwrapping and enclosing callable names use iterative walks that honor the extraction deadline |
| Hook root selection | At most 8 acted-on roots from at most 256 examined payload candidates; reaching either is reported, not trimmed silently |
| Hook SessionStart | 10 s total across every child, each run through the kernel's bounded process boundary with a 64 KiB output cap; a partial pass names how far it got |
| `dcjsoncheck` | Manifest stdin capped at 1 MiB; per-invocation stdout/stderr capture capped at 8 MiB, and exceeding it fails that invocation rather than truncating its evidence; each invocation runs under a wall-clock deadline (default 120 s, `--deadline-secs N`) and a command still alive at it is killed and reported as failed |

The session append size check is not a global reservation across concurrent
writers. The source and resolver limits describe accounted bytes, not a precise
whole-process RSS ceiling. `dcjsoncheck`'s manifest and commands are the
operator's, not repository content.

One bounded runner serves every process boundary in the Rust workspace, and it
lives in `dc-proc` so `dc-verify` and `dc-regress` can use it without
depending on the kernel — `devmap_extract::subprocess` is a re-export of that one
implementation, not a second copy. `dc-proc` also owns the shared `cli`
contract helpers (shared by `dcstore`, `dcverify`, `dcjsoncheck`, and
`dcgrep`) and the bounded `lean_kernel` runner. Its properties are the ones a caller cannot
reliably assemble by hand: a wall-clock deadline, a kill that reaches the
child's whole process group, and both pipes drained concurrently on their own
threads. That last one is load-bearing rather than tidy: a reader that takes
stdout to EOF before touching stderr deadlocks the moment a child fills the
stderr pipe, so hand-rolled capture is not a supported substitute.

### A session child's stderr tail

A session child (`dc_proc::spawn_session`: a language server under `devmap
build --lsp`, `git cat-file --batch` under dc-regress) has its stderr piped
and drained on its own thread to EOF, so a chatty child never blocks on a full
pipe. Only the last `SESSION_STDERR_TAIL_BYTES` (4096) are retained, in
memory, for the life of the session; earlier bytes are counted and discarded.
The tail is never written to a log, a store or the terminal as the child wrote
it. It reaches an operator by one path: `LspDidNotRun::NonZeroExit`, where
`lsp::surface_stderr` passes it through `dc_redact::redact_secrets` (the same
table dc-verify's secret gate and Waylode's — formerly GitPulse's — ledger use), drops the first line
when bytes were dropped (a line cut mid-token matches no credential shape),
and replaces control characters. That redacted text is what the build readout
prints after `last stderr (redacted):` and what `build --json` carries at
`lsp.servers[].stderr_tail`. The tail is read once, after the server is killed
and reaped, by waiting for the drain thread to reach EOF for up to
`SESSION_STDERR_EOF_DEADLINE` (5 s; the wait ends at EOF, so it costs nothing
unless a descendant left the process group and kept the pipe). If the pipe had
not closed by then the readout says `stderr tail incomplete` and the JSON row
carries `stderr_tail_incomplete: true`, so an empty tail from a pipe that never
closed is not reported as a server that said nothing. The bound, the redaction
and the no-raw-logging rule above are unchanged. dc-regress drains its git session's stderr into
the same bounded tail and never reads it; its refusals carry only their own
text.

What the redaction does and does not cover is a property of `dc-redact`, not
of this path: it redacts the credential shapes the table names — vendor
prefixed keys (Anthropic, OpenAI, Stripe, GitHub, GitLab, Slack, AWS access
key ids, Hugging Face, npm, PyPI and the others listed there), bare Google
OAuth tokens and client secrets (`ya29.`, `1//`, `GOCSPX-`), private-key PEM
headers, JSON web tokens, HTTP `Authorization` credentials, passwords inline
in a URL or on a command line, and a value assigned to a key named like a
credential. It does not redact anything else a server may print: absolute
paths (which name the operator's home directory), hostnames, environment
variable values that are not credential-shaped, source text the server echoes,
a key split across two lines, or a PEM body without its header. A server's
stderr is shown only when the server exited, and only its last 4 KiB.

Route scan results carry attempted/read/skipped/unreadable counts and source
bytes. `scan.complete` is false after unreadable, oversized, budget-skipped or
unavailable-handler input. Completeness applies to files named by the graph,
not every file in the working tree. Missing handler evidence produces
`handler_keys: null`, `handler_keys_available: false`, a
`handler_source_unavailable` shape verdict and unknown impact risk. Pattern
matches remain regex evidence, not proof of an API's runtime response.

For Rust embedders, `Resolver::resolve_all` now returns
`Result<ResolutionResult, ResolutionLimitError>`; propagate the error before
analysis or publication. `resolve_all_with_limits` permits explicit budgets.
Repeated ambiguity shares immutable `Arc<[(String, String)]>` candidate data;
the serialized candidate array is unchanged. Limit exhaustion refuses the
whole result instead of sampling candidates and publishing a partial graph.
`is_cache_directory` now returns `io::Result<bool>`, and
`CacheVerdict::Unreadable` must not be treated as outside a cache directory.

Compact graph readers reject repeated structural keys instead of decoding an
ambiguous layout. Both graph HTML pages go through one shell
(`devmap-query/src/page.rs`): the only repository text interpolated into markup
is the `<title>` and the fingerprint comment, both through
`escape::html_escape` (the single escape sink for generated artifacts), and the
payload rides as JSON in a raw-text script element escaped by
`escape::json_script_escape`. The page script (the shared TypeScript package
under `devmap-query/assets/code-map`) puts every name into the DOM as a text
node, never as markup, so a hostile file name is inert structurally; its
controls are built from DOM nodes, not composed strings.

The human-readable CLI reports absent scan coverage as unreported rather than
as complete, matching how the library reads the same field.

## Read-side withholding

The write gate's `SecretPathPatterns` (`policy/file.go`) also bound what the
read tools hand back, because a secret that enters a model's context cannot be
redacted afterwards.

- **`devcouncil_get_diff`.** Tracked and untracked hunks for a path under
  `SecretPathPatterns` are withheld: the section is removed from
  `unified_diff` and the file stays in `files` with `"withheld":
  "secret_path"`. An untracked secret file is listed and never opened; it no
  longer fails the whole result. A path that escapes the root still does. The
  rule is `policy.WithholdSecretDiff`, applied to the text actually returned,
  before truncation; a section with hunks whose names cannot be read is
  withheld too, and so is any text before the first section header, which
  git never writes.
- **Verify.** Lappi, a model, is shown the diff through the same rule.
  `dcverify` still reads the whole diff — it is a local scanner and its secret
  gate exists to see credentials — but a gap built from a finding on a secret
  path carries `withheld: secret_path` in place of the quoted line.
- **`dcgrep`.** `search`, `files` and `rank` refuse a target whose canonical
  path is, or lies inside, a `.git` or `.devcouncil` component below the root
  (case-folded; a worktree's `.git` file and a symlink into either included).
  The walk's own exclusions only reach names below the target.
- **DevMap.** `dc_glob::secret_paths` carries the same list (a test fails
  when it drifts from the Go one). Extraction withholds a secret file's
  literal values, docstrings and string-made references before they reach
  the cache or the store. In every file, texts taken from the source lose what
  is shaped like a `dc_redact` credential. `devmap_extract::secret` decides this
  for every text of an extraction, at any depth. Names and paths stay in a
  secret file, because they are what the index is for: symbols, called commands,
  object keys, HTML ids, import, route and asset paths, and Terraform labels.
  That holds where the source writes one as a string, too. Numbers in source
  text stay as well, such as a default in a signature. Headings are not stored.
  A link to a secret file, or a path through a linked directory, is not indexed
  under that name, only the file under its own. A hard link can't be told. A line that starts like a decorator is withheld as a
  whole. The verb of a route or of a client call stays if it is one of HTTP's;
  any other word there becomes `ANY`. Of a client call neither the keys it reads
  nor the variable it fills stay. Source text keeps only
  what stands outside string literals and comments, and in a language whose
  quotes the module doesn't know, only a single word. An import statement is
  shortened to the module it names, except in Rust, Java and Kotlin, where the
  resolver reads its keywords. A field the module doesn't name is withheld
  completely, and a test fails until it is named.
  In an ordinary file only what looks like a credential is recognised, so treat
  the index like the source it was made from.
  Known limits: an ordinary string in an ordinary file stays, a regular
  expression's text counts as code, and a token made of a known prefix and
  lowercase words only is taken for a name. Each generation write
  scrubs `generation_literals` and `file_payloads` rows for secret paths.
  Rebuild a store written by an older version before relying on this.
  `literals`,
  `search`, `ask` (with `--evidence`), `explore` and `skeleton` mark such
  items `withheld: secret_path` and return no source for them.
  The first build with an extractor that withholds more than the one before
  also cleans the rest of the file: it keeps the latest generation only, sweeps
  the text dictionaries, rebuilds the full-text indexes and rewrites the store,
  so freed pages go as well. That takes free space of about twice the store,
  and once its size on the disk of the temporary folder. Without it, or while
  another process is reading, the build says that the clean-up waits, `devmap
  status --json` has `older_text_pending: true` with the reason in
  `older_text_waits_for` (`null` in both means that it could not tell), no lane
  is based on the store, and the next build tries again. `repo_map.json`,
  `code_graph.json` and `code_graph.compact.json` repeat what the store said,
  so those that exist are written again first; one that cannot be written has
  the clean-up wait. A code graph of DevMap beside a `repo_map.json` of another
  program cannot be written and is deleted. `map.html`, `graph.html`,
  `graph.graphml`, links, files in a linked directory and files that another
  program wrote are left alone. The build names both. A new index beside such
  files goes through the same clean-up. `devmap build --seed-from` and `devmap
  seed --stacked` replace the worktree's own earlier exports without naming
  them; a plain `devmap seed` and `devmap cache unpack` leave them, so delete
  them before. The copy of a store in an
  archive made earlier, in a backup or in a lane's sealed base is not reached,
  nor is a file exported elsewhere: delete those, and seed the lanes again.

## Verification

The project gate is `npm run ci:local`; `rust/verify.sh` adds release worker,
determinism and resource checks beyond its quick mode. Security regressions
live beside their owners (`*_security` tests, `renewal_identity`,
`complete_secret_spans`, `ambiguity_budget`, and `nested_source_limits`), and
in Go beside `integrate_write_security_test.go` and `proc/lookpath_test.go`. The
browser test of the HTML pages (hostile names stay text in every place the page
shows them) requires the explicit browser environment documented in
`rust/devmap-query/tests/tooltip_security.rs`. Child-process tests marked
ignored are invoked by bounded parent tests; running the children alone does
not provide their timeout or stack controls.

Passing these checks establishes the tested boundaries. It does not establish
that every repository file was audited or that every deployed build contains
the fixes.
