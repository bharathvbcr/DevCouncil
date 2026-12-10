package flags

import (
	"fmt"
	"sort"
	"strings"
	"sync"
)

// This file is the other half of the unknown-variable check in ValidateEnv:
// the MANVI_* names that are not flags of this catalogue and are still not
// mistakes.
//
// The registry refuses an unknown MANVI_* variable because a mistyped flag
// name that quietly does nothing is a setting that looks applied. But MANVI_
// is the prefix of a whole product family, not of this catalogue alone. Manvi
// builds on this package and reads several dozen MANVI_* variables directly
// with os.Getenv; its scripts, its CI workflows and GitPulse's export more; and
// Manvi defines flags of its own on the registry NewHarnessRegistry returns —
// after that function has already loaded, and so already checked, the
// environment. A check that knew only this catalogue stopped every one of
// those processes at startup.
//
// So the names are written down here, each traced to the code that reads or
// exports it, and everything else is still refused. A name is accepted when it
// is one of:
//
//   - a flag defined on the registry (the caller's own check, in ValidateEnv);
//   - an exact name in runtimeEnv or lateFlagEnv below;
//   - a member of one of the open-ended families in runtimeEnvSuffixes and
//     runtimeEnvPrefixes;
//   - a name a consumer registered with DeclareRuntimeEnv;
//   - a name under a deferred flag namespace (deferredFlagNamespaces) that the
//     registry does not define any flag in yet.
//
// A name on the retired list is never accepted by any of these: ValidateEnv
// refuses retired and legacy DEVHARNESS_* names before it asks this file
// anything, and DeclareRuntimeEnv refuses to register one.

