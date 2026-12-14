package release

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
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

// CompatManifestName is the release asset filename uploaded alongside release
// archives and installers.
const CompatManifestName = "release-compat.json"

// CompatManifestSchemaVersion is the current release-compat.json format version.
const CompatManifestSchemaVersion = 1

// CompanionBinaries are the companion analysis binaries packaged in standalone
// release bundles alongside devmap and devcouncil.
var CompanionBinaries = []string{
	"dcstore",
	"dcverify",
	"dcgrep",
}

var (
	commitSHARe = regexp.MustCompile(`^[0-9a-f]{40}$`)
	sha256HexRe = regexp.MustCompile(`^[0-9a-f]{64}$`)
	// Standalone bundle asset name: devcouncil_vX.Y.Z_<os>_<arch>.tar.gz
	standaloneBundleRe = regexp.MustCompile(`^devcouncil_(v[0-9]+\.[0-9]+\.[0-9]+)_([a-z0-9]+)_([a-z0-9]+)\.tar\.gz$`)
)

// CompatInstaller describes one installer asset and its SHA-256 digest.
type CompatInstaller struct {
	Name   string `json:"name"`
	SHA256 string `json:"sha256"`
}

// CompatArchive describes one platform archive asset and its SHA-256 digest.
type CompatArchive struct {
	Name     string   `json:"name"`
	Target   string   `json:"target"`
	Format   string   `json:"format"`
	Binaries []string `json:"binaries"`
	SHA256   string   `json:"sha256"`
}

// CompatManifest is the machine-readable compatibility contract published with
// every DevCouncil GitHub Release.
type CompatManifest struct {
	SchemaVersion     int               `json:"schema_version"`
	Tag               string            `json:"tag"`
	Version           string            `json:"version"`
	Commit            string            `json:"commit"`
	GeneratedAt       string            `json:"generated_at"`
	Schemas           map[string]any    `json:"schemas"`
	Installers        []CompatInstaller `json:"installers"`
	Archives          []CompatArchive   `json:"archives"`
	CompanionBinaries []string          `json:"companion_binaries"`
}

// FileSHA256 returns the lowercase hex SHA-256 digest of the file at path.
func FileSHA256(path string) (string, error) {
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

// indexArtifactFiles maps base filename -> full path for every file under dir.
// If two files share a base name, lexicographically first path wins deterministically.
func indexArtifactFiles(dir string) (map[string]string, error) {
	info, err := os.Stat(dir)
	if err != nil {
		return nil, err
	}
	if !info.IsDir() {
		return nil, fmt.Errorf("artifacts path is not a directory: %s", dir)
	}
	files := map[string]string{}
	err = filepath.WalkDir(dir, func(p string, d os.DirEntry, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		if d.IsDir() {
			return nil
		}
		name := d.Name()
		if existing, ok := files[name]; !ok || p < existing {
			files[name] = p
		}
		return nil
	})
	if err != nil {
		return nil, err
	}
	return files, nil
}

func readSchemaVersionsMap(path string) (map[string]any, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		return nil, fmt.Errorf("read schema versions %s: %w", path, err)
	}
	var out map[string]any
	if err := json.Unmarshal(raw, &out); err != nil {
		return nil, fmt.Errorf("parse schema versions %s: %w", path, err)
	}
	if len(out) == 0 {
		return nil, fmt.Errorf("schema versions %s is empty", path)
	}
	return out, nil
}

func archiveTargetAndFormat(name string) (target, format string, binaries []string, ok bool) {
	if strings.HasPrefix(name, DistPackage+"-") {
		rest := strings.TrimPrefix(name, DistPackage+"-")
		switch {
		case strings.HasSuffix(rest, ".tar.xz"):
			return strings.TrimSuffix(rest, ".tar.xz"), "tar.xz", []string{"devmap"}, true
		case strings.HasSuffix(rest, ".zip"):
			return strings.TrimSuffix(rest, ".zip"), "zip", []string{"devmap.exe"}, true
		case strings.HasSuffix(rest, ".tar.gz"):
			return strings.TrimSuffix(rest, ".tar.gz"), "tar.gz", []string{"devmap"}, true
		}
	}
	if m := standaloneBundleRe.FindStringSubmatch(name); m != nil {
		osName, arch := m[2], m[3]
		target := standaloneTargetTriple(osName, arch)
		bins := []string{"devcouncil", "devmap", "dcstore", "dcverify", "dcgrep", "dcredact"}
		return target, "tar.gz", bins, true
	}
	return "", "", nil, false
}

