package flags

import (
	"strings"
	"testing"
)

func TestNewHarnessRegistryRejectsStaleRetiredAndUnknownEnvVars(t *testing.T) {
	t.Run("stale DEVHARNESS_ variable", func(t *testing.T) {
		t.Setenv("DEVHARNESS_HARNESS_POSTURE", "strict")
		_, err := NewHarnessRegistry("")
		if err == nil {
			t.Fatal("expected error for DEVHARNESS_HARNESS_POSTURE, got nil")
		}
		if !strings.Contains(err.Error(), "DEVHARNESS_HARNESS_POSTURE") ||
			!strings.Contains(err.Error(), "MANVI_HARNESS_POSTURE") {
			t.Errorf("error %q should name old var and MANVI_* replacement", err.Error())
		}
	})

	t.Run("retired MANVI_ variable", func(t *testing.T) {
		t.Setenv("MANVI_VERIFY_DIFF_COVERAGE_ENFORCE", "true")
		_, err := NewHarnessRegistry("")
		if err == nil {
			t.Fatal("expected error for retired MANVI_VERIFY_DIFF_COVERAGE_ENFORCE, got nil")
		}
		if !strings.Contains(err.Error(), "MANVI_VERIFY_DIFF_COVERAGE_ENFORCE") {
			t.Errorf("error %q should name retired var", err.Error())
		}
	})

	t.Run("unknown MANVI_ typo variable", func(t *testing.T) {
		t.Setenv("MANVI_TYPO", "1")
		_, err := NewHarnessRegistry("")
		if err == nil {
			t.Fatal("expected error for unknown MANVI_TYPO, got nil")
		}
		if !strings.Contains(err.Error(), "MANVI_TYPO") {
			t.Errorf("error %q should name MANVI_TYPO", err.Error())
		}
	})

	t.Run("valid defined flag and known runtime MANVI_ vars succeed", func(t *testing.T) {
		t.Setenv("MANVI_HARNESS_POSTURE", "strict")
		t.Setenv("MANVI_VERIFY_BINARY", "/usr/local/bin/dcverify")
		t.Setenv("MANVI_MAP_BINARY", "/usr/local/bin/devmap")
		t.Setenv("MANVI_STATE_DIR", "/tmp/manvi-state")
		reg, err := NewHarnessRegistry("")
		if err != nil {
			t.Fatalf("unexpected error for valid MANVI_* vars: %v", err)
		}
		posture, origin, err := reg.String(HarnessPosture)
		if err != nil || posture != "strict" || origin != OriginEnv {
			t.Fatalf("posture = (%q, %q, %v), want (strict, env, nil)", posture, origin, err)
		}
	})
}

// The names below are written out here, not read from runtimeenv.go, on
// purpose: each list is what a consumer was found to read or export, and a
// name dropped from the production list must fail a test rather than quietly
// drop out of the loop that checks it.

