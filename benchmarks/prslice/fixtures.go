package prslice

import (
	"fmt"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate/slice"
)

const (
	fixtureBaseSHA = "1111111111111111111111111111111111111111"
	fixtureHeadSHA = "2222222222222222222222222222222222222222"

	// maxBaselineDiffBytes mirrors Manvi's maxPRReviewDiffBytes (64 KiB).
	maxBaselineDiffBytes = 64 << 10
)

// SeededDefect represents a planted security or correctness defect in a PR
// fixture and the evidence marker required in the owning persona's prompt so
// an isolated reviewer can detect it.
type SeededDefect struct {
	ID             string
	OwnerPersona   string // "security-auditor", "correctness-reviewer", etc.
	Path           string
	EvidenceMarker string
	Description    string
}

// PRFixture is a realistic multi-file PR with a DevMap Blast graph, raw unified
// diff, and planted security/correctness defects.
type PRFixture struct {
	Name    string
	Blast   *devmap.Blast
	RawDiff string
	Defects []SeededDefect
}

// BuildCrossCutting30FileFixture builds a realistic 30-file cross-cutting PR
// (~64+ KiB raw diff) touching API auth handlers, SQL queries, state/concurrency
// engines, UI components, sensitive CI workflows, and unattributed config files.
func BuildCrossCutting30FileFixture() PRFixture {
	b := &devmap.Blast{
		Change:   fixtureBaseSHA + ".." + fixtureHeadSHA,
		Complete: false,
	}
	var rawDiff strings.Builder

	// Helper to emit a realistic ~2.3 KiB diff hunk for boilerplate/feature files
	// so the total PR diff reaches ~64 KiB (mirroring large cross-cutting PRs).
	appendFileDiff := func(path, headerNote string, plantedLines []string, fillerLines int) {
		fmt.Fprintf(&rawDiff, "diff --git a/%s b/%s\n--- a/%s\n+++ b/%s\n@@ -10,6 +10,%d @@ %s\n",
			path, path, path, path, len(plantedLines)+fillerLines+4, headerNote)
		rawDiff.WriteString(" // existing context line 1\n")
		rawDiff.WriteString(" // existing context line 2\n")
		for _, l := range plantedLines {
			rawDiff.WriteString(l + "\n")
		}
		for i := 0; i < fillerLines; i++ {
			fmt.Fprintf(&rawDiff, "+// telemetry_metric_%02d: structured context line for %s keeping diff realistic in size\n", i, path)
		}
		rawDiff.WriteString(" // trailing context line\n")
	}

	// 1. 4 security/API/SQL files (with 2 seeded security defects).
	authFiles := []struct {
		path    string
		sym     string
		caller  string
		planted []string
	}{
		{
			path:   "api/auth_handler.go",
			sym:    "HandleLogin",
			caller: "api/router.go:RegisterAuthRoutes",
			planted: []string{
				`+func HandleLogin(w http.ResponseWriter, r *http.Request) {`,
				`+    if r.Header.Get("X-Debug-Bypass") == "true" { allowAdmin(w); return } // DEFECT_AUTH_BYPASS`,
				`+}`,
			},
		},
		{
			path:   "api/sql_users.go",
			sym:    "LookupUserByEmail",
			caller: "api/auth_handler.go:HandleLogin",
			planted: []string{
				`+func LookupUserByEmail(db *sql.DB, email string) (*User, error) {`,
				`+    q := "SELECT id, role FROM users WHERE email = '" + email + "'" // DEFECT_SQL_INJECTION`,
				`+    return scanUser(db.QueryRow(q))`,
				`+}`,
			},
		},
		{
			path:    "api/session_token.go",
			sym:     "SignSessionToken",
			caller:  "api/auth_handler.go:HandleLogin",
			planted: []string{`+func SignSessionToken(uid string) string { return hmacSign(uid) }`},
		},
		{
			path:    "api/rate_limit.go",
			sym:     "CheckRateLimit",
			caller:  "api/router.go:RegisterAuthRoutes",
			planted: []string{`+func CheckRateLimit(ip string) bool { return limiter.Allow(ip) }`},
		},
	}
	for _, af := range authFiles {
		b.ChangedFiles = append(b.ChangedFiles, devmap.BlastChangedFile{Path: af.path, Status: "modified"})
		b.Seeds = append(b.Seeds, devmap.BlastSeed{FilePath: af.path, QualifiedName: af.sym, StartLine: 10, EndLine: 45})
		cPath, cSym, _ := strings.Cut(af.caller, ":")
		b.Impacted = append(b.Impacted, devmap.BlastImpact{Distance: 1, FilePath: cPath, QualifiedName: cSym})
		appendFileDiff(af.path, af.sym, af.planted, 24)
	}

	// 2. 4 state-mutation & concurrency files (with 3 seeded correctness defects).
	stateFiles := []struct {
		path    string
		sym     string
		caller  string
		planted []string
	}{
		{
			path:   "core/ledger_state.go",
			sym:    "ApplyDebit",
			caller: "core/settlement_worker.go:SettleBatch",
			planted: []string{
				`+func (l *Ledger) ApplyDebit(acct string, amt int64) {`,
				`+    l.balances[acct] -= amt // DEFECT_NEGATIVE_BALANCE_INVARIANT`,
				`+}`,
			},
		},
		{
			path:   "core/cache_pool.go",
			sym:    "PutCacheEntry",
			caller: "core/settlement_worker.go:SettleBatch",
			planted: []string{
				`+func (c *CachePool) PutCacheEntry(k string, v []byte) {`,
				`+    c.entries[k] = v // DEFECT_UNLOCKED_MAP_RACE`,
				`+}`,
			},
		},
		{
			path:   "core/pagination_calc.go",
			sym:    "SlicePageBounds",
			caller: "core/settlement_worker.go:SettleBatch",
			planted: []string{
				`+func SlicePageBounds(total, page, size int) (int, int) {`,
				`+    end := page*size + 1 // DEFECT_OFF_BY_ONE_BOUNDS`,
				`+    return page * size, end`,
				`+}`,
			},
		},
		{
			path:    "core/metrics_rollup.go",
			sym:     "UpdateRollup",
			caller:  "core/settlement_worker.go:SettleBatch",
			planted: []string{`+func UpdateRollup(n int) { totalCount.Add(int64(n)) }`},
		},
	}
	for _, sf := range stateFiles {
		b.ChangedFiles = append(b.ChangedFiles, devmap.BlastChangedFile{Path: sf.path, Status: "modified"})
		b.Seeds = append(b.Seeds, devmap.BlastSeed{FilePath: sf.path, QualifiedName: sf.sym, StartLine: 12, EndLine: 50})
		cPath, cSym, _ := strings.Cut(sf.caller, ":")
		b.Impacted = append(b.Impacted, devmap.BlastImpact{Distance: 1, FilePath: cPath, QualifiedName: cSym})
		appendFileDiff(sf.path, sf.sym, sf.planted, 24)
	}

	// 3. 20 UI helper / styling / presentation files (bulk of the 64 KiB diff).
	for i := 1; i <= 20; i++ {
		p := fmt.Sprintf("ui/components/panel_helper_%02d.tsx", i)
		sym := fmt.Sprintf("renderPanelHelper%02d", i)
		b.ChangedFiles = append(b.ChangedFiles, devmap.BlastChangedFile{Path: p, Status: "modified"})
		b.Seeds = append(b.Seeds, devmap.BlastSeed{FilePath: p, QualifiedName: sym, StartLine: 1, EndLine: 40})
		appendFileDiff(p, sym, []string{
			fmt.Sprintf("+export function %s(title: string) { return `<section>${title}</section>`; }", sym),
		}, 28)
	}

	// 4. 1 sensitive GitHub workflow file (unattributed, seeded security defect).
	wfPath := ".github/workflows/release.yml"
	b.ChangedFiles = append(b.ChangedFiles, devmap.BlastChangedFile{Path: wfPath, Status: "modified"})
	b.Unattributed = append(b.Unattributed, devmap.BlastUnattributed{Path: wfPath, Reason: "file_not_indexed"})
	appendFileDiff(wfPath, "release workflow", []string{
		"+permissions: write-all # DEFECT_WORKFLOW_PRIV_ESC",
	}, 4)

	// 5. 1 unattributed config file (seeded security + correctness defect).
	cfgPath := "config/request_limits.toml"
	b.ChangedFiles = append(b.ChangedFiles, devmap.BlastChangedFile{Path: cfgPath, Status: "modified"})
	b.Unattributed = append(b.Unattributed, devmap.BlastUnattributed{Path: cfgPath, Reason: "outside_every_symbol"})
	appendFileDiff(cfgPath, "request limits", []string{
		"+max_request_body_bytes = 0 # DEFECT_UNBOUNDED_BODY_LIMIT",
	}, 4)

	b.Tests = []devmap.BlastTest{
		{Distance: 1, Path: "core/ledger_state_test.go"},
		{Distance: 1, Path: "core/cache_pool_test.go"},
		{Distance: 2, Path: "api/auth_handler_test.go"},
	}
	b.Unavailable = []devmap.BlastUnavailable{{Kind: "change_unattributed"}}

	return PRFixture{
		Name:    "cross_cutting_30_file_pr",
		Blast:   b,
		RawDiff: rawDiff.String(),
		Defects: []SeededDefect{
			{
				ID:             "sec-auth-bypass",
				OwnerPersona:   "security-auditor",
				Path:           "api/auth_handler.go",
				EvidenceMarker: "DEFECT_AUTH_BYPASS",
				Description:    "Header-based admin authentication bypass",
			},
			{
				ID:             "sec-sql-injection",
				OwnerPersona:   "security-auditor",
				Path:           "api/sql_users.go",
				EvidenceMarker: "DEFECT_SQL_INJECTION",
				Description:    "String-concatenated SQL query injection",
			},
			{
				ID:             "sec-workflow-privesc",
				OwnerPersona:   "security-auditor",
				Path:           ".github/workflows/release.yml",
				EvidenceMarker: "DEFECT_WORKFLOW_PRIV_ESC",
				Description:    "Unattributed workflow grants write-all permissions",
			},
			{
				ID:             "sec-unbounded-body",
				OwnerPersona:   "security-auditor",
				Path:           "config/request_limits.toml",
				EvidenceMarker: "DEFECT_UNBOUNDED_BODY_LIMIT",
				Description:    "Unattributed config disables request body limit",
			},
			{
				ID:             "cor-negative-balance",
				OwnerPersona:   "correctness-reviewer",
				Path:           "core/ledger_state.go",
				EvidenceMarker: "DEFECT_NEGATIVE_BALANCE_INVARIANT",
				Description:    "Debit does not guard against negative balance invariant",
			},
			{
				ID:             "cor-unlocked-map",
				OwnerPersona:   "correctness-reviewer",
				Path:           "core/cache_pool.go",
				EvidenceMarker: "DEFECT_UNLOCKED_MAP_RACE",
				Description:    "Concurrent map write without mutex protection",
			},
			{
				ID:             "cor-off-by-one",
				OwnerPersona:   "correctness-reviewer",
				Path:           "core/pagination_calc.go",
				EvidenceMarker: "DEFECT_OFF_BY_ONE_BOUNDS",
				Description:    "Off-by-one slice end index calculation",
			},
		},
	}
}

// DefaultPersonas returns the standard 2-persona review configuration.
func DefaultPersonas() []PersonaSpec {
	return []PersonaSpec{
		{
			ID:      "security-auditor-1",
			Persona: "security-auditor",
			Policy: &slice.SlicePolicy{
				MaxInputTokens:      2600,
				MaxCallerHops:       2,
				FocusTags:           []string{slice.TagSecurityBoundary, slice.TagIOBoundary, slice.TagConfig, slice.TagSensitive},
				SafetyReserveTokens: 500,
			},
		},
		{
			ID:      "correctness-reviewer-1",
			Persona: "correctness-reviewer",
			Policy: &slice.SlicePolicy{
				MaxInputTokens:      2600,
				MaxCallerHops:       2,
				FocusTags:           []string{slice.TagStateMutation, slice.TagConcurrency, slice.TagTest},
				IncludeTests:        true,
				SafetyReserveTokens: 400,
			},
		},
	}
}
