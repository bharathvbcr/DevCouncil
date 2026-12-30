package release

import (
	"encoding/json"
	"os"
	"path/filepath"
	"reflect"
	"regexp"
	"slices"
	"strings"
	"testing"
)

const (
	compatTag    = "v0.2.0"
	compatCommit = "1d82b1cf63bbdeef76866bcbe1dace41d69eba58"
)

// compatTree is a consistent checkout holding the repository's own schema and
// release-train files, plus every asset a release of it carries.
func compatTree(t *testing.T) (Sources, string) {
	t.Helper()
	dir := scratchTree(t, defaultTree())
	for _, rel := range []string{"protocols/schema-versions/v1.json", "protocols/release-train/v1.json"} {
		write(t, filepath.Join(dir, rel), readFile(t, filepath.Join(repoRoot(t), rel)))
	}
	artifacts := filepath.Join(dir, "artifacts")
	names := slices.Concat(RequiredArchives, RequiredInstallers, RequiredStandaloneBundles(compatTag))
	for _, name := range names {
		write(t, filepath.Join(artifacts, name), "asset:"+name)
	}
	return DefaultSources(dir), artifacts
}

func generated(t *testing.T) (Sources, string, string) {
	t.Helper()
	src, artifacts := compatTree(t)
	m, err := GenerateCompatManifest(src, compatTag, compatCommit, artifacts)
	if err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(artifacts, CompatManifestName)
	if err := WriteCompatManifest(path, m); err != nil {
		t.Fatal(err)
	}
	return src, artifacts, path
}

func validate(src Sources, path, artifacts string) []string {
	return ValidateCompatManifest(src, path, artifacts, compatTag, "0.2.0", compatCommit)
}

func TestCompatManifestRoundTripsAndNamesEveryAsset(t *testing.T) {
	src, artifacts, path := generated(t)
	if errs := validate(src, path, artifacts); len(errs) != 0 {
		t.Fatalf("a generated manifest must validate: %q", errs)
	}
	result := Inspect(src, Options{Tag: compatTag, ArtifactsDir: artifacts, CompatPath: path, Commit: compatCommit, SkipWorkflows: true})
	if len(result.Errors) != 0 {
		t.Fatalf("Inspect: %q", result.Errors)
	}
	var m CompatManifest
	if err := json.Unmarshal([]byte(readFile(t, path)), &m); err != nil {
		t.Fatal(err)
	}
	shapes := map[string][3]string{}
	for _, a := range m.Archives {
		shapes[a.Name] = [3]string{a.Target, a.Format, strings.Join(a.Binaries, " ")}
	}
	const bundle = "devcouncil devmap dcstore dcverify dcgrep dcredact dc-compat"
	mustEqual(t, shapes, map[string][3]string{
		"devmap-cli-x86_64-unknown-linux-gnu.tar.xz":  {"x86_64-unknown-linux-gnu", "tar.xz", "devmap"},
		"devmap-cli-aarch64-unknown-linux-gnu.tar.xz": {"aarch64-unknown-linux-gnu", "tar.xz", "devmap"},
		"devmap-cli-aarch64-apple-darwin.tar.xz":      {"aarch64-apple-darwin", "tar.xz", "devmap"},
		"devmap-cli-x86_64-apple-darwin.tar.xz":       {"x86_64-apple-darwin", "tar.xz", "devmap"},
		"devmap-cli-x86_64-pc-windows-msvc.zip":       {"x86_64-pc-windows-msvc", "zip", "devmap.exe"},
		"devcouncil_v0.2.0_linux_amd64.tar.gz":        {"x86_64-unknown-linux-gnu", "tar.gz", bundle},
		"devcouncil_v0.2.0_linux_arm64.tar.gz":        {"aarch64-unknown-linux-gnu", "tar.gz", bundle},
		"devcouncil_v0.2.0_darwin_arm64.tar.gz":       {"aarch64-apple-darwin", "tar.gz", bundle},
		"devcouncil_v0.2.0_darwin_amd64.tar.gz":       {"x86_64-apple-darwin", "tar.gz", bundle},
	})
}