// manviRuntimeEnv is what Manvi's production code reads with os.Getenv.
var manviRuntimeEnv = []string{
	"MANVI_AGY_BINARY", "MANVI_ANTHROPIC_BUDGET_LEDGER", "MANVI_ANTHROPIC_BUDGET_USD",
	"MANVI_BEDROCK_BUDGET_LEDGER", "MANVI_BEDROCK_BUDGET_USD", "MANVI_BEDROCK_ENDPOINT",
	"MANVI_BEDROCK_STS_BUNDLE", "MANVI_BUDGET_DAILY_USD", "MANVI_BUDGET_LEDGER",
	"MANVI_BUDGET_RUN_USD", "MANVI_CLAUDE_BINARY", "MANVI_CLAUDE_SANDBOX",
	"MANVI_CODEX_BINARY", "MANVI_COVERAGE", "MANVI_CREDENTIAL_FD",
	"MANVI_DEVCOUNCIL_BINARY", "MANVI_DEVCOUNCIL_MCP_BINARY", "MANVI_DEVMAP_MCP_BINARY",
	"MANVI_FETCH_HOSTS", "MANVI_FILE_LOG", "MANVI_FX", "MANVI_GITPULSE_MCP_BINARY",
	"MANVI_GRAPH", "MANVI_GREP_BINARY", "MANVI_KEYCHAIN", "MANVI_LLM_LOCAL_KEEP_ALIVE",
	"MANVI_LOG_DIR", "MANVI_LOG_LEVEL", "MANVI_MANAGED_MAX_PER_DAY",
	"MANVI_MANAGED_MAX_PER_TASK", "MANVI_MAP_BINARY", "MANVI_MCP_TRUST",
	"MANVI_MCP_TRUST_FILE", "MANVI_MODEL", "MANVI_PROJECT_ROOT", "MANVI_ROOT",
	"MANVI_SKILL_DIRS", "MANVI_STATE_DIR", "MANVI_STORE_BINARY", "MANVI_STORE_DB",
	"MANVI_TERM_PROGRESS", "MANVI_TERM_TITLE", "MANVI_TUI_THEME", "MANVI_UPDATE_API_URL",
	"MANVI_USER_CONFIG", "MANVI_USER_SKILLS", "MANVI_VERIFY_BINARY", "MANVI_VERIFY_COMMAND",
	"MANVI_VERIFY_MAX_PER_DAY", "MANVI_VERIFY_MAX_PER_TASK", "MANVI_WAYLODE_MCP_BINARY",
	"MANVI_WORKTREE_LAYOUT",
}

// manviScriptEnv is what Manvi's verify.sh, release and consumer scripts and
// CI workflow export around `go test` and the manvi binary.
var manviScriptEnv = []string{
	"MANVI_ALLOW_UNPINNED_MODULES", "MANVI_CONSUMER_JARVIS", "MANVI_CONSUMER_REPLACES",
	"MANVI_CONSUMER_VANI", "MANVI_CONSUMER_VANI_CMD", "MANVI_FUZZMAX", "MANVI_FUZZMIN",
	"MANVI_FUZZTIME", "MANVI_FUZZ_WORKERS", "MANVI_GATE_SOAK", "MANVI_GO_TEST_JSON_OUT",
	"MANVI_RELEASE_ENGINE", "MANVI_REQUIRE_MODULE_PINS", "MANVI_SMOKE_BIN",
	"MANVI_SMOKE_TIMEOUT_MS", "MANVI_STEP_TIMES", "MANVI_UPDATE_CONTRACT",
}

// manviTestEnv is what Manvi's tests set on a re-executed binary, a helper
// child, or their own process before building a registry.
var manviTestEnv = []string{
	"MANVI_BARE_APPROVER_HELPER", "MANVI_CATALOG_WRITER_HELPER", "MANVI_CODINGAGENT_ENV_DUMP",
	"MANVI_CREDENTIALS_LOCKED_MEM_CHILD", "MANVI_EXTRA_SKILL_DIRS", "MANVI_FSIZE_CHILD_DIR",
	"MANVI_HELPER_BASE", "MANVI_HELPER_DB", "MANVI_HELPER_DCSTORE", "MANVI_HELPER_REPO",
	"MANVI_LINUX_DIAGNOSTIC_PID", "MANVI_QUICK_HELPER", "MANVI_RUNPROC_SETSID_HELPER",
	"MANVI_RUNPROC_SETSID_OWNER", "MANVI_SESSION_CRASH_DIR", "MANVI_SESSION_CRASH_MODE",
	"MANVI_SESSION_CRASH_STEP", "MANVI_TEST_ALLOW_SKIP", "MANVI_TEST_BINARY",
	"MANVI_TEST_BLOCK_HELPER", "MANVI_TEST_CLONE_DST", "MANVI_TEST_CLONE_SRC",
	"MANVI_TEST_CODEX_BINARY", "MANVI_TEST_CODEX_TURN", "MANVI_TEST_CREDENTIAL_FD_MAIN",
	"MANVI_TEST_MCP_TOKEN", "MANVI_TEST_SECCOMP_CHILD", "MANVI_TUI_PTY_HELPER",
	"MANVI_TUI_PTY_PANIC", "MANVI_VERIFY_OWNER_HELPER",
}

