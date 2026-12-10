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
	"sync"
)

// Version must match package.json, package-lock.json, rust/Cargo.toml
// [workspace.package], and the release tag.
const Version = "0.2.5"

// buildIDOverride may be injected at link time with
// -ldflags "-X github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/version.buildIDOverride=...".
var buildIDOverride string

var (
	buildIDOnce sync.Once
	cachedID    string
)

// BuildID returns the embedded build identifier: the 12-character git revision
// (with a "-dirty" suffix when the working tree had uncommitted changes) or
// "unknown" when VCS metadata is absent.
func BuildID() string {
	if buildIDOverride != "" {
		return buildIDOverride
	}
	buildIDOnce.Do(func() {
		cachedID = readBuildIDFromRuntime()
	})
	return cachedID
}

func readBuildIDFromRuntime() string {
	info, ok := debug.ReadBuildInfo()
	if !ok || info == nil {
		return "unknown"
	}
	var rev, modified string
	for _, s := range info.Settings {
		switch s.Key {
		case "vcs.revision":
			rev = s.Value
		case "vcs.modified":
			modified = s.Value
		}
	}
	return formatBuildID(rev, modified)
}

func formatBuildID(rev, modified string) string {
	if rev == "" {
		return "unknown"
	}
	if len(rev) > 12 {
		rev = rev[:12]
	}
	if modified == "true" {
		return rev + "-dirty"
	}
	return rev
}
