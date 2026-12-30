# `smq` — Standalone Semantic Merge Queue CLI

`smq` is a local-first Rust CLI that orchestrates semantic merge batches across
`devmap` and `forge-sched` over subprocess JSON and git bundle IPC. It lives in
its own Cargo workspace (`rust/smq/`) so HTTP and GitHub API dependencies never
enter `devmap-cli` or the core `rust/` workspace.

## Architecture

1. **Plan (`devmap --json merge-queue-plan`)**:
   - Polls ready (open, non-draft) PRs from GitHub or accepts local `--target` refs.
   - Invokes `devmap --json merge-queue-plan` as a bounded subprocess with
     version-checked, fail-closed JSON schema validation.
   - Handles exit codes `0` (clean), `1` (conflicts), and `2` (degraded).
   - On exit code `2`, schema mismatch, or missing `devmap`, falls back cleanly to
     `git merge-tree --write-tree` and FIFO batching.
2. **Speculative Merge (Quarantined Worktree)**:
   - Creates a temporary detached `git worktree` and merges batch targets there,
     never modifying the caller's checkout, branch, or index.
3. **Affected Test Selection (`devmap --json affected`)**:
   - Queries `devmap --json affected` on the speculative merge's changed files.
   - Falls back to the default/full test command when resolution is unavailable,
     incomplete, or truncated.
4. **Execution (`forge-sched` Bundle IPC + Local Fallback)**:
   - Streams a `git bundle` of the speculative commit to
     `forge-sched submit --priority land --bundle` over stdin and waits for completion.
   - Falls back automatically to local test execution inside the quarantined
     worktree when `--local` is set or when Forge is unavailable (exit `69`, `75`,
     `78`, or binary missing).
5. **Binary-Search Bisection**:
   - On batch failure, bisects with binary search to isolate culprit PR(s), land
     healthy subsets, and defer cross-PR interaction failures without false blame.
6. **GitHub Landing & Commit Status**:
   - Lands passing PRs via squash (`PUT /repos/{owner}/{repo}/pulls/{n}/merge`) or
     fast-forward (`PATCH /repos/{owner}/{repo}/git/refs/heads/{base}` with
     `force: false`).
   - Publishes **one consolidated Commit Status** per PR head SHA (`smq/merge-queue`).
   - Persists queue state atomically to `.smq/smq-state.json` (`0600` on Unix).

## Usage

```bash
# Plan compatible batches for local branches (no GitHub mutation)
smq plan --base main --target feat-a --target feat-b

# Dry-run speculative merges, affected tests, and bisection locally
smq run --dry-run --local --base main --target feat-a --target feat-b --test-cmd "cargo test"

# Live run polling GitHub PRs (reads GITHUB_TOKEN or SMQ_GITHUB_TOKEN from env)
smq run --repo owner/repo --base main --merge-method squash --test-cmd "cargo test"

# Inspect persisted state from the most recent run
smq status --json
```

## Security Model

- **Authentication**: Tokens are read exclusively from `SMQ_GITHUB_TOKEN` or
  `GITHUB_TOKEN` environment variables (never CLI flags).
- **Minimal Scopes**: Requires only `pull_requests: write`, `contents: write`
  (for squash/fast-forward landing), and `statuses: write` (for Commit Statuses).
- **Hard Guardrails**: `smq` never force-pushes (`force: false` is hardcoded),
  never closes pull requests, and never deletes remote or local branches.
- **Transport & Redaction**: HTTPS is enforced for `--github-api-base` (except
  `http://127.0.0.1` / `http://localhost` for tests). Tokens and `ghp_`/`github_pat_`
  patterns are redacted from all logs, errors, and persisted state files.
- **Rate Limits**: Handles HTTP `429` and `403` (`X-RateLimit-Remaining: 0` /
  `Retry-After`) and transient `5xx` responses with bounded retry backoff.