// manviLateFlagEnv is the variables of the flags Manvi defines on the registry
// after NewHarnessRegistry returns, tier flags aside.
var manviLateFlagEnv = []string{
	"MANVI_HARNESS_BATCH_TOOL", "MANVI_HARNESS_CHECKPOINT_AUTO_CRITIC",
	"MANVI_HARNESS_CHECKPOINT_BOUNCES", "MANVI_HARNESS_CORE_TOOLS_ONLY",
	"MANVI_HARNESS_DEBATE_TOOL", "MANVI_HARNESS_DYNAMIC_TOOLS",
	"MANVI_HARNESS_EXEC_CONTAINMENT", "MANVI_HARNESS_EXEC_CONTAINMENT_ALLOW_PATHS",
	"MANVI_HARNESS_SCRIPT_TOOL", "MANVI_HARNESS_SERIAL_LOOKUPS", "MANVI_HARNESS_SPEC",
	"MANVI_HARNESS_TOOL_IDLE_TURNS", "MANVI_HARNESS_TOOL_PROFILE", "MANVI_HARNESS_TOOL_SURFACE",
	"MANVI_LLM_ANTHROPIC_WEB_SEARCH", "MANVI_LLM_ANTHROPIC_WEB_SEARCH_MAX_USES",
}

// manviTierEnv is the variables of Manvi's tier flags: a model, an effort and
// a fallback per tier, and the roster.
var manviTierEnv = []string{
	"MANVI_LLM_TIER_ADVISOR", "MANVI_LLM_TIER_ADVISOR_EFFORT", "MANVI_LLM_TIER_ADVISOR_FALLBACK",
	"MANVI_LLM_TIER_BASIC", "MANVI_LLM_TIER_BASIC_EFFORT", "MANVI_LLM_TIER_BASIC_FALLBACK",
	"MANVI_LLM_TIER_HEAVY", "MANVI_LLM_TIER_HEAVY_EFFORT", "MANVI_LLM_TIER_HEAVY_FALLBACK",
	"MANVI_LLM_TIER_LITE", "MANVI_LLM_TIER_LITE_EFFORT", "MANVI_LLM_TIER_LITE_FALLBACK",
	"MANVI_LLM_TIER_MAIN", "MANVI_LLM_TIER_MAIN_EFFORT", "MANVI_LLM_TIER_MAIN_FALLBACK",
	"MANVI_LLM_TIER_ROSTER",
}

// gitpulseEnv is what GitPulse and GitPulse-labs set on the manvi process they
// start, read themselves, or export from their workflows. The four that are
// flags of this catalogue (MANVI_HARNESS_INIT_ENABLED, MANVI_LLM_PROVIDER_DEFAULT,
// MANVI_LLM_LOCAL_BASE_URL, MANVI_LLM_LOCAL_MODEL) are checked with a value in
// TestConsumerFlagVariablesLoadAsFlags.
var gitpulseEnv = []string{
	"MANVI_AGY_BINARY", "MANVI_ANTHROPIC_BUDGET_LEDGER", "MANVI_ANTHROPIC_BUDGET_USD",
	"MANVI_CLAUDE_BINARY", "MANVI_CODEX_BINARY", "MANVI_CREDENTIAL_FD", "MANVI_GREP_BINARY",
	"MANVI_MODEL", "MANVI_REV", "MANVI_STATE_DIR", "MANVI_STORE_BINARY",
	"MANVI_UPDATE_CONTRACT", "MANVI_VERIFY_BINARY",
}

// devcouncilEnv is what DevCouncil's own Go code, tests and scripts read.
var devcouncilEnv = []string{
	"MANVI_GATE_SEED", "MANVI_GATE_SOAK", "MANVI_GREP_BINARY", "MANVI_MAP_BINARY",
	"MANVI_STORE_BINARY", "MANVI_VERIFY_BINARY",
}

// harnessRegistryWithEnv builds the harness registry against a supplied
// environment, so a test neither mutates the process nor inherits what the
// machine running it happens to export.
func harnessRegistryWithEnv(t *testing.T, environ ...string) (*Registry, error) {
	t.Helper()
	r := New()
	if err := DefineHarnessFlags(r); err != nil {
		t.Fatal(err)
	}
	r.envList = func() []string { return environ }
	r.envLookup = func(key string) (string, bool) {
		for _, kv := range environ {
			if k, v, ok := strings.Cut(kv, "="); ok && k == key {
				return v, true
			}
		}
		return "", false
	}
	return r, r.LoadEnv()
}

