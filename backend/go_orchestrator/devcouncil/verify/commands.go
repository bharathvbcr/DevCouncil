package verify

import (
	"context"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"time"
	"unicode/utf8"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// CommandTimeout bounds one verification command. A verification command is
// usually a whole test suite, so the bound is generous: it exists so that a
// hung suite ends the run with a failure instead of holding `devcouncil verify`
// and the MCP verify tool open forever.
const CommandTimeout = 30 * time.Minute

// commandOutputLimit bounds what one command's output may occupy in memory.
// The stored summary was already cut to 2000 bytes; this bounds the copy that
// summary is cut from.
const commandOutputLimit = 4 << 20

// commandWaitDelay bounds the wait for the output pipes to close after the
// command's process group is killed.
const commandWaitDelay = 2 * time.Second

// CommandIsMalformed uses the runner's structured outcome. Child output is
// untrusted text: a failing test may print any tooling error without changing
// the fact that its process ran and failed. A command stopped by its deadline
// ran; it is not malformed.
func CommandIsMalformed(outcome CommandOutcome) bool {
	return !outcome.TimedOut && (outcome.Skipped || outcome.ExitCode < 0)
}

// RunVerificationCommands executes planner/config verification commands.
//
// Invariant: a command that could not run yields invalid_verification_command
// or skipped_verification_command — never a silent pass.
func RunVerificationCommands(taskID string, commands []string, run func(string) CommandOutcome) []Gap {
	gaps, _ := runVerificationCommands(taskID, commands, run)
	return gaps
}

// CommandRecord is the evidence one verification command leaves behind: what
// ran, how it ended and how long it took, with a bounded tail of its output.
// It is what the stored run's commands_json carries, so a run that executed
// `go vet ./...` and `false` is distinguishable from one that executed nothing.
type CommandRecord struct {
	Command    string `json:"command"`
	ExitCode   int    `json:"exit_code"`
	DurationMS int64  `json:"duration_ms"`
	TimedOut   bool   `json:"timed_out,omitempty"`
	// Skipped marks a command that did not run (no runner, or refused).
	Skipped bool   `json:"skipped,omitempty"`
	Reason  string `json:"reason,omitempty"`
	Tail    string `json:"output_tail,omitempty"`
}

// commandTailLimit bounds the output kept per command record.
const commandTailLimit = 2000

func commandRecord(cmd string, outcome CommandOutcome, took time.Duration) CommandRecord {
	tail := outcome.Summary
	if tail == "" {
		tail = strings.TrimSpace(outcome.Stderr)
	}
	if tail == "" {
		tail = strings.TrimSpace(outcome.Stdout)
	}
	return CommandRecord{
		Command:    cmd,
		ExitCode:   outcome.ExitCode,
		DurationMS: took.Milliseconds(),
		TimedOut:   outcome.TimedOut,
		Skipped:    outcome.Skipped,
		Reason:     outcome.Reason,
		Tail:       truncateTail(tail, commandTailLimit),
	}
}

// truncateTail keeps the end of s: the last lines of a failing run are the
// ones that name the failure.
func truncateTail(s string, limit int) string {
	if len(s) <= limit {
		return s
	}
	cut := len(s) - limit
	for cut < len(s) && !utf8.RuneStart(s[cut]) {
		cut++
	}
	return s[cut:]
}

func runVerificationCommands(taskID string, commands []string, run func(string) CommandOutcome) ([]Gap, []CommandRecord) {
	gaps, records, _, _ := runVerificationChecks(taskID, nil, commands, run, nil)
	return gaps, records
}

type preparedCheck struct {
	display string
	desc    dc.RunnerDescriptor
	legacy  bool
	err     error
}

func runVerificationChecks(
	taskID string,
	checks []dc.RunnerDescriptor,
	legacyCommands []string,
	run func(string) CommandOutcome,
	runDesc func(dc.RunnerDescriptor) CommandOutcome,
) ([]Gap, []CommandRecord, []StructuredTestReport, map[string]bool) {
	total := len(checks) + len(legacyCommands)
	if total == 0 {
		return nil, nil, nil, nil
	}

	prepared := make([]preparedCheck, 0, total)
	for _, desc := range checks {
		display := desc.Display()
		if display == "" && desc.ID != "" {
			display = desc.ID
		}
		err := desc.Validate()
		prepared = append(prepared, preparedCheck{
			display: display,
			desc:    desc,
			legacy:  false,
			err:     err,
		})
	}
	for _, raw := range legacyCommands {
		desc, err := dc.ParseLegacyCommand(raw)
		prepared = append(prepared, preparedCheck{
			display: raw,
			desc:    desc,
			legacy:  true,
			err:     err,
		})
	}

	var gaps []Gap
	records := make([]CommandRecord, 0, len(prepared))
	var reports []StructuredTestReport
	passedChecks := make(map[string]bool)

	for _, item := range prepared {
		cmd := item.display
		c := cmd

		// Validation happens upfront before execution: shell redirects, pipes,
		// chaining, subshells, and quiet flags are rejected immediately as
		// invalid_verification_command regardless of whether a runner exists.
		if item.err != nil {
			summary := "Invalid verification command: " + item.err.Error()
			records = append(records, CommandRecord{
				Command:  cmd,
				ExitCode: -1,
				Reason:   item.err.Error(),
				Tail:     truncateTail(summary, commandTailLimit),
			})
			gaps = append(gaps, Gap{
				ID:       StableGapID(taskID, "BADCMD-"+cmd),
				Severity: "medium",
				GapType:  "invalid_verification_command",
				TaskID:   taskID,
				Description: "Verification command rejected at validation time: '" + cmd +
					"' (" + item.err.Error() + ").",
				Evidence: []string{truncate(item.err.Error(), 500)},
				RecommendedFix: "Declare a structured verification_checks runner descriptor (runner, args, report_format) " +
					"without shell pipes, redirects, or quiet flags.",
				Blocking:         true,
				SuggestedCommand: &c,
			})
			continue
		}

		if runDesc == nil && run == nil {
			records = append(records, CommandRecord{Command: cmd, ExitCode: -1, Skipped: true, Reason: "command runner unavailable"})
			gaps = append(gaps, Gap{
				ID:       StableGapID(taskID, "SKIP-"+cmd),
				Severity: "low",
				GapType:  "skipped_verification_command",
				TaskID:   taskID,
				Description: "Skipped verification command '" + cmd +
					"': command runner unavailable.",
				Evidence:         []string{"command runner unavailable"},
				RecommendedFix:   "Replace it with a command for this repo's stack, or remove it from the task's verification_checks/expected_tests.",
				Blocking:         true,
				SuggestedCommand: &c,
			})
			continue
		}

		began := time.Now()
		var outcome CommandOutcome
		if runDesc != nil {
			outcome = runDesc(item.desc)
		} else {
			outcome = run(cmd)
		}
		records = append(records, commandRecord(cmd, outcome, time.Since(began)))

		// First, before the exit code is read: a stopped command reports -1,
		// which is otherwise the "could not run" shape.
		if outcome.TimedOut {
			reason := outcome.Reason
			if reason == "" {
				reason = "stopped before it finished"
			}
			gaps = append(gaps, Gap{
				ID:               StableGapID(taskID, "TIMEOUT-"+cmd),
				Severity:         "high",
				GapType:          "test_failed",
				TaskID:           taskID,
				Description:      "Verification command did not finish: '" + cmd + "' (" + reason + ").",
				Evidence:         []string{truncate(outcome.Summary, 500)},
				RecommendedFix:   "Find what hangs or runs long, fix it, then re-run: " + cmd,
				Blocking:         true,
				SuggestedCommand: &c,
			})
			continue
		}
		if outcome.Skipped {
			reason := outcome.Reason
			if reason == "" {
				reason = "not applicable"
			}
			if outcome.SandboxUnavailable {
				gaps = append(gaps, Gap{
					ID:               StableGapID(taskID, "ORACLE-SANDBOX-UNAVAILABLE", cmd),
					Severity:         "critical",
					GapType:          "rigor_check_unavailable",
					TaskID:           taskID,
					Description:      "Read-only verification sandbox unavailable (ORACLE-SANDBOX-UNAVAILABLE); refusing to execute '" + cmd + "' unsandboxed: " + reason + ".",
					Evidence:         []string{"ORACLE-SANDBOX-UNAVAILABLE", reason},
					RecommendedFix:   "Install and enable the OS read-only verification sandbox (`bwrap` with user/mount namespaces on Linux, or `/usr/bin/sandbox-exec` on macOS) before re-running verification.",
					Blocking:         true,
					SuggestedCommand: &c,
				})
				continue
			}
			gaps = append(gaps, Gap{
				ID:               StableGapID(taskID, "SKIP-"+cmd),
				Severity:         "low",
				GapType:          "skipped_verification_command",
				TaskID:           taskID,
				Description:      "Skipped verification command '" + cmd + "': " + reason + ".",
				Evidence:         []string{reason},
				RecommendedFix:   "Replace it with a command for this repo's stack, or remove it from the task's expected_tests.",
				Blocking:         true,
				SuggestedCommand: &c,
			})
			continue
		}
		if outcome.ExitCode == 0 {
			rep, hasRep, reason, unattested, reportFailed := inspectDescriptorOutcome(item.desc, outcome)
			if reportFailed {
				gaps = append(gaps, Gap{
					ID:               StableGapID(taskID, "TESTFAIL-"+cmd),
					Severity:         "high",
					GapType:          "test_failed",
					TaskID:           taskID,
					Description:      "Structured test report recorded failing tests despite exit 0: '" + cmd + "' (" + reason + ").",
					Evidence:         []string{reason},
					RecommendedFix:   "Fix the failing test(s) reported in the structured test report, then re-run: " + cmd,
					Blocking:         true,
					SuggestedCommand: &c,
				})
				continue
			}
			if unattested {
				gaps = append(gaps, Gap{
					ID:       StableGapID(taskID, "UNATTESTED-"+cmd),
					Severity: "high",
					GapType:  "unattested_test_run",
					TaskID:   taskID,
					Description: "Verification test command exited 0 without attesting executed tests via a structured report: '" +
						cmd + "' (" + reason + ").",
					Evidence: []string{reason},
					RecommendedFix: "Ensure the test runner executes at least one real test and emits a valid structured report " +
						"(go test -json, pytest --junitxml, Cargo JSON, or Vitest/Jest JSON), then re-run: " + cmd,
					Blocking:         true,
					SuggestedCommand: &c,
				})
				continue
			}
			if hasRep {
				reports = append(reports, rep)
			}
			passedChecks[cmd] = true
			if d := item.desc.Display(); d != "" {
				passedChecks[d] = true
			}
			if item.desc.ID != "" {
				passedChecks[item.desc.ID] = true
			}
			if outcome.CheckID != "" {
				passedChecks[outcome.CheckID] = true
			}
			continue
		}
		summary := outcome.Summary
		if summary == "" {
			summary = strings.TrimSpace(outcome.Stderr)
		}
		if summary == "" {
			summary = strings.TrimSpace(outcome.Stdout)
		}
		if CommandIsMalformed(outcome) {
			if summary == "" {
				summary = "Failed to run command"
			}
			gaps = append(gaps, Gap{
				ID:       StableGapID(taskID, "BADCMD-"+cmd),
				Severity: "medium",
				GapType:  "invalid_verification_command",
				TaskID:   taskID,
				Description: "Verification command could not run (not a code failure): '" + cmd +
					"'. It appears malformed or its tooling is unavailable, so this command " +
					"proves nothing either way.",
				Evidence: []string{truncate(summary, 500)},
				RecommendedFix: "Regenerate the task's verification commands with 'dev repair', or edit them " +
					"to be a single runnable command (e.g. 'python -m pytest <file>').",
				Blocking:         true,
				SuggestedCommand: &c,
			})
			continue
		}
		gaps = append(gaps, Gap{
			ID:               StableGapID(taskID, "TESTFAIL-"+cmd),
			Severity:         "high",
			GapType:          "test_failed",
			TaskID:           taskID,
			Description:      "Verification command failed: '" + cmd + "'.",
			Evidence:         []string{"exit code " + itoa(outcome.ExitCode) + ": " + truncate(summary, 500)},
			RecommendedFix:   "Fix the failing check, then re-run: " + cmd,
			Blocking:         true,
			SuggestedCommand: &c,
		})
	}
	return gaps, records, reports, passedChecks
}

// DefaultRunCommand executes a legacy verification command string directly via
// exec (after strict validation by dc.ParseLegacyCommand), never via a shell.
func DefaultRunCommand(ctx context.Context, root string) func(string) CommandOutcome {
	return RunCommandWithEnv(ctx, root, LoadEnvPolicy(root))
}

// RunCommandWithEnv is DefaultRunCommand with the environment policy already
// resolved, for a caller that also records the policy (VerifyTask does).
func RunCommandWithEnv(ctx context.Context, root string, policy EnvPolicy) func(string) CommandOutcome {
	return RunCommandWithEnvAndTimeout(ctx, root, policy, CommandTimeout)
}

// RunCommandWithEnvAndTimeout is RunCommandWithEnv with an explicit per-command
// timeout (e.g. from execution.command_timeout in .devcouncil/config.yaml).
func RunCommandWithEnvAndTimeout(ctx context.Context, root string, policy EnvPolicy, timeout time.Duration) func(string) CommandOutcome {
	if timeout <= 0 {
		timeout = CommandTimeout
	}
	return runCommandWithPolicy(ctx, root, timeout, commandOutputLimit, policy)
}

// DefaultRunDescriptor executes a structured RunnerDescriptor directly via exec
// in root without shell interpretation.
func DefaultRunDescriptor(ctx context.Context, root string) func(dc.RunnerDescriptor) CommandOutcome {
	return RunDescriptorWithEnv(ctx, root, LoadEnvPolicy(root))
}

// RunDescriptorWithEnv is DefaultRunDescriptor with a resolved EnvPolicy.
func RunDescriptorWithEnv(ctx context.Context, root string, policy EnvPolicy) func(dc.RunnerDescriptor) CommandOutcome {
	return runDescriptorWithPolicy(ctx, root, CommandTimeout, commandOutputLimit, policy)
}

// runCommand is DefaultRunCommand with its bounds as parameters.
func runCommand(ctx context.Context, root string, timeout time.Duration, limit int) func(string) CommandOutcome {
	return runCommandWithPolicy(ctx, root, timeout, limit, EnvPolicy{})
}

func runCommandWithPolicy(ctx context.Context, root string, timeout time.Duration, limit int, policy EnvPolicy) func(string) CommandOutcome {
	runDesc := runDescriptorWithPolicy(ctx, root, timeout, limit, policy)
	return func(command string) CommandOutcome {
		desc, err := dc.ParseLegacyCommand(command)
		if err != nil {
			return CommandOutcome{
				ExitCode: -1,
				Summary:  "Failed to run command: " + err.Error(),
				Stderr:   err.Error(),
			}
		}
		return runDesc(desc)
	}
}

func runDescriptorWithPolicy(ctx context.Context, root string, timeout time.Duration, limit int, policy EnvPolicy) func(dc.RunnerDescriptor) CommandOutcome {
	return func(desc dc.RunnerDescriptor) CommandOutcome {
		if err := desc.Validate(); err != nil {
			return CommandOutcome{
				ExitCode: -1,
				Summary:  "Failed to run command: " + err.Error(),
				Stderr:   err.Error(),
			}
		}
		cctx, cancel := context.WithTimeout(ctx, timeout)
		defer cancel()

		format := dc.InferReportFormat(desc)
		execArgs, junitPath, cleanupJUnit, prepErr := prepareRunnerArgs(desc, format)
		if prepErr != nil {
			return CommandOutcome{
				ExitCode: -1,
				Summary:  "Failed to run command: " + prepErr.Error(),
				Stderr:   prepErr.Error(),
			}
		}
		if cleanupJUnit != nil {
			defer cleanupJUnit()
		}

		// #nosec G204 -- direct exec of validated RunnerDescriptor without a shell.
		cmd := exec.CommandContext(cctx, desc.Runner, execArgs...)
		proc.ConfigureGroup(cmd)
		cmd.Dir = root
		env := policy.Environ(os.Environ())
		for k, v := range desc.Env {
			env = append(env, k+"="+v)
		}
		cmd.Env = env

		stdoutBuf := &proc.CappedBuffer{Limit: limit}
		stderrBuf := &proc.CappedBuffer{Limit: limit}
		cmd.Stdout = stdoutBuf
		cmd.Stderr = stderrBuf
		cmd.WaitDelay = commandWaitDelay

		err, abandoned := proc.RunBounded(cctx, cmd.Run)
		if abandoned || cctx.Err() != nil {
			reason := stopReason(ctx, cctx, timeout)
			return CommandOutcome{
				ExitCode: -1,
				TimedOut: true,
				Reason:   reason,
				Summary:  "stopped: " + reason,
			}
		}

		stdoutText := stdoutBuf.String()
		stderrText := stderrBuf.String()
		combined := stdoutText
		if stderrText != "" {
			if combined != "" {
				combined += "\n" + stderrText
			} else {
				combined = stderrText
			}
		}
		summary := truncate(combined, 2000)
		if stdoutBuf.Overflowed() || stderrBuf.Overflowed() {
			summary = fmt.Sprintf("[output truncated at %d bytes]\n%s", limit, summary)
		}
		if err != nil {
			var ee *exec.ExitError
			if errors.As(err, &ee) {
				return CommandOutcome{
					ExitCode:     ee.ExitCode(),
					Summary:      summary,
					Stdout:       stdoutText,
					Stderr:       stderrText,
					ReportFormat: format,
					CheckID:      desc.ID,
				}
			}
			return CommandOutcome{
				ExitCode:     -1,
				Summary:      "Failed to run command: " + err.Error(),
				Stdout:       stdoutText,
				Stderr:       err.Error(),
				ReportFormat: format,
				CheckID:      desc.ID,
			}
		}

		outcome := CommandOutcome{
			ExitCode:       0,
			Summary:        summary,
			Stdout:         stdoutText,
			Stderr:         stderrText,
			OutputCaptured: true,
			ReportFormat:   format,
			CheckID:        desc.ID,
		}
		if junitPath != "" {
			if data, readErr := os.ReadFile(junitPath); readErr == nil {
				outcome.ReportData = data
			}
		}
		if format != dc.ReportFormatNone {
			raw := outcome.ReportData
			if len(raw) == 0 {
				raw = []byte(stdoutText)
			}
			if rep, parseErr := ParseStructuredReport(format, desc.Runner, raw); parseErr == nil {
				outcome.Report = &rep
			}
		}
		return outcome
	}
}

// prepareRunnerArgs injects structured report flags for recognized built-in
// test runners while leaving custom wrappers untouched.
func prepareRunnerArgs(desc dc.RunnerDescriptor, format dc.ReportFormat) (args []string, junitPath string, cleanup func(), err error) {
	args = append([]string(nil), desc.Args...)
	switch format {
	case dc.ReportFormatGoTestJSON:
		if !hasFlagToken(args, "-json") {
			// Insert -json immediately after the "test" subcommand.
			for i, a := range args {
				if a == "test" {
					out := make([]string, 0, len(args)+1)
					out = append(out, args[:i+1]...)
					out = append(out, "-json")
					out = append(out, args[i+1:]...)
					return out, "", nil, nil
				}
			}
		}
	case dc.ReportFormatJUnitXML:
		if existing := extractFlagValue(args, "--junitxml"); existing != "" {
			return args, existing, nil, nil
		}
		tmpFile, tmpErr := os.CreateTemp("", "devcouncil-junit-*.xml")
		if tmpErr != nil {
			return nil, "", nil, fmt.Errorf("create temp junit xml file: %w", tmpErr)
		}
		path := tmpFile.Name()
		_ = tmpFile.Close()
		args = append(args, "--junitxml="+path)
		return args, path, func() { _ = os.Remove(path) }, nil
	case dc.ReportFormatVitestJSON:
		if !hasFlagToken(args, "--reporter") {
			args = append(args, "--reporter=json")
		}
	case dc.ReportFormatJestJSON:
		if !hasFlagToken(args, "--json") {
			args = append(args, "--json")
		}
	}
	return args, "", nil, nil
}

func extractFlagValue(args []string, flag string) string {
	prefix := flag + "="
	for i, a := range args {
		if strings.HasPrefix(a, prefix) {
			return strings.TrimPrefix(a, prefix)
		}
		if a == flag && i+1 < len(args) {
			return args[i+1]
		}
	}
	return ""
}

// inspectDescriptorOutcome validates a zero-exit command outcome against its
// structured report format (or fallback test-runner checks for runners without
// a structured report format).
func inspectDescriptorOutcome(desc dc.RunnerDescriptor, outcome CommandOutcome) (rep StructuredTestReport, hasRep bool, reason string, unattested bool, failed bool) {
	if outcome.ExitCode != 0 {
		return StructuredTestReport{}, false, "", false, false
	}
	format := outcome.ReportFormat
	if format == dc.ReportFormatNone {
		format = dc.InferReportFormat(desc)
	}
	if outcome.Report != nil {
		r := *outcome.Report
		if r.FailedCount > 0 {
			return r, true, fmt.Sprintf("structured report recorded %d failing test(s)", r.FailedCount), false, true
		}
		if r.PassedCount <= 0 {
			return r, true, fmt.Sprintf("structured %s report attested 0 passing tests", format), true, false
		}
		return r, true, "", false, false
	}
	if format != dc.ReportFormatNone {
		raw := outcome.ReportData
		if len(raw) == 0 && outcome.Stdout != "" {
			raw = []byte(outcome.Stdout)
		}
		if len(raw) == 0 && !outcome.OutputCaptured && outcome.Stderr == "" && outcome.Summary == "" {
			// Bare synthetic unit-test stub CommandOutcome{ExitCode: 0} with no output.
			return StructuredTestReport{}, false, "", false, false
		}
		if len(raw) == 0 {
			return StructuredTestReport{}, false, fmt.Sprintf("expected structured %s report but runner produced empty output", format), true, false
		}
		parsed, err := ParseStructuredReport(format, desc.Runner, raw)
		if err != nil {
			return StructuredTestReport{}, false, fmt.Sprintf("failed to parse structured %s report: %v", format, err), true, false
		}
		if parsed.FailedCount > 0 {
			return parsed, true, fmt.Sprintf("structured %s report recorded %d failing test(s)", format, parsed.FailedCount), false, true
		}
		if parsed.PassedCount <= 0 {
			return parsed, true, fmt.Sprintf("structured %s report attested 0 passing tests", format), true, false
		}
		return parsed, true, "", false, false
	}

	// Non-structured runners (unittest, swift_test) still require attestation.
	kind, isTest := dc.ClassifyRunnerDescriptor(desc)
	if !isTest {
		return StructuredTestReport{}, false, "", false, false
	}
	text := outcome.Stdout
	if text == "" {
		text = outcome.Stderr
	}
	if text == "" {
		text = outcome.Summary
	}
	if !outcome.OutputCaptured && text == "" {
		return StructuredTestReport{}, false, "", false, false
	}
	trimmed := strings.TrimSpace(text)
	cleanText := stripANSI(text)
	switch kind {
	case "unittest":
		if trimmed == "" {
			return StructuredTestReport{}, false, "unittest exited 0 with empty output", true, false
		}
		if countAfterPrefix(cleanText, "Ran ") <= 0 {
			return StructuredTestReport{}, false, "unittest exited 0 with 0 tests executed", true, false
		}
		if !hasUnittestOKFooter(cleanText) {
			return StructuredTestReport{}, false, "unittest exited 0 without printing its `OK` completion footer", true, false
		}
	case "swift_test":
		if trimmed == "" {
			return StructuredTestReport{}, false, "swift test exited 0 with empty output", true, false
		}
		if countAfterPrefix(cleanText, "Executed ") <= 0 && countAfterPrefix(cleanText, "Test run with ") <= 0 {
			return StructuredTestReport{}, false, "swift test exited 0 without reporting any executed tests", true, false
		}
	case "bun_test":
		if trimmed == "" {
			return StructuredTestReport{}, false, "bun test exited 0 with empty output", true, false
		}
		if !hasBunTestPassSummary(cleanText) {
			return StructuredTestReport{}, false, "bun test exited 0 without reporting any passed tests", true, false
		}
	case "npm_test":
		if trimmed == "" {
			return StructuredTestReport{}, false, "npm test exited 0 with empty output", true, false
		}
		if !hasGenericJSTestPassSummary(cleanText) {
			return StructuredTestReport{}, false, "npm test exited 0 without reporting any passed tests", true, false
		}
	}
	return StructuredTestReport{}, false, "", false, false
}

// InspectTestRunnerOutcome validates that a recognized test-runner command
// exiting 0 actually attested to executing >= 1 passing test via a structured
// report (or runner attestation for unittest/swift_test). Shell redirects,
// pipes, chaining, and quiet flags are rejected upfront.
func InspectTestRunnerOutcome(command string, outcome CommandOutcome) (reason string, unattested bool) {
	if outcome.ExitCode != 0 {
		return "", false
	}
	desc, err := dc.ParseLegacyCommand(command)
	if err != nil {
		return err.Error(), true
	}
	_, _, r, unatt, failed := inspectDescriptorOutcome(desc, outcome)
	if failed {
		return r, true
	}
	return r, unatt
}

var _ = filepath.Clean

type runnerStage struct {
	kind             string
	tokens           []string
	stdoutRedirected bool
}

func classifyTestRunnerStages(command string) []runnerStage {
	var out []runnerStage
	for _, rawStage := range splitUnquotedShellStages(command) {
		for _, rawPipe := range splitUnquotedPipeline(rawStage) {
			stage := trimOuterSubshellParens(rawPipe)
			if stage == "" {
				continue
			}
			cleaned, stdoutRedirected := stripUnquotedRedirects(stage)
			cleaned = strings.TrimSpace(cleaned)
			if cleaned == "" {
				continue
			}
			if kind, tokens := classifySingleRunnerStage(cleaned); kind != "" {
				out = append(out, runnerStage{
					kind:             kind,
					tokens:           tokens,
					stdoutRedirected: stdoutRedirected,
				})
			}
		}
	}
	return out
}

func splitUnquotedPipeline(stage string) []string {
	var parts []string
	inSingle, inDouble, escaped := false, false, false
	start := 0
	for i := 0; i < len(stage); i++ {
		c := stage[i]
		if escaped {
			escaped = false
			continue
		}
		if !inSingle && c == '\\' {
			escaped = true
			continue
		}
		if !inDouble && c == '\'' {
			inSingle = !inSingle
			continue
		}
		if !inSingle && c == '"' {
			inDouble = !inDouble
			continue
		}
		if inSingle || inDouble {
			continue
		}
		if c == '|' {
			// Skip `>|` noclobber redirect (not a pipeline).
			if i > 0 && stage[i-1] == '>' {
				continue
			}
			parts = append(parts, strings.TrimSpace(stage[start:i]))
			if i+1 < len(stage) && stage[i+1] == '&' {
				i++
			}
			start = i + 1
		}
	}
	if start <= len(stage) {
		parts = append(parts, strings.TrimSpace(stage[start:]))
	}
	return parts
}

func splitUnquotedShellStages(command string) []string {
	var stages []string
	inSingle, inDouble, escaped := false, false, false
	start := 0
	for i := 0; i < len(command); i++ {
		c := command[i]
		if escaped {
			escaped = false
			continue
		}
		if !inSingle && c == '\\' {
			escaped = true
			continue
		}
		if !inDouble && c == '\'' {
			inSingle = !inSingle
			continue
		}
		if !inSingle && c == '"' {
			inDouble = !inDouble
			continue
		}
		if inSingle || inDouble {
			continue
		}
		if c == ';' || c == '\n' {
			stages = append(stages, strings.TrimSpace(command[start:i]))
			start = i + 1
			continue
		}
		if (c == '&' || c == '|') && i+1 < len(command) && command[i+1] == c {
			stages = append(stages, strings.TrimSpace(command[start:i]))
			i++
			start = i + 1
		}
	}
	if start <= len(command) {
		stages = append(stages, strings.TrimSpace(command[start:]))
	}
	return stages
}

func trimOuterSubshellParens(s string) string {
	s = strings.TrimSpace(s)
	for strings.HasPrefix(s, "(") {
		s = strings.TrimSpace(strings.TrimPrefix(s, "("))
	}
	for strings.HasSuffix(s, ")") {
		s = strings.TrimSpace(strings.TrimSuffix(s, ")"))
	}
	return s
}

// stripUnquotedRedirects removes unquoted shell redirections from a single
// pipeline segment and reports whether stdout (or both stdout+stderr) was
// redirected to a file or device (such as `/dev/null`). Safe fd-to-fd stream
// merges (`2>&1`, `1>&2`, `>&2`, `>&1`) are stripped without flagging stdout
// redirection because runCommandWithPolicy captures stdout and stderr together.
func stripUnquotedRedirects(stage string) (cleaned string, stdoutRedirected bool) {
	var b strings.Builder
	b.Grow(len(stage))
	inSingle, inDouble, escaped := false, false, false
	i := 0
	for i < len(stage) {
		c := stage[i]
		if escaped {
			b.WriteByte(c)
			escaped = false
			i++
			continue
		}
		if !inSingle && c == '\\' {
			b.WriteByte(c)
			escaped = true
			i++
			continue
		}
		if !inDouble && c == '\'' {
			inSingle = !inSingle
			b.WriteByte(c)
			i++
			continue
		}
		if !inSingle && c == '"' {
			inDouble = !inDouble
			b.WriteByte(c)
			i++
			continue
		}
		if inSingle || inDouble {
			b.WriteByte(c)
			i++
			continue
		}
		// Check for optional leading fd digit (`0`, `1`, `2`) immediately before
		// `>` or `<`, at a token boundary.
		fd := byte(0)
		opIdx := i
		if (c == '0' || c == '1' || c == '2') && i+1 < len(stage) && (stage[i+1] == '>' || stage[i+1] == '<') {
			if i == 0 || stage[i-1] == ' ' || stage[i-1] == '\t' {
				fd = c
				opIdx = i + 1
			}
		}
		// Combined stdout+stderr redirect: `&>` or `&>>`.
		if c == '&' && i+1 < len(stage) && stage[i+1] == '>' {
			j := i + 2
			if j < len(stage) && stage[j] == '>' {
				j++
			}
			j = consumeShellWord(stage, j)
			stdoutRedirected = true
			b.WriteByte(' ')
			i = j
			continue
		}
		if stage[opIdx] == '>' {
			j := opIdx + 1
			if j < len(stage) && stage[j] == '&' {
				// fd duplication (`2>&1`, `1>&2`, `>&2`, `>&1`) or bash `>&file`.
				k := j + 1
				for k < len(stage) && (stage[k] == ' ' || stage[k] == '\t') {
					k++
				}
				if k < len(stage) && (stage[k] == '1' || stage[k] == '2') &&
					(k+1 == len(stage) || stage[k+1] == ' ' || stage[k+1] == '\t') {
					// Safe stream merge into captured stdout/stderr.
					b.WriteByte(' ')
					i = k + 1
					continue
				}
				// `>&file` or `>&-` redirects/closes stdout unless fd == '2'.
				j = consumeShellWord(stage, j+1)
				if fd != '2' {
					stdoutRedirected = true
				}
				b.WriteByte(' ')
				i = j
				continue
			}
			if j < len(stage) && (stage[j] == '>' || stage[j] == '|') {
				j++
			}
			j = consumeShellWord(stage, j)
			if fd != '2' {
				stdoutRedirected = true
			}
			b.WriteByte(' ')
			i = j
			continue
		}
		if stage[opIdx] == '<' {
			j := opIdx + 1
			if j < len(stage) && stage[j] == '<' {
				j++
				if j < len(stage) && stage[j] == '<' {
					j++
				}
			}
			j = consumeShellWord(stage, j)
			b.WriteByte(' ')
			i = j
			continue
		}
		b.WriteByte(c)
		i++
	}
	return b.String(), stdoutRedirected
}

func consumeShellWord(s string, i int) int {
	for i < len(s) && (s[i] == ' ' || s[i] == '\t') {
		i++
	}
	inSingle, inDouble, escaped := false, false, false
	for i < len(s) {
		c := s[i]
		if escaped {
			escaped = false
			i++
			continue
		}
		if !inSingle && c == '\\' {
			escaped = true
			i++
			continue
		}
		if !inDouble && c == '\'' {
			inSingle = !inSingle
			i++
			continue
		}
		if !inSingle && c == '"' {
			inDouble = !inDouble
			i++
			continue
		}
		if !inSingle && !inDouble && (c == ' ' || c == '\t' || c == '>' || c == '<') {
			break
		}
		i++
	}
	return i
}

func hasUnquotedRedirectOrPipe(stage string) bool {
	_, redirected := stripUnquotedRedirects(stage)
	return redirected || len(splitUnquotedPipeline(stage)) > 1
}

func classifySingleRunnerStage(command string) (string, []string) {
	fields := strings.Fields(command)
	for len(fields) > 0 && isEnvAssignment(fields[0]) {
		fields = fields[1:]
	}
	if len(fields) > 0 && (fields[0] == "env" || fields[0] == "time") {
		fields = fields[1:]
		for len(fields) > 0 && (isEnvAssignment(fields[0]) || strings.HasPrefix(fields[0], "-")) {
			fields = fields[1:]
		}
	}
	if len(fields) >= 2 && (fields[0] == "uv" || fields[0] == "poetry") && fields[1] == "run" {
		fields = fields[2:]
	}
	if len(fields) >= 2 && (fields[0] == "npx" || fields[0] == "pnpx" || fields[0] == "bunx") {
		fields = fields[1:]
		for len(fields) > 0 && strings.HasPrefix(fields[0], "-") {
			fields = fields[1:]
		}
	}
	if len(fields) >= 3 && fields[0] == "pnpm" && fields[1] == "exec" {
		fields = fields[2:]
	}
	if len(fields) == 0 {
		return "", nil
	}
	for _, tok := range fields {
		switch tok {
		case "--help", "-h", "--version", "-V", "--collect-only", "--no-run", "--list", "--list-tests", "--listTests", "--showConfig":
			return "", nil
		}
	}
	prog := baseProg(fields[0])
	switch prog {
	case "pytest", "py.test":
		return "pytest", fields[1:]
	case "python", "python3":
		for i := 1; i+1 < len(fields); i++ {
			if fields[i] == "-m" {
				switch fields[i+1] {
				case "pytest":
					return "pytest", fields[i+2:]
				case "unittest":
					return "unittest", fields[i+2:]
				}
				break
			}
		}
	case "cargo":
		if idx := firstSubcommand(fields[1:]); idx >= 0 && fields[1+idx] == "test" {
			return "cargo_test", fields[2+idx:]
		}
	case "go":
		rest := skipGoGlobalFlags(fields[1:])
		if len(rest) > 0 && rest[0] == "test" {
			for _, f := range rest[1:] {
				if f == "-c" || f == "-i" || strings.HasPrefix(f, "-list") {
					return "", nil
				}
			}
			return "go_test", rest[1:]
		}
	case "swift":
		if len(fields) >= 2 && fields[1] == "test" && (len(fields) < 3 || fields[2] != "list") {
			return "swift_test", fields[2:]
		}
	case "vitest":
		if len(fields) >= 2 && fields[1] == "list" {
			return "", nil
		}
		return "vitest", fields[1:]
	case "jest":
		return "jest", fields[1:]
	case "bun":
		if len(fields) >= 2 && fields[1] == "test" {
			return "bun_test", fields[2:]
		}
	case "npm":
		if len(fields) >= 2 && (fields[1] == "test" || fields[1] == "t") {
			return "npm_test", fields[2:]
		}
		if len(fields) >= 3 && fields[1] == "run" && fields[2] == "test" {
			return "npm_test", fields[3:]
		}
	case "pnpm":
		if len(fields) >= 2 && fields[1] == "test" {
			return "pnpm_test", fields[2:]
		}
		if len(fields) >= 3 && fields[1] == "run" && fields[2] == "test" {
			return "pnpm_test", fields[3:]
		}
	case "yarn":
		if len(fields) >= 2 && fields[1] == "test" {
			return "yarn_test", fields[2:]
		}
		if len(fields) >= 3 && fields[1] == "run" && fields[2] == "test" {
			return "yarn_test", fields[3:]
		}
		if len(fields) >= 2 && (fields[1] == "vitest" || fields[1] == "jest") {
			return fields[1], fields[2:]
		}
	}
	return "", nil
}

func isEnvAssignment(tok string) bool {
	eq := strings.IndexByte(tok, '=')
	if eq <= 0 {
		return false
	}
	for i := 0; i < eq; i++ {
		c := tok[i]
		if !((c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || c == '_' || (i > 0 && c >= '0' && c <= '9')) {
			return false
		}
	}
	return true
}

func baseProg(p string) string {
	if i := strings.LastIndexAny(p, `/\`); i >= 0 {
		return p[i+1:]
	}
	return p
}

func firstSubcommand(args []string) int {
	for i := 0; i < len(args); i++ {
		a := args[i]
		if a == "--manifest-path" || a == "--target" || a == "--profile" || a == "-C" {
			i++
			continue
		}
		if strings.HasPrefix(a, "-") || strings.HasPrefix(a, "+") {
			continue
		}
		return i
	}
	return -1
}

func skipGoGlobalFlags(args []string) []string {
	for len(args) > 0 {
		if args[0] == "-C" && len(args) >= 2 {
			args = args[2:]
			continue
		}
		if strings.HasPrefix(args[0], "-C=") {
			args = args[1:]
			continue
		}
		break
	}
	return args
}

func hasFlagToken(tokens []string, want string) bool {
	for _, tok := range tokens {
		if tok == want || strings.HasPrefix(tok, want+"=") {
			return true
		}
	}
	return false
}

func positiveCountBeforeWord(text, word string) int {
	total := 0
	fields := strings.FieldsFunc(text, func(r rune) bool {
		return r == ' ' || r == '\t' || r == '\n' || r == '\r' || r == ',' || r == ';' || r == '(' || r == ')' || r == '='
	})
	for i := 1; i < len(fields); i++ {
		if fields[i] == word {
			if n, ok := parseNonNegInt(fields[i-1]); ok && n > 0 {
				total += n
			}
		}
	}
	return total
}

func countAfterPrefix(text, prefix string) int {
	total := 0
	rest := text
	for {
		idx := strings.Index(rest, prefix)
		if idx < 0 {
			break
		}
		rest = rest[idx+len(prefix):]
		tok := strings.Fields(rest)
		if len(tok) > 0 {
			if n, ok := parseNonNegInt(tok[0]); ok {
				total += n
			}
		}
	}
	return total
}

func parseNonNegInt(s string) (int, bool) {
	if s == "" {
		return 0, false
	}
	n := 0
	for i := 0; i < len(s); i++ {
		if s[i] < '0' || s[i] > '9' {
			return 0, false
		}
		n = n*10 + int(s[i]-'0')
	}
	return n, true
}

func hasPytestSummaryFooter(text string) bool {
	for _, line := range strings.Split(text, "\n") {
		t := strings.TrimSpace(line)
		if positiveCountBeforeWord(t, "passed") <= 0 {
			continue
		}
		if hasPytestDurationSuffix(t) {
			return true
		}
	}
	return false
}

func hasPytestDurationSuffix(line string) bool {
	rest := line
	for {
		idx := strings.Index(rest, " in ")
		if idx < 0 {
			return false
		}
		rest = rest[idx+len(" in "):]
		fields := strings.Fields(rest)
		if len(fields) == 0 {
			return false
		}
		tok := strings.TrimRight(fields[0], "=)")
		if isPytestSecondsToken(tok) {
			return true
		}
	}
}

func isPytestSecondsToken(tok string) bool {
	if len(tok) < 2 || tok[len(tok)-1] != 's' {
		return false
	}
	body := tok[:len(tok)-1]
	if body[0] < '0' || body[0] > '9' {
		return false
	}
	dots := 0
	for i := 0; i < len(body); i++ {
		c := body[i]
		if c == '.' {
			dots++
			if dots > 1 || i == len(body)-1 {
				return false
			}
			continue
		}
		if c < '0' || c > '9' {
			return false
		}
	}
	return true
}

func hasUnittestOKFooter(text string) bool {
	for _, line := range strings.Split(text, "\n") {
		t := strings.TrimSpace(line)
		if t == "OK" || strings.HasPrefix(t, "OK (") {
			return true
		}
	}
	return false
}

func parseCargoTestSummary(text string) (runningBinaries, okResults, passed int) {
	for _, line := range strings.Split(text, "\n") {
		t := strings.TrimSpace(line)
		if strings.HasPrefix(t, "Running ") || strings.HasPrefix(t, "Doc-tests ") {
			runningBinaries++
		}
		if strings.HasPrefix(t, "test result: ok.") {
			okResults++
			passed += positiveCountBeforeWord(t, "passed")
		}
	}
	return runningBinaries, okResults, passed
}

func goTestJSONHasPassingTest(text string) bool {
	for _, line := range strings.Split(text, "\n") {
		t := strings.TrimSpace(line)
		if !strings.HasPrefix(t, "{") {
			continue
		}
		if strings.Contains(t, `"Action":"pass"`) && strings.Contains(t, `"Test":"`) {
			return true
		}
	}
	return false
}

func goTestPlainHasAttestedPackage(text string) bool {
	for _, line := range strings.Split(text, "\n") {
		t := strings.TrimSpace(line)
		if strings.HasPrefix(t, "ok ") || strings.HasPrefix(t, "ok\t") {
			if !strings.Contains(t, "[no tests to run]") {
				return true
			}
		}
	}
	return false
}

func stripANSI(s string) string {
	if !strings.ContainsRune(s, '\x1b') {
		return s
	}
	var b strings.Builder
	b.Grow(len(s))
	for i := 0; i < len(s); i++ {
		if s[i] == '\x1b' && i+1 < len(s) && s[i+1] == '[' {
			i += 2
			for i < len(s) && !((s[i] >= 'a' && s[i] <= 'z') || (s[i] >= 'A' && s[i] <= 'Z')) {
				i++
			}
			continue
		}
		b.WriteByte(s[i])
	}
	return b.String()
}

func hasVitestOrJestPassSummary(text string) bool {
	for _, line := range strings.Split(text, "\n") {
		t := strings.TrimSpace(line)
		if strings.HasPrefix(t, "Tests:") || strings.HasPrefix(t, "Tests ") || strings.HasPrefix(t, "Tests\t") {
			if positiveCountBeforeWord(t, "passed") > 0 {
				return true
			}
		}
	}
	return false
}

func hasBunTestPassSummary(text string) bool {
	for _, line := range strings.Split(text, "\n") {
		t := strings.TrimSpace(line)
		if positiveCountBeforeWord(t, "pass") > 0 {
			return true
		}
	}
	return false
}

func hasGenericJSTestPassSummary(text string) bool {
	if hasVitestOrJestPassSummary(text) || hasBunTestPassSummary(text) {
		return true
	}
	for _, line := range strings.Split(text, "\n") {
		t := strings.TrimSpace(line)
		if positiveCountBeforeWord(t, "passed") > 0 || positiveCountBeforeWord(t, "passing") > 0 {
			return true
		}
		if countAfterPrefix(t, "pass ") > 0 {
			return true
		}
	}
	return false
}

// verifyShell names the shell a verification command runs under on goos, and
// the arguments that follow it.
//
// Everywhere but Windows that is `/bin/sh -c`. On Windows there is no
// /bin/sh, so it is cmd.exe from ComSpec (or SystemRoot's System32 when
// ComSpec is unset), run as `/d /s /c`: /d skips the AutoRun registry hook so
// nothing the host's registry adds runs with the command, and /s /c is the
// quoting rule windowsShellCommandLine writes the line for.
//
// It is a pure function of goos and getenv so the Windows branch is exercised
// by `go test` on every host, not only on a Windows job.
//
// Refusals, each failing closed with its reason:
//   - no ComSpec and no SystemRoot: there is no shell to name;
//   - a shell path that is not absolute (bare, `.\`, `C:x`, `\x`): exec would
//     resolve it against cmd.Dir, the repository under verification, and run a
//     cmd.exe the repository supplied;
//   - a quote in the shell path, which would end the quoted program name early;
//   - a line break in the command: cmd.exe runs only the first line, so the
//     rest would be reported as verified without having run.
func verifyShell(goos string, getenv func(string) string, command string) (string, []string, error) {
	if goos != "windows" {
		return "/bin/sh", []string{"-c", command}, nil
	}
	shell := getenv("ComSpec")
	source := "ComSpec"
	if shell == "" {
		root := getenv("SystemRoot")
		if root == "" {
			return "", nil, errors.New("neither ComSpec nor SystemRoot is set, so there is no cmd.exe to run the verification command with")
		}
		shell = strings.TrimRight(root, `\/`) + `\System32\cmd.exe`
		source = "SystemRoot"
	}
	if strings.Contains(shell, `"`) {
		return "", nil, fmt.Errorf("the shell named by %s (%q) contains a quote, so it cannot be written as one program name", source, shell)
	}
	if !windowsAbsolute(shell) {
		return "", nil, fmt.Errorf("the shell named by %s (%q) is not an absolute path, and a relative one would be resolved inside the repository under verification", source, shell)
	}
	if strings.ContainsAny(command, "\r\n") {
		return "", nil, errors.New("the command contains a line break, and cmd.exe would run only its first line")
	}
	return shell, []string{"/d", "/s", "/c", command}, nil
}

// windowsAbsolute reports whether p is fully qualified under Windows rules: a
// drive letter followed by a separator, or a UNC / device prefix. `C:x` (drive
// relative) and `\x` (current-drive rooted) are not. Written out rather than
// via filepath.IsAbs because that answers for the host, and verifyShell is
// tested for Windows on every host.
func windowsAbsolute(p string) bool {
	if len(p) >= 2 && isWindowsSeparator(p[0]) && isWindowsSeparator(p[1]) {
		return true
	}
	if len(p) < 3 || p[1] != ':' || !isWindowsSeparator(p[2]) {
		return false
	}
	c := p[0] | 0x20
	return c >= 'a' && c <= 'z'
}

func isWindowsSeparator(b byte) bool { return b == '\\' || b == '/' }

// windowsShellCommandLine writes the whole Windows command line for a
// verifyShell result. Go builds a Windows command line by escaping each
// argument with backslashes, a convention cmd.exe does not parse, so the line
// is written whole instead: with /s, cmd strips the first and last quote of
// what follows /c and runs everything between them exactly as typed.
func windowsShellCommandLine(shell, command string) string {
	return `"` + shell + `" /d /s /c "` + command + `"`
}

// stopReason says why a command was stopped: its own deadline, or the caller
// cancelling (or timing out) the whole verification.
func stopReason(parent, cmdCtx context.Context, timeout time.Duration) string {
	switch {
	case errors.Is(parent.Err(), context.Canceled):
		return "verification was cancelled"
	case parent.Err() != nil:
		return "the verification's deadline was reached"
	case errors.Is(cmdCtx.Err(), context.DeadlineExceeded):
		return fmt.Sprintf("deadline of %s reached", timeout)
	default:
		return "stopped before it finished"
	}
}

func truncate(s string, n int) string {
	if len(s) <= n {
		return s
	}
	return s[:n]
}
