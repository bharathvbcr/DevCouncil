# Model Routing

> **Architectural boundary:** Upstream agent harness routing (OpenRouter, Vertex AI, Doubleword, Ollama) and local debate role models remain owned by **Manvi**. See [PHASE7_LONG_TAIL.md](https://github.com/bharathvbcr/DevCouncil/blob/b18cea3f23d2df9b3ba9d995a8d7b183aafa923e/docs/PHASE7_LONG_TAIL.md). For hosted pull request reviews inside `devcouncil-app`, DevCouncil embeds a pure-Go AWS Bedrock router (`backend/go_orchestrator/devcouncil/modelrouter`) using AWS SigV4 signing with zero external SDK dependencies.

## Embedded PR Review Routing (`devcouncil/modelrouter`)

- **Interactive slash commands** (`/review`, `/describe`, `/improve`, `/ask`) route to **AWS Bedrock flex inference** (`POST /model/{modelId}/converse` with `serviceTier: {"type": "flex"}`).
- **Large automated pull request reviews** (exceeding the configured diff-byte or changed-file threshold) route to **AWS Bedrock batch inference** (`POST /model-invocation-job` when batch S3 config is set, or batch-tiered Converse).
- **Private repository entitlement**: `devcouncil-app` verifies entitlement via `RelayEntitlementClient` before invoking Bedrock and fails closed when unentitled.
- **Egress scrubbing**: All LLM-generated walkthroughs, replies, and inline suggestions pass through `redact.Scrubber` fail-closed before GitHub API egress.

## Historical Note

The Python `ModelRouter`, `src/devcouncil/llm/model_defaults.yaml`, and the `dev setup` / `dev doctor` / `dev cost` commands were deleted with the Phase 7 orchestrator cut (`3286db5`). `.devcouncil/config.yaml` may still carry a leftover `models:` block from the Python era; the Go host does not read it.