// Every name a consumer reads or exports is accepted by the same check that
// refuses a typo. This is the regression test for the bulk-integration
// failure: with six names known, Manvi's CLI died at startup on
// MANVI_FILE_LOG, MANVI_KEYCHAIN, MANVI_REQUIRE_MODULE_PINS and
// MANVI_USER_CONFIG.
func TestConsumerRuntimeVariablesAreAccepted(t *testing.T) {
	for group, names := range map[string][]string{
		"manvi runtime":     manviRuntimeEnv,
		"manvi scripts":     manviScriptEnv,
		"manvi tests":       manviTestEnv,
		"manvi late flags":  manviLateFlagEnv,
		"manvi tier flags":  manviTierEnv,
		"gitpulse":          gitpulseEnv,
		"devcouncil itself": devcouncilEnv,
	} {
		t.Run(group, func(t *testing.T) {
			environ := []string{"HOME=/home/x"}
			for _, name := range names {
				// One at a time as well as together: the error for a whole
				// group would name every miss, but a pass for the group must
				// not hide that one name was only accepted beside another.
				if _, err := harnessRegistryWithEnv(t, name+"=1"); err != nil {
					t.Errorf("%s is refused: %v", name, err)
				}
				environ = append(environ, name+"=1")
			}
			if _, err := harnessRegistryWithEnv(t, environ...); err != nil {
				t.Errorf("the %s variables together are refused: %v", group, err)
			}
		})
	}

	// And through the constructor consumers actually call, on the process
	// environment, with the names the failure reported.
	t.Run("NewHarnessRegistry on the process environment", func(t *testing.T) {
		for _, name := range []string{
			"MANVI_FILE_LOG", "MANVI_KEYCHAIN", "MANVI_REQUIRE_MODULE_PINS", "MANVI_USER_CONFIG",
			"MANVI_PROJECT_ROOT", "MANVI_LLM_TIER_MAIN", "MANVI_GRAPH", "MANVI_MCP_TRUST",
			"MANVI_MCP_TRUST_FILE", "MANVI_EXTRA_SKILL_DIRS", "MANVI_HARNESS_SPEC", "MANVI_REV",
		} {
			t.Setenv(name, "x")
		}
		// Present and empty is how a test clears a variable, and it is still
		// present: the check goes by name.
		t.Setenv("MANVI_STATE_DIR", "")
		if _, err := NewHarnessRegistry(""); err != nil {
			t.Fatalf("NewHarnessRegistry refuses variables consumers set: %v", err)
		}
	})
}

// The catalogue flags a consumer sets through the environment are read as
// flags, with their value and origin, not merely tolerated.
func TestConsumerFlagVariablesLoadAsFlags(t *testing.T) {
	reg, err := harnessRegistryWithEnv(t,
		"MANVI_HARNESS_INIT_ENABLED=false",
		"MANVI_LLM_PROVIDER_DEFAULT=local",
		"MANVI_LLM_LOCAL_BASE_URL=http://127.0.0.1:11434/v1",
		"MANVI_LLM_LOCAL_MODEL=fixture-model",
		"MANVI_STATE_DIR=/tmp/state", "MANVI_STORE_BINARY=/usr/local/bin/dcstore", "MANVI_MODEL=",
	)
	if err != nil {
		t.Fatalf("the environment GitPulse hands manvi is refused: %v", err)
	}
	for key, want := range map[string]string{
		HarnessInitEnabled: "false",
		LLMDefaultProvider: "local",
		LLMLocalBaseURL:    "http://127.0.0.1:11434/v1",
		LLMLocalModel:      "fixture-model",
	} {
		v, err := reg.Lookup(key)
		if err != nil || v.Raw != want || v.Origin != OriginEnv {
			t.Errorf("%s = (%q, %s, %v), want (%q, env, nil)", key, v.Raw, v.Origin, err, want)
		}
	}
}

