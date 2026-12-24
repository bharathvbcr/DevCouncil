package release

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"reflect"
	"regexp"
	"slices"
	"sort"
	"strings"
	"time"
)

// CompatManifestName is the release asset protocols/release-train/v1.json
// requires of DevCouncil. Its format is protocols/release-compat/v1.schema.json.
const CompatManifestName = "release-compat.json"

// CompatManifestSchemaVersion is the release-compat.json format version.
const CompatManifestSchemaVersion = 1

// releaseTrainRepo is this repository's key in the release train manifest.
const releaseTrainRepo = "DevCouncil"

// CompanionBinaries is every binary release.yml packs into a standalone bundle
// beside devcouncil and devmap. dc-parity is built there too, but only to check
// the bundle; it does not ship.
var CompanionBinaries = []string{"dcstore", "dcverify", "dcgrep", "dcredact", "dc-compat"}

// standaloneTriples is the Rust target each StandaloneTargets entry is built
// for: the runners in build-standalone-bundles compile for their own host.
var standaloneTriples = map[string]string{
	"linux_amd64":  "x86_64-unknown-linux-gnu",
	"linux_arm64":  "aarch64-unknown-linux-gnu",
	"darwin_arm64": "aarch64-apple-darwin",
	"darwin_amd64": "x86_64-apple-darwin",
}

// trainSchemaSources maps each schema name the release train uses to its
// group and key in protocols/schema-versions/v1.json. scripts/stack-docs.mjs
// reads the same pairs.
var trainSchemaSources = map[string][2]string{
	"devmap_store_current":      {"devmap_store", "current_schema_version"},
	"min_reader_schema_version": {"devmap_store", "min_reader_schema_version"},
	"extraction_schema_version": {"devmap_formats", "extraction_schema_version"},
	"dc_store_schema":           {"dc_store", "schema_version"},
	"workbench_schema":          {"dc_store", "workbench_schema"},
	"host_contract_version":     {"devmap_formats", "host_contract_version"},
	"dc_verify_schema":          {"dc_verify", "schema_version"},
}

var (
	commitSHARe = regexp.MustCompile(`^[0-9a-f]{40}$`)
	sha256HexRe = regexp.MustCompile(`^[0-9a-f]{64}$`)
)

// IsCommitSHA reports whether s is a full lowercase commit SHA.
func IsCommitSHA(s string) bool { return commitSHARe.MatchString(s) }

// CompatInstaller is one installer asset and its digest.
type CompatInstaller struct {
	Name   string `json:"name"`
	SHA256 string `json:"sha256"`
}

// CompatArchive is one platform archive, what it holds, and its digest.
type CompatArchive struct {
	Name     string   `json:"name"`
	Target   string   `json:"target"`
	Format   string   `json:"format"`
	Binaries []string `json:"binaries"`
	SHA256   string   `json:"sha256"`
}

// CompatManifest is release-compat.json: what a release was built from, the
// schema versions it speaks, and the digest of every asset it installs from.
type CompatManifest struct {
	SchemaVersion     int               `json:"schema_version"`
	Tag               string            `json:"tag"`
	Version           string            `json:"version"`
	Commit            string            `json:"commit"`
	GeneratedAt       string            `json:"generated_at"`
	Schemas           map[string]any    `json:"schemas"`
	RequiredSchemas   map[string]any    `json:"required_schemas"`
	Installers        []CompatInstaller `json:"installers"`
	Archives          []CompatArchive   `json:"archives"`
	CompanionBinaries []string          `json:"companion_binaries"`
}

func fileSHA256(path string) (string, error) {
	f, err := os.Open(path)
	if err != nil {
		return "", err
	}
	defer f.Close()
	h := sha256.New()
	if _, err := io.Copy(h, f); err != nil {
		return "", err
	}
	return hex.EncodeToString(h.Sum(nil)), nil
}

// assetIndex is every path under the artifacts directory, by base name.
type assetIndex map[string][]string

func indexAssets(dir string) (assetIndex, error) {
	info, err := os.Stat(dir)
	if err != nil {
		return nil, err
	}
	if !info.IsDir() {
		return nil, fmt.Errorf("artifacts path is not a directory: %s", dir)
	}
	index := assetIndex{}
	err = filepath.WalkDir(dir, func(p string, d os.DirEntry, err error) error {
		if err == nil && !d.IsDir() {
			index[d.Name()] = append(index[d.Name()], p)
		}
		return err
	})
	return index, err
}

