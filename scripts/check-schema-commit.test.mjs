import assert from "node:assert/strict";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import {
  classifyCommitText,
  detectSchemaConstantChanges,
  evaluateSchemaCommit,
  validateReleasePleaseManifest,
} from "./check-schema-commit.mjs";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

const SAMPLE_DEVMAP_SCHEMA_DIFF = `diff --git a/rust/devmap-store/src/schema.rs b/rust/devmap-store/src/schema.rs
index 1111111..2222222 100644
--- a/rust/devmap-store/src/schema.rs
+++ b/rust/devmap-store/src/schema.rs
@@ -1914,7 +1914,7 @@
-pub const CURRENT_SCHEMA_VERSION: i32 = 34;
+pub const CURRENT_SCHEMA_VERSION: i32 = 35;
`;

const SAMPLE_ALL_FOUR_DIFF = `diff --git a/rust/devmap-store/src/schema.rs b/rust/devmap-store/src/schema.rs
--- a/rust/devmap-store/src/schema.rs
+++ b/rust/devmap-store/src/schema.rs
-pub const CURRENT_SCHEMA_VERSION: i32 = 34;
+pub const CURRENT_SCHEMA_VERSION: i32 = 35;
diff --git a/rust/dc-store/src/lib.rs b/rust/dc-store/src/lib.rs
--- a/rust/dc-store/src/lib.rs
+++ b/rust/dc-store/src/lib.rs
-pub const SCHEMA_VERSION: u32 = 11;
+pub const SCHEMA_VERSION: u32 = 12;
diff --git a/rust/dc-store/src/workbench/mod.rs b/rust/dc-store/src/workbench/mod.rs
--- a/rust/dc-store/src/workbench/mod.rs
+++ b/rust/dc-store/src/workbench/mod.rs
-pub const WORKBENCH_SCHEMA: i64 = 18;
+pub const WORKBENCH_SCHEMA: i64 = 19;
diff --git a/rust/dc-verify/src/wire_gen.rs b/rust/dc-verify/src/wire_gen.rs
--- a/rust/dc-verify/src/wire_gen.rs
+++ b/rust/dc-verify/src/wire_gen.rs
-pub const SCHEMA_VERSION: u32 = 2;
+pub const SCHEMA_VERSION: u32 = 3;
`;

test("detectSchemaConstantChanges detects all four tracked constants", () => {
  const found = detectSchemaConstantChanges(SAMPLE_ALL_FOUR_DIFF);
  assert.deepEqual(found, [
    { file: "rust/devmap-store/src/schema.rs", constant: "CURRENT_SCHEMA_VERSION" },
    { file: "rust/dc-store/src/lib.rs", constant: "SCHEMA_VERSION" },
    { file: "rust/dc-store/src/workbench/mod.rs", constant: "WORKBENCH_SCHEMA" },
    { file: "rust/dc-verify/src/wire_gen.rs", constant: "SCHEMA_VERSION" },
  ]);
});

test("detectSchemaConstantChanges ignores unrelated edits in tracked files", () => {
  const diff = `diff --git a/rust/devmap-store/src/schema.rs b/rust/devmap-store/src/schema.rs
--- a/rust/devmap-store/src/schema.rs
+++ b/rust/devmap-store/src/schema.rs
@@ -10,3 +10,4 @@
+// Updated comment mentioning CURRENT_SCHEMA_VERSION
`;
  assert.deepEqual(detectSchemaConstantChanges(diff), []);
});

test("classifyCommitText recognizes breaking and minor Conventional Commit markers", () => {
  assert.deepEqual(classifyCommitText("feat!: drop legacy table"), { ok: true, kind: "breaking" });
  assert.deepEqual(classifyCommitText("fix(store)!: incompatible column type"), { ok: true, kind: "breaking" });
  assert.deepEqual(
    classifyCommitText("refactor(store): migrate index\n\nBREAKING CHANGE: requires schema 35"),
    { ok: true, kind: "breaking" },
  );
  assert.deepEqual(
    classifyCommitText("chore: bump\n\nBREAKING-CHANGE: wire schema v3"),
    { ok: true, kind: "breaking" },
  );
  assert.deepEqual(classifyCommitText("feat(store): add nullable column"), { ok: true, kind: "minor" });
  assert.deepEqual(classifyCommitText("feat: add new wire field"), { ok: true, kind: "minor" });

  assert.deepEqual(classifyCommitText("fix(store): bump schema"), { ok: false, kind: null });
  assert.deepEqual(classifyCommitText("chore: update constants"), { ok: false, kind: null });
  assert.deepEqual(classifyCommitText("bump schema to 35"), { ok: false, kind: null });
});

test("evaluateSchemaCommit rejects schema diff without required Conventional Commit indicator", () => {
  const res = evaluateSchemaCommit(SAMPLE_DEVMAP_SCHEMA_DIFF, [
    "fix(store): tweak table layout",
    "chore: follow up",
  ]);
  assert.equal(res.ok, false);
  assert.equal(res.changed.length, 1);
  assert.match(res.reason, /CURRENT_SCHEMA_VERSION/);
  assert.match(res.reason, /VERSIONING\.md/);
});

test("evaluateSchemaCommit accepts breaking or feat commit marker", () => {
  const breaking = evaluateSchemaCommit(SAMPLE_DEVMAP_SCHEMA_DIFF, [
    "fix(store)!: incompatible schema v35",
  ]);
  assert.equal(breaking.ok, true);
  assert.equal(breaking.matchedKind, "breaking");

  const minor = evaluateSchemaCommit(SAMPLE_DEVMAP_SCHEMA_DIFF, [
    "feat(store): additive column in schema v35",
  ]);
  assert.equal(minor.ok, true);
  assert.equal(minor.matchedKind, "minor");
});

test("evaluateSchemaCommit passes when no tracked schema constant changed", () => {
  const res = evaluateSchemaCommit("", ["chore: update README"]);
  assert.equal(res.ok, true);
  assert.deepEqual(res.changed, []);
});

test("validateReleasePleaseManifest passes on this repository", () => {
  assert.deepEqual(validateReleasePleaseManifest(REPO_ROOT), []);
});