// Broadening the list must not open the check. Each of these looks like
// something real — a misspelt flag, a misspelt runtime name, a family with
// nothing in it, a made-up name from a consumer's own test fixtures — and each
// is still refused, by name.
func TestUnknownVariablesAreStillRefused(t *testing.T) {
	unknown := []string{
		"MANVI_TYPO",
		// Misspelt flags, the first of them a safety flag.
		"MANVI_HARNESS_POSTUR", "MANVI_POLICY_FILEMODE", "MANVI_LLM_LOCAL_MODLE",
		// Misspelt or near-miss runtime names.
		"MANVI_STATE_DIRS", "MANVI_FILE_LOGS", "MANVI_LLM_LOCAL_KEEPALIVE", "MANVI_FX_FOO",
		"MANVI_HARNESS_SPECS", "MANVI_MAP_BINARY_PATH", "MANVI_REVISION",
		// Families need a member: the bare affix names nothing.
		"MANVI_BINARY", "MANVI__BINARY", "MANVI_HELPER", "MANVI__HELPER", "MANVI_HELPER_", "MANVI_TEST_", "MANVI_TEST",
		// Fixture names in consumers' tests that no program reads: Manvi's
		// contract and update tests, GitPulse's sidecar filter and manvi_use
		// tests. MANVI_LLM_ANTHROPIC_API_KEY is one of them — Manvi takes its
		// key from ANTHROPIC_API_KEY or the credential descriptor, so a key
		// exported under this name is an instruction that would be dropped.
		"MANVI_NEW_THING", "MANVI_NEW_THING_TWO", "MANVI_SOMETHING_ELSE", "MANVI_FIXTURE_ONLY_A_LITERAL",
		"MANVI_AUTO_UPDATE", "MANVI_CHECK_UPDATES", "MANVI_UPDATE_CHECK",
		"MANVI_LOG", "MANVI_X", "MANVI_LLM_ANTHROPIC_API_KEY",
	}
	for _, name := range unknown {
		_, err := harnessRegistryWithEnv(t, "HOME=/home/x", name+"=1")
		if err == nil {
			t.Errorf("%s is accepted; an unknown %s variable must be refused", name, envPrefix)
			continue
		}
		if !strings.Contains(err.Error(), "unknown") || !strings.Contains(err.Error(), name) {
			t.Errorf("%s: error %q should call it unknown and name it", name, err)
		}
	}

	// Known names beside it do not excuse an unknown one, and every unknown
	// name is reported, once, in order.
	_, err := harnessRegistryWithEnv(t,
		"MANVI_FILE_LOG=1", "MANVI_ZED=1", "MANVI_MAP_BINARY=/bin/devmap", "MANVI_ALPHA=1", "MANVI_ZED=2")
	if err == nil || !strings.Contains(err.Error(), "MANVI_ALPHA, MANVI_ZED") || strings.Contains(err.Error(), "MANVI_FILE_LOG") {
		t.Fatalf("err = %v, want it to name MANVI_ALPHA, MANVI_ZED and nothing else", err)
	}
	if strings.Count(err.Error(), "MANVI_ZED") != 1 {
		t.Errorf("err = %v, want MANVI_ZED named once", err)
	}
}