// digest hashes the one asset called name. Two files with that name are
// refused: a release holds one of them, and which one is not known here.
func (a assetIndex) digest(name string) (string, error) {
	switch paths := a[name]; len(paths) {
	case 0:
		return "", fmt.Errorf("release asset %s is missing", name)
	case 1:
		return fileSHA256(paths[0])
	default:
		return "", fmt.Errorf("release asset %s is ambiguous: %s", name, strings.Join(paths, ", "))
	}
}

// expectedArchives is every archive a release for tag carries, without
// digests. Target, format and binaries follow from the name, so the validator
// compares an entry with this instead of trusting what it says.
func expectedArchives(tag string) []CompatArchive {
	var out []CompatArchive
	for _, name := range RequiredArchives {
		target := strings.TrimPrefix(name, DistPackage+"-")
		archive := CompatArchive{Name: name, Format: "tar.xz", Binaries: []string{"devmap"}}
		if strings.HasSuffix(name, ".zip") {
			archive.Format, archive.Binaries = "zip", []string{"devmap.exe"}
		}
		archive.Target = strings.TrimSuffix(target, "."+archive.Format)
		out = append(out, archive)
	}
	for _, target := range StandaloneTargets {
		out = append(out, CompatArchive{
			Name:     fmt.Sprintf("devcouncil_%s_%s.tar.gz", tag, target),
			Target:   standaloneTriples[target],
			Format:   "tar.gz",
			Binaries: append([]string{"devcouncil", "devmap"}, CompanionBinaries...),
		})
	}
	sort.Slice(out, func(i, j int) bool { return out[i].Name < out[j].Name })
	return out
}

// expectedInstallers is the installer list Inspect requires, sorted.
func expectedInstallers(src Sources) []string {
	distToml, _ := readText(src.DistWorkspacePath)
	names := withDeclaredInstallers(declaredInstallerAssets(distToml))
	sort.Strings(names)
	return names
}

func readJSONFile(path string, into any) error {
	raw, err := os.ReadFile(path)
	if err != nil {
		return err
	}
	if err := json.Unmarshal(raw, into); err != nil {
		return fmt.Errorf("parse %s: %w", path, err)
	}
	return nil
}

// compatSchemas reads the schema versions this checkout owns, and the ones the
// release train requires of it under the train's own names. The two files must
// agree: a train that asks for a number this checkout does not have would be
// answered by a manifest that cannot satisfy it.
func compatSchemas(src Sources) (schemas, required map[string]any, err error) {
	if err := readJSONFile(src.SchemaVersionsPath, &schemas); err != nil {
		return nil, nil, fmt.Errorf("schema versions: %w", err)
	}
	// The train names the schemas a repository must carry as keys into its own
	// top-level table; a repository that lags one says so in schema_overrides.
	var train struct {
		Schemas      map[string]any `json:"schemas"`
		Repositories map[string]struct {
			RequiredSchemaKeys []string `json:"required_schema_keys"`
			SchemaOverrides    map[string]struct {
				Value any `json:"value"`
			} `json:"schema_overrides"`
		} `json:"repositories"`
	}
	if err := readJSONFile(src.ReleaseTrainPath, &train); err != nil {
		return nil, nil, fmt.Errorf("release train: %w", err)
	}
	repo := train.Repositories[releaseTrainRepo]
	if len(repo.RequiredSchemaKeys) == 0 {
		return nil, nil, fmt.Errorf("%s declares no required_schema_keys for %s", src.ReleaseTrainPath, releaseTrainRepo)
	}
	names := slices.Clone(repo.RequiredSchemaKeys)
	sort.Strings(names)
	want := map[string]any{}
	for _, name := range names {
		if _, twice := want[name]; twice {
			return nil, nil, fmt.Errorf("%s lists required schema %s twice for %s", src.ReleaseTrainPath, quote(name), releaseTrainRepo)
		}
		value, ok := train.Schemas[name]
		if over, lagging := repo.SchemaOverrides[name]; lagging {
			value, ok = over.Value, over.Value != nil
		}
		if !ok || value == nil {
			if _, known := trainSchemaSources[name]; !known {
				return nil, nil, fmt.Errorf("%s requires schema %s, which this gate cannot map to %s", src.ReleaseTrainPath, quote(name), src.SchemaVersionsPath)
			}
			return nil, nil, fmt.Errorf("%s requires schema %s but gives it no value", src.ReleaseTrainPath, quote(name))
		}
		want[name] = value
	}
	required = map[string]any{}
	for _, name := range names {
		at, known := trainSchemaSources[name]
		if !known {
			return nil, nil, fmt.Errorf("%s requires schema %s, which this gate cannot map to %s", src.ReleaseTrainPath, quote(name), src.SchemaVersionsPath)
		}
		group, _ := schemas[at[0]].(map[string]any)
		have, ok := group[at[1]]
		if !ok || have == nil {
			return nil, nil, fmt.Errorf("%s has no %s.%s", src.SchemaVersionsPath, at[0], at[1])
		}
		if !reflect.DeepEqual(have, want[name]) {
			return nil, nil, fmt.Errorf("%s requires %s %v, but %s has %v", src.ReleaseTrainPath, name, want[name], src.SchemaVersionsPath, have)
		}
		required[name] = have
	}
	return schemas, required, nil
}