func standaloneTargetTriple(osName, arch string) string {
	switch osName + "/" + arch {
	case "linux/amd64":
		return "x86_64-unknown-linux-gnu"
	case "linux/arm64":
		return "aarch64-unknown-linux-gnu"
	case "darwin/arm64":
		return "aarch64-apple-darwin"
	case "darwin/amd64":
		return "x86_64-apple-darwin"
	default:
		return osName + "-" + arch
	}
}

func requiredInstallerList(src Sources) []string {
	required := slices.Clone(RequiredInstallers)
	if distToml, ok := readText(src.DistWorkspacePath); ok && src.DistWorkspacePath != "" {
		for _, asset := range declaredInstallerAssets(distToml) {
			if !slices.Contains(required, asset) {
				required = append(required, asset)
			}
		}
	}
	sort.Strings(required)
	return required
}

// GenerateCompatManifest builds a release-compat.json manifest from the
// checkout's protocols/schema-versions/v1.json and the release assets in
// artifactsDir.
func GenerateCompatManifest(src Sources, tag, commit, artifactsDir string) (*CompatManifest, error) {
	version, reason := ParseTag(tag)
	if reason != "" {
		return nil, fmt.Errorf("invalid release tag: %s", reason)
	}
	commit = strings.ToLower(strings.TrimSpace(commit))
	if !commitSHARe.MatchString(commit) {
		return nil, fmt.Errorf("commit %s must be a 40-character lowercase hex SHA", quote(commit))
	}
	if src.SchemaVersionsPath == "" {
		return nil, fmt.Errorf("schema versions path is not configured")
	}
	schemas, err := readSchemaVersionsMap(src.SchemaVersionsPath)
	if err != nil {
		return nil, err
	}
	files, err := indexArtifactFiles(artifactsDir)
	if err != nil {
		return nil, err
	}

	reqInstallers := requiredInstallerList(src)
	installers := make([]CompatInstaller, 0, len(reqInstallers))
	for _, name := range reqInstallers {
		p, ok := files[name]
		if !ok {
			return nil, fmt.Errorf("missing required installer %s in %s", name, artifactsDir)
		}
		sum, err := FileSHA256(p)
		if err != nil {
			return nil, fmt.Errorf("hash installer %s: %w", name, err)
		}
		installers = append(installers, CompatInstaller{Name: name, SHA256: sum})
	}

	archiveNames := slices.Clone(RequiredArchives)
	// Also include any standalone bundles matching this release tag.
	for name := range files {
		if m := standaloneBundleRe.FindStringSubmatch(name); m != nil && m[1] == tag {
			if !slices.Contains(archiveNames, name) {
				archiveNames = append(archiveNames, name)
			}
		}
	}
	sort.Strings(archiveNames)

	archives := make([]CompatArchive, 0, len(archiveNames))
	for _, name := range archiveNames {
		p, ok := files[name]
		if !ok {
			return nil, fmt.Errorf("missing required archive %s in %s", name, artifactsDir)
		}
		target, format, binaries, ok := archiveTargetAndFormat(name)
		if !ok {
			return nil, fmt.Errorf("unrecognized archive asset name %s", quote(name))
		}
		sum, err := FileSHA256(p)
		if err != nil {
			return nil, fmt.Errorf("hash archive %s: %w", name, err)
		}
		archives = append(archives, CompatArchive{
			Name:     name,
			Target:   target,
			Format:   format,
			Binaries: binaries,
			SHA256:   sum,
		})
	}

	return &CompatManifest{
		SchemaVersion:     CompatManifestSchemaVersion,
		Tag:               tag,
		Version:           version,
		Commit:            commit,
		GeneratedAt:       time.Now().UTC().Format(time.RFC3339),
		Schemas:           schemas,
		Installers:        installers,
		Archives:          archives,
		CompanionBinaries: slices.Clone(CompanionBinaries),
	}, nil
}