// A runtime name never excuses a legacy or a retired one. The legacy prefix is
// refused whatever follows it, including the spelling of a variable that is
// accepted under the current prefix, and every retired setting is refused
// beside any number of accepted names.
func TestLegacyAndRetiredVariablesAreStillRefused(t *testing.T) {
	for _, legacy := range []string{
		"DEVHARNESS_HARNESS_POSTURE", "DEVHARNESS_STATE_DIR", "DEVHARNESS_MAP_BINARY",
		"DEVHARNESS_FILE_LOG", "DEVHARNESS_LLM_TIER_MAIN", "DEVHARNESS_TEST_ALLOW_SKIP",
	} {
		_, err := harnessRegistryWithEnv(t, "MANVI_STATE_DIR=/s", "MANVI_FILE_LOG=1", legacy+"=1")
		want := envPrefix + strings.TrimPrefix(legacy, legacyEnvPrefix)
		if err == nil || !strings.Contains(err.Error(), legacy) || !strings.Contains(err.Error(), want) {
			t.Errorf("%s: err = %v, want a refusal naming it and %s", legacy, err, want)
		}
	}

	retired := Retirements()
	if len(retired) == 0 {
		t.Fatal("no retirements to check; this test would pass on nothing")
	}
	for _, r := range retired {
		_, err := harnessRegistryWithEnv(t, "MANVI_STATE_DIR=/s", "MANVI_FILE_LOG=1", r.Env+"=true")
		if err == nil || !strings.Contains(err.Error(), "retired") || !strings.Contains(err.Error(), r.Env) {
			t.Errorf("%s: err = %v, want a refusal calling it retired", r.Env, err)
		}
		if IsRuntimeEnv(r.Env) {
			t.Errorf("%s is a retired setting and is listed as a runtime variable", r.Env)
		}
		if err := DeclareRuntimeEnv(r.Env); err == nil {
			t.Errorf("DeclareRuntimeEnv accepted the retired %s", r.Env)
		}
		if IsRuntimeEnv(r.Env) {
			t.Errorf("a refused DeclareRuntimeEnv still registered %s", r.Env)
		}
	}
}

// The runtime list and the catalogue do not overlap. A catalogue flag that was
// also a runtime name would be two answers to what the variable is, and a late
// flag that the catalogue came to define would make Manvi's Define fail as a
// duplicate. Nor may a family swallow a flag's variable: typo detection inside
// a family is what the family gives up.
func TestRuntimeVariablesAndCatalogueFlagsAreDisjoint(t *testing.T) {
	r := New()
	if err := DefineHarnessFlags(r); err != nil {
		t.Fatal(err)
	}
	keys := r.Keys()
	if len(keys) == 0 {
		t.Fatal("the catalogue defines no flags; this test would pass on nothing")
	}
	for _, key := range keys {
		if env := EnvKey(key); IsRuntimeEnv(env) {
			t.Errorf("%s is the variable of the catalogue flag %s and is also accepted as a runtime variable", env, key)
		}
		for _, ns := range deferredFlagNamespaces {
			if strings.HasPrefix(key, ns) {
				t.Errorf("the catalogue defines %s under the deferred namespace %s, which closes it before any consumer runs", key, ns)
			}
		}
	}
	for name := range runtimeEnv {
		if !validRuntimeEnvName(name) {
			t.Errorf("runtimeEnv holds %q, which is not a %s variable name", name, envPrefix)
		}
		if _, both := lateFlagEnv[name]; both {
			t.Errorf("%s is in both runtimeEnv and lateFlagEnv", name)
		}
	}
	for name := range lateFlagEnv {
		if !validRuntimeEnvName(name) {
			t.Errorf("lateFlagEnv holds %q, which is not a %s variable name", name, envPrefix)
		}
	}
}