// GenerateCompatManifest describes the release of tag at commit from this
// checkout and the assets in artifactsDir. Every asset a release must carry
// has to be there.
func GenerateCompatManifest(src Sources, tag, commit, artifactsDir string) (*CompatManifest, error) {
	version, reason := ParseTag(tag)
	if reason != "" {
		return nil, errors.New(reason)
	}
	if !IsCommitSHA(commit) {
		return nil, fmt.Errorf("commit %s is not a 40-character lowercase hex SHA", quote(commit))
	}
	schemas, required, err := compatSchemas(src)
	if err != nil {
		return nil, err
	}
	assets, err := indexAssets(artifactsDir)
	if err != nil {
		return nil, err
	}
	m := &CompatManifest{
		SchemaVersion:     CompatManifestSchemaVersion,
		Tag:               tag,
		Version:           version,
		Commit:            commit,
		GeneratedAt:       time.Now().UTC().Format(time.RFC3339),
		Schemas:           schemas,
		RequiredSchemas:   required,
		Archives:          expectedArchives(tag),
		CompanionBinaries: slices.Clone(CompanionBinaries),
	}
	for _, name := range expectedInstallers(src) {
		sum, err := assets.digest(name)
		if err != nil {
			return nil, err
		}
		m.Installers = append(m.Installers, CompatInstaller{Name: name, SHA256: sum})
	}
	for i := range m.Archives {
		if m.Archives[i].SHA256, err = assets.digest(m.Archives[i].Name); err != nil {
			return nil, err
		}
	}
	return m, nil
}

// WriteCompatManifest writes m as indented JSON.
func WriteCompatManifest(path string, m *CompatManifest) error {
	body, err := json.MarshalIndent(m, "", "  ")
	if err != nil {
		return err
	}
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		return err
	}
	return os.WriteFile(path, append(body, '\n'), 0o644)
}

func decodeCompatManifest(raw []byte) (*CompatManifest, error) {
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.DisallowUnknownFields()
	var m CompatManifest
	if err := dec.Decode(&m); err != nil {
		return nil, err
	}
	if _, err := dec.Token(); !errors.Is(err, io.EOF) {
		return nil, errors.New("trailing data after the manifest")
	}
	return &m, nil
}

