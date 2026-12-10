package components

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"os"
	"path/filepath"
	"slices"
	"sort"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/safefile"
)

// ManifestSchemaVersion is the current install-manifest.json schema version.
// Shared with rust/devmap-cli/src/manifest.rs and pinned by contract tests.
const ManifestSchemaVersion = 1

const (
	manifestLockTimeout = 5 * time.Second
	manifestLockStale   = 30 * time.Second
)

// Manifest is the authoritative declarative installation manifest under
// $PREFIX/share/devcouncil/install-manifest.json.
type Manifest struct {
	SchemaVersion int                        `json:"schema_version"`
	Prefix        string                     `json:"prefix"`
	UpdatedAt     string                     `json:"updated_at,omitempty"`
	Binaries      map[string]BinaryRecord    `json:"binaries"`
	Disabled      []string                   `json:"disabled,omitempty"`
	Workspaces    map[string]WorkspaceRecord `json:"workspaces,omitempty"`
	HostConfigs   map[string]HostConfigRec   `json:"host_configs,omitempty"`
	Plugins       map[string]PluginRecord    `json:"plugins,omitempty"`
}

// BinaryRecord tracks one installed binary, its digest, aliases, and origin.
type BinaryRecord struct {
	Binary      string   `json:"binary"`
	Path        string   `json:"path"`
	SHA256      string   `json:"sha256,omitempty"`
	Version     string   `json:"version,omitempty"`
	Aliases     []string `json:"aliases,omitempty"`
	InstalledAt string   `json:"installed_at,omitempty"`
	Source      string   `json:"source,omitempty"`
	Ref         string   `json:"ref,omitempty"`
}

// WorkspaceRecord tracks a registered workspace's hosts and managed receipts.
type WorkspaceRecord struct {
	Path            string            `json:"path"`
	Hosts           []string          `json:"hosts,omitempty"`
	SkillsHashes    map[string]string `json:"skills_hashes,omitempty"`
	AgentsHashes    map[string]string `json:"agents_hashes,omitempty"`
	LastConvergedAt string            `json:"last_converged_at,omitempty"`
}

// HostConfigRec tracks a host MCP/config target reconciled against the manifest.
type HostConfigRec struct {
	Host       string `json:"host"`
	ConfigPath string `json:"config_path"`
	BinaryPath string `json:"binary_path,omitempty"`
	Workspace  string `json:"workspace,omitempty"`
	UpdatedAt  string `json:"updated_at,omitempty"`
}

// PluginRecord tracks a Claude plugin installation and its deterministic content digest.
type PluginRecord struct {
	Profile       string `json:"profile"`
	Dir           string `json:"dir"`
	Version       string `json:"version,omitempty"`
	ContentSHA256 string `json:"content_sha256,omitempty"`
	Origin        string `json:"origin,omitempty"`
	UpdatedAt     string `json:"updated_at,omitempty"`
}

// ManifestPath returns $PREFIX/share/devcouncil/install-manifest.json.
func ManifestPath(prefix string) string {
	return filepath.Join(prefix, "share", "devcouncil", "install-manifest.json")
}

func manifestLockPath(prefix string) string {
	return filepath.Join(prefix, "share", "devcouncil", "install-manifest.lock")
}

func emptyManifest(prefix string) Manifest {
	return Manifest{
		SchemaVersion: ManifestSchemaVersion,
		Prefix:        prefix,
		Binaries:      map[string]BinaryRecord{},
		Workspaces:    map[string]WorkspaceRecord{},
		HostConfigs:   map[string]HostConfigRec{},
		Plugins:       map[string]PluginRecord{},
	}
}

// LoadManifest reads $PREFIX/share/devcouncil/install-manifest.json strictly
// read-only. If install-manifest.json does not exist yet, it migrates legacy
// components.json (and disabled) in memory without mutating disk.
// A corrupt manifest or corrupt legacy components.json is returned as an error.
func LoadManifest(prefix string) (Manifest, error) {
	m := emptyManifest(prefix)
	mPath := ManifestPath(prefix)
	data, err := os.ReadFile(mPath)
	switch {
	case err == nil:
		var parsed Manifest
		if err := json.Unmarshal(data, &parsed); err != nil {
			m.Disabled = mergeDisabled(prefix, nil)
			return m, fmt.Errorf("install manifest %s is corrupt (%w); fix or remove it, nothing was changed", mPath, err)
		}
		if parsed.SchemaVersion > ManifestSchemaVersion {
			return m, fmt.Errorf("install manifest %s has unsupported schema_version %d (known: %d)", mPath, parsed.SchemaVersion, ManifestSchemaVersion)
		}
		if parsed.Binaries != nil {
			m.Binaries = parsed.Binaries
		}
		if parsed.Workspaces != nil {
			m.Workspaces = parsed.Workspaces
		}
		if parsed.HostConfigs != nil {
			m.HostConfigs = parsed.HostConfigs
		}
		if parsed.Plugins != nil {
			m.Plugins = parsed.Plugins
		}
		m.UpdatedAt = parsed.UpdatedAt
		m.Disabled = mergeDisabled(prefix, parsed.Disabled)
		m.Prefix = prefix
		m.SchemaVersion = ManifestSchemaVersion
		return m, nil
	case !errors.Is(err, fs.ErrNotExist):
		return m, fmt.Errorf("install manifest %s is unreadable: %w", mPath, err)
	}

	// Fall back to legacy components.json on first read (read-only migration).
	legacy, err := loadLegacyComponentsState(prefix)
	if err != nil {
		m.Disabled = legacy.Disabled
		return m, err
	}
	for id, rec := range legacy.Installed {
		binName := filepath.Base(rec.Binary)
		var aliases []string
		if c, ok := Lookup(id); ok {
			binName = c.Binary
			aliases = append([]string(nil), c.Aliases...)
		}
		digest, _ := FileSHA256(rec.Binary)
		m.Binaries[id] = BinaryRecord{
			Binary:      binName,
			Path:        rec.Binary,
			SHA256:      digest,
			Aliases:     aliases,
			InstalledAt: rec.At,
			Source:      rec.Source,
			Ref:         rec.Ref,
		}
	}
	m.Disabled = legacy.Disabled
	m.Prefix = prefix
	m.SchemaVersion = ManifestSchemaVersion
	return m, nil
}