// runtimeEnv is the exact MANVI_* names read directly from the environment —
// not through the registry — by DevCouncil, Manvi or GitPulse, or exported by
// their scripts and workflows into processes that build a registry.
//
// Adding a name here is a statement that some program reads it. A name nothing
// reads does not belong: accepting it would bring back the silent no-op this
// check exists to remove.
var runtimeEnv = map[string]struct{}{
	// Read by DevCouncil's own gate tests (gate/redirect_generative_test.go);
	// Manvi's verify.sh sets the first. The binary overrides DevCouncil reads
	// (MANVI_VERIFY_BINARY, MANVI_MAP_BINARY, MANVI_GREP_BINARY,
	// MANVI_STORE_BINARY) are covered by the _BINARY family below.
	"MANVI_GATE_SOAK": {},
	"MANVI_GATE_SEED": {},

	// Read straight from the environment by Manvi's production code
	// (manvi/cmd/manvi and the packages beside it). GitPulse's sidecar sets
	// several of them on the manvi process it starts: MANVI_STATE_DIR,
	// MANVI_MODEL, MANVI_CREDENTIAL_FD and the two MANVI_ANTHROPIC_BUDGET_*
	// names.
	"MANVI_ANTHROPIC_BUDGET_LEDGER": {},
	"MANVI_ANTHROPIC_BUDGET_USD":    {},
	"MANVI_BEDROCK_BUDGET_LEDGER":   {},
	"MANVI_BEDROCK_BUDGET_USD":      {},
	"MANVI_BEDROCK_ENDPOINT":        {},
	"MANVI_BEDROCK_STS_BUNDLE":      {},
	"MANVI_BUDGET_DAILY_USD":        {},
	"MANVI_BUDGET_LEDGER":           {},
	"MANVI_BUDGET_RUN_USD":          {},
	"MANVI_CLAUDE_SANDBOX":          {},
	"MANVI_COVERAGE":                {},
	"MANVI_CREDENTIAL_FD":           {},
	"MANVI_FETCH_HOSTS":             {},
	"MANVI_FILE_LOG":                {},
	"MANVI_FX":                      {},
	"MANVI_GRAPH":                   {},
	"MANVI_KEYCHAIN":                {},
	// Read by Manvi's local adapter with os.Getenv. It sits beside the
	// llm.local.* flags of this catalogue and is not one of them.
	"MANVI_LLM_LOCAL_KEEP_ALIVE": {},
	"MANVI_LOG_DIR":              {},
	"MANVI_LOG_LEVEL":            {},
	"MANVI_MANAGED_MAX_PER_DAY":  {},
	"MANVI_MANAGED_MAX_PER_TASK": {},
	"MANVI_MCP_TRUST":            {},
	"MANVI_MCP_TRUST_FILE":       {},
	"MANVI_MODEL":                {},
	"MANVI_PROJECT_ROOT":         {},
	"MANVI_ROOT":                 {},
	"MANVI_SKILL_DIRS":           {},
	"MANVI_STATE_DIR":            {},
	"MANVI_STORE_DB":             {},
	"MANVI_TERM_PROGRESS":        {},
	"MANVI_TERM_TITLE":           {},
	"MANVI_TUI_THEME":            {},
	"MANVI_UPDATE_API_URL":       {},
	"MANVI_USER_CONFIG":          {},
	"MANVI_USER_SKILLS":          {},
	"MANVI_VERIFY_COMMAND":       {},
	"MANVI_VERIFY_MAX_PER_DAY":   {},
	"MANVI_VERIFY_MAX_PER_TASK":  {},
	"MANVI_WORKTREE_LAYOUT":      {},

	// Exported by Manvi's verify.sh, its release and consumer scripts and its
	// CI workflow. They configure the script, not the harness, but the script
	// runs `go test` and the manvi binary with them still in the environment —
	// verify.yml sets MANVI_REQUIRE_MODULE_PINS for whole jobs.
	"MANVI_ALLOW_UNPINNED_MODULES": {},
	"MANVI_CONSUMER_JARVIS":        {},
	"MANVI_CONSUMER_REPLACES":      {},
	"MANVI_CONSUMER_VANI":          {},
	"MANVI_CONSUMER_VANI_CMD":      {},
	"MANVI_FUZZMAX":                {},
	"MANVI_FUZZMIN":                {},
	"MANVI_FUZZTIME":               {},
	"MANVI_FUZZ_WORKERS":           {},
	"MANVI_GO_TEST_JSON_OUT":       {},
	"MANVI_RELEASE_ENGINE":         {},
	"MANVI_REQUIRE_MODULE_PINS":    {},
	"MANVI_SMOKE_BIN":              {},
	"MANVI_SMOKE_TIMEOUT_MS":       {},
	"MANVI_STEP_TIMES":             {},
	// MANVI_UPDATE_CONTRACT=1 makes Manvi's contract tests rewrite their
	// golden files; it is set for a whole `go test` run.
	"MANVI_UPDATE_CONTRACT": {},

	// Exported by GitPulse's workflows to every step of a job: the Manvi
	// commit its CI builds. GitPulse's sidecar forwards each ambient MANVI_*
	// variable that does not look like a secret to the manvi process it
	// starts, so this one reaches a registry.
	"MANVI_REV": {},

	// Set by Manvi's tests on a re-executed test binary or a helper child and
	// read there — and MANVI_LINUX_DIAGNOSTIC_PID, which an operator sets for
	// an opt-in diagnostic test in Manvi's native crates. The names that end in
	// _HELPER or start with MANVI_HELPER_ or MANVI_TEST_ are covered by the
	// families below; these do not fit one.
	"MANVI_CODINGAGENT_ENV_DUMP":         {},
	"MANVI_CREDENTIALS_LOCKED_MEM_CHILD": {},
	"MANVI_FSIZE_CHILD_DIR":              {},
	"MANVI_LINUX_DIAGNOSTIC_PID":         {},
	"MANVI_RUNPROC_SETSID_OWNER":         {},
	"MANVI_SESSION_CRASH_DIR":            {},
	"MANVI_SESSION_CRASH_MODE":           {},
	"MANVI_SESSION_CRASH_STEP":           {},
	"MANVI_TUI_PTY_PANIC":                {},
	// The one exception to "some program reads it": a Manvi test clears this
	// name (t.Setenv to the empty string) before it builds a registry, and
	// nothing in Manvi reads it — the variable Manvi reads is
	// MANVI_SKILL_DIRS. It is accepted so that test passes against this
	// package unchanged, and it should be dropped here once Manvi drops the
	// line.
	"MANVI_EXTRA_SKILL_DIRS": {},
}

