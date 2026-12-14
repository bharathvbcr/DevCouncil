package release

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func setupCompatFixture(t *testing.T, tag string) (Sources, string) {
	t.Helper()
	root := t.TempDir()
	schemaPath := filepath.Join(root, "protocols", "schema-versions", "v1.json")
	if err := os.MkdirAll(filepath.Dir(schemaPath), 0o755); err != nil {
		t.Fatal(err)
	}
	schemaBody := `{
  "devmap_store": { "current_schema_version": 34, "min_reader_schema_version": 30 },
  "devmap_formats": { "extraction_schema_version": "118", "code_graph_schema_version": 2, "resolution_reuse_epoch": "16", "stack_lease_format": 2 },
  "dc_store": { "schema_version": 11, "workbench_schema": 18 },
  "dc_verify": { "schema_version": 2, "evidence_schema_version": 1, "schema_path": "protocols/dcverify/v2.schema.json" },
  "dc_evidence": { "schema_version": 1 },
  "dc_grep": { "schema_version": 1, "cache_schema": 4, "lexical_schema": 4, "lexical_store_schema": 4, "lexical_encoded_schema": 1 }
}`
	if err := os.WriteFile(schemaPath, []byte(schemaBody), 0o644); err != nil {
		t.Fatal(err)
	}

	artifactsDir := filepath.Join(root, "artifacts")
	if err := os.MkdirAll(artifactsDir, 0o755); err != nil {
		t.Fatal(err)
	}
	for _, name := range RequiredArchives {
		if err := os.WriteFile(filepath.Join(artifactsDir, name), []byte("archive:"+name), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	for _, name := range RequiredInstallers {
		if err := os.WriteFile(filepath.Join(artifactsDir, name), []byte("installer:"+name), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	bundle := "devcouncil_" + tag + "_linux_amd64.tar.gz"
	if err := os.WriteFile(filepath.Join(artifactsDir, bundle), []byte("bundle:"+bundle), 0o644); err != nil {
		t.Fatal(err)
	}

	src := DefaultSources(root)
	return src, artifactsDir
}

func TestGenerateAndValidateCompatManifestRoundTrip(t *testing.T) {
	const tag = "v0.2.6"
	const commit = "1d82b1cf63bbdeef76866bcbe1dace41d69eba58"
	src, artifactsDir := setupCompatFixture(t, tag)

	m, err := GenerateCompatManifest(src, tag, commit, artifactsDir)
	if err != nil {
		t.Fatalf("GenerateCompatManifest: %v", err)
	}
	if m.SchemaVersion != 1 || m.Tag != tag || m.Version != "0.2.6" || m.Commit != commit {
		t.Fatalf("unexpected header: %+v", m)
	}
	if len(m.Archives) != len(RequiredArchives)+1 {
		t.Fatalf("expected %d archives (4 dist + 1 standalone), got %d", len(RequiredArchives)+1, len(m.Archives))
	}
	if len(m.Installers) != len(RequiredInstallers) {
		t.Fatalf("expected %d installers, got %d", len(RequiredInstallers), len(m.Installers))
	}

	manifestPath := filepath.Join(artifactsDir, CompatManifestName)
	if err := WriteCompatManifest(manifestPath, m); err != nil {
		t.Fatalf("WriteCompatManifest: %v", err)
	}
	if errs := ValidateCompatManifest(src, manifestPath, artifactsDir, tag, "0.2.6"); len(errs) != 0 {
		t.Fatalf("expected valid manifest, got errors: %v", errs)
	}
}

func TestValidateCompatManifestRejectsSchemaDriftAndDigestTampering(t *testing.T) {
	const tag = "v0.2.6"
	const commit = "1d82b1cf63bbdeef76866bcbe1dace41d69eba58"
	src, artifactsDir := setupCompatFixture(t, tag)

	m, err := GenerateCompatManifest(src, tag, commit, artifactsDir)
	if err != nil {
		t.Fatalf("GenerateCompatManifest: %v", err)
	}
	manifestPath := filepath.Join(artifactsDir, CompatManifestName)
	if err := WriteCompatManifest(manifestPath, m); err != nil {
		t.Fatal(err)
	}

	// 1. Mutate an archive on disk so its digest disagrees with release-compat.json.
	tampered := filepath.Join(artifactsDir, RequiredArchives[0])
	if err := os.WriteFile(tampered, []byte("tampered-bytes"), 0o644); err != nil {
		t.Fatal(err)
	}
	errs := ValidateCompatManifest(src, manifestPath, artifactsDir, tag, "0.2.6")
	if len(errs) == 0 || !strings.Contains(strings.Join(errs, "\n"), "sha256 mismatch") {
		t.Fatalf("expected sha256 mismatch error, got: %v", errs)
	}

	// Restore archive, then mutate schema in release-compat.json.
	if err := os.WriteFile(tampered, []byte("archive:"+RequiredArchives[0]), 0o644); err != nil {
		t.Fatal(err)
	}
	raw, err := os.ReadFile(manifestPath)
	if err != nil {
		t.Fatal(err)
	}
	var parsed map[string]any
	if err := json.Unmarshal(raw, &parsed); err != nil {
		t.Fatal(err)
	}
	schemas := parsed["schemas"].(map[string]any)
	devmapStore := schemas["devmap_store"].(map[string]any)
	devmapStore["current_schema_version"] = 22
	mutated, err := json.MarshalIndent(parsed, "", "  ")
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(manifestPath, mutated, 0o644); err != nil {
		t.Fatal(err)
	}
	errs = ValidateCompatManifest(src, manifestPath, artifactsDir, tag, "0.2.6")
	if len(errs) == 0 || !strings.Contains(strings.Join(errs, "\n"), "schemas disagree") {
		t.Fatalf("expected schema disagreement error, got: %v", errs)
	}
}
