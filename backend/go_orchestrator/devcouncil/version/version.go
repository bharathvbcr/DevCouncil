// Package version is the single Go-side owner of the DevCouncil product
// version.
//
// It is a library rather than a constant in `package main` because `package
// main` is unreachable: `devcouncil/mcp` cannot import the host binary, so the
// MCP server's `serverInfo` — the one field through which every host learns
// which build answered it — was written as its own literal and stopped
// tracking the product at 0.1.0 while releases went to 0.2.3. Nothing could
// have caught that, because there was no shared constant for it to disagree
// with. One importable constant is what makes the disagreement unrepresentable.
//
// The release identity gate (`devcouncil/release`, run as `cmd/dcrelease`)
// parses this file with `(?m)^const Version = "([^"]+)"`, so the assignment must stay a quoted string
// literal on one line. It is the Go arm of the release identity check, which
// compares this against package.json, package-lock.json, the Rust workspace
// version and the vX.Y.Z tag before any build minutes are spent.
package version

import (
	"runtime/debug"
	"strings"
)

// Version must match package.json, package-lock.json, rust/Cargo.toml
// [workspace.package], and the release tag.
const Version = "0.2.5" // x-release-please-version

// Optional ldflags overrides when VCS metadata is stripped from the build
// (for example, source-tarball builds without a .git directory).
var (
	buildRevision string
	buildDirty    string
)

// BuildID returns a build identifier derived from the embedded VCS git
// revision (truncated to 12 hex characters) and dirty state, e.g.
// "a1b2c3d4e5f6" or "a1b2c3d4e5f6-dirty". When neither ldflags nor Go VCS
// build settings are present, it returns "unknown".
func BuildID() string {
	if rev := strings.TrimSpace(buildRevision); rev != "" {
		return formatBuildID(rev, isDirtyFlag(buildDirty))
	}
	info, ok := debug.ReadBuildInfo()
	if !ok {
		return "unknown"
	}
	return buildIDFromInfo(info)
}

func buildIDFromInfo(info *debug.BuildInfo) string {
	if info == nil {
		return "unknown"
	}
	var rev string
	var dirty bool
	for _, s := range info.Settings {
		switch s.Key {
		case "vcs.revision":
			rev = strings.TrimSpace(s.Value)
		case "vcs.modified":
			dirty = isDirtyFlag(s.Value)
		}
	}
	if rev == "" {
		return "unknown"
	}
	return formatBuildID(rev, dirty)
}

func formatBuildID(rev string, dirty bool) string {
	if len(rev) > 12 {
		rev = rev[:12]
	}
	if dirty {
		return rev + "-dirty"
	}
	return rev
}

func isDirtyFlag(raw string) bool {
	switch strings.ToLower(strings.TrimSpace(raw)) {
	case "1", "true", "yes", "dirty":
		return true
	default:
		return false
	}
}
