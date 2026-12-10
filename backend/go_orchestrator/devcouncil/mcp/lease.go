package mcp

import (
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"testing"
	"time"
)

const (
	// LeaseSchemaVersion is the shared JSON lease schema version read by devmap.
	LeaseSchemaVersion = 1
	// LeaseDirEnv overrides the user-scoped lease directory (must be absolute).
	LeaseDirEnv = "DEVCOUNCIL_LEASE_DIR"
	// RoleDevCouncilMCP is the lease role for `devcouncil mcp`.
	RoleDevCouncilMCP = "devcouncil-mcp"
)

// ServerLeaseRecord matches rust/devmap-serve/src/lease.rs ServerLeaseRecord.
type ServerLeaseRecord struct {
	SchemaVersion          uint32 `json:"schema_version"`
	Role                   string `json:"role"`
	PID                    int    `json:"pid"`
	Version                string `json:"version"`
	BuildID                string `json:"build_id"`
	LaunchPath             string `json:"launch_path"`
	ResolvedExecutablePath string `json:"resolved_executable_path"`
	StartedAt              string `json:"started_at"`
	ExecutableSize         *int64 `json:"executable_size,omitempty"`
	ExecutableMtimeNS      *int64 `json:"executable_mtime_ns,omitempty"`
}

// LeaseGuard removes the process's lease file on clean exit.
type LeaseGuard struct {
	path string
}

// Path returns the on-disk lease file path.
func (g *LeaseGuard) Path() string {
	if g == nil {
		return ""
	}
	return g.path
}

// Close removes the lease file if it still exists.
func (g *LeaseGuard) Close() error {
	if g == nil || g.path == "" {
		return nil
	}
	err := os.Remove(g.path)
	if errors.Is(err, os.ErrNotExist) {
		return nil
	}
	return err
}

// ResolveLeaseDir returns the user-scoped runtime directory where live server
// leases are stored, matching rust/devmap-serve/src/lease.rs.
func ResolveLeaseDir() (string, error) {
	return resolveLeaseDirWith(runtime.GOOS, os.Getenv)
}

func resolveLeaseDirWith(goos string, getenv func(string) string) (string, error) {
	if explicit := getenv(LeaseDirEnv); explicit != "" {
		if !isPlatformAbs(explicit, goos) {
			return "", fmt.Errorf("%s=%s is not an absolute path", LeaseDirEnv, explicit)
		}
		return explicit, nil
	}
	switch goos {
	case "windows":
		if base := getenv("LOCALAPPDATA"); base != "" && isPlatformAbs(base, goos) {
			return filepath.Join(base, "DevCouncil", "runtime", "leases"), nil
		}
		if home := getenv("USERPROFILE"); home != "" && isPlatformAbs(home, goos) {
			return filepath.Join(home, "AppData", "Local", "DevCouncil", "runtime", "leases"), nil
		}
		return "", errors.New("no absolute LOCALAPPDATA or USERPROFILE for the lease directory")
	case "darwin":
		if home := getenv("HOME"); home != "" && isPlatformAbs(home, goos) {
			return filepath.Join(home, "Library", "Caches", "DevCouncil", "runtime", "leases"), nil
		}
		return "", errors.New("no absolute HOME for the lease directory")
	default:
		if rt := getenv("XDG_RUNTIME_DIR"); rt != "" && isPlatformAbs(rt, goos) {
			return filepath.Join(rt, "devcouncil", "leases"), nil
		}
		if state := getenv("XDG_STATE_HOME"); state != "" && isPlatformAbs(state, goos) {
			return filepath.Join(state, "devcouncil", "leases"), nil
		}
		if home := getenv("HOME"); home != "" && isPlatformAbs(home, goos) {
			return filepath.Join(home, ".local", "state", "devcouncil", "leases"), nil
		}
		return "", errors.New("no absolute XDG_RUNTIME_DIR, XDG_STATE_HOME, or HOME for the lease directory")
	}
}

func isPlatformAbs(p, goos string) bool {
	if filepath.IsAbs(p) {
		return true
	}
	if goos == "windows" {
		if len(p) >= 3 && ((p[0] >= 'a' && p[0] <= 'z') || (p[0] >= 'A' && p[0] <= 'Z')) && p[1] == ':' && (p[2] == '\\' || p[2] == '/') {
			return true
		}
		if len(p) >= 2 && p[0] == '\\' && p[1] == '\\' {
			return true
		}
	}
	return false
}

// AcquireLease writes a live-server lease JSON file atomically and returns a
// guard that removes it on Close(). Under `go test`, implicit writes to the
// user's home/runtime directory are skipped unless DEVCOUNCIL_LEASE_DIR is set.
func AcquireLease(role, ver, buildID string) (*LeaseGuard, error) {
	if testing.Testing() && os.Getenv(LeaseDirEnv) == "" {
		return nil, nil
	}
	dir, err := ResolveLeaseDir()
	if err != nil {
		return nil, err
	}
	return writeLeaseIn(dir, role, ver, buildID, captureBinaryIdentity())
}

func writeLeaseIn(dir, role, ver, buildID string, id *binaryIdentity) (*LeaseGuard, error) {
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return nil, err
	}
	pid := os.Getpid()
	resolved := ""
	launch := ""
	var sizePtr *int64
	var mtimePtr *int64
	if id != nil {
		resolved = id.resolvedPath
		launch = id.launchPath
		if launch == "" {
			launch = resolved
		}
		if id.resolvedFP != nil {
			sz := id.resolvedFP.size
			mt := id.resolvedFP.modTime.UnixNano()
			sizePtr = &sz
			mtimePtr = &mt
		}
	}
	rec := ServerLeaseRecord{
		SchemaVersion:          LeaseSchemaVersion,
		Role:                   role,
		PID:                    pid,
		Version:                ver,
		BuildID:                buildID,
		LaunchPath:             launch,
		ResolvedExecutablePath: resolved,
		StartedAt:              time.Now().UTC().Format(time.RFC3339),
		ExecutableSize:         sizePtr,
		ExecutableMtimeNS:      mtimePtr,
	}
	data, err := json.MarshalIndent(rec, "", "  ")
	if err != nil {
		return nil, err
	}
	finalPath := filepath.Join(dir, fmt.Sprintf("%s-%d.json", role, pid))
	tmpPath := filepath.Join(dir, fmt.Sprintf(".%s-%d.tmp", role, pid))
	if err := os.WriteFile(tmpPath, data, 0o600); err != nil {
		return nil, err
	}
	if err := os.Rename(tmpPath, finalPath); err != nil {
		_ = os.Remove(tmpPath)
		return nil, err
	}
	return &LeaseGuard{path: finalPath}, nil
}
