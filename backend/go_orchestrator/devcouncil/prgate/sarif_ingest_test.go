package prgate

import (
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

const (
	semgrepSARIF = `{
  "version": "2.1.0",
  "$schema": "https://json.schemastore.org/sarif-2.1.0.json",
  "runs": [{
    "tool": {"driver": {"name": "Semgrep OSS"}},
    "results": [{
      "ruleId": "go.lang.security.audit.sqli.formatted-sql",
      "level": "error",
      "message": {"text": "RAW SECRET SQL SNIPPET: password=supersecret_token_12345"},
      "locations": [{
        "physicalLocation": {
          "artifactLocation": {"uri": "backend/db/query.go"},
          "region": {"startLine": 42}
        }
      }]
    }]
  }]
}`

	ruffSARIF = `{
  "version": "2.1.0",
  "runs": [{
    "tool": {"driver": {"name": "ruff"}},
    "results": [{
      "ruleId": "S603",
      "level": "warning",
      "message": {"text": "subprocess call: check for execution of untrusted input"},
      "locations": [{
        "physicalLocation": {
          "artifactLocation": {"uri": "scripts/deploy.py"},
          "region": {"startLine": 19}
        }
      }]
    }]
  }]
}`

	eslintSARIF = `{
  "version": "2.1.0",
  "runs": [{
    "tool": {"driver": {"name": "ESLint"}},
    "results": [{
      "ruleId": "security/detect-eval-with-expression",
      "level": "error",
      "message": {"text": "eval with argument of type Identifier"},
      "locations": [{
        "physicalLocation": {
          "artifactLocation": {"uri": "file:///web/src/eval_helper.ts"},
          "region": {"startLine": 7}
        }
      }]
    }]
  }]
}`

	golangciSARIF = `{
  "version": "2.1.0",
  "runs": [{
    "tool": {"driver": {"name": "golangci-lint"}},
    "results": [{
      "ruleId": "gosec",
      "level": "warning",
      "message": {"text": "G104: Errors unhandled"},
      "locations": [{
        "physicalLocation": {
          "artifactLocation": {"uri": "./pkg/net/client.go"},
          "region": {"startLine": 88}
        }
      }]
    }]
  }]
}`

	codeqlSARIF = `{
  "version": "2.1.0",
  "runs": [{
    "tool": {
      "driver": {
        "name": "CodeQL",
        "rules": [{
          "id": "go/command-injection",
          "defaultConfiguration": {"level": "warning"},
          "properties": {"security-severity": "9.3"}
        }]
      }
    },
    "results": [
      {
        "ruleIndex": 0,
        "message": {"text": "Unsanitized user input flows to exec.Command"},
        "locations": [{
          "physicalLocation": {
            "artifactLocation": {"uri": "cmd/runner/exec.go"},
            "region": {"startLine": 115}
          }
        }]
      },
      {
        "ruleId": "go/suppressed-example",
        "level": "error",
        "suppressions": [{"kind": "inSource", "status": "accepted"}],
        "message": {"text": "Suppressed alert should be ignored"},
        "locations": [{
          "physicalLocation": {
            "artifactLocation": {"uri": "cmd/runner/ignored.go"},
            "region": {"startLine": 10}
          }
        }]
      }
    ]
  }]
}`
)

func baseCleanEvalInput() EvalInput {
	return EvalInput{
		Mode:         "enforce",
		BaseSHA:      testBase,
		HeadSHA:      testHead,
		MergeBaseSHA: testBase,
		Range:        cleanRange(),
		Blast:        cleanBlast(),
	}
}

func TestParseSARIFSupportedToolsAndPrivacyInvariants(t *testing.T) {
	dir := t.TempDir()
	files := map[string]string{
		"semgrep.sarif":  semgrepSARIF,
		"ruff.sarif":     ruffSARIF,
		"eslint.sarif":   eslintSARIF,
		"golangci.sarif": golangciSARIF,
		"codeql.sarif":   codeqlSARIF,
	}
	var paths []string
	for name, body := range files {
		p := filepath.Join(dir, name)
		if err := os.WriteFile(p, []byte(body), 0o600); err != nil {
			t.Fatal(err)
		}
		paths = append(paths, p)
	}

	inputs := LoadSARIFInputs(paths)
	for _, in := range inputs {
		if in.Err != nil {
			t.Fatalf("unexpected error loading %s: %v", in.Path, in.Err)
		}
	}

	evalIn := baseCleanEvalInput()
	evalIn.SARIFInputs = inputs

	rep1 := Evaluate(evalIn)
	// Reverse input order and confirm determinism.
	for i, j := 0, len(inputs)-1; i < j; i, j = i+1, j-1 {
		inputs[i], inputs[j] = inputs[j], inputs[i]
	}
	evalIn.SARIFInputs = inputs
	rep2 := Evaluate(evalIn)

	if rep1.Outcome != OutcomeFailure || rep1.ExitCode != ExitFail {
		t.Fatalf("got outcome=%q exit=%d, want failure/1", rep1.Outcome, rep1.ExitCode)
	}
	if len(rep1.Findings) != 5 {
		t.Fatalf("got %d findings, want 5 (1 per tool, suppressed excluded): %+v", len(rep1.Findings), rep1.Findings)
	}
	// Verify Semgrep (error), ESLint (error), and CodeQL (security-severity 9.3) are blocking; Ruff & golangci-lint are advisory.
	if rep1.Summary.BlockingFindings != 3 || rep1.Summary.AdvisoryFindings != 2 {
		t.Fatalf("got blocking=%d advisory=%d, want 3/2", rep1.Summary.BlockingFindings, rep1.Summary.AdvisoryFindings)
	}

	// Verify privacy invariants: raw tool message text never leaks into FindingItem, JSON, Markdown, or SARIF.
	for i, f := range rep1.Findings {
		if f != rep2.Findings[i] {
			t.Fatalf("non-deterministic finding at %d: %+v != %+v", i, f, rep2.Findings[i])
		}
		if f.GapType != "external_sast" {
			t.Fatalf("finding %d gap_type=%q, want external_sast", i, f.GapType)
		}
		if f.Message != FixedGapMessage("external_sast") {
			t.Fatalf("finding %d message=%q, want fixed message", i, f.Message)
		}
		if strings.Contains(f.Message, "supersecret") || strings.Contains(f.EvidenceRedacted, "supersecret") {
			t.Fatalf("raw SARIF message leaked into finding %+v", f)
		}
		if f.RuleID == "" || f.Tool == "" {
			t.Fatalf("finding %d missing tool/rule_id: %+v", i, f)
		}
	}

	md := RenderMarkdown(rep1)
	if strings.Contains(md, "supersecret") || strings.Contains(md, "RAW SECRET") {
		t.Fatalf("raw SARIF message leaked into Markdown output")
	}
	sarifOut, err := RenderSARIF(rep1)
	if err != nil {
		t.Fatalf("RenderSARIF: %v", err)
	}
	if strings.Contains(string(sarifOut), "supersecret") {
		t.Fatalf("raw SARIF message leaked into exported SARIF output")
	}
}

func TestSARIFSecretPathRedacted(t *testing.T) {
	payload := `{
  "version": "2.1.0",
  "runs": [{
    "tool": {"driver": {"name": "Semgrep"}},
    "results": [{
      "ruleId": "generic.secrets.rule",
      "level": "error",
      "message": {"text": "leaked"},
      "locations": [{
        "physicalLocation": {
          "artifactLocation": {"uri": ".env.production"},
          "region": {"startLine": 3}
        }
      }]
    }]
  }]
}`
	rep, err := ParseSARIF([]byte(payload))
	if err != nil {
		t.Fatalf("ParseSARIF: %v", err)
	}
	evalIn := baseCleanEvalInput()
	evalIn.SARIFInputs = []SARIFInputResult{{Path: "semgrep.sarif", Report: rep}}
	out := Evaluate(evalIn)
	if len(out.Findings) != 1 {
		t.Fatalf("expected 1 finding, got %d", len(out.Findings))
	}
	if out.Findings[0].Path != policy.WithheldSecretPath {
		t.Fatalf("got path=%q, want %q", out.Findings[0].Path, policy.WithheldSecretPath)
	}
}

func TestSARIFFailClosedDegradedExit2(t *testing.T) {
	dir := t.TempDir()

	malformedPath := filepath.Join(dir, "bad.sarif")
	if err := os.WriteFile(malformedPath, []byte(`{not valid json`), 0o600); err != nil {
		t.Fatal(err)
	}
	unsupportedPath := filepath.Join(dir, "v1.sarif")
	if err := os.WriteFile(unsupportedPath, []byte(`{"version":"1.0.0","runs":[]}`), 0o600); err != nil {
		t.Fatal(err)
	}
	missingPath := filepath.Join(dir, "does_not_exist.sarif")

	cases := []struct {
		name     string
		inputs   []SARIFInputResult
		wantCode string
	}{
		{
			name:     "unreadable_file",
			inputs:   LoadSARIFInputs([]string{missingPath}),
			wantCode: DegradedSARIFUnreadable,
		},
		{
			name:     "malformed_json",
			inputs:   LoadSARIFInputs([]string{malformedPath}),
			wantCode: DegradedSARIFParseFailed,
		},
		{
			name:     "unsupported_version",
			inputs:   LoadSARIFInputs([]string{unsupportedPath}),
			wantCode: DegradedSARIFUnsupportedVersion,
		},
		{
			name: "oversize_payload",
			inputs: func() []SARIFInputResult {
				_, err := ParseSARIF(make([]byte, MaxSARIFInputBytes+1))
				return []SARIFInputResult{{Path: "huge.sarif", Err: err}}
			}(),
			wantCode: DegradedSARIFTooLarge,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			evalIn := baseCleanEvalInput()
			evalIn.SARIFInputs = tc.inputs
			rep := Evaluate(evalIn)
			if rep.Outcome != OutcomeError {
				t.Fatalf("got outcome=%q, want error", rep.Outcome)
			}
			if rep.ExitCode != ExitError {
				t.Fatalf("got exit_code=%d, want %d", rep.ExitCode, ExitError)
			}
			found := false
			for _, d := range rep.Degraded {
				if d.Code == tc.wantCode {
					found = true
					break
				}
			}
			if !found {
				t.Fatalf("expected degraded code %q in %+v", tc.wantCode, rep.Degraded)
			}
		})
	}
}
