# Model Routing

> **Architectural boundary:** **DevCouncil** owns cost-tiered pull request review inference (AWS Bedrock `flex` and `batch` tiers) via the shared pure-Go LLM and budget module (`github.com/bharathvbcr/DevCouncil/backend/llm`), while **Manvi** owns interactive agent harnesses, multi-provider session routing (Anthropic, Gemini, OpenRouter, xAI, Ollama, Bedrock), and interactive role models.

## Shared Go LLM & Budget Module

Both `DevCouncil/backend/go_orchestrator` and `Manvi/manvi` import the standalone pure-Go module `github.com/bharathvbcr/DevCouncil/backend/llm`, which provides:

- `llm` — provider-neutral `Provider`, `Request`, `Message`, `Stream`, and `Usage` contracts
- `llm/bedrock` — pure-Go AWS Bedrock Runtime adapter (SigV4 and bearer-token auth, AWS EventStream binary framing, and `flex`/`batch` service tiers)
- `llm/budget` — schema v3 file-backed budget ledger and metered `budget.Provider` wrapper ensuring every provider attempt reserves and settles against hard spend caps
- `llm/transport` — hardened HTTP/SSE transport with admission gating, retry budgets, and stall guards

## Ownership Split

| Concern | Owner | Mechanism |
| --- | --- | --- |
| Deterministic PR static checks (`dcverify`, `devmap`, `dcredact`) | **DevCouncil** (unlimited base tier) | Stage 1 in `devcouncil-app` and default `devcouncil pr-gate` (zero LLM calls) |
| Cost-tiered multi-persona PR review & opt-in auto-fix | **DevCouncil** (metered, hard spend caps) | Stage 2 in `devcouncil-app` and opt-in `devcouncil pr-gate --llm-review` via `devcouncil/prreview` targeting AWS Bedrock `flex`/`batch` tiers |
| Interactive agent harnesses & multi-provider role routing | **Manvi** | `Manvi/manvi` importing `DevCouncil/backend/llm` |

The legacy Python `ModelRouter`, `src/devcouncil/llm/model_defaults.yaml`, and `dev setup` / `dev doctor` / `dev cost` commands remain deleted. Autonomous pull request merging is strictly prohibited across both `devcouncil-app` and `devcouncil pr-gate`.