func TestCompatManifestRefusesEveryEditedField(t *testing.T) {
	src, artifacts, path := generated(t)
	original := readFile(t, path)
	archive := func(m map[string]any) map[string]any { return m["archives"].([]any)[0].(map[string]any) }
	for name, tc := range map[string]struct {
		edit func(map[string]any)
		want string
	}{
		"unknown field":         {func(m map[string]any) { m["extra"] = 1 }, "unknown field"},
		"unknown archive field": {func(m map[string]any) { archive(m)["url"] = "x" }, "unknown field"},
		"format version":        {func(m map[string]any) { m["schema_version"] = 2 }, "schema_version is 2"},
		"tag":                   {func(m map[string]any) { m["tag"] = "v0.2.1" }, "tag is"},
		"tag suffix":            {func(m map[string]any) { m["tag"] = "v0.2.0-rc1" }, "invalid tag"},
		"version":               {func(m map[string]any) { m["version"] = "0.2.1" }, "version is"},
		"another commit":        {func(m map[string]any) { m["commit"] = strings.Repeat("a", 40) }, "commit is"},
		"timestamp":             {func(m map[string]any) { m["generated_at"] = "today" }, "RFC 3339"},
		"schemas": {func(m map[string]any) {
			m["schemas"].(map[string]any)["devmap_store"].(map[string]any)["current_schema_version"] = 1
		}, "schemas disagree"},
		"required schemas":       {func(m map[string]any) { delete(m["required_schemas"].(map[string]any), "dc_store_schema") }, "required_schemas disagree"},
		"empty companion":        {func(m map[string]any) { m["companion_binaries"].([]any)[0] = "" }, "companion_binaries"},
		"extra companion":        {func(m map[string]any) { m["companion_binaries"] = append(m["companion_binaries"].([]any), "") }, "companion_binaries"},
		"archive target":         {func(m map[string]any) { archive(m)["target"] = "riscv64" }, "target is"},
		"archive format":         {func(m map[string]any) { archive(m)["format"] = "zip" }, "format is"},
		"empty archive binary":   {func(m map[string]any) { archive(m)["binaries"].([]any)[0] = "" }, "binaries are"},
		"archive digest":         {func(m map[string]any) { archive(m)["sha256"] = strings.Repeat("0", 64) }, "sha256 mismatch"},
		"malformed digest":       {func(m map[string]any) { archive(m)["sha256"] = "ABC" }, "invalid sha256"},
		"unknown archive":        {func(m map[string]any) { archive(m)["name"] = "other.tar.gz" }, "does not ship"},
		"missing archive":        {func(m map[string]any) { m["archives"] = m["archives"].([]any)[1:] }, "is missing archive"},
		"duplicate archive":      {func(m map[string]any) { m["archives"] = append(m["archives"].([]any), archive(m)) }, "twice"},
		"missing installers":     {func(m map[string]any) { m["installers"] = nil }, "is missing installer"},
		"unknown installer name": {func(m map[string]any) { m["installers"].([]any)[0].(map[string]any)["name"] = "" }, "does not ship"},
	} {
		t.Run(name, func(t *testing.T) {
			var m map[string]any
			if err := json.Unmarshal([]byte(original), &m); err != nil {
				t.Fatal(err)
			}
			tc.edit(m)
			write(t, path, mustJSON(t, m))
			if errs := validate(src, path, artifacts); !anyContains(errs, tc.want) {
				t.Fatalf("want an error containing %q, got %q", tc.want, errs)
			}
		})
	}
	write(t, path, original+"{}")
	if errs := validate(src, path, artifacts); !anyContains(errs, "trailing data") {
		t.Fatalf("trailing data was accepted: %q", errs)
	}
	write(t, path, original)
	if errs := validate(src, path, artifacts); len(errs) != 0 {
		t.Fatalf("the unedited manifest must still validate: %q", errs)
	}
}

func TestCompatManifestNoticesAChangedAssetAndRefusesUncheckableInputs(t *testing.T) {
	src, artifacts, path := generated(t)
	// Neither an unknown commit nor an unreadable asset directory is a pass.
	if errs := ValidateCompatManifest(src, path, artifacts, compatTag, "0.2.0", ""); !anyContains(errs, "cannot be checked", "commit") {
		t.Fatalf("no expected commit: %q", errs)
	}
	if errs := validate(src, path, ""); !anyContains(errs, "cannot be checked") {
		t.Fatalf("no artifacts: %q", errs)
	}
	asset := filepath.Join(artifacts, RequiredInstallers[0])
	write(t, asset, "tampered")
	if errs := validate(src, path, artifacts); !anyContains(errs, RequiredInstallers[0], "sha256 mismatch") {
		t.Fatalf("tampered installer: %q", errs)
	}
	if err := os.Remove(asset); err != nil {
		t.Fatal(err)
	}
	if errs := validate(src, path, artifacts); !anyContains(errs, RequiredInstallers[0], "is missing") {
		t.Fatalf("removed installer: %q", errs)
	}
}