// SaveManifest acquires an inter-process lock and writes install-manifest.json
// atomically via safefile.WriteAtomic. It also updates legacy components.json
// and disabled for backward compatibility with older readers.
func SaveManifest(m Manifest) error {
	saveMu.Lock()
	defer saveMu.Unlock()

	dir := filepath.Dir(ManifestPath(m.Prefix))
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return err
	}

	unlock, err := acquireManifestLock(manifestLockPath(m.Prefix))
	if err != nil {
		return err
	}
	defer unlock()

	return writeManifestLocked(m)
}

func writeManifestLocked(m Manifest) error {
	m.SchemaVersion = ManifestSchemaVersion
	m.UpdatedAt = time.Now().UTC().Format(time.RFC3339)
	m.Disabled = sanitizeDisabled(m.Disabled)
	if m.Binaries == nil {
		m.Binaries = map[string]BinaryRecord{}
	}
	data, err := json.MarshalIndent(m, "", "  ")
	if err != nil {
		return err
	}
	data = append(data, '\n')
	if err := safefile.WriteAtomic(ManifestPath(m.Prefix), data, 0o644); err != nil {
		return err
	}

	// Keep legacy components.json and disabled synchronized for read-only
	// backward compatibility.
	legacy := m.ToLegacyState()
	legacyData, err := json.MarshalIndent(legacy, "", "  ")
	if err != nil {
		return err
	}
	legacyData = append(legacyData, '\n')
	if err := safefile.WriteAtomic(statePath(m.Prefix), legacyData, 0o644); err != nil {
		return err
	}
	body := strings.Join(m.Disabled, "\n")
	if body != "" {
		body += "\n"
	}
	return safefile.WriteAtomic(disabledTextPath(m.Prefix), []byte(body), 0o644)
}

// ToLegacyState projects the manifest onto the legacy components.json struct.
func (m Manifest) ToLegacyState() State {
	st := emptyState(m.Prefix)
	st.Disabled = sanitizeDisabled(m.Disabled)
	for id, rec := range m.Binaries {
		st.Installed[id] = InstallRec{
			Binary: rec.Path,
			At:     rec.InstalledAt,
			Origin: Origin{
				Source: rec.Source,
				Ref:    rec.Ref,
			},
		}
	}
	return st
}

// RecordBinary updates a binary entry in the manifest, computing its SHA-256
// digest if the file exists on disk.
func (m *Manifest) RecordBinary(id, binPath, ver string, from Origin) {
	if m.Binaries == nil {
		m.Binaries = map[string]BinaryRecord{}
	}
	binName := filepath.Base(binPath)
	var aliases []string
	if c, ok := Lookup(id); ok {
		binName = c.Binary
		aliases = append([]string(nil), c.Aliases...)
	}
	digest, _ := FileSHA256(binPath)
	m.Binaries[id] = BinaryRecord{
		Binary:      binName,
		Path:        binPath,
		SHA256:      digest,
		Version:     ver,
		Aliases:     aliases,
		InstalledAt: time.Now().UTC().Format(time.RFC3339),
		Source:      from.Source,
		Ref:         from.Ref,
	}
}

// ForgetBinary removes a binary entry and any disabled mark for id.
func (m *Manifest) ForgetBinary(id string) {
	delete(m.Binaries, id)
	m.Disabled = slices.DeleteFunc(m.Disabled, func(s string) bool { return s == id })
}

// legacyFileReceipt matches the schema of .devcouncil-skills.json and
// .devcouncil-agents.json written by devmap.
type legacyFileReceipt struct {
	Schema int               `json:"schema"`
	Files  map[string]string `json:"files"`
}