// WriteCompatManifest marshals m as indented JSON with a trailing newline.
func WriteCompatManifest(path string, m *CompatManifest) error {
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		return err
	}
	var buf strings.Builder
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	enc.SetIndent("", "  ")
	if err := enc.Encode(m); err != nil {
		return err
	}
	return os.WriteFile(path, []byte(buf.String()), 0o644)
}

// ValidateCompatManifest checks that manifestPath parses as a valid v1
// release-compat.json, matches protocols/schema-versions/v1.json, matches
// expectedTag/expectedVersion (when non-empty), and matches the SHA-256 digest
// of every required and listed archive and installer under artifactsDir.
func ValidateCompatManifest(src Sources, manifestPath, artifactsDir, expectedTag, expectedVersion string) []string {
	raw, err := os.ReadFile(manifestPath)
	if err != nil {
		return []string{fmt.Sprintf("missing release compatibility manifest %s: %v", manifestPath, err)}
	}
	var m CompatManifest
	if err := json.Unmarshal(raw, &m); err != nil {
		return []string{fmt.Sprintf("release compatibility manifest %s is not valid JSON: %v", manifestPath, err)}
	}

	var errs []string
	if m.SchemaVersion != CompatManifestSchemaVersion {
		errs = append(errs, fmt.Sprintf("%s schema_version is %d, expected %d", CompatManifestName, m.SchemaVersion, CompatManifestSchemaVersion))
	}
	tagVersion, reason := ParseTag(m.Tag)
	if reason != "" {
		errs = append(errs, fmt.Sprintf("%s has invalid tag: %s", CompatManifestName, reason))
	}
	if m.Version == "" || (tagVersion != "" && m.Version != tagVersion) {
		errs = append(errs, fmt.Sprintf("%s version %s disagrees with tag %s", CompatManifestName, quote(m.Version), quote(m.Tag)))
	}
	if expectedTag != "" && m.Tag != expectedTag {
		errs = append(errs, fmt.Sprintf("%s tag is %s, expected %s", CompatManifestName, quote(m.Tag), quote(expectedTag)))
	}
	if expectedVersion != "" && m.Version != expectedVersion {
		errs = append(errs, fmt.Sprintf("%s version is %s, expected %s", CompatManifestName, quote(m.Version), quote(expectedVersion)))
	}
	if !commitSHARe.MatchString(m.Commit) {
		errs = append(errs, fmt.Sprintf("%s commit %s is not a 40-character lowercase hex SHA", CompatManifestName, quote(m.Commit)))
	}
	if strings.TrimSpace(m.GeneratedAt) == "" {
		errs = append(errs, CompatManifestName+" is missing generated_at")
	} else if _, err := time.Parse(time.RFC3339, m.GeneratedAt); err != nil {
		errs = append(errs, fmt.Sprintf("%s generated_at %s is not RFC 3339: %v", CompatManifestName, quote(m.GeneratedAt), err))
	}

	// Schema parity against protocols/schema-versions/v1.json.
	if src.SchemaVersionsPath == "" {
		errs = append(errs, "schema versions path is not configured")
	} else {
		wantSchemas, err := readSchemaVersionsMap(src.SchemaVersionsPath)
		if err != nil {
			errs = append(errs, err.Error())
		} else if !reflect.DeepEqual(m.Schemas, wantSchemas) {
			errs = append(errs, fmt.Sprintf("%s schemas disagree with %s", CompatManifestName, src.SchemaVersionsPath))
		}
	}

	for _, bin := range CompanionBinaries {
		if !slices.Contains(m.CompanionBinaries, bin) {
			errs = append(errs, fmt.Sprintf("%s companion_binaries is missing %s", CompatManifestName, quote(bin)))
		}
	}

	var files map[string]string
	if artifactsDir != "" {
		var idxErr error
		files, idxErr = indexArtifactFiles(artifactsDir)
		if idxErr != nil {
			errs = append(errs, fmt.Sprintf("cannot inspect artifacts directory %s: %v", artifactsDir, idxErr))
			return errs
		}
	}

	seenInstallers := map[string]bool{}
	for _, inst := range m.Installers {
		if inst.Name == "" {
			errs = append(errs, CompatManifestName+" has an installer entry with an empty name")
			continue
		}
		if seenInstallers[inst.Name] {
			errs = append(errs, fmt.Sprintf("%s lists duplicate installer %s", CompatManifestName, quote(inst.Name)))
			continue
		}
		seenInstallers[inst.Name] = true
		if !sha256HexRe.MatchString(inst.SHA256) {
			errs = append(errs, fmt.Sprintf("%s installer %s has invalid sha256 %s", CompatManifestName, quote(inst.Name), quote(inst.SHA256)))
			continue
		}
		if files != nil {
			p, ok := files[inst.Name]
			if !ok {
				errs = append(errs, fmt.Sprintf("%s installer %s is absent from %s", CompatManifestName, quote(inst.Name), artifactsDir))
				continue
			}
			got, err := FileSHA256(p)
			if err != nil {
				errs = append(errs, fmt.Sprintf("hash installer %s: %v", inst.Name, err))
			} else if got != inst.SHA256 {
				errs = append(errs, fmt.Sprintf("%s installer %s sha256 mismatch: manifest has %s, disk has %s", CompatManifestName, quote(inst.Name), inst.SHA256, got))
			}
		}
	}
	for _, req := range requiredInstallerList(src) {
		if !seenInstallers[req] {
			errs = append(errs, fmt.Sprintf("%s is missing required installer %s", CompatManifestName, quote(req)))
		}
	}

	seenArchives := map[string]bool{}
	for _, arch := range m.Archives {
		if arch.Name == "" {
			errs = append(errs, CompatManifestName+" has an archive entry with an empty name")
			continue
		}
		if seenArchives[arch.Name] {
			errs = append(errs, fmt.Sprintf("%s lists duplicate archive %s", CompatManifestName, quote(arch.Name)))
			continue
		}
		seenArchives[arch.Name] = true
		if arch.Target == "" {
			errs = append(errs, fmt.Sprintf("%s archive %s has an empty target", CompatManifestName, quote(arch.Name)))
		}
		if arch.Format != "tar.xz" && arch.Format != "tar.gz" && arch.Format != "zip" {
			errs = append(errs, fmt.Sprintf("%s archive %s has unsupported format %s", CompatManifestName, quote(arch.Name), quote(arch.Format)))
		}
		if len(arch.Binaries) == 0 {
			errs = append(errs, fmt.Sprintf("%s archive %s lists no binaries", CompatManifestName, quote(arch.Name)))
		}
		if !sha256HexRe.MatchString(arch.SHA256) {
			errs = append(errs, fmt.Sprintf("%s archive %s has invalid sha256 %s", CompatManifestName, quote(arch.Name), quote(arch.SHA256)))
			continue
		}
		if files != nil {
			p, ok := files[arch.Name]
			if !ok {
				errs = append(errs, fmt.Sprintf("%s archive %s is absent from %s", CompatManifestName, quote(arch.Name), artifactsDir))
				continue
			}
			got, err := FileSHA256(p)
			if err != nil {
				errs = append(errs, fmt.Sprintf("hash archive %s: %v", arch.Name, err))
			} else if got != arch.SHA256 {
				errs = append(errs, fmt.Sprintf("%s archive %s sha256 mismatch: manifest has %s, disk has %s", CompatManifestName, quote(arch.Name), arch.SHA256, got))
			}
		}
	}
	for _, req := range RequiredArchives {
		if !seenArchives[req] {
			errs = append(errs, fmt.Sprintf("%s is missing required archive %s", CompatManifestName, quote(req)))
		}
	}

	return errs
}
