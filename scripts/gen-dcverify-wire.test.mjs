import assert from "node:assert/strict";
import fs from "node:fs";
import test from "node:test";
import {
  GO_OUT_PATH,
  RUST_OUT_PATH,
  SCHEMA_PATH,
  generateGo,
  generateRust,
  validateDef,
} from "./gen-dcverify-wire.mjs";

const schema = JSON.parse(fs.readFileSync(SCHEMA_PATH, "utf8"));

test("checked-in Rust and Go wire bindings match protocols/dcverify/v2.schema.json", () => {
  assert.equal(fs.readFileSync(RUST_OUT_PATH, "utf8"), generateRust(schema));
  assert.equal(fs.readFileSync(GO_OUT_PATH, "utf8"), generateGo(schema));
});

test("v2 schema validates canonical health, check, evidence-check, and error envelopes", () => {
  assert.deepEqual(
    validateDef(schema, "health_response", {
      ok: true,
      id: "dcverify",
      component: "dc-verify",
      version: "0.2.5",
      verifier: "dc-verify",
      schema_version: 2,
      evidence_schema_versions: [1],
    }),
    []
  );

  assert.deepEqual(
    validateDef(schema, "check_response", {
      ok: true,
      schema_version: 2,
      files: 1,
      stub_ast_parsed_files: 1,
      runner_hijack_checked: true,
      lean_tcb_checked: false,
      in_scope: ["src/a.go"],
      orphans: [],
      untouched_planned: [],
      findings: [],
      coverage_unmeasured: ["src/a.go"],
      coverage_gaps: [],
      coverage_skipped_by_type: [],
      substance: {
        added_lines: 1,
        substantive_lines: 1,
        trivial: 0,
        moved: 0,
        repeated: 0,
        generated: 0,
        judged: false,
        low: false,
        files: [{ path: "src/a.go", added_lines: 1, substantive_lines: 1 }],
      },
      stub_ast_degraded: [],
      binary_scan_degraded: [{ path: "blob.bin", reason: "refusing to follow a symlink" }],
      checks: [
        { name: "assert_free_test", status: "passed", reason_code: "" },
        { name: "binary_scan", status: "not_run", reason_code: "binary_scan_degraded" },
        { name: "diff_coverage", status: "not_run", reason_code: "coverage_profile_not_supplied" },
        { name: "lean_tcb", status: "not_applicable", reason_code: "no_lean_files" },
        { name: "runner_hijack", status: "passed", reason_code: "" },
        { name: "secret_scan", status: "passed", reason_code: "" },
        { name: "stub_detection", status: "passed", reason_code: "" },
      ],
    }),
    []
  );

  assert.deepEqual(
    validateDef(schema, "evidence_check_response", {
      ok: true,
      evidence_schema_version: 1,
      verdict: "passed",
      contract_sha256: "abc",
      bundle_sha256: "def",
      run_id: "run-1",
      criteria: [{ id: "c1", required: true, verdict: "passed", reason: "ok" }],
      issues: [],
    }),
    []
  );

  assert.deepEqual(
    validateDef(schema, "error_response", {
      ok: false,
      error: "unknown command",
    }),
    []
  );
});

test("v2 schema rejects unknown fields and wrong schema_version", () => {
  const unknownFieldErrs = validateDef(schema, "health_response", {
    ok: true,
    id: "dcverify",
    component: "dc-verify",
    version: "0.2.5",
    verifier: "dc-verify",
    schema_version: 2,
    evidence_schema_versions: [1],
    unexpected: true,
  });
  assert.ok(unknownFieldErrs.some((e) => e.includes('unexpected additional property "unexpected"')));

  const wrongVersionErrs = validateDef(schema, "check_response", {
    ok: true,
    schema_version: 1,
    files: 0,
    stub_ast_parsed_files: 0,
    runner_hijack_checked: true,
    lean_tcb_checked: false,
    in_scope: [],
    orphans: [],
    untouched_planned: [],
    findings: [],
    coverage_unmeasured: [],
    coverage_gaps: [],
    coverage_skipped_by_type: [],
    substance: {
      added_lines: 0,
      substantive_lines: 0,
      trivial: 0,
      moved: 0,
      repeated: 0,
      generated: 0,
      judged: false,
      low: false,
      files: [],
    },
    stub_ast_degraded: [],
    binary_scan_degraded: [],
    checks: [],
  });
  assert.ok(wrongVersionErrs.some((e) => e.includes("expected const 2")));
});