// MigrateWorkspaceReceipts reads legacy .devcouncil-skills.json and
// .devcouncil-agents.json from workspaceRoot into m.Workspaces without mutating
// the legacy files. It returns true if any manifest data changed.
func MigrateWorkspaceReceipts(m *Manifest, workspaceRoot string) (bool, error) {
	absRoot, err := filepath.Abs(workspaceRoot)
	if err != nil {
		return false, err
	}
	if m.Workspaces == nil {
		m.Workspaces = map[string]WorkspaceRecord{}
	}
	ws, existed := m.Workspaces[absRoot]
	ws.Path = absRoot
	changed := !existed

	skillsPath := filepath.Join(absRoot, ".devcouncil-skills.json")
	if hashes, ok, err := readLegacyReceipt(skillsPath); err != nil {
		return false, fmt.Errorf("read %s: %w", skillsPath, err)
	} else if ok && !mapsEqual(ws.SkillsHashes, hashes) {
		ws.SkillsHashes = hashes
		changed = true
	}

	agentsPath := filepath.Join(absRoot, ".devcouncil-agents.json")
	if hashes, ok, err := readLegacyReceipt(agentsPath); err != nil {
		return false, fmt.Errorf("read %s: %w", agentsPath, err)
	} else if ok && !mapsEqual(ws.AgentsHashes, hashes) {
		ws.AgentsHashes = hashes
		changed = true
	}

	// Discover integrated hosts from .devcouncil-integrate-<host>.json receipts.
	if entries, err := os.ReadDir(absRoot); err == nil {
		for _, entry := range entries {
			name := entry.Name()
			if !strings.HasPrefix(name, ".devcouncil-integrate-") || !strings.HasSuffix(name, ".json") {
				continue
			}
			host := strings.TrimSuffix(strings.TrimPrefix(name, ".devcouncil-integrate-"), ".json")
			if host != "" && !slices.Contains(ws.Hosts, host) {
				ws.Hosts = append(ws.Hosts, host)
				sort.Strings(ws.Hosts)
				changed = true
			}
		}
	}

	if changed {
		m.Workspaces[absRoot] = ws
	}
	return changed, nil
}

func readLegacyReceipt(path string) (map[string]string, bool, error) {
	data, err := os.ReadFile(path)
	if err != nil {
		if errors.Is(err, fs.ErrNotExist) {
			return nil, false, nil
		}
		return nil, false, err
	}
	var rec legacyFileReceipt
	if err := json.Unmarshal(data, &rec); err != nil {
		return nil, false, err
	}
	out := make(map[string]string, len(rec.Files))
	for k, v := range rec.Files {
		out[k] = v
	}
	return out, true, nil
}

func mapsEqual(a, b map[string]string) bool {
	if len(a) != len(b) {
		return false
	}
	for k, v := range a {
		if bv, ok := b[k]; !ok || bv != v {
			return false
		}
	}
	return true
}

// FileSHA256 computes the lowercase hex SHA-256 digest of path.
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

// ComputePluginContentSHA256 computes a deterministic SHA-256 digest over a
// Claude plugin directory's managed files. Mirrors rust/devmap-cli/src/manifest.rs.
func ComputePluginContentSHA256(pluginDir string) (string, error) {
	var files []string
	err := filepath.WalkDir(pluginDir, func(p string, d fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		if d.IsDir() {
			return nil
		}
		rel, err := filepath.Rel(pluginDir, p)
		if err != nil {
			return err
		}
		files = append(files, filepath.ToSlash(rel))
		return nil
	})
	if err != nil {
		return "", err
	}
	sort.Strings(files)
	h := sha256.New()
	for _, rel := range files {
		data, err := os.ReadFile(filepath.Join(pluginDir, filepath.FromSlash(rel)))
		if err != nil {
			return "", err
		}
		fh := sha256.Sum256(data)
		fmt.Fprintf(h, "%s:%x\n", rel, fh)
	}
	return hex.EncodeToString(h.Sum(nil)), nil
}

// acquireManifestLock uses O_CREATE|O_EXCL on a sibling lock file with a
// bounded wait and stale-lock recovery.
func acquireManifestLock(lockPath string) (func(), error) {
	deadline := time.Now().Add(manifestLockTimeout)
	for {
		f, err := os.OpenFile(lockPath, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0o644)
		if err == nil {
			_, _ = fmt.Fprintf(f, "%d\n", os.Getpid())
			_ = f.Close()
			return func() { _ = os.Remove(lockPath) }, nil
		}
		if !errors.Is(err, fs.ErrExist) {
			return nil, fmt.Errorf("lock install manifest %s: %w", lockPath, err)
		}
		if info, statErr := os.Stat(lockPath); statErr == nil && time.Since(info.ModTime()) > manifestLockStale {
			_ = os.Remove(lockPath)
			continue
		}
		if time.Now().After(deadline) {
			return nil, fmt.Errorf("timed out waiting for install manifest lock %s", lockPath)
		}
		time.Sleep(25 * time.Millisecond)
	}
}
