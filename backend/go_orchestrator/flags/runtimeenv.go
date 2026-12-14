package flags

import (
	"fmt"
	"sort"
	"strings"
	"sync"
)

// This file is the other half of the unknown-variable check in ValidateEnv:
// the runtime environment variables under a registry's prefix that are not
// flags of the catalogue and are still not mistakes.
//
// The registry refuses an unknown <prefix>* variable because a mistyped flag
// name that quietly does nothing is a setting that looks applied. Programs
// built on this package also read process-level runtime variables directly
// with os.Getenv, pass companion binary overrides (*_BINARY), mark test
// helpers (*_HELPER, <prefix>HELPER_*, <prefix>TEST_*), or define late
// dynamic flag namespaces after an initial LoadEnv.
//
// A name under r.envPrefix is accepted when it is one of:
//
//   - a flag defined on the registry (the caller's own check, in ValidateEnv);
//   - an exact DevCouncil runtime name in devCouncilRuntimeEnv (when using
//     DefaultEnvPrefix);
//   - a name registered on the registry via r.DeclareRuntimeEnv, or
//     process-wide via DeclareRuntimeEnv (for DefaultEnvPrefix);
//   - a member of one of the open-ended families (*_BINARY, *_HELPER,
//     <prefix>HELPER_*, <prefix>TEST_*);
//   - a name under a deferred flag namespace registered via
//     r.RegisterDeferredNamespaces in which the registry does not define any
//     flag yet.
//
// A name on the retired list is never accepted by any of these: ValidateEnv
// refuses legacy-prefix and retired names before it asks this file anything,
// and DeclareRuntimeEnv refuses to register a retired name.

// devCouncilRuntimeEnv is the exact DEVCOUNCIL_* names read directly from the
// environment — not through the registry — by DevCouncil's own binaries,
// packages, and scripts.
var devCouncilRuntimeEnv = map[string]struct{}{
	"DEVCOUNCIL_ALLOW_NO_DCVERIFY":       {},
	"DEVCOUNCIL_APP_ID":                  {},
	"DEVCOUNCIL_APP_LISTEN":              {},
	"DEVCOUNCIL_APP_PRIVATE_KEY_FILE":    {},
	"DEVCOUNCIL_BIN":                     {},
	"DEVCOUNCIL_COMPONENTS_HELPER_SLEEP": {},
	"DEVCOUNCIL_FILE_LOG":                {},
	"DEVCOUNCIL_GITHUB_API_BASE":         {},
	"DEVCOUNCIL_GITPULSE_ROOT":           {},
	"DEVCOUNCIL_GUSSET_ENGINE_SHA256":    {},
	"DEVCOUNCIL_LAPPI_ASK":               {},
	"DEVCOUNCIL_LAPPI_COLLECT":           {},
	"DEVCOUNCIL_LOG_DIR":                 {},
	"DEVCOUNCIL_LOG_LEVEL":               {},
	"DEVCOUNCIL_MCP_CALL_TIMEOUT_MS":     {},
	"DEVCOUNCIL_MCP_PROTOCOL_DEFAULT":    {},
	"DEVCOUNCIL_PROJECT_ROOT":            {},
	"DEVCOUNCIL_RELAY_TOKEN":             {},
	"DEVCOUNCIL_RELAY_URL":               {},
	"DEVCOUNCIL_REQUIRE_CROSSCHECK":      {},
	"DEVCOUNCIL_ROOT":                    {},
	"DEVCOUNCIL_WAYLODE_ROOT":            {},
	"DEVCOUNCIL_WEBHOOK_SECRET":          {},
}

// runtimeEnvSuffixes and runtimeEnvPrefixFamilies are the open-ended families
// shared across any registry prefix:
//
//   - *_BINARY: companion binary path overrides.
//   - *_HELPER and <prefix>HELPER_*: re-executed test binary markers and args.
//   - <prefix>TEST_*: variables a test harness reads or plants.
//
// A defined flag is matched before these families are consulted.
var (
	runtimeEnvSuffixes       = []string{"_BINARY", "_HELPER"}
	runtimeEnvPrefixFamilies = []string{"HELPER_", "TEST_"}
)

// declaredRuntimeEnv holds process-wide runtime names registered for
// DefaultEnvPrefix.
var declaredRuntimeEnv = struct {
	mu    sync.RWMutex
	names map[string]struct{}
}{names: map[string]struct{}{}}

// DeclareRuntimeEnv registers additional DefaultEnvPrefix (DEVCOUNCIL_*)
// environment variables process-wide so ValidateEnv (and LoadEnv /
// NewHarnessRegistry using DefaultEnvPrefix) accepts them instead of refusing
// them as unknown.
//
// For custom-prefix registries, prefer (*Registry).DeclareRuntimeEnv so
// validation uses the registry's own prefix and retirements.
func DeclareRuntimeEnv(names ...string) error {
	var bad []string
	for _, name := range names {
		if !validRuntimeEnvNameFor(DefaultEnvPrefix, name) {
			bad = append(bad, fmt.Sprintf("%q is not %s followed by upper-case letters, digits or underscores", name, DefaultEnvPrefix))
		}
	}
	if len(bad) > 0 {
		sort.Strings(bad)
		return fmt.Errorf("flags: cannot declare runtime environment variable(s): %s", strings.Join(bad, "; "))
	}
	declaredRuntimeEnv.mu.Lock()
	defer declaredRuntimeEnv.mu.Unlock()
	for _, name := range names {
		declaredRuntimeEnv.names[name] = struct{}{}
	}
	return nil
}

