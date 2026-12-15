//go:build unix

package main

import (
	json "encoding/json/v2"
	"fmt"
	"os"
	"path/filepath"
	"regexp"
	"runtime"
	"slices"
	"strings"
	"testing"
)

// extractRustDoctorWarningKeys reads rust/devmap-cli/src/commands/doctor.rs and
// returns every unique `"*_warning"` JSON key emitted by `devmap doctor --json`.
func extractRustDoctorWarningKeys(t *testing.T) []string {
	t.Helper()
	_, thisFile, _, ok := runtime.Caller(0)
	if !ok {
		t.Fatal("runtime.Caller failed")
	}
	// backend/go_orchestrator/cmd/devcouncil/doctor_contract_test.go -> repo root
	repoRoot := filepath.Clean(filepath.Join(filepath.Dir(thisFile), "..", "..", "..", ".."))
	doctorRS := filepath.Join(repoRoot, "rust", "devmap-cli", "src", "commands", "doctor.rs")
	raw, err := os.ReadFile(doctorRS)
	if err != nil {
		t.Fatalf("read %s: %v", doctorRS, err)
	}
	// Match JSON field keys in doctor_report / extend_agent_tools:
	// e.g. `"edge_confidence_warning":` or `"agent_tools_warning".into()`
	re := regexp.MustCompile(`"([a-z][a-z0-9_]*_warning)"\s*(?::|\.into\(\))`)
	matches := re.FindAllStringSubmatch(string(raw), -1)
	seen := map[string]bool{}
	var keys []string
	for _, m := range matches {
		k := m[1]
		if !seen[k] {
			seen[k] = true
			keys = append(keys, k)
		}
	}
	slices.Sort(keys)
	if len(keys) < 19 {
		t.Fatalf("extracted only %d *_warning keys from %s (want >= 19): %v", len(keys), doctorRS, keys)
	}
	return keys
}