// lateFlagEnv is the variables of the flags Manvi defines on the registry
// after NewHarnessRegistry has returned (harnessFlagDefs and webSearchFlagDefs
// in manvi/cmd/manvi).
//
// They are flags, and Manvi's second LoadEnv reads and validates them as
// flags. They are listed here because of the order: NewHarnessRegistry loads
// the environment before a consumer can Define anything, so at that first load
// these names belong to no flag yet, and without this list a legal
// MANVI_HARNESS_SPEC stopped the process before the flag it sets existed. A
// consumer that adds a late-defined flag registers its variable with
// DeclareRuntimeEnv; this list is what makes Manvi work as it is today.
//
// The tier flags, also defined late, are a family and are handled by
// deferredFlagNamespaces.
var lateFlagEnv = map[string]struct{}{
	"MANVI_HARNESS_BATCH_TOOL":                   {},
	"MANVI_HARNESS_CHECKPOINT_AUTO_CRITIC":       {},
	"MANVI_HARNESS_CHECKPOINT_BOUNCES":           {},
	"MANVI_HARNESS_CORE_TOOLS_ONLY":              {},
	"MANVI_HARNESS_DEBATE_TOOL":                  {},
	"MANVI_HARNESS_DYNAMIC_TOOLS":                {},
	"MANVI_HARNESS_EXEC_CONTAINMENT":             {},
	"MANVI_HARNESS_EXEC_CONTAINMENT_ALLOW_PATHS": {},
	"MANVI_HARNESS_SCRIPT_TOOL":                  {},
	"MANVI_HARNESS_SERIAL_LOOKUPS":               {},
	"MANVI_HARNESS_SPEC":                         {},
	"MANVI_HARNESS_TOOL_IDLE_TURNS":              {},
	"MANVI_HARNESS_TOOL_PROFILE":                 {},
	"MANVI_HARNESS_TOOL_SURFACE":                 {},
	"MANVI_LLM_ANTHROPIC_WEB_SEARCH":             {},
	"MANVI_LLM_ANTHROPIC_WEB_SEARCH_MAX_USES":    {},
}

// runtimeEnvSuffixes and runtimeEnvPrefixes are the open-ended families: sets
// of runtime names that grow with every tool or test, where an exact list
// would be out of date the day after it was written.
//
//   - *_BINARY: the path override for one companion binary. DevCouncil reads
//     MANVI_VERIFY_BINARY, MANVI_MAP_BINARY, MANVI_GREP_BINARY and
//     MANVI_STORE_BINARY; Manvi adds one per program it can start
//     (MANVI_CLAUDE_BINARY, MANVI_CODEX_BINARY, MANVI_AGY_BINARY,
//     MANVI_DEVCOUNCIL_BINARY, MANVI_*_MCP_BINARY) and GitPulse sets them.
//
//   - *_HELPER and MANVI_HELPER_*: the marker a Go test sets on a re-executed
//     copy of its own binary, and the arguments it passes beside it. Manvi's
//     TUI tests re-execute the binary as `manvi tui` with
//     MANVI_TUI_PTY_HELPER=1, and that child builds a registry.
//
//   - MANVI_TEST_*: variables a test harness reads or plants
//     (MANVI_TEST_CODEX_BINARY, MANVI_TEST_MCP_TOKEN). The retired
//     MANVI_TEST_ALLOW_SKIP falls here too and is not this package's to
//     report: testsupport no longer honours it and names its replacement,
//     and Manvi's verify.sh refuses a run that sets it.
//
// No flag of this catalogue has a variable in any of these families, and one
// that did would still load: a defined flag is matched before the families
// are. What a family gives up is typo detection inside itself.
var (
	runtimeEnvSuffixes = []string{"_BINARY", "_HELPER"}
	runtimeEnvPrefixes = []string{envPrefix + "HELPER_", envPrefix + "TEST_"}
)

