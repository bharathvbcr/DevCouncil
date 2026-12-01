package main

import (
	"os"
	"path/filepath"
	"reflect"
	"regexp"
	"sort"
	"strings"
	"testing"
	"time"
)

// These tests read the workflow files as text. The repository has no YAML
// dependency and takes none for this; the workflow's shape (where an `if:` or a
// permission sits) is what they pin, and a step is a block that starts at
// `      - ` under `steps:`.

const workflowDir = "../../../../.github/workflows"

type wfStep struct {
	name  string
	lines []string
}

// has reports whether the step's own YAML, comments excluded, contains sub.
// A comment above the next step is split onto this one, and must not count.
func (s wfStep) has(sub string) bool {
	var code []string
	for _, l := range s.lines {
		if !strings.HasPrefix(strings.TrimSpace(l), "#") {
			code = append(code, l)
		}
	}
	return strings.Contains(strings.Join(code, "\n"), sub)
}

type wfFile struct {
	text   string
	header []string // everything before `steps:`
	steps  []wfStep
}

func loadWorkflow(t *testing.T, name string) wfFile {
	t.Helper()
	body, err := os.ReadFile(filepath.Join(workflowDir, name))
	if err != nil {
		t.Fatal(err)
	}
	f := wfFile{text: string(body)}
	inSteps := false
	for _, line := range strings.Split(f.text, "\n") {
		if !inSteps {
			f.header = append(f.header, line)
			if line == "    steps:" {
				inSteps = true
			}
			continue
		}
		if strings.HasPrefix(line, "      - ") {
			f.steps = append(f.steps, wfStep{})
		}
		if len(f.steps) > 0 {
			cur := &f.steps[len(f.steps)-1]
			cur.lines = append(cur.lines, line)
			if m := regexp.MustCompile(`^      - (?:name|uses): (.*)$`).FindStringSubmatch(line); m != nil && cur.name == "" {
				cur.name = strings.TrimSpace(m[1])
			}
			if m := regexp.MustCompile(`^        name: (.*)$`).FindStringSubmatch(line); m != nil {
				cur.name = strings.TrimSpace(m[1])
			}
		}
	}
	return f
}

func (f wfFile) step(t *testing.T, prefix string) wfStep {
	t.Helper()
	for _, s := range f.steps {
		if strings.HasPrefix(s.name, prefix) {
			return s
		}
	}
	t.Fatalf("no step starting %q; steps are %v", prefix, func() (n []string) {
		for _, s := range f.steps {
			n = append(n, s.name)
		}
		return
	}())
	return wfStep{}
}

// gated is the condition of every step that needs the selector binary: it runs
// whatever earlier steps did, but only when the selector was built.
const gated = "if: ${{ !cancelled() && steps.selector.outcome == 'success' }}"

// fullGated is gated plus the scope step's answer, read fail-closed: only an
// explicit "false" leaves the full suite (and the audit, which compares the
// selection against it) out. An empty output, from a scope step that crashed
// or was skipped, runs it.
const fullGated = "if: ${{ !cancelled() && steps.selector.outcome == 'success' && steps.scope.outputs.full != 'false' }}"

func TestTheWorkflowRunsThePlanAndTheFullSuiteWhateverEarlierStepsDid(t *testing.T) {
	f := loadWorkflow(t, "selected-tests.yml")
	if s := f.step(t, "Plan the selection"); !s.has(gated) {
		t.Errorf("step %q lacks `%s`: a failed devmap build or index would skip it, and the full suite and the artifact with it", "Plan the selection", gated)
	}
	for _, name := range []string{"Full suite", "Audit the selection"} {
		if s := f.step(t, name); !s.has(fullGated) {
			t.Errorf("step %q lacks `%s`: a failed devmap build or index would skip it, or a crashed scope step would leave the full suite out", name, fullGated)
		}
	}
	if full := f.step(t, "Full suite"); full.has("continue-on-error") {
		t.Error("the Full suite step is the gate and must not continue on error")
	}
	upload := f.step(t, "Upload selection-recall.json")
	if !upload.has("if: ${{ always() }}") {
		t.Error("the artifact must be uploaded on every run")
	}
}

func TestADevmapBuildOrIndexFailureIsAWarningNotAFailedJob(t *testing.T) {
	f := loadWorkflow(t, "selected-tests.yml")
	for _, name := range []string{"Build devmap", "Index this commit"} {
		s := f.step(t, name)
		if !s.has("continue-on-error: true") {
			t.Errorf("step %q must continue on error: its failure is a blast error, which runs everything", name)
		}
	}
	index := f.step(t, "Index this commit")
	if !index.has("::warning::") {
		t.Error("a failed index must say so with ::warning::")
	}
	for _, name := range []string{"Index this commit", "Plan the selection"} {
		if !f.step(t, name).has("timeout-minutes:") {
			t.Errorf("step %q has no timeout-minutes", name)
		}
	}
}