// ValidateCompatManifest lists every way the manifest at manifestPath differs
// from what this checkout would release as tag, version and commit from the
// assets in artifactsDir. An empty tag or version was not stated by the caller
// and is not compared; commit and artifactsDir are required, since the
// manifest is a claim about both.
func ValidateCompatManifest(src Sources, manifestPath, artifactsDir, tag, version, commit string) []string {
	raw, err := os.ReadFile(manifestPath)
	if err != nil {
		return []string{fmt.Sprintf("cannot read %s: %v", CompatManifestName, err)}
	}
	m, err := decodeCompatManifest(raw)
	if err != nil {
		return []string{fmt.Sprintf("%s is not a valid manifest: %v", manifestPath, err)}
	}

	var errs []string
	fail := func(format string, args ...any) {
		errs = append(errs, CompatManifestName+" "+fmt.Sprintf(format, args...))
	}
	if m.SchemaVersion != CompatManifestSchemaVersion {
		fail("schema_version is %d, expected %d", m.SchemaVersion, CompatManifestSchemaVersion)
	}
	tagVersion, reason := ParseTag(m.Tag)
	if reason != "" {
		fail("has an invalid tag: %s", reason)
	} else if m.Version != tagVersion {
		fail("version %s disagrees with its tag %s", quote(m.Version), quote(m.Tag))
	}
	if tag != "" && m.Tag != tag {
		fail("tag is %s, expected %s", quote(m.Tag), quote(tag))
	}
	if version != "" && m.Version != version {
		fail("version is %s, expected %s", quote(m.Version), quote(version))
	}
	switch {
	case !IsCommitSHA(commit):
		fail("cannot be checked: the release commit %s is not a full SHA", quote(commit))
	case m.Commit != commit:
		fail("commit is %s, expected %s", quote(m.Commit), quote(commit))
	}
	if _, err := time.Parse(time.RFC3339, m.GeneratedAt); err != nil {
		fail("generated_at %s is not RFC 3339", quote(m.GeneratedAt))
	}

	if schemas, required, err := compatSchemas(src); err != nil {
		fail("cannot be checked: %v", err)
	} else {
		if !reflect.DeepEqual(m.Schemas, schemas) {
			fail("schemas disagree with %s", src.SchemaVersionsPath)
		}
		if !reflect.DeepEqual(m.RequiredSchemas, required) {
			fail("required_schemas disagree with %s", src.ReleaseTrainPath)
		}
	}
	if !slices.Equal(m.CompanionBinaries, CompanionBinaries) {
		fail("companion_binaries are %q, expected %q", m.CompanionBinaries, CompanionBinaries)
	}

	assets, err := indexAssets(artifactsDir)
	if err != nil {
		fail("cannot be checked: %v", err)
		return errs
	}
	checkDigest := func(kind, name, sum string) {
		if !sha256HexRe.MatchString(sum) {
			fail("%s %s has an invalid sha256 %s", kind, quote(name), quote(sum))
			return
		}
		got, err := assets.digest(name)
		if err != nil {
			fail("%s %s cannot be checked: %v", kind, quote(name), err)
		} else if got != sum {
			fail("%s %s sha256 mismatch: manifest has %s, the asset has %s", kind, quote(name), sum, got)
		}
	}

	seen := map[string]bool{}
	installers := expectedInstallers(src)
	for _, inst := range m.Installers {
		switch {
		case !slices.Contains(installers, inst.Name):
			fail("lists installer %s, which this release does not ship", quote(inst.Name))
			continue
		case seen[inst.Name]:
			fail("lists installer %s twice", quote(inst.Name))
			continue
		}
		seen[inst.Name] = true
		checkDigest("installer", inst.Name, inst.SHA256)
	}
	for _, name := range installers {
		if !seen[name] {
			fail("is missing installer %s", quote(name))
		}
	}

	archives := map[string]CompatArchive{}
	for _, archive := range expectedArchives(m.Tag) {
		archives[archive.Name] = archive
	}
	for _, got := range m.Archives {
		want, known := archives[got.Name]
		switch {
		case !known:
			fail("lists archive %s, which this release does not ship", quote(got.Name))
			continue
		case seen[got.Name]:
			fail("lists archive %s twice", quote(got.Name))
			continue
		}
		seen[got.Name] = true
		if got.Target != want.Target {
			fail("archive %s target is %s, expected %s", quote(got.Name), quote(got.Target), quote(want.Target))
		}
		if got.Format != want.Format {
			fail("archive %s format is %s, expected %s", quote(got.Name), quote(got.Format), quote(want.Format))
		}
		if !slices.Equal(got.Binaries, want.Binaries) {
			fail("archive %s binaries are %q, expected %q", quote(got.Name), got.Binaries, want.Binaries)
		}
		checkDigest("archive", got.Name, got.SHA256)
	}
	for _, want := range expectedArchives(m.Tag) {
		if !seen[want.Name] {
			fail("is missing archive %s", quote(want.Name))
		}
	}
	return errs
}
