import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { describe, it } from "node:test";
import {
  checkResearchLedger,
  detectDefaultOnEnvFlags,
  expectedStudyPathForFlag,
  parseCargoFeatures,
  validateStudyDocument,
} from "./check-research-ledger.mjs";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const REAL_SCHEMA = readFileSync(path.join(REPO_ROOT, "protocols", "research-ledger", "v1.schema.json"), "utf8");

function validStudyMarkdown(title = "Sample Study") {
  return [
    `# ${title}`,
    "",
    "## Pre-stated hypothesis",
    "Prototype improves recall by 5%.",
    "",
    "## Refuting result",
    "Precision drops below baseline.",
    "",
    "## Baseline comparison",
    "Compared against default tree-sitter build.",
    "",
    "## Decision",
    "Active evaluation.",
    "",
    "## Owning-loop handover spec",
    "Owned by devmap-resolve.",
    "",
  ].join("\n");
}

function makeFixture(entries = []) {
  const dir = mkdtempSync(path.join(tmpdir(), "dc-research-ledger-"));
  mkdirSync(path.join(dir, "protocols", "research-ledger"), { recursive: true });
  mkdirSync(path.join(dir, "docs", "research"), { recursive: true });
  writeFileSync(path.join(dir, "protocols", "research-ledger", "v1.schema.json"), REAL_SCHEMA);
  writeFileSync(
    path.join(dir, "docs", "research", "ledger.json"),
    JSON.stringify({ schema_version: 1, repository: "DevCouncil", entries }, null, 2),
  );
  return dir;
}