// DeclareRuntimeEnv registers additional environment variables under this
// registry's configured envPrefix so ValidateEnv and LoadEnv accept them
// instead of refusing them as unknown.
//
// Every name must match r.envPrefix followed by upper-case letters, digits, or
// underscores, and must not match any retirement registered on this registry;
// any invalid or retired name refuses the whole call and registers nothing.
func (r *Registry) DeclareRuntimeEnv(names ...string) error {
	r.mu.Lock()
	defer r.mu.Unlock()
	retired := map[string]string{}
	for _, ret := range r.retirementsLocked() {
		retired[ret.Env] = ret.Why
	}
	var bad []string
	for _, name := range names {
		switch {
		case !validRuntimeEnvNameFor(r.envPrefix, name):
			bad = append(bad, fmt.Sprintf("%q is not %s followed by upper-case letters, digits or underscores", name, r.envPrefix))
		case retired[name] != "":
			bad = append(bad, fmt.Sprintf("%s is a retired setting (%s)", name, retired[name]))
		}
	}
	if len(bad) > 0 {
		sort.Strings(bad)
		return fmt.Errorf("flags: cannot declare runtime environment variable(s): %s", strings.Join(bad, "; "))
	}
	if r.runtimeEnv == nil {
		r.runtimeEnv = map[string]struct{}{}
	}
	for _, name := range names {
		r.runtimeEnv[name] = struct{}{}
	}
	return nil
}

// RegisterDeferredNamespaces records config-key prefixes (for example,
// "llm.tier.") whose flags a consumer defines after an initial LoadEnv.
// Variables under such a namespace are accepted while the registry defines no
// flag in it; once any flag in that namespace is defined, the namespace closes
// and only defined names pass ValidateEnv.
func (r *Registry) RegisterDeferredNamespaces(namespaces ...string) {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.deferredNamespaces = append(r.deferredNamespaces, namespaces...)
}

// validRuntimeEnvNameFor reports whether name is prefix followed by at least
// one character, all of them upper-case letters, digits, or underscores.
func validRuntimeEnvNameFor(prefix, name string) bool {
	if prefix == "" {
		return false
	}
	rest, ok := strings.CutPrefix(name, prefix)
	if !ok || rest == "" {
		return false
	}
	for _, c := range rest {
		if (c < 'A' || c > 'Z') && (c < '0' || c > '9') && c != '_' {
			return false
		}
	}
	return true
}

// IsRuntimeEnv reports whether name is a DefaultEnvPrefix (DEVCOUNCIL_*)
// variable accepted without a flag of that name: a built-in DevCouncil runtime
// variable, a member of an open-ended family, or a name registered with
// DeclareRuntimeEnv.
func IsRuntimeEnv(name string) bool {
	if !strings.HasPrefix(name, DefaultEnvPrefix) {
		return false
	}
	if _, ok := devCouncilRuntimeEnv[name]; ok {
		return true
	}
	if matchesRuntimeEnvFamily(DefaultEnvPrefix, name) {
		return true
	}
	declaredRuntimeEnv.mu.RLock()
	defer declaredRuntimeEnv.mu.RUnlock()
	_, ok := declaredRuntimeEnv.names[name]
	return ok
}

// IsRuntimeEnv reports whether name is an accepted runtime environment
// variable for this registry without a flag of that name.
func (r *Registry) IsRuntimeEnv(name string) bool {
	r.mu.RLock()
	defer r.mu.RUnlock()
	return r.isRuntimeEnvLocked(name)
}

func (r *Registry) isRuntimeEnvLocked(name string) bool {
	if r.envPrefix == "" || !strings.HasPrefix(name, r.envPrefix) {
		return false
	}
	if r.envPrefix == DefaultEnvPrefix {
		if _, ok := devCouncilRuntimeEnv[name]; ok {
			return true
		}
		declaredRuntimeEnv.mu.RLock()
		_, declaredGlobal := declaredRuntimeEnv.names[name]
		declaredRuntimeEnv.mu.RUnlock()
		if declaredGlobal {
			return true
		}
	}
	if _, ok := r.runtimeEnv[name]; ok {
		return true
	}
	return matchesRuntimeEnvFamily(r.envPrefix, name)
}

func matchesRuntimeEnvFamily(envPrefix, name string) bool {
	for _, suffix := range runtimeEnvSuffixes {
		// Longer than the prefix and the suffix together: <prefix>_BINARY and
		// <prefix>BINARY name nothing.
		if strings.HasSuffix(name, suffix) && len(name) > len(envPrefix)+len(suffix) {
			return true
		}
	}
	for _, family := range runtimeEnvPrefixFamilies {
		prefix := envPrefix + family
		if strings.HasPrefix(name, prefix) && len(name) > len(prefix) {
			return true
		}
	}
	return false
}

// inOpenDeferredNamespaceLocked reports whether name is a variable under a
// deferred flag namespace in which this registry defines no flag yet. The
// caller holds r.mu.
func (r *Registry) inOpenDeferredNamespaceLocked(name string) bool {
	for _, ns := range r.deferredNamespaces {
		prefix := EnvKeyFor(r.envPrefix, ns)
		if !strings.HasPrefix(name, prefix) || len(name) == len(prefix) {
			continue
		}
		open := true
		for key := range r.defs {
			if strings.HasPrefix(key, ns) {
				open = false
				break
			}
		}
		if open {
			return true
		}
	}
	return false
}
