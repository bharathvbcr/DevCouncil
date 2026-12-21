// Package components is the install catalog for DevCouncil binaries.
//
// `devcouncil install` is the one installer and this catalog is its single
// source of names. scripts/install.sh and scripts/install.ps1 are only
// bootstraps: they build the host into a temporary directory and run it with
// their arguments, so they hold no catalog of their own to drift from this.
package components

import (
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"sort"
	"strings"
)

// Kind is how a component is built.
type Kind string

const (
	KindGo   Kind = "go"
	KindRust Kind = "rust"
)

// Component is one independently installable binary.
type Component struct {
	ID          string   `json:"id"`
	Binary      string   `json:"binary"`
	Aliases     []string `json:"aliases,omitempty"`
	Kind        Kind     `json:"kind"`
	Package     string   `json:"package"`
	Description string   `json:"description"`
	Standalone  bool     `json:"standalone"`
}

// Catalog is the ordered list. Presets resolve to subsets of these IDs.
var Catalog = []Component{
	{
		ID:          "host",
		Binary:      "devcouncil",
		Aliases:     []string{"devc", "dev"},
		Kind:        KindGo,
		Package:     "./cmd/devcouncil",
		Description: "Go host: MCP, integrate, skills, verify, map forwarding (also installed as `devc` and `dev`)",
	},
	{
		ID:          "devmap",
		Binary:      "devmap",
		Aliases:     []string{"devc-map", "dc-map"},
		Kind:        KindRust,
		Package:     "devmap-cli",
		Description: "Code-intelligence graph CLI — installable on its own (also installed as `devc-map` and `dc-map`)",
		Standalone:  true,
	},
	{
		ID:          "dcstore",
		Binary:      "dcstore",
		Aliases:     []string{"devc-store", "dc-store"},
		Kind:        KindRust,
		Package:     "dc-store",
		Description: "Task and lease store (also installed as `devc-store` and `dc-store`)",
	},
	{
		ID:          "dcverify",
		Binary:      "dcverify",
		Aliases:     []string{"devc-verify", "dc-verify"},
		Kind:        KindRust,
		Package:     "dc-verify",
		Description: "Deterministic verifier (also installed as `devc-verify` and `dc-verify`)",
	},
	{
		ID:          "dcgrep",
		Binary:      "dcgrep",
		Aliases:     []string{"devc-grep", "dc-grep"},
		Kind:        KindRust,
		Package:     "dc-grep",
		Description: "Ignore-aware repository search (also installed as `devc-grep` and `dc-grep`)",
	},
	{
		ID:          "dcredact",
		Binary:      "dcredact",
		Aliases:     []string{"devc-redact", "dc-redact"},
		Kind:        KindRust,
		Package:     "dc-redact-cli",
		Description: "Credential redaction over JSON-on-stdio (also installed as `devc-redact` and `dc-redact`)",
	},
	{
		ID:          "dc-compat",
		Binary:      "dc-compat",
		Aliases:     []string{"dccompat", "devc-compat"},
		Kind:        KindRust,
		Package:     "dc-compat",
		Description: "Canonical binary compatibility verifier over JSON-on-stdio (also installed as `dccompat` and `devc-compat`)",
	},
}

// Preset expands a named bundle. Preset names win over component IDs when both
// could match (devmap is both).
var Presets = map[string][]string{
	"all":       {"host", "devmap", "dcstore", "dcverify", "dcgrep", "dcredact", "dc-compat"},
	"analysis":  {"devmap", "dcstore", "dcverify", "dcgrep", "dcredact", "dc-compat"},
	"codeintel": {"devmap"},
	"devmap":    {"devmap"},
	"host":      {"host"},
}

// Lookup returns a catalog entry by ID or alias.
func Lookup(id string) (Component, bool) {
	for _, c := range Catalog {
		if c.ID == id || slices.Contains(c.Aliases, id) {
			return c, true
		}
	}
	return Component{}, false
}

// Resolve turns positional names (presets and/or IDs) into a de-duplicated
// component list. Empty means the `all` preset.
func Resolve(names []string) ([]Component, error) {
	if len(names) == 0 {
		names = []string{"all"}
	}
	seen := map[string]bool{}
	var out []Component
	for _, raw := range names {
		n := strings.TrimSpace(strings.ToLower(raw))
		if n == "" {
			continue
		}
		if ids, ok := Presets[n]; ok {
			for _, id := range ids {
				if seen[id] {
					continue
				}
				c, ok := Lookup(id)
				if !ok {
					return nil, fmt.Errorf("internal: preset %q names unknown component %q", n, id)
				}
				seen[id] = true
				out = append(out, c)
			}
			continue
		}
		c, ok := Lookup(n)
		if !ok {
			return nil, fmt.Errorf("unknown component or preset %q (known: %s)", raw, KnownNames())
		}
		if seen[c.ID] {
			continue
		}
		seen[c.ID] = true
		out = append(out, c)
	}
	if len(out) == 0 {
		return nil, fmt.Errorf("no components selected")
	}
	return out, nil
}

// KnownNames is the help string for errors.
func KnownNames() string {
	names := make([]string, 0, len(Catalog)+len(Presets))
	for _, c := range Catalog {
		names = append(names, c.ID)
	}
	for p := range Presets {
		if _, isComponent := Lookup(p); isComponent {
			continue
		}
		names = append(names, p)
	}
	sort.Strings(names)
	return strings.Join(names, ", ")
}

// IncludesHost reports whether the selection contains the Go host.
func IncludesHost(cs []Component) bool {
	for _, c := range cs {
		if c.ID == "host" {
			return true
		}
	}
	return false
}

// RustIDs returns rust component IDs in catalog order.
func RustIDs(cs []Component) []string {
	var ids []string
	for _, c := range cs {
		if c.Kind == KindRust {
			ids = append(ids, c.ID)
		}
	}
	return ids
}

// FindSourceRoot locates a DevCouncil checkout. Empty string means none.
func FindSourceRoot() string {
	for _, env := range []string{"DEVCOUNCIL_ROOT", "WAYLODE_DEVCOUNCIL_ROOT", "GITPULSE_DEVCOUNCIL_ROOT"} {
		if v := strings.TrimSpace(os.Getenv(env)); v != "" && looksLikeCheckout(v) {
			return v
		}
	}
	wd, err := os.Getwd()
	if err != nil {
		return ""
	}
	for dir := wd; ; {
		if looksLikeCheckout(dir) {
			return dir
		}
		parent := filepath.Dir(dir)
		if parent == dir {
			break
		}
		dir = parent
	}
	return ""
}

func looksLikeCheckout(root string) bool {
	_, err1 := os.Stat(filepath.Join(root, "rust", "devmap-cli", "Cargo.toml"))
	_, err2 := os.Stat(filepath.Join(root, "backend", "go_orchestrator", "go.mod"))
	return err1 == nil && err2 == nil
}

// DefaultPrefix is ~/.local, matching the install scripts.
func DefaultPrefix() string {
	if v := strings.TrimSpace(os.Getenv("PREFIX")); v != "" {
		return v
	}
	home, err := os.UserHomeDir()
	if err != nil || home == "" {
		return filepath.Join(".", ".local")
	}
	return filepath.Join(home, ".local")
}

// PublicGit is the repository to clone for a checkout install. The host has
// no other install route: it links the Gusset engine through cgo and its
// go.mod replaces gusset with a sibling path, so `go install ...@latest`
// cannot build it, and releases ship no host archive.
const PublicGit = "https://github.com/bharathvbcr/DevCouncil.git"