// TestDoctorContractEveryDevmapWarningIsSurfacedByDevcouncilDoctor verifies
// that every `*_warning` field emitted by `rust/devmap-cli/src/commands/doctor.rs`,
// plus `git.warning`, `freshness.repo_map.stale`, `freshness.stacked_lane.error`,
// and any future `*_warning` key, is surfaced by `devcouncil doctor` in both
// `--json` and text output (under both canonical `diagnostics` and legacy
// fallback modes).
func TestDoctorContractEveryDevmapWarningIsSurfacedByDevcouncilDoctor(t *testing.T) {
	t.Setenv("DEVMAP_HOME", "")
	warningKeys := extractRustDoctorWarningKeys(t)
	// Also test a hypothetical future warning key to ensure doctor.go never
	// silently drops newly added `*_warning` fields from doctor.rs.
	allKeys := append(slices.Clone(warningKeys), "future_new_probe_warning")

	type probeCase struct {
		name     string
		sentinel string
		payload  map[string]any
	}
	var cases []probeCase

	for _, key := range allKeys {
		code := strings.TrimSuffix(key, "_warning")
		sentinel := "CONTRACT_SENTINEL_" + strings.ToUpper(code)

		// 1. Legacy payload (no `diagnostics` array): tests fallback parsing.
		cases = append(cases, probeCase{
			name:     "legacy/" + key,
			sentinel: sentinel,
			payload: map[string]any{
				key: sentinel,
			},
		})

		// 2. Canonical payload (with `diagnostics` array): tests typed contract.
		cases = append(cases, probeCase{
			name:     "canonical/" + key,
			sentinel: sentinel,
			payload: map[string]any{
				key: sentinel,
				"diagnostics": []map[string]any{
					{
						"code":     code,
						"severity": "warning",
						"category": "contract",
						"message":  sentinel,
					},
				},
			},
		})
	}

	// Nested git.warning, freshness.repo_map.stale, and freshness.stacked_lane.error
	// under both legacy and canonical modes.
	cases = append(cases,
		probeCase{
			name:     "legacy/git.warning",
			sentinel: "CONTRACT_SENTINEL_GIT_WARNING",
			payload: map[string]any{
				"git": map[string]any{"warning": "CONTRACT_SENTINEL_GIT_WARNING", "error": nil},
			},
		},
		probeCase{
			name:     "canonical/git.warning",
			sentinel: "CONTRACT_SENTINEL_GIT_WARNING",
			payload: map[string]any{
				"git": map[string]any{"warning": "CONTRACT_SENTINEL_GIT_WARNING", "error": nil},
				"diagnostics": []map[string]any{
					{"code": "git_version", "severity": "warning", "category": "git", "message": "CONTRACT_SENTINEL_GIT_WARNING"},
				},
			},
		},
		probeCase{
			name:     "legacy/freshness.repo_map.stale",
			sentinel: "CONTRACT_SENTINEL_REPO_MAP_STALE",
			payload: map[string]any{
				"freshness": map[string]any{
					"repo_map":     map[string]any{"stale": true, "reason": "CONTRACT_SENTINEL_REPO_MAP_STALE"},
					"stacked_lane": map[string]any{"error": nil},
				},
			},
		},
		probeCase{
			name:     "canonical/freshness.repo_map.stale",
			sentinel: "CONTRACT_SENTINEL_REPO_MAP_STALE",
			payload: map[string]any{
				"freshness": map[string]any{
					"repo_map":     map[string]any{"stale": true, "reason": "CONTRACT_SENTINEL_REPO_MAP_STALE"},
					"stacked_lane": map[string]any{"error": nil},
				},
				"diagnostics": []map[string]any{
					{"code": "repo_map_stale", "severity": "warning", "category": "freshness", "message": "CONTRACT_SENTINEL_REPO_MAP_STALE", "remedy": "devmap build"},
				},
			},
		},
		probeCase{
			name:     "legacy/freshness.stacked_lane.error",
			sentinel: "CONTRACT_SENTINEL_STACKED_LANE_ERROR",
			payload: map[string]any{
				"freshness": map[string]any{
					"repo_map":     map[string]any{"stale": false, "reason": nil},
					"stacked_lane": map[string]any{"error": "CONTRACT_SENTINEL_STACKED_LANE_ERROR"},
				},
			},
		},
		probeCase{
			name:     "canonical/freshness.stacked_lane.error",
			sentinel: "CONTRACT_SENTINEL_STACKED_LANE_ERROR",
			payload: map[string]any{
				"freshness": map[string]any{
					"repo_map":     map[string]any{"stale": false, "reason": nil},
					"stacked_lane": map[string]any{"error": "CONTRACT_SENTINEL_STACKED_LANE_ERROR"},
				},
				"diagnostics": []map[string]any{
					{"code": "stacked_lane_error", "severity": "warning", "category": "freshness", "message": "CONTRACT_SENTINEL_STACKED_LANE_ERROR", "remedy": "devmap build"},
				},
			},
		},
	)

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			rawJSON, err := json.Marshal(tc.payload)
			if err != nil {
				t.Fatalf("marshal payload: %v", err)
			}
			env, err := parseDevmapDoctorJSON(rawJSON)
			if err != nil {
				t.Fatalf("parseDevmapDoctorJSON: %v", err)
			}
			report := doctorReport{OK: true, Root: "/tmp/contract-test"}
			applyDevmapDoctorEnvelope(env, &report)
			report.OK = len(report.Problems) == 0

			// 1. Verify JSON output contains the sentinel.
			encoded, err := json.Marshal(report)
			if err != nil {
				t.Fatalf("marshal doctorReport: %v", err)
			}
			if !strings.Contains(string(encoded), tc.sentinel) {
				t.Fatalf("doctor --json dropped %s (sentinel %q not in JSON):\n%s", tc.name, tc.sentinel, string(encoded))
			}

			// 2. Verify text output contains the sentinel.
			_, textOut := captureStdout(t, func() int {
				printDoctor(report)
				return 0
			})
			if !strings.Contains(textOut, tc.sentinel) {
				t.Fatalf("doctor text output dropped %s (sentinel %q not in text):\n%s", tc.name, tc.sentinel, textOut)
			}

			// 3. Verify store_index vs search_index labeling invariant.
			if strings.HasSuffix(tc.name, "/store_index_warning") {
				if report.DevmapSearchIndexDamaged {
					t.Fatalf("store_index_warning must not set devmap_search_index_damaged")
				}
				if !strings.Contains(textOut, "devmap store index:") {
					t.Fatalf("store_index_warning must be labeled 'devmap store index:':\n%s", textOut)
				}
				if strings.Contains(textOut, "devmap search index:") {
					t.Fatalf("store_index_warning must not be labeled 'devmap search index:':\n%s", textOut)
				}
			}
			if strings.HasSuffix(tc.name, "/search_index_warning") {
				if !strings.Contains(textOut, "devmap search index:") {
					t.Fatalf("search_index_warning must be labeled 'devmap search index:':\n%s", textOut)
				}
			}
		})
	}

	// Verify plugin_cleanup_note does not trigger warnings or fail doctor.
	t.Run("ignores_plugin_cleanup_note", func(t *testing.T) {
		rawJSON := []byte(fmt.Sprintf(`{"plugin_cleanup_note":%q,"diagnostics":[]}`, "leftover cache version 0.0.1"))
		env, err := parseDevmapDoctorJSON(rawJSON)
		if err != nil {
			t.Fatalf("parseDevmapDoctorJSON: %v", err)
		}
		report := doctorReport{OK: true, Root: "/tmp/contract-test"}
		applyDevmapDoctorEnvelope(env, &report)
		report.OK = len(report.Problems) == 0
		if !report.OK {
			t.Fatalf("plugin_cleanup_note must not fail doctor: problems=%v", report.Problems)
		}
		if len(report.Warnings) != 0 || len(report.HostWarnings) != 0 || len(report.DevmapDiagnostics) != 0 {
			t.Fatalf("plugin_cleanup_note must not emit warnings/diagnostics: %+v", report)
		}
	})
}
