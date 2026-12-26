# Security Impact: Sandboxed Repo-Cache Service, Checkout Leases, and Signing Key Enforcement

This document describes the security boundaries introduced by extracting `RepoCacheManager` and `SnapshotCache` into the dedicated `devcouncil-repocache` service (`backend/go_orchestrator/devcouncil/repocache` and `cmd/devcouncil-repocache`) and wiring stateless `manvi-review-worker` processes to redeem short-lived checkout leases.

## 1. Trust Boundaries and Credential Isolation

| Component | Credentials Held | Network Egress | Untrusted Code Execution |
|---|---|---|---|
| `devcouncil-app` (`prgateapp`) | GitHub App RSA private key, GitHub webhook secret, relay HMAC secret, repo-cache ingress HMAC secret (`DEVCOUNCIL_REPOCACHE_INGRESS_SECRET`), review callback HMAC secret | GitHub API, `gitpulse-relay`, `devcouncil-repocache` ingress | Never runs repo hooks/tests; delegates deterministic PR Gate and review dispatch |
| `devcouncil-repocache` | Ingress HMAC secret, worker HMAC secret (`DEVCOUNCIL_REPOCACHE_WORKER_SECRET`), lease signing secret (`DEVCOUNCIL_REPOCACHE_LEASE_SECRET`); receives per-request GitHub installation token only on `/v1/repo-cache/sync-and-lease` | GitHub git fetch (ingress only) | Hardened git (`core.hooksPath=/dev/null`, `core.fsmonitor=false`, `protocol.file.allow=never` on remote fetches, `submodule.recurse=false`); purges `GIT_ASKPASS` and token files immediately after fetch |
| `manvi-review-worker` | LLM provider credentials (`aws_bedrock` / `anthropic_api`), relay worker HMAC secret, repo-cache worker HMAC secret, persistent Ed25519 signing key (`--signing-key-file`) | `gitpulse-relay`, `devcouncil-repocache` redeem endpoint, consented LLM provider | Refuses startup if `GITHUB_TOKEN`, `GH_TOKEN`, or `DEVCOUNCIL_APP_PRIVATE_KEY_FILE` is set; `AllowVerificationExec: false`, `RunAffectedTests: false`, `AutoFix: nil` |

## 2. Internal API Authentication

All internal HTTP calls to `devcouncil-repocache` use canonical HMAC-SHA256 signatures over:

```text
METHOD "\n" PATH "\n" UNIX_TIMESTAMP "\n" HEX(SHA256(BODY))
```

carried in `X-DevCouncil-Timestamp` and `X-DevCouncil-Signature: sha256=<hex>` with a bounded 5-minute clock skew window and constant-time comparison (`hmac.Equal`).

- `POST /v1/repo-cache/sync-and-lease` is authenticated exclusively with `DEVCOUNCIL_REPOCACHE_INGRESS_SECRET`.
- `POST /v1/repo-cache/redeem` is authenticated with `DEVCOUNCIL_REPOCACHE_WORKER_SECRET` **and** requires a valid checkout lease token signed with `DEVCOUNCIL_REPOCACHE_LEASE_SECRET`.
- Non-loopback URLs must use `https://` (`prgate.IsLoopbackHTTPURL` permits loopback HTTP only for local tests).

## 3. Checkout Lease Token Lifecycle and Tenant Isolation

- **Format**: `base64url(JSON(CheckoutLeaseClaims)) + "." + base64url(HMAC-SHA256(leaseSecret, "devcouncil-repocache-lease-v1\n" + payloadB64))`
- **Scope**: Each lease token is strictly bound to one `(installation_id, owner, repo, base_sha, head_sha)` tuple (plus `job_id` and random 128-bit `lease_id`).
- **TTL**: Defaults to and is hard-capped at `20m` (`MaxCheckoutLeaseTTL`), matching Manvi's `work.review.pr` timeout budget.
- **Validation**:
  - Malformed, tampered, wrong-secret, or expired lease tokens fail closed with **HTTP 401**.
  - Any mismatch in `installation_id`, `owner`, `repo`, `base_sha`, or `head_sha` fails closed with **HTTP 403** (`tenant_mismatch`), preventing cross-tenant or cross-commit replay.
- **On-disk partitioning**: Warm bare mirrors are keyed by `SHA256(installation_id || 0x00 || lower(owner) || 0x00 || lower(repo))` and BaseSHA `devmap.sqlite` snapshots are keyed by `SHA256("snapshot-v1" || installation_id || owner || repo || base_sha || devmap_version || schema_version)`.
- **Merge base certainty**: Mirrors and per-job checkouts hold a bounded history. A merge base is used only when no commit at the shallow boundary could lead to a newer one; otherwise the history is deepened, up to 2000 commits by default, and past that limit the sync, the export and the pull request's checks fail closed. A base branch that merged a very old branch can reach the limit: merge the latest base commit into the pull request, or rebase onto it. That makes the base commit itself the merge base, so older history is not needed.
- **Shared mirror history**: Fetches go through a scratch git directory (`fetch.git` beside `mirror.git`) and never shorten the history other jobs of the same tenant are reading. Evicted mirrors are moved to `trash/` under the cache root before they are deleted.
- **Archive safety**: Exported checkouts strip remote URLs and `FETCH_HEAD`, omit device nodes/FIFOs, and `manvi-review-worker`'s `PrepareCheckout` rejects path traversal (`..`), absolute paths, symlinks escaping the ephemeral job root, and archive size/file-count limits, marks working-tree files read-only (`0444`), verifies `git rev-parse HEAD == job.HeadSHA`, and deletes the ephemeral directory on job completion.

## 4. Ed25519 Signing Key Enforcement

- `manvi-review-worker` requires `--signing-key-file` (or `MANVI_PR_REVIEW_SIGNING_KEY_FILE`) fail-closed at startup. It refuses to start when the flag is missing, unreadable, or invalid, eliminating ephemeral Ed25519 key fallback.
- `devcouncil-app`'s `/callbacks/manvi-review` (`handleReviewCallback`) continues to verify every `dc.ReviewRecord` signature fail-closed against `ReviewSigners` (HTTP 401 on untrusted keys) and requires `dcredact` redaction (HTTP 422 otherwise). The record's `subject_hash` and `criterion_sha256`, which the signature covers, must also be the ones Manvi derives from the callback's `head_sha` and `base_sha` (HTTP 422 `review_record_commit_mismatch`), so a record signed for one change cannot be replayed for another.