func TestGenerateCompatManifestRefusesAnIncompleteOrAmbiguousRelease(t *testing.T) {
	generate := func(src Sources, tag, commit, artifacts, want string) {
		t.Helper()
		if _, err := GenerateCompatManifest(src, tag, commit, artifacts); err == nil || !strings.Contains(err.Error(), want) {
			t.Fatalf("want an error containing %q, got %v", want, err)
		}
	}
	src, artifacts := compatTree(t)
	generate(src, "v0.2", compatCommit, artifacts, "v0.2")
	generate(src, compatTag, "abc123", artifacts, "40-character")

	// The same name twice: a digest of either would be a guess.
	write(t, filepath.Join(artifacts, "nested", RequiredArchives[0]), "other bytes")
	generate(src, compatTag, compatCommit, artifacts, "ambiguous")
	if err := os.RemoveAll(filepath.Join(artifacts, "nested")); err != nil {
		t.Fatal(err)
	}

	bundle := filepath.Join(artifacts, "devcouncil_v0.2.0_darwin_amd64.tar.gz")
	if err := os.Remove(bundle); err != nil {
		t.Fatal(err)
	}
	generate(src, compatTag, compatCommit, artifacts, "darwin_amd64.tar.gz is missing")
	write(t, bundle, "back")

	train := readFile(t, src.ReleaseTrainPath)
	edit := func(name string, value any) {
		var doc map[string]any
		if err := json.Unmarshal([]byte(train), &doc); err != nil {
			t.Fatal(err)
		}
		// The train keeps each value once, in its top-level table, and a
		// repository lists the keys it requires.
		doc["schemas"].(map[string]any)[name] = value
		repo := doc["repositories"].(map[string]any)["DevCouncil"].(map[string]any)
		if keys := repo["required_schema_keys"].([]any); !slices.Contains(keys, any(name)) {
			repo["required_schema_keys"] = append(keys, name)
		}
		write(t, src.ReleaseTrainPath, mustJSON(t, doc))
	}
	edit("dc_store_schema", 1)
	generate(src, compatTag, compatCommit, artifacts, "requires dc_store_schema 1")
	edit("new_schema", 1)
	generate(src, compatTag, compatCommit, artifacts, "cannot map")
}

// The binaries a manifest claims are the ones release.yml puts in the tarball, with the
// licences of what is compiled into them.
func TestStandaloneBundleContentsMatchTheReleaseWorkflow(t *testing.T) {
	m := regexp.MustCompile(`tar -czf "\$\{OUT_DIR\}/\$\{ASSET\}" -C "\$\{STAGE_DIR\}" (.+)`).FindStringSubmatch(readWorkflow(t, "release.yml"))
	if m == nil {
		t.Fatal("release.yml no longer packs the standalone bundle with the tar line this test reads")
	}
	mustEqual(t, slices.Concat([]string{"devcouncil", "devmap"}, CompanionBinaries, []string{"NOTICE", "LICENSE-MIT", "LICENSE-APACHE"}), strings.Fields(m[1]))
	for _, target := range StandaloneTargets {
		if standaloneTriples[target] == "" {
			t.Errorf("standalone target %s has no Rust triple", target)
		}
	}
}

// The published schema and the Go types name the same fields, and the schema
// asks for every number the release train does.
func TestCompatJSONSchemaNamesTheFieldsTheGateWrites(t *testing.T) {
	type object struct {
		Required   []string          `json:"required"`
		Properties map[string]object `json:"properties"`
		Additional *bool             `json:"additionalProperties"`
	}
	var schema struct {
		object
		Defs map[string]object `json:"$defs"`
	}
	raw := readFile(t, filepath.Join(repoRoot(t), "protocols", "release-compat", "v1.schema.json"))
	if err := json.Unmarshal([]byte(raw), &schema); err != nil {
		t.Fatal(err)
	}
	check := func(label string, o object, v any) {
		t.Helper()
		var fields []string
		for i, typ := 0, reflect.TypeOf(v); i < typ.NumField(); i++ {
			fields = append(fields, typ.Field(i).Tag.Get("json"))
		}
		mustEqual(t, o.Required, fields)
		if len(o.Properties) != len(fields) || o.Additional == nil || *o.Additional {
			t.Errorf("%s: schema must describe exactly the required fields and refuse others", label)
		}
	}
	check("manifest", schema.object, CompatManifest{})
	check("installer", schema.Defs["installer_asset"], CompatInstaller{})
	check("archive", schema.Defs["archive_asset"], CompatArchive{})

	schemas, required, err := compatSchemas(DefaultSources(repoRoot(t)))
	if err != nil {
		t.Fatal(err)
	}
	declared := slices.Clone(schema.Properties["required_schemas"].Required)
	slices.Sort(declared)
	names := make([]string, 0, len(required))
	for name := range required {
		names = append(names, name)
	}
	slices.Sort(names)
	mustEqual(t, declared, names)
	for _, group := range schema.Properties["schemas"].Required {
		have, _ := schemas[group].(map[string]any)
		for _, key := range schema.Properties["schemas"].Properties[group].Required {
			if have[key] == nil {
				t.Errorf("the schema requires %s.%s, which protocols/schema-versions/v1.json does not have", group, key)
			}
		}
	}
}