func TestTheJobCanOnlyReadContentsAndHoldsNoToken(t *testing.T) {
	f := loadWorkflow(t, "selected-tests.yml")
	header := strings.Join(f.header, "\n")
	if !regexp.MustCompile(`(?m)^    permissions:\n      contents: read\n    (?:\S|#)`).MatchString(header) {
		t.Errorf("job permissions must be exactly contents: read:\n%s", header)
	}
	if strings.Contains(f.text, "actions: read") || strings.Contains(f.text, "actions: write") {
		t.Error("nothing in this job reads or writes Actions: upload-artifact uses the runner's own token")
	}
	if strings.Contains(f.text, "GH_TOKEN") || strings.Contains(f.text, "github.token") {
		t.Error("no step needs GITHUB_TOKEN: cargo build and test run the changed code")
	}
}

func TestTheAuditIsToldWhichRunItRecords(t *testing.T) {
	f := loadWorkflow(t, "selected-tests.yml")
	audit := f.step(t, "Audit the selection")
	for _, want := range []string{`--ref "$GITHUB_REF"`, `--event "$GITHUB_EVENT_NAME"`, `--run-id "$GITHUB_RUN_ID"`} {
		if !audit.has(want) {
			t.Errorf("the audit step does not pass %s", want)
		}
	}
	if audit.has("--base-artifact") || audit.has("--base-branch") {
		t.Error("the audit step passes a base artifact: the job records, it does not measure recall")
	}
	if !audit.has("continue-on-error: true") {
		t.Error("the audit is not a gate: it must continue on error")
	}
}

func TestTheWorkflowRunsTheSelectorsEndToEndTestsUnderTheE2ETagAndOnlyThose(t *testing.T) {
	f := loadWorkflow(t, "selected-tests.yml")
	s := f.step(t, "Selector end-to-end")
	if !s.has("-tags e2e") || !s.has("-run '^TestE2E'") || !s.has("./cmd/dctestselect") {
		t.Errorf("the end-to-end step must run `go test -tags e2e ./cmd/dctestselect -run '^TestE2E'`:\n%s", strings.Join(s.lines, "\n"))
	}
	// go test's default package timeout is 10 minutes and panics the binary, so
	// the 25-minute bound inside the whole-crate test only works if -timeout
	// is passed and is longer than it.
	m := regexp.MustCompile(`-timeout (\S+)`).FindStringSubmatch(strings.Join(s.lines, "\n"))
	if m == nil {
		t.Fatalf("the end-to-end step passes no -timeout, so go test's 10-minute default kills the 25-minute bound:\n%s", strings.Join(s.lines, "\n"))
	}
	if d, err := time.ParseDuration(m[1]); err != nil || d <= 25*time.Minute {
		t.Errorf("-timeout %s must be a duration longer than the 25-minute in-test bound", m[1])
	}
}

func TestOnlyTheBaseBranchSavesTheCache(t *testing.T) {
	f := loadWorkflow(t, "selected-tests.yml")
	if s := f.step(t, "Swatinem/rust-cache"); !s.has("save-if: ${{ github.ref == 'refs/heads/main' }}") {
		t.Error("rust-cache must save only on main: another cache entry per branch is cost with no reader")
	}
}

func TestTheSelectedAndFullPhasesAreExplainedAsDifferingInFeatures(t *testing.T) {
	f := loadWorkflow(t, "selected-tests.yml")
	if !strings.Contains(f.text, "feature-unification") || !strings.Contains(f.text, "selected_phase_failed_only") {
		t.Error("the workflow must say why a selected-only red is possible and where it is recorded")
	}
	if !strings.Contains(f.text, "does not measure recall") {
		t.Error("the workflow header must say the job orders and records and does not measure recall")
	}
}

var excludeFlag = regexp.MustCompile(`--exclude\s+(\S+)`)

// rust.yml's Test step is the definition this job's universe copies. A new
// crate excluded there and not here would be tested twice and mean different
// things; one dropped there and kept here would stop being tested here.
func TestTheExcludeListIsRustYmlsTestStepList(t *testing.T) {
	f := loadWorkflow(t, "rust.yml")
	var test wfStep
	found := false
	for _, s := range f.steps {
		// The first: the `test` job's, whose universe this job copies.
		if s.name == "Test" && !found {
			test, found = s, true
		}
	}
	if !found {
		t.Fatal("rust.yml has no step named Test")
	}
	var got []string
	for _, line := range test.lines {
		if strings.Contains(line, "cargo test") {
			for _, m := range excludeFlag.FindAllStringSubmatch(line, -1) {
				got = append(got, m[1])
			}
		}
	}
	want := append([]string{}, DefaultRustExcludes...)
	sort.Strings(got)
	sort.Strings(want)
	if len(got) == 0 || !reflect.DeepEqual(got, want) {
		t.Fatalf("rust.yml's Test step excludes %v, DefaultRustExcludes is %v", got, want)
	}
}