// NewHarnessRegistry loads the environment before a consumer can define its
// own flags. This walks the order Manvi's newRegistry takes — build, Define,
// LoadEnv again — and checks both halves: the first load does not refuse the
// variable of a flag that does not exist yet, and the second reads it as a
// flag and is exact about the namespace it now knows.
func TestFlagsDefinedAfterTheFirstEnvLoad(t *testing.T) {
	lateDefs := []Def{
		{Key: "harness.spec", Kind: KindString, Default: "", Mutable: HumanOnly},
		{Key: "llm.tier.main", Kind: KindString, Default: "", Mutable: HumanOnly},
		{Key: "llm.tier.main.effort", Kind: KindString, Default: "", Mutable: HumanOnly},
	}

	t.Run("a late flag set in the environment is read on the second load", func(t *testing.T) {
		reg, err := harnessRegistryWithEnv(t,
			"MANVI_HARNESS_SPEC=review", "MANVI_LLM_TIER_MAIN=claude-test", "MANVI_LLM_TIER_MAIN_EFFORT=high")
		if err != nil {
			t.Fatalf("the first load refuses variables of flags not defined yet: %v", err)
		}
		if err := reg.Define(lateDefs...); err != nil {
			t.Fatal(err)
		}
		if err := reg.LoadEnv(); err != nil {
			t.Fatalf("the second load: %v", err)
		}
		for key, want := range map[string]string{
			"harness.spec": "review", "llm.tier.main": "claude-test", "llm.tier.main.effort": "high",
		} {
			v, err := reg.Lookup(key)
			if err != nil || v.Raw != want || v.Origin != OriginEnv {
				t.Errorf("%s = (%q, %s, %v), want (%q, env, nil)", key, v.Raw, v.Origin, err, want)
			}
		}
	})

	t.Run("a misspelt tier is refused once the tier flags exist", func(t *testing.T) {
		reg, err := harnessRegistryWithEnv(t, "MANVI_LLM_TIER_MIAN=claude-test")
		if err != nil {
			t.Fatalf("the first load cannot know the tier names and must not refuse one: %v", err)
		}
		if err := reg.Define(lateDefs...); err != nil {
			t.Fatal(err)
		}
		err = reg.LoadEnv()
		if err == nil || !strings.Contains(err.Error(), "MANVI_LLM_TIER_MIAN") {
			t.Fatalf("err = %v, want the second load to refuse MANVI_LLM_TIER_MIAN", err)
		}
	})

	t.Run("the namespace prefix alone names nothing", func(t *testing.T) {
		if _, err := harnessRegistryWithEnv(t, "MANVI_LLM_TIER_=x"); err == nil {
			t.Fatal("MANVI_LLM_TIER_ is accepted")
		}
	})
}

// DeclareRuntimeEnv is how a consumer names a variable this package has never
// heard of, before the first load. It registers exactly what it is given and
// refuses anything that is not a current-prefix name.
func TestDeclareRuntimeEnv(t *testing.T) {
	// The registration is process-wide; put it back so no other test in this
	// binary sees a name this one declared.
	declaredRuntimeEnv.mu.Lock()
	saved := declaredRuntimeEnv.names
	declaredRuntimeEnv.names = map[string]struct{}{}
	declaredRuntimeEnv.mu.Unlock()
	t.Cleanup(func() {
		declaredRuntimeEnv.mu.Lock()
		declaredRuntimeEnv.names = saved
		declaredRuntimeEnv.mu.Unlock()
	})

	const declared, neighbour = "MANVI_ACME_WIDGET_LIMIT", "MANVI_ACME_WIDGET_LIMITS"
	if _, err := harnessRegistryWithEnv(t, declared+"=3"); err == nil {
		t.Fatalf("%s is accepted before anyone declared it", declared)
	}
	if err := DeclareRuntimeEnv(declared, declared); err != nil {
		t.Fatalf("DeclareRuntimeEnv: %v", err)
	}
	if !IsRuntimeEnv(declared) {
		t.Fatalf("IsRuntimeEnv(%s) = false after declaring it", declared)
	}
	if _, err := harnessRegistryWithEnv(t, declared+"=3"); err != nil {
		t.Fatalf("a declared variable is refused: %v", err)
	}
	if _, err := harnessRegistryWithEnv(t, neighbour+"=3"); err == nil || !strings.Contains(err.Error(), neighbour) {
		t.Fatalf("err = %v, want %s still refused: a declaration is a name, not a prefix", err, neighbour)
	}

	for _, bad := range []string{
		"", "MANVI_", "manvi_acme", "MANVI_acme", "MANVI_ACME-WIDGET", "MANVI_ACME WIDGET", "MANVI_ACME=1",
		"ACME_WIDGET", "DEVHARNESS_ACME_WIDGET", "DEVHARNESS_HARNESS_POSTURE",
		EnvKey("verify.rigor.enabled"),
	} {
		// Beside a good name, to show the call is all or nothing.
		if err := DeclareRuntimeEnv("MANVI_ACME_OTHER", bad); err == nil {
			t.Errorf("DeclareRuntimeEnv accepted %q", bad)
		}
	}
	if IsRuntimeEnv("MANVI_ACME_OTHER") {
		t.Error("a refused call registered the good name beside the bad one")
	}
	if _, err := harnessRegistryWithEnv(t, "DEVHARNESS_ACME_WIDGET=1"); err == nil {
		t.Error("a legacy variable is accepted after a refused declaration")
	}
}