describe("DevCouncil check-research-ledger", () => {
  it("passes on the real DevCouncil repository with registered legacy studies", () => {
    const res = checkResearchLedger(REPO_ROOT);
    assert.deepEqual(res.errors, []);
    assert.ok(res.entries >= 2, `expected at least 2 legacy entries, got ${res.entries}`);
  });

  it("fails with the missing docs/research/<topic>.md path when an unregistered DEVMAP_EXP_* env var is added to Go or Rust", () => {
    const dir = makeFixture([]);
    try {
      mkdirSync(path.join(dir, "backend", "go_orchestrator", "pkg"), { recursive: true });
      writeFileSync(
        path.join(dir, "backend", "go_orchestrator", "pkg", "exp.go"),
        'package pkg\nimport "os"\nfunc f() bool { return os.Getenv("DEVMAP_EXP_GRAPH_PRUNE") == "1" }\n',
      );
      mkdirSync(path.join(dir, "rust", "devmap-cli", "src"), { recursive: true });
      writeFileSync(
        path.join(dir, "rust", "devmap-cli", "src", "exp.rs"),
        'pub fn g() -> bool { std::env::var("DEVMAP_EXP_FAST_INDEX").is_ok() }\n',
      );

      const res = checkResearchLedger(dir);
      const joined = res.errors.join("\n");
      assert.match(joined, /DEVMAP_EXP_GRAPH_PRUNE/);
      assert.match(joined, /docs\/research\/graph-prune\.md/);
      assert.match(joined, /DEVMAP_EXP_FAST_INDEX/);
      assert.match(joined, /docs\/research\/fast-index\.md/);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("fails with the missing docs/research/<topic>.md path when an unregistered Cargo exp-* feature is declared", () => {
    const dir = makeFixture([]);
    try {
      mkdirSync(path.join(dir, "rust", "devmap-cli"), { recursive: true });
      writeFileSync(
        path.join(dir, "rust", "devmap-cli", "Cargo.toml"),
        '[package]\nname = "devmap-cli"\n\n[features]\ndefault = []\nexp-call-rank = []\n',
      );
      const res = checkResearchLedger(dir);
      const joined = res.errors.join("\n");
      assert.match(joined, /exp-call-rank/);
      assert.match(joined, /docs\/research\/call-rank\.md/);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("rejects enabling any exp-* feature in Cargo default features", () => {
    const parsed = parseCargoFeatures(
      '[features]\ndefault = [\n  "exp-call-rank",\n]\nexp-call-rank = []\n',
    );
    assert.deepEqual(parsed.expFeatures, ["exp-call-rank"]);
    assert.deepEqual(parsed.defaultExpFeatures, ["exp-call-rank"]);

    const dir = makeFixture([
      {
        study_id: "call-rank",
        repository: "DevCouncil",
        flag_name: "exp-call-rank",
        flag_kind: "cargo_feature",
        status: "active",
        hypothesis_summary: "Rank callers.",
        owning_loop: "devmap-query",
        study_path: "docs/research/call-rank.md",
      },
    ]);
    try {
      writeFileSync(path.join(dir, "docs", "research", "call-rank.md"), validStudyMarkdown());
      mkdirSync(path.join(dir, "rust", "devmap-cli"), { recursive: true });
      writeFileSync(
        path.join(dir, "rust", "devmap-cli", "Cargo.toml"),
        '[package]\nname = "devmap-cli"\n\n[features]\ndefault = ["exp-call-rank"]\nexp-call-rank = []\n',
      );
      const res = checkResearchLedger(dir);
      assert.ok(res.errors.some((e) => e.includes("default features must not enable") && e.includes("exp-call-rank")));
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("passes when an active exp-* Cargo feature and DEVMAP_EXP_* env var have valid studies, and fails if dangling after drop", () => {
    const entries = [
      {
        study_id: "call-rank",
        repository: "DevCouncil",
        flag_name: "exp-call-rank",
        flag_kind: "cargo_feature",
        status: "active",
        hypothesis_summary: "Rank callers.",
        owning_loop: "devmap-query",
        study_path: "docs/research/call-rank.md",
      },
    ];
    const dir = makeFixture(entries);
    try {
      writeFileSync(path.join(dir, "docs", "research", "call-rank.md"), validStudyMarkdown());
      mkdirSync(path.join(dir, "rust", "devmap-cli"), { recursive: true });
      writeFileSync(
        path.join(dir, "rust", "devmap-cli", "Cargo.toml"),
        '[package]\nname = "devmap-cli"\n\n[features]\ndefault = []\nexp-call-rank = []\n',
      );
      assert.deepEqual(checkResearchLedger(dir).errors, []);

      // Transition to drop while leaving flag in Cargo.toml -> dangling flag error.
      entries[0].status = "drop";
      writeFileSync(
        path.join(dir, "docs", "research", "ledger.json"),
        JSON.stringify({ schema_version: 1, repository: "DevCouncil", entries }, null, 2),
      );
      const dropped = checkResearchLedger(dir);
      assert.ok(dropped.errors.some((e) => e.includes("dangling experimental") && e.includes("exp-call-rank")));

      // Remove flag from Cargo.toml -> passes cleanly.
      writeFileSync(
        path.join(dir, "rust", "devmap-cli", "Cargo.toml"),
        '[package]\nname = "devmap-cli"\n\n[features]\ndefault = []\n',
      );
      assert.deepEqual(checkResearchLedger(dir).errors, []);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("rejects study documents missing required sections", () => {
    const errs = validateStudyDocument("# Incomplete\n\n## Pre-stated hypothesis\nOnly one section.\n", "docs/research/x.md");
    assert.ok(errs.some((e) => e.includes("Refuting result")));
    assert.ok(errs.some((e) => e.includes("Baseline comparison")));
    assert.ok(errs.some((e) => e.includes("Decision")));
    assert.ok(errs.some((e) => e.includes("Owning-loop handover spec")));
    assert.equal(expectedStudyPathForFlag("DEVMAP_EXP_MY_TOPIC"), "docs/research/my-topic.md");
  });

  it("rejects default-on Rust and Go DEVMAP_EXP_* env flags for active and iterate studies", () => {
    const rustDirectTrue = detectDefaultOnEnvFlags(
      'pub fn on() -> bool { std::env::var("DEVMAP_EXP_FAST_PATH").map(|v| v != "0").unwrap_or(true) }\n',
      "rust/devmap-query/src/fast.rs",
    );
    assert.equal(rustDirectTrue.length, 1);
    assert.equal(rustDirectTrue[0].flag, "DEVMAP_EXP_FAST_PATH");

    const rustEnumDefault = detectDefaultOnEnvFlags(
      [
        'pub const EXP_FOO_ENV: &str = "DEVMAP_EXP_FOO";',
        "#[derive(Default)]",
        "pub enum FooMode { Off, #[default] Hybrid }",
        "pub fn mode() -> FooMode {",
        '    std::env::var(EXP_FOO_ENV).ok().map(|_| FooMode::Hybrid).unwrap_or(FooMode::Hybrid)',
        "}",
      ].join("\n"),
      "rust/devmap-query/src/foo.rs",
    );
    assert.ok(rustEnumDefault.length >= 1);
    assert.equal(rustEnumDefault[0].flag, "DEVMAP_EXP_FOO");

    const rustUnwrapOrDefault = detectDefaultOnEnvFlags(
      [
        'pub const EXP_BAR_ENV: &str = "DEVMAP_EXP_BAR";',
        "#[derive(Default)]",
        "pub enum BarMode { Off, #[default] Enabled }",
        "pub fn mode() -> BarMode {",
        "    std::env::var(EXP_BAR_ENV).ok().map(|_| BarMode::Enabled).unwrap_or_default()",
        "}",
      ].join("\n"),
      "rust/devmap-query/src/bar.rs",
    );
    assert.equal(rustUnwrapOrDefault.length, 1);
    assert.equal(rustUnwrapOrDefault[0].flag, "DEVMAP_EXP_BAR");

    const goNegated = detectDefaultOnEnvFlags(
      'package p\nimport "os"\nfunc on() bool { return os.Getenv("DEVMAP_EXP_GO_OPT") != "0" }\n',
      "backend/go_orchestrator/pkg/opt.go",
    );
    assert.equal(goNegated.length, 1);
    assert.equal(goNegated[0].flag, "DEVMAP_EXP_GO_OPT");

    const dir = makeFixture([
      {
        study_id: "foo-exp",
        repository: "DevCouncil",
        flag_name: "DEVMAP_EXP_FOO",
        flag_kind: "env",
        status: "active",
        hypothesis_summary: "Active test study.",
        owning_loop: "devmap-query",
        study_path: "docs/research/foo-exp.md",
      },
      {
        study_id: "go-opt",
        repository: "DevCouncil",
        flag_name: "DEVMAP_EXP_GO_OPT",
        flag_kind: "env",
        status: "iterate",
        hypothesis_summary: "Iterate test study.",
        owning_loop: "devcouncil-verify",
        study_path: "docs/research/go-opt.md",
      },
    ]);
    try {
      writeFileSync(path.join(dir, "docs", "research", "foo-exp.md"), validStudyMarkdown("Foo"));
      writeFileSync(path.join(dir, "docs", "research", "go-opt.md"), validStudyMarkdown("Go Opt"));
      mkdirSync(path.join(dir, "rust", "devmap-query", "src"), { recursive: true });
      writeFileSync(
        path.join(dir, "rust", "devmap-query", "src", "foo.rs"),
        'pub const EXP_FOO_ENV: &str = "DEVMAP_EXP_FOO";\npub fn on() -> bool { std::env::var(EXP_FOO_ENV).ok().map(|v| v != "0").unwrap_or(true) }\n',
      );
      mkdirSync(path.join(dir, "backend", "go_orchestrator", "pkg"), { recursive: true });
      writeFileSync(
        path.join(dir, "backend", "go_orchestrator", "pkg", "opt.go"),
        'package pkg\nimport "os"\nfunc on() bool { return os.Getenv("DEVMAP_EXP_GO_OPT") != "0" }\n',
      );

      const res = checkResearchLedger(dir);
      const joined = res.errors.join("\n");
      assert.match(joined, /DEVMAP_EXP_FOO.*must default to off/);
      assert.match(joined, /DEVMAP_EXP_GO_OPT.*must default to off/);

      // Flip both to default-off -> passes cleanly.
      writeFileSync(
        path.join(dir, "rust", "devmap-query", "src", "foo.rs"),
        'pub const EXP_FOO_ENV: &str = "DEVMAP_EXP_FOO";\npub fn on() -> bool { std::env::var(EXP_FOO_ENV).ok().is_some_and(|v| v == "1") }\n',
      );
      writeFileSync(
        path.join(dir, "backend", "go_orchestrator", "pkg", "opt.go"),
        'package pkg\nimport "os"\nfunc on() bool { return os.Getenv("DEVMAP_EXP_GO_OPT") == "1" }\n',
      );
      assert.deepEqual(checkResearchLedger(dir).errors, []);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("rejects active Rust env flags whose enum #[default], empty parser branch, or unwrap_or fallback defaults to enabled", () => {
    const dir = makeFixture([
      {
        study_id: "semantic-conflict-prediction",
        repository: "DevCouncil",
        flag_name: "DEVMAP_EXP_SEMANTIC_CONFLICT",
        flag_kind: "env",
        status: "active",
        hypothesis_summary: "Static semantic conflict analysis.",
        owning_loop: "devmap-query",
        study_path: "docs/research/semantic-conflict-prediction.md",
      },
    ]);
    try {
      writeFileSync(
        path.join(dir, "docs", "research", "semantic-conflict-prediction.md"),
        validStudyMarkdown("Semantic Conflict"),
      );
      mkdirSync(path.join(dir, "rust", "devmap-query", "src"), { recursive: true });
      const rustFile = path.join(dir, "rust", "devmap-query", "src", "semantic_conflict.rs");

      // Reproduces the PR #826 default-on Hybrid regression.
      writeFileSync(
        rustFile,
        [
          'pub const EXP_SEMANTIC_CONFLICT_ENV: &str = "DEVMAP_EXP_SEMANTIC_CONFLICT";',
          "#[derive(Default)]",
          "pub enum SemanticConflictMode {",
          "    Off,",
          "    #[default]",
          "    Hybrid,",
          "}",
          "pub fn parse_mode(raw: &str) -> SemanticConflictMode {",
          "    let trimmed = raw.trim();",
          "    if trimmed.is_empty() {",
          "        return SemanticConflictMode::Hybrid;",
          "    }",
          "    SemanticConflictMode::Off",
          "}",
          "pub fn mode() -> SemanticConflictMode {",
          "    std::env::var(EXP_SEMANTIC_CONFLICT_ENV)",
          "        .ok()",
          "        .map(|raw| parse_mode(&raw))",
          "        .unwrap_or(SemanticConflictMode::Hybrid)",
          "}",
        ].join("\n"),
      );

      const res = checkResearchLedger(dir);
      const joined = res.errors.join("\n");
      assert.ok(res.errors.length >= 3, `expected enum, empty-parser, and unwrap_or violations, got: ${joined}`);
      assert.match(joined, /rust\/devmap-query\/src\/semantic_conflict\.rs/);
      assert.match(joined, /DEVMAP_EXP_SEMANTIC_CONFLICT/);
      assert.match(joined, /docs\/research\/semantic-conflict-prediction\.md/);
      assert.match(joined, /#\[default\] on enabled variant Hybrid/);
      assert.match(joined, /defaults to enabled variant SemanticConflictMode::Hybrid/);
      assert.match(joined, /empty env parser branch returns enabled variant SemanticConflictMode::Hybrid/);

      // Remediating to Off passes cleanly.
      writeFileSync(
        rustFile,
        [
          'pub const EXP_SEMANTIC_CONFLICT_ENV: &str = "DEVMAP_EXP_SEMANTIC_CONFLICT";',
          "#[derive(Default)]",
          "pub enum SemanticConflictMode {",
          "    #[default]",
          "    Off,",
          "    Hybrid,",
          "}",
          "pub fn parse_mode(raw: &str) -> SemanticConflictMode {",
          "    let trimmed = raw.trim();",
          "    if trimmed.is_empty() {",
          "        return SemanticConflictMode::Off;",
          "    }",
          "    SemanticConflictMode::Hybrid",
          "}",
          "pub fn mode() -> SemanticConflictMode {",
          "    std::env::var(EXP_SEMANTIC_CONFLICT_ENV)",
          "        .ok()",
          "        .map(|raw| parse_mode(&raw))",
          "        .unwrap_or(SemanticConflictMode::Off)",
          "}",
        ].join("\n"),
      );
      assert.deepEqual(checkResearchLedger(dir).errors, []);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("rejects iterate Rust env flags with default-true unwrap_or fallbacks", () => {
    const dir = makeFixture([
      {
        study_id: "context-pack",
        repository: "DevCouncil",
        flag_name: "DEVMAP_EXP_CONTEXT_PACK",
        flag_kind: "env",
        status: "iterate",
        hypothesis_summary: "Two-channel seeding context pack.",
        owning_loop: "devmap-query",
        study_path: "docs/research/context-pack.md",
      },
    ]);
    try {
      writeFileSync(
        path.join(dir, "docs", "research", "context-pack.md"),
        validStudyMarkdown("Context Pack"),
      );
      mkdirSync(path.join(dir, "rust", "devmap-query", "src"), { recursive: true });
      const rustFile = path.join(dir, "rust", "devmap-query", "src", "context_pack.rs");
      writeFileSync(
        rustFile,
        [
          'pub const EXP_CONTEXT_PACK_ENV: &str = "DEVMAP_EXP_CONTEXT_PACK";',
          "pub fn is_enabled() -> bool {",
          '    std::env::var(EXP_CONTEXT_PACK_ENV).map(|v| v != "0").unwrap_or(true)',
          "}",
        ].join("\n"),
      );

      const res = checkResearchLedger(dir);
      const joined = res.errors.join("\n");
      assert.match(joined, /rust\/devmap-query\/src\/context_pack\.rs/);
      assert.match(joined, /DEVMAP_EXP_CONTEXT_PACK/);
      assert.match(joined, /docs\/research\/context-pack\.md/);
      assert.match(joined, /defaults to true/);

      // Default-off Rust check passes cleanly.
      writeFileSync(
        rustFile,
        [
          'pub const EXP_CONTEXT_PACK_ENV: &str = "DEVMAP_EXP_CONTEXT_PACK";',
          "pub fn is_enabled() -> bool {",
          '    std::env::var(EXP_CONTEXT_PACK_ENV).ok().is_some_and(|v| v == "1")',
          "}",
        ].join("\n"),
      );
      assert.deepEqual(checkResearchLedger(dir).errors, []);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("rejects active Go env flags that default to enabled via opt-out checks or LookupEnv fallbacks", () => {
    const dir = makeFixture([
      {
        study_id: "go-fast-plan",
        repository: "DevCouncil",
        flag_name: "DEVMAP_EXP_GO_FAST_PLAN",
        flag_kind: "env",
        status: "active",
        hypothesis_summary: "Fast Go planning.",
        owning_loop: "devcouncil-core",
        study_path: "docs/research/go-fast-plan.md",
      },
    ]);
    try {
      writeFileSync(
        path.join(dir, "docs", "research", "go-fast-plan.md"),
        validStudyMarkdown("Go Fast Plan"),
      );
      mkdirSync(path.join(dir, "backend", "go_orchestrator", "pkg"), { recursive: true });
      const goFile = path.join(dir, "backend", "go_orchestrator", "pkg", "exp.go");

      // Case 1: os.Getenv(...) != "0"
      writeFileSync(
        goFile,
        [
          "package pkg",
          'import "os"',
          'func enabled() bool { return os.Getenv("DEVMAP_EXP_GO_FAST_PLAN") != "0" }',
        ].join("\n"),
      );
      let res = checkResearchLedger(dir);
      let joined = res.errors.join("\n");
      assert.match(joined, /backend\/go_orchestrator\/pkg\/exp\.go/);
      assert.match(joined, /DEVMAP_EXP_GO_FAST_PLAN/);
      assert.match(joined, /docs\/research\/go-fast-plan\.md/);
      assert.match(joined, /defaults to enabled/);

      // Case 2: os.LookupEnv returning true when !ok
      writeFileSync(
        goFile,
        [
          "package pkg",
          'import "os"',
          'const expFastPlanEnv = "DEVMAP_EXP_GO_FAST_PLAN"',
          "func enabled() bool {",
          "    v, ok := os.LookupEnv(expFastPlanEnv)",
          "    if !ok {",
          "        return true",
          "    }",
          '    return v != "0"',
          "}",
        ].join("\n"),
      );
      res = checkResearchLedger(dir);
      joined = res.errors.join("\n");
      assert.match(joined, /DEVMAP_EXP_GO_FAST_PLAN/);
      assert.match(joined, /os\.LookupEnv defaults to true/);

      // Case 3: default-off Go check passes cleanly.
      writeFileSync(
        goFile,
        [
          "package pkg",
          'import "os"',
          'const expFastPlanEnv = "DEVMAP_EXP_GO_FAST_PLAN"',
          "func enabled() bool {",
          "    v, ok := os.LookupEnv(expFastPlanEnv)",
          "    if !ok {",
          "        return false",
          "    }",
          '    return v == "1" || v == "true"',
          "}",
        ].join("\n"),
      );
      assert.deepEqual(checkResearchLedger(dir).errors, []);

      // Direct unit test for comment stripping (comments mentioning unwrap_or(true) must be ignored).
      const commentedRust = [
        '// std::env::var("DEVMAP_EXP_GO_FAST_PLAN").unwrap_or(true)',
        'pub fn ok() -> bool { std::env::var("DEVMAP_EXP_GO_FAST_PLAN").map(|v| v == "1").unwrap_or(false) }',
      ].join("\n");
      assert.deepEqual(detectDefaultOnEnvFlags(commentedRust, "rust"), []);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});