// deferredFlagNamespaces are config-key prefixes whose flags a consumer defines
// only after NewHarnessRegistry has loaded the environment, and whose members
// cannot be listed here because the consumer generates them.
//
// llm.tier. is Manvi's: one model, effort and fallback key per agent tier plus
// the roster, defined in manvi/cmd/manvi/tiers.go after the repository config
// has loaded, deliberately, so that file can never set one.
//
// A variable under such a namespace (MANVI_LLM_TIER_*) is accepted while the
// registry defines no flag in it — the consumer has not got there yet. Once
// the registry defines one, the namespace is closed and only the defined names
// pass, so the consumer's own LoadEnv, run after its Define, still refuses
// MANVI_LLM_TIER_MIAN. That keeps the check exact in the one place a typo
// costs money, without this package knowing Manvi's tier names.
var deferredFlagNamespaces = []string{"llm.tier."}

// declaredRuntimeEnv holds the names consumers registered at run time.
var declaredRuntimeEnv = struct {
	mu    sync.RWMutex
	names map[string]struct{}
}{names: map[string]struct{}{}}

// DeclareRuntimeEnv registers additional MANVI_* environment variables that a
// program built on this package reads or defines for itself, so ValidateEnv
// (and so LoadEnv and NewHarnessRegistry) accepts them instead of refusing
// them as unknown.
//
// It exists because NewHarnessRegistry loads the environment before it returns
// the registry: a consumer cannot Define its own flags, or say which variables
// it reads directly, in time for that first check. A consumer calls this once,
// before it builds a registry — from an init function or the top of main —
// with the variables of the flags it defines later and the names it reads with
// os.Getenv. The registration is process-wide and additive; declaring a name
// twice is not an error.
//
// It cannot be used to bring back a setting this harness removed. A name must
// be MANVI_ followed by upper-case letters, digits and underscores, and must
// not be the variable of a retired setting; either refuses the whole call and
// registers nothing. Legacy DEVHARNESS_* names cannot be declared at all.
func DeclareRuntimeEnv(names ...string) error {
	retired := map[string]string{}
	for _, r := range Retirements() {
		retired[r.Env] = r.Why
	}
	var bad []string
	for _, name := range names {
		switch {
		case !validRuntimeEnvName(name):
			bad = append(bad, fmt.Sprintf("%q is not %s followed by upper-case letters, digits or underscores", name, envPrefix))
		case retired[name] != "":
			bad = append(bad, fmt.Sprintf("%s is a retired setting (%s)", name, retired[name]))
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

// validRuntimeEnvName reports whether name is MANVI_ followed by at least one
// character, all of them upper-case letters, digits or underscores.
func validRuntimeEnvName(name string) bool {
	rest, ok := strings.CutPrefix(name, envPrefix)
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

// IsRuntimeEnv reports whether name is a MANVI_* variable this package accepts
// without a flag of that name: an exact runtime name, the variable of a flag
// Manvi defines late, a member of an open-ended family, or a name registered
// with DeclareRuntimeEnv.
//
// It does not answer for flags — a registry knows its own — nor for the
// deferred namespaces, whose answer depends on what a registry defines. And it
// says nothing about retirement: ValidateEnv refuses a retired name before it
// consults this.
func IsRuntimeEnv(name string) bool {
	if !strings.HasPrefix(name, envPrefix) {
		return false
	}
	if _, ok := runtimeEnv[name]; ok {
		return true
	}
	if _, ok := lateFlagEnv[name]; ok {
		return true
	}
	for _, suffix := range runtimeEnvSuffixes {
		// Longer than the prefix and the suffix together: MANVI__BINARY and
		// MANVI_BINARY name nothing.
		if strings.HasSuffix(name, suffix) && len(name) > len(envPrefix)+len(suffix) {
			return true
		}
	}
	for _, prefix := range runtimeEnvPrefixes {
		if strings.HasPrefix(name, prefix) && len(name) > len(prefix) {
			return true
		}
	}
	declaredRuntimeEnv.mu.RLock()
	defer declaredRuntimeEnv.mu.RUnlock()
	_, ok := declaredRuntimeEnv.names[name]
	return ok
}

// inOpenDeferredNamespaceLocked reports whether name is a variable under a
// deferred flag namespace in which this registry defines no flag yet. The
// caller holds r.mu.
func (r *Registry) inOpenDeferredNamespaceLocked(name string) bool {
	for _, ns := range deferredFlagNamespaces {
		prefix := EnvKey(ns)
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