func TestAFailedSelectorBuildSaysSoInsteadOfFailingWithExit127(t *testing.T) {
	f := loadWorkflow(t, "selected-tests.yml")
	build := f.step(t, "Build the selector")
	if !build.has("id: selector") || build.has("continue-on-error") {
		t.Error("the selector build must have id `selector` and must stay fatal: the job is red when it fails")
	}
	gate := f.step(t, "Selector build gate")
	if !gate.has("steps.selector.outcome != 'success'") || !gate.has("::error::selector build failed; full suite not run") || !gate.has("exit 1") {
		t.Errorf("the gate step must name the failure and keep the job red:\n%s", strings.Join(gate.lines, "\n"))
	}
	for _, name := range []string{"Plan the selection", "Selected tests", "Full suite", "Audit the selection"} {
		if !f.step(t, name).has("steps.selector.outcome == 'success'") {
			t.Errorf("step %q runs the selector binary without checking that it was built", name)
		}
	}
}

// A pull request runs the selection alone, but only when the selector itself
// says the plan can stand in for the full suite. Every other path runs the full
// suite: a full-shaped run (main, train/**, nightly, dispatch), a plan scope
// rejects, a scope step that never wrote its output.
func TestAPullRequestLeavesTheFullSuiteOutOnlyWhenTheSelectorSaysItMay(t *testing.T) {
	f := loadWorkflow(t, "selected-tests.yml")
	header := strings.Join(f.header, "\n")
	fullRun := regexp.MustCompile(`(?m)^      FULL_RUN: (.*)$`).FindStringSubmatch(header)
	if fullRun == nil {
		t.Fatalf("the job env sets no FULL_RUN:\n%s", header)
	}
	for _, want := range []string{"github.event_name == 'schedule'", "github.event_name == 'workflow_dispatch'", "github.ref == 'refs/heads/main'", "startsWith(github.ref, 'refs/heads/train/')"} {
		if !strings.Contains(fullRun[1], want) {
			t.Errorf("FULL_RUN does not include %s, so that run would skip the full suite: %s", want, fullRun[1])
		}
	}
	if strings.Contains(fullRun[1], "pull_request") {
		t.Errorf("FULL_RUN names pull_request; the full suite is off pull requests: %s", fullRun[1])
	}
	scope := f.step(t, "Decide whether the full suite runs")
	if !scope.has("id: scope") || !scope.has(gated) || scope.has("continue-on-error") {
		t.Errorf("the scope step must have id scope, run under %s, and not continue on error:\n%s", gated, strings.Join(scope.lines, "\n"))
	}
	body := strings.Join(scope.lines, "\n")
	// full starts true and only scope's exit 0 on a non-full run turns it off.
	start, off := strings.Index(body, "full=true"), strings.Index(body, "full=false")
	if start < 0 || off < 0 || start > off {
		t.Errorf("the scope step must set full=true before anything can set full=false:\n%s", body)
	}
	if !scope.has(`if [ "$FULL_RUN" != true ] && "$RUNNER_TEMP/dctestselect" scope --plan "$RUNNER_TEMP/selection/plan.json"; then`) {
		t.Errorf("full=false must be reached only through FULL_RUN != true and dctestselect scope exiting 0:\n%s", body)
	}
	if strings.Count(body, "full=false") != 1 || !scope.has(`echo "full=$full" >> "$GITHUB_OUTPUT"`) {
		t.Errorf("the scope step must write its one decision to GITHUB_OUTPUT:\n%s", body)
	}
	// Steps are in file order: the decision must exist before the suite reads it.
	var order []string
	for _, s := range f.steps {
		order = append(order, s.name)
	}
	idx := func(prefix string) int {
		for i, n := range order {
			if strings.HasPrefix(n, prefix) {
				return i
			}
		}
		return -1
	}
	if !(idx("Plan the selection") < idx("Decide whether the full suite runs") && idx("Decide whether the full suite runs") < idx("Full suite")) {
		t.Errorf("the scope step must sit between the plan and the full suite: %v", order)
	}
	if !strings.Contains(header, "BASE_BRANCH: ${{ github.base_ref || github.event.repository.default_branch || github.ref_name }}") {
		t.Error("BASE_BRANCH must fall back to github.ref_name: a schedule payload may carry no repository, and an empty --base-ref exits 2")
	}
	if !strings.Contains(f.text, "  schedule:\n    - cron:") {
		t.Error("the full suite is off pull requests, so the workflow needs a nightly schedule")
	}
}

// The concurrency group ends in the run's shape, so a selected-only PR run does
// not cancel the full run of a train push of the same branch, and a push to
// main does not cancel the nightly.
func TestTheConcurrencyGroupNamesTheRunShape(t *testing.T) {
	f := loadWorkflow(t, "selected-tests.yml")
	group := regexp.MustCompile(`(?m)^  group: (.*)$`).FindStringSubmatch(f.text)
	if group == nil {
		t.Fatal("no concurrency group")
	}
	for _, shape := range []string{"'nightly'", "'full'", "'selected'"} {
		if !strings.Contains(group[1], shape) {
			t.Errorf("the concurrency group does not name the %s shape: %s", shape, group[1])
		}
	}
}
