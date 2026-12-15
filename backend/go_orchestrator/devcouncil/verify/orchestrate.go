package verify

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"syscall"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gating"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/safefile"
)

// AllowedNextToolsForVerify names the tools an agent may call after a verify.
//
// These are the eight this host actually serves — the set devcouncil.Registry
// advertises through Specs() and tools/list. The list is spelled here rather
// than read from the registry because package devcouncil imports verify, so
// reading it back would be an import cycle. devcouncil's
// allowed_next_tools_test.go holds the two lists to each other in both
// directions, which is the seam a second copy needs to be safe.
//
// It previously carried the Python surface's names — devcouncil_read_file,
// devcouncil_write_file, devcouncil_apply_patch, devcouncil_run_command,
// devcouncil_get_evidence, devcouncil_update_task_scope — of which six of eight
// are served by nothing here (GAP-P7-NEXT-TOOLS-DRIFT). An agent that followed
// them called into a tool the host does not have and got an error in place of
// the repair step the verifier had just told it to take.
func AllowedNextToolsForVerify() []string {
	return []string{
		"devcouncil_get_diff",
		"devcouncil_checkout_task",
		"devcouncil_renew_lease",
		"devcouncil_release_task",
		"devcouncil_next_task",
		"devcouncil_verify_task",
		"devcouncil_get_gaps",
		"devcouncil_policy_check_write",
		"devcouncil_policy_check_command",
	}
}

// SandboxLocal runs verification commands directly on the host through /bin/sh -c.
const SandboxLocal = "local"

// SandboxSeatbeltRO runs verification commands on darwin inside /usr/bin/sandbox-exec
// denying file-write* inside the repository root while allowing scratch TMPDIR writes.
const SandboxSeatbeltRO = "seatbelt-ro"

// SandboxBwrapRO runs verification commands on linux inside bubblewrap (`bwrap`)
// mounting the root filesystem and repository read-only while binding an isolated
// writable scratch TMPDIR.
const SandboxBwrapRO = "bwrap-ro"

// SandboxReadOnly selects the host OS's read-only verification sandbox
// (SandboxSeatbeltRO on darwin, SandboxBwrapRO on linux) and fails closed if
// neither OS-enforced read-only backend is operational on this host.
const SandboxReadOnly = "readonly"

// ParseSandbox resolves a requested sandbox to the one verify will actually
// run in, or refuses it.
//
// `docker` and `nix` used to be accepted here, ignored, and written onto the
// report and the store as the sandbox the run used — so a run that executed on
// the host could be recorded as isolated (TASK-P7-2). A request for isolation
// this host does not have is refused rather than downgraded: an operator who
// asked for a container is relying on it, and running their commands on the
// host anyway is exactly the outcome they asked to avoid.
func ParseSandbox(requested string) (string, error) {
	return ParseSandboxWithOSAndBin(requested, runtime.GOOS, "/usr/bin/sandbox-exec", "")
}

// ParseSandboxWithOSAndBin is the deterministic, cross-platform testable core of
// ParseSandbox. When bwrapBin is empty on linux, "bwrap" is resolved on PATH and
// verified with a bounded live namespace probe so environments where user/mount
// namespaces are disabled fail closed upfront rather than silently downgrading.
func ParseSandboxWithOSAndBin(requested, goos, seatbeltBin, bwrapBin string) (string, error) {
	trimmed := strings.TrimSpace(requested)
	switch trimmed {
	case "", SandboxLocal:
		return SandboxLocal, nil
	case SandboxSeatbeltRO:
		if goos != "darwin" {
			return "", fmt.Errorf("sandbox %q requires darwin /usr/bin/sandbox-exec", requested)
		}
		if seatbeltBin == "" {
			seatbeltBin = "/usr/bin/sandbox-exec"
		}
		if _, err := os.Stat(seatbeltBin); err != nil {
			return "", fmt.Errorf("sandbox %q is unavailable on this host: %w", requested, err)
		}
		return SandboxSeatbeltRO, nil
	case SandboxBwrapRO:
		if goos != "linux" {
			return "", fmt.Errorf("sandbox %q requires linux bwrap", requested)
		}
		resolved := strings.TrimSpace(bwrapBin)
		if resolved == "" {
			found, err := exec.LookPath("bwrap")
			if err != nil {
				return "", fmt.Errorf("sandbox %q is unavailable on this host (bwrap missing): %w", requested, err)
			}
			resolved = found
		}
		if err := ProbeLinuxBwrapWithBin(context.Background(), resolved); err != nil {
			return "", fmt.Errorf("sandbox %q is unavailable or blocked on this host: %w", requested, err)
		}
		return SandboxBwrapRO, nil
	case SandboxReadOnly:
		switch goos {
		case "darwin":
			return ParseSandboxWithOSAndBin(SandboxSeatbeltRO, goos, seatbeltBin, bwrapBin)
		case "linux":
			return ParseSandboxWithOSAndBin(SandboxBwrapRO, goos, seatbeltBin, bwrapBin)
		default:
			return "", fmt.Errorf("sandbox %q requires darwin sandbox-exec or linux bwrap (got %s)", requested, goos)
		}
	default:
		return "", fmt.Errorf(
			"sandbox %q is not implemented: verification commands run on the host "+
				"(/bin/sh -c in the project root), so the only default sandbox is %q",
			requested, SandboxLocal)
	}
}

// Run executes the Phase-5 verification gates for one task and returns gaps.
//
// Coverage that cannot run is recorded as CoverageSkippedReason — never as a
// measured pass. Commands that cannot run become skipped/invalid gaps. The
// same rule governs the rigor gates: RigorApplied names what ran, and
// RigorSkippedReason says why when nothing did.
//
// ctx bounds the subprocess work — the rigor gates are a dcverify child — so a
// cancelled verify does not leave one running.
func Run(ctx context.Context, in Input) (gaps []Gap, meta runMeta) {
	// What ran, not what was asked for. Entry points validate Sandbox with
	// ParseSandbox before calling Run.
	meta.Sandbox = SandboxLocal
	var sandboxInitErr error
	if in.Sandbox != "" {
		if resolved, err := ParseSandbox(in.Sandbox); err == nil {
			meta.Sandbox = resolved
			if (resolved == SandboxSeatbeltRO || resolved == SandboxBwrapRO) && in.RunCommand == nil && in.Root != "" {
				in.RunCommand = RunSandboxedCommandWithEnv(ctx, in.Root, in.EnvPolicy)
			}
		} else {
			meta.Sandbox = in.Sandbox
			sandboxInitErr = err
		}
	}
	meta.GateMode = in.GateMode
	if in.GateOrigin == "invalid" {
		meta.GateMode = "enforce"
	} else if meta.GateMode == "" {
		meta.GateMode = "off"
	}
	if verificationSkipped(meta.GateMode) && (in.EnvPolicy.Err != "" || in.VerificationConfig.Err != "") {
		meta.GateMode = "enforce"
	}
	meta.Env = in.EnvPolicy
	meta.Difficulty = in.Difficulty
	if meta.Difficulty == "" && in.Task != nil {
		meta.Difficulty = in.Task.Difficulty
	}
	if meta.Difficulty == "" {
		meta.Difficulty = "easy"
	}
	meta.DiffEmpty = in.DiffEmpty
	taskID := ""
	var planned []dc.PlannedFile
	if in.Task != nil {
		taskID = in.Task.ID
		planned = in.Task.PlannedFiles
	}

	if in.GateOrigin == "invalid" {
		meta.GateOrigin, meta.GateError = in.GateOrigin, in.GateConfigError
		gaps = append(gaps, gateConfigGap(taskID, in))
	}
	if in.EnvPolicy.Err != "" {
		gaps = append(gaps, envConfigGap(taskID, in.EnvPolicy.Err))
	}
	if in.VerificationConfig.Err != "" {
		gaps = append(gaps, verificationConfigGap(taskID, in.VerificationConfig.ConfigPath, in.VerificationConfig.Err))
	}

	workPresent := in.WorkPresent || (!in.DiffEmpty && len(in.ChangedFiles) > 0)
	if g := DetectNoWorkGap(taskID, planned, workPresent); g != nil {
		gaps = append(gaps, *g)
	}
	// One judge for the three scope detectors: each changed path is asked of the
	// filesystem once for the whole run, not once per detector.
	judge := policy.NewScopeJudge(in.Root)
	gaps = append(gaps, DetectPlannedFileGapsWith(judge, taskID, planned, in.ChangedFiles)...)
	gaps = append(gaps, DetectOrphanDiffGapsWith(judge, taskID, planned, in.ChangedFiles, in.AddedFiles)...)
	gaps = append(gaps, DetectDependencyRiskGapsWith(judge, taskID, planned, in.ChangedFiles)...)
	if in.GitErr != nil {
		gaps = append(gaps, gitStateGap(taskID, in.GitErr))
	}

	var oracleSnap *OracleSnapshot
	if in.OracleSnapshot != nil {
		oracleSnap = in.OracleSnapshot
	} else if len(in.OraclePaths) > 0 && in.Root != "" {
		snap, snapErr := CaptureOracleSnapshot(in.Root, in.OraclePaths)
		if snapErr != nil {
			gaps = append(gaps, Gap{
				ID:             StableGapID(taskID, "ORACLE-CAPTURE"),
				Severity:       "critical",
				GapType:        "oracle_tampering",
				TaskID:         taskID,
				Description:    "Held-out oracle snapshot could not be captured prior to running verification commands: " + snapErr.Error(),
				Evidence:       []string{snapErr.Error()},
				RecommendedFix: "Ensure all declared held-out oracle files exist as regular repo-contained files before running verification.",
				Blocking:       true,
			})
		} else {
			oracleSnap = &snap
		}
	}

	commands := in.Commands
	if len(commands) == 0 && in.Task != nil {
		commands = in.Task.ExpectedTests
		if len(commands) == 0 {
			commands = in.Task.AllowedCommands
		}
	}
	var commandGaps []Gap
	var commandRecords []CommandRecord
	if sandboxInitErr != nil {
		commandGaps = append(commandGaps, Gap{
			ID:             StableGapID(taskID, "ORACLE-SANDBOX-UNAVAILABLE"),
			Severity:       "critical",
			GapType:        "rigor_check_unavailable",
			TaskID:         taskID,
			Description:    "Read-only verification sandbox unavailable (ORACLE-SANDBOX-UNAVAILABLE): " + sandboxInitErr.Error() + ".",
			Evidence:       []string{"ORACLE-SANDBOX-UNAVAILABLE", sandboxInitErr.Error()},
			RecommendedFix: "Install and enable the OS read-only verification sandbox (`bwrap` with user/mount namespaces on Linux, or `/usr/bin/sandbox-exec` on macOS) before re-running verification.",
			Blocking:       true,
		})
	} else {
		commandGaps, commandRecords = runVerificationCommands(taskID, commands, in.RunCommand)
	}
	if oracleSnap != nil {
		if oracleGaps := VerifyOracleSnapshot(taskID, in.Root, *oracleSnap); len(oracleGaps) > 0 {
			commandGaps = append(commandGaps, oracleGaps...)
		}
	}
	if in.Reviews.Recheck != nil && in.Reviews.SubjectErr == nil && in.Reviews.Subject != "" {
		after, err := in.Reviews.Recheck()
		switch {
		case err != nil:
			in.Reviews.SubjectErr = fmt.Errorf("the content could not be named again after the verification commands: %w", err)
		case after != in.Reviews.Subject:
			in.Reviews.SubjectErr = fmt.Errorf("the content changed while the verification commands ran "+
				"(%s before, %s after), so no review can be matched to what was verified", in.Reviews.Subject, after)
		}
	}
	gaps = append(gaps, commandGaps...)
	meta.Commands = commandRecords

	if in.DevMapCone != nil {
		cone := VerifyDevMapCone(taskID, *in.DevMapCone)
		gaps = append(gaps, cone.Gaps...)
		meta.DegradedReasons = append(meta.DegradedReasons, cone.DegradedReasons...)
	}

	// Unified, diff-scoped DevMap structural diagnostics: evaluates a
	// pre-fetched `devmap diagnostics` envelope (dead symbols, abandoned
	// clusters, unwired files, clones, graph_intel) over changed/planned files
	// without ever deleting code. A live DevMap client is evaluated by the
	// multi-query structural pass below instead, so one run never reports the
	// same structural finding from both evaluators.
	if in.DevMapDiagnostics != nil || in.DevMapDiagnosticsErr != nil {
		scopePaths := in.ChangedFiles
		if len(scopePaths) == 0 {
			scopePaths = plannedExpectingChange(planned)
		}
		structEval := EvaluateStructuralDiagnostics(taskID, in.DevMapDiagnostics, in.DevMapDiagnosticsErr, scopePaths, meta.GateMode)
		gaps = append(gaps, structEval.Gaps...)
		meta.DegradedReasons = append(meta.DegradedReasons, structEval.DegradedReasons...)
	}

	if in.DevMap != nil {
		scopedFiles := in.ChangedFiles
		if len(scopedFiles) == 0 {
			scopedFiles = plannedExpectingChange(planned)
		}
		if len(scopedFiles) > 0 {
			structGaps, structReport := EvaluateStructural(ctx, in.DevMap, taskID, scopedFiles, StructuralOptions{
				Advisory: in.StructuralAdvisory,
			})
			gaps = append(gaps, structGaps...)
			meta.Structural = &structReport
			if structReport.Degraded && len(structReport.DegradedReasons) > 0 {
				meta.DegradedReasons = append(meta.DegradedReasons, structReport.DegradedReasons...)
			}
		}
	}

	// Each claimed acceptance criterion, dispatched on its verification
	// method. Commands count as passing only if at least one ran and none
	// produced a gap: no commands is no evidence, not clean evidence.
	var claimed []string
	if in.Task != nil {
		claimed = in.Task.AcceptanceCriterionIDs
	}
	commandsPassed := len(commands) > 0 && len(commandGaps) == 0
	criteriaGaps := dispatchCriteria(taskID, claimed, in.Requirements, in.RequirementsErr, commands, commandsPassed, in.Reviews)
	gaps = append(gaps, criteriaGaps...)
	if modeEnforces(in.GateMode) {
		for _, g := range criteriaGaps {
			if g.GapType == "coarse_acceptance_proof" {
				meta.DegradedReasons = append(meta.DegradedReasons, "coarse_acceptance_proof: "+g.Description)
			}
		}
		if len(commands) == 0 && len(claimed) == 0 && hasCodeChanges(in.ChangedFiles) {
			meta.DegradedReasons = append(meta.DegradedReasons,
				"code changes verified with empty expected_tests, allowed_commands, and acceptance_criterion_ids")
		}
	}

	// Automatic in-verifier coverage collection when configured, no explicit
	// --coverage override was supplied, and the diff has executable code changes.
	coverageCollectErr := ""
	if in.CoveragePath == "" &&
		in.VerificationConfig.Err == "" &&
		in.VerificationConfig.DiffCoverage.ShouldMeasure() &&
		strings.TrimSpace(in.VerificationConfig.DiffCoverage.Command) != "" &&
		!in.DiffEmpty &&
		strings.TrimSpace(in.DiffContent) != "" &&
		hasCodeChanges(in.ChangedFiles) &&
		!verificationSkipped(in.GateMode) &&
		sandboxInitErr == nil {
		collectedPath, cleanup, rec, covGap, collectErr := collectCoverageProfile(
			taskID, in.Root, in.VerificationConfig.DiffCoverage, in.RunCommand,
		)
		if cleanup != nil {
			defer cleanup()
		}
		if rec != nil {
			meta.Commands = append(meta.Commands, *rec)
		}
		if oracleSnap != nil {
			if oracleGaps := VerifyOracleSnapshot(taskID, in.Root, *oracleSnap); len(oracleGaps) > 0 {
				gaps = append(gaps, oracleGaps...)
			}
		}
		if covGap != nil {
			gaps = append(gaps, *covGap)
		}
		if collectedPath != "" {
			in.CoveragePath = collectedPath
		}
		coverageCollectErr = collectErr
	}

	// Stub detection, secret scanning and diff∩coverage, all of which live in
	// dcverify. The outcome carries its own account of what ran: never
	// coverage_measured=true for "could not measure", and never an empty
	// RigorApplied that a reader could take for "no findings".
	rigor := runRigorGatesWithCoverageErr(ctx, in, taskID, plannedExpectingChange(planned), coverageCollectErr)
	gaps = append(gaps, rigor.gaps...)
	if len(rigor.orphans) > 0 {
		gaps = append(gaps, DetectOrphanDiffGapsWith(judge, taskID, planned, rigor.orphans, in.AddedFiles)...)
		gaps = append(gaps, DetectDependencyRiskGapsWith(judge, taskID, planned, rigor.orphans)...)
	}
	meta.RigorApplied = rigor.applied
	meta.RigorSkippedReason = rigor.skippedReason
	meta.CoverageEnforced = isCoverageEnforced(in.VerificationConfig.DiffCoverage, in.VerificationConfig.Rigor, meta.Difficulty) && hasCodeChanges(in.ChangedFiles)
	meta.CoverageMeasured = rigor.coverageMeasured
	meta.CoverageSkippedReason = rigor.coverageSkippedReason
	meta.DegradedReasons = append(meta.DegradedReasons, rigor.degradedReasons...)
	// Independent of the rigor pass: a gitlink's range is not read whether or
	// not dcverify ran, so the run says so either way.
	meta.DegradedReasons = append(meta.DegradedReasons, gitlinkReasons(in.MovedGitlinks)...)
	// Tool state the secret gate could not read as text, named whether or not
	// the gate ran on the rest of it.
	meta.DegradedReasons = append(meta.DegradedReasons, in.ToolStateUnscanned...)
	if rigor.unavailable && !in.AllowNoRigor && !verificationSkipped(in.GateMode) {
		// The secret and stub scans never ran. In any active gate mode
		// (enforce, advisory, warn) that is not a pass; the operator opts out
		// explicitly via AllowNoRigor, or installs dcverify.
		meta.DegradedReasons = append(meta.DegradedReasons, rigor.skippedReason)
	}

	// Lappi, admission only: it may append advisory, non-blocking gaps and
	// nothing else (verify/lappi.go). Nil in.Lappi — the default — skips it.
	gaps = appendLappiAdvisory(gaps, runLappi(ctx, in, taskID, gaps))

	meta.CompilerActive = false
	meta.VerificationMode = "coarse"
	gaps = NormalizeGaps(gaps)
	return gaps, meta
}

type runMeta struct {
	Sandbox               string
	GateOrigin            string
	GateError             string
	Env                   EnvPolicy
	GateMode              string
	Difficulty            string
	DiffEmpty             bool
	CoverageEnforced      bool
	CoverageMeasured      bool
	CoverageSkippedReason string
	CompilerActive        bool
	VerificationMode      string
	// RigorApplied names the rigor gates that ran; RigorSkippedReason says why
	// when none did. Exactly one is populated — see verify/rigor.go, where an
	// empty RigorApplied with no reason beside it is the ambiguity this pair
	// was introduced to remove.
	RigorApplied       []string
	RigorSkippedReason string
	// DegradedReasons are checks that could not run and did not become a
	// blocking gap. A run with any is "degraded": never passed.
	DegradedReasons []string
	// Structural holds optional DevMap structural diagnostics summary metadata.
	Structural *StructuralReport
	// Commands is what each verification command did, for the stored run.
	Commands   []CommandRecord
	StartedAt  time.Time
	FinishedAt time.Time
}

// gitStateGap reports that the git reads verification judges failed. Blocking
// and hard-safety (gating.IsHardSafetyGap): an advisory mode must not turn
// "git could not be read" into a pass on a diff nobody looked at.
func gitStateGap(taskID string, err error) Gap {
	return Gap{
		ID:       StableGapID(taskID, "GITSTATE"),
		Severity: "high",
		GapType:  "rigor_check_unavailable",
		TaskID:   taskID,
		Description: "The working tree's changes could not be read from git, so the diff-based gates " +
			"(scope, stub detection, secret scanning, coverage) did not examine this change: " + err.Error(),
		Evidence:       []string{"git: " + err.Error()},
		RecommendedFix: "Make git readable in the project root (is it a repository, is git installed and on PATH?), then re-verify.",
		Blocking:       true,
	}
}

func modeEnforces(gateMode string) bool {
	return strings.TrimSpace(strings.ToLower(gateMode)) == "enforce"
}

func modeAdvisory(gateMode string) bool {
	mode := strings.TrimSpace(strings.ToLower(gateMode))
	return mode == "advisory" || mode == "warn"
}

// DemoteForMode returns gaps as the gate mode treats them: under advisory the
// demotable ones lose Blocking, and under a skipped mode none block. Every
// surface that lists gaps (blocking_gaps, next_actions, advisory_actions, the
// stored rows) reads this, so the verdict and what it lists cannot disagree —
// StatusFromGaps used to demote for the verdict only while the lists still
// said blocking:true. The input is not modified.
func DemoteForMode(gaps []Gap, gateMode string) []Gap {
	skipped := verificationSkipped(gateMode)
	advisory := modeAdvisory(gateMode)
	out := make([]Gap, len(gaps))
	copy(out, gaps)
	for i := range out {
		if !out[i].Blocking {
			continue
		}
		if skipped || (advisory && gating.MayDemote(out[i].GapType, true)) {
			out[i].Blocking = false
		}
	}
	return out
}

// Verdict is the status a run earns: StatusFromGaps, then "degraded" when the
// run is clean only because something did not run or its failure was demoted.
//
// Degraded is a distinct outcome and never passed: a failing expected command
// demoted by advisory mode is a failing command, and an enforce run whose
// secret and stub scans never executed has not examined the diff. Manvi
// already treats degraded as never-passed.
func Verdict(gaps []Gap, meta runMeta) (status string, passed bool, reasons []string) {
	status, passed = StatusFromGaps(gaps, meta.GateMode)
	if status != "verified" {
		return status, passed, nil
	}
	reasons = append(reasons, meta.DegradedReasons...)
	if meta.CoverageEnforced && !meta.CoverageMeasured && !meta.DiffEmpty {
		hasCoverageReason := false
		for _, r := range reasons {
			if strings.HasPrefix(r, "diff coverage enforcement ") {
				hasCoverageReason = true
				break
			}
		}
		if !hasCoverageReason {
			reason := "diff coverage enforcement is active but coverage was not measured"
			if meta.CoverageSkippedReason != "" {
				reason += ": " + meta.CoverageSkippedReason
			}
			reasons = append(reasons, reason)
		}
	}
	if modeAdvisory(meta.GateMode) {
		for _, g := range gaps {
			if g.Blocking && g.GapType == "test_failed" {
				reasons = append(reasons, "expected verification command failed (demoted by advisory mode): "+g.Description)
			}
		}
	}
	if len(reasons) > 0 {
		return "degraded", false, reasons
	}
	return status, passed, nil
}

// StatusFromGaps maps gaps to blocked/verified under gate_mode.
//
// off skips quality verification. advisory still blocks hard-safety gaps.
// enforce blocks every gap marked Blocking. Unknown spellings fail closed
// rather than skipping, matching gatescfg.Normalize.
func StatusFromGaps(gaps []Gap, gateMode string) (status string, passed bool) {
	if verificationSkipped(gateMode) {
		return "skipped", false
	}
	mode := strings.TrimSpace(strings.ToLower(gateMode))
	advisory := mode == "advisory" || mode == "warn"
	for _, g := range gaps {
		if !g.Blocking {
			continue
		}
		if advisory && gating.MayDemote(g.GapType, true) {
			continue
		}
		return "blocked", false
	}
	return "verified", true
}

// verdictReasons is the degraded_reasons list Verdict would put on the
// payload for this run. Nil becomes an empty list so the stored JSON is an
// array whether or not there was a reason.
func verdictReasons(gaps []Gap, meta runMeta) []string {
	_, _, reasons := Verdict(gaps, meta)
	if reasons == nil {
		return []string{}
	}
	return reasons
}

func verificationSkipped(gateMode string) bool {
	return verificationSkippedWithOrigin(gateMode, "default")
}

func verificationSkippedWithOrigin(gateMode, origin string) bool {
	mode := strings.TrimSpace(strings.ToLower(gateMode))
	switch mode {
	case "off", "false", "0", "no", "none":
		return origin != "invalid"
	case "":
		return origin == "" || origin == "default"
	default:
		return false
	}
}

// ToMCP builds the leased verify_task payload.
func ToMCP(taskID string, gaps []Gap, meta runMeta) MCPResult {
	status, passed, reasons := Verdict(gaps, meta)
	skipped := verificationSkippedWithOrigin(meta.GateMode, meta.GateOrigin)
	gaps = DemoteForMode(gaps, meta.GateMode)
	blocking, advisory := SplitNextActions(gaps)
	blockingGaps := make([]Gap, 0)
	for _, g := range gaps {
		if g.Blocking {
			blockingGaps = append(blockingGaps, g)
		}
	}
	if blockingGaps == nil {
		blockingGaps = []Gap{}
	}
	rigor := meta.RigorApplied
	if rigor == nil {
		rigor = []string{}
	}
	return MCPResult{
		OK:                    true,
		TaskID:                taskID,
		Passed:                passed,
		Status:                status,
		GateMode:              meta.GateMode,
		GateModeOrigin:        meta.GateOrigin,
		GateModeError:         meta.GateError,
		Difficulty:            meta.Difficulty,
		DiffEmpty:             meta.DiffEmpty,
		CoverageMeasured:      meta.CoverageMeasured,
		CoverageSkippedReason: meta.CoverageSkippedReason,
		CompilerActive:        meta.CompilerActive,
		VerificationMode:      meta.VerificationMode,
		VerificationSkipped:   skipped,
		Sandbox:               meta.Sandbox,
		RigorApplied:          rigor,
		RigorSkippedReason:    meta.RigorSkippedReason,
		DegradedReasons:       reasons,
		Structural:            meta.Structural,
		BlockingGaps:          blockingGaps,
		NextActions:           blocking,
		AdvisoryActions:       advisory,
		AllowedNextTools:      AllowedNextToolsForVerify(),
	}
}

// ToCLITask builds one CLI task entry.
func ToCLITask(taskID string, gaps []Gap, meta runMeta) TaskCLIResult {
	status, _, reasons := Verdict(gaps, meta)
	skipped := verificationSkippedWithOrigin(meta.GateMode, meta.GateOrigin)
	gaps = DemoteForMode(gaps, meta.GateMode)
	blocking, advisory := SplitNextActions(gaps)
	blockingCount := 0
	for _, g := range gaps {
		if g.Blocking {
			blockingCount++
		}
	}
	rigor := meta.RigorApplied
	if rigor == nil {
		rigor = []string{}
	}
	if gaps == nil {
		gaps = []Gap{}
	}
	return TaskCLIResult{
		TaskID:                taskID,
		Status:                status,
		GateMode:              meta.GateMode,
		GateModeOrigin:        meta.GateOrigin,
		GateModeError:         meta.GateError,
		Difficulty:            meta.Difficulty,
		DiffEmpty:             meta.DiffEmpty,
		CoverageMeasured:      meta.CoverageMeasured,
		CoverageSkippedReason: meta.CoverageSkippedReason,
		CompilerActive:        meta.CompilerActive,
		VerificationMode:      meta.VerificationMode,
		VerificationSkipped:   skipped,
		RigorApplied:          rigor,
		RigorSkippedReason:    meta.RigorSkippedReason,
		DegradedReasons:       reasons,
		Structural:            meta.Structural,
		GapCount:              len(gaps),
		BlockingGapCount:      blockingCount,
		Gaps:                  gaps,
		NextActions:           blocking,
		AdvisoryActions:       advisory,
	}
}

// GitState is what one collection of the working tree's git state found.
//
// Changed, Diff and Empty are the change the gates judge. The rest is what the
// change touches that the diff cannot carry: see CollectGitStateReport.
type GitState struct {
	// Changed, Diff and Empty are CollectGitState's three results.
	Changed []string
	// Added holds newly added or untracked non-tool-state paths in Changed.
	Added map[string]struct{}
	Diff  string
	Empty bool
	// MovedGitlinks is every submodule gitlink the change adds, deletes, moves
	// or retypes, tool-state paths included. The diff shows a move as one
	// `Subproject commit` line, so nothing in Diff says what the submodule's
	// history holds; Run names each as not scanned.
	MovedGitlinks []proc.GitlinkChange
	// ToolStateDiff is the diff of the tool-owned state (policy.ToolStateDirs)
	// that git sees: tracked files, and untracked files git does not ignore.
	// It is the secret gate's input and nothing else's: it is never in Diff or
	// Changed. ToolStateUnscanned names what it could not carry, as degraded
	// reasons. See toolstate.go for the limit: ignored files are not read.
	ToolStateDiff string
	// ToolStateIndexDiff is the index's version of the tool-state files where the
	// index is not what the worktree holds, and ToolStateBinaryPaths the binary
	// tool-state paths dcverify must read (capped). See toolstate.go.
	ToolStateIndexDiff   string
	ToolStateBinaryPaths []string
	ToolStateUnscanned   []string
}

// CollectGitState probes the working tree for changed files and unified diff:
// the three results of CollectGitStateReport that the diff-based gates judge.
func CollectGitState(ctx context.Context, root string) (changed []string, diff string, empty bool, err error) {
	state, err := CollectGitStateReport(ctx, root)
	if err != nil {
		return nil, "", true, err
	}
	return state.Changed, state.Diff, state.Empty, nil
}

// CollectGitStateReport probes the working tree for changed files and unified diff.
//
// Every read goes through one proc.GitSession, so the repository's config is
// read once for the operation. A read that fails is reported, never read as
// "nothing changed": the one failure that has a meaning of its own is a
// repository with no HEAD yet, which lists its untracked files instead. A
// missing object in a partial clone — git no longer fetches one on demand —
// is an error like any other.
//
// Path names are compared exactly as git wrote them. Every listing is
// NUL-delimited (-z), and no name is trimmed or has its separators rewritten:
// `f.txt ` and `f.txt` are two files, and folding them onto each other let one
// hide the other's bytes from the scan.
func CollectGitStateReport(ctx context.Context, root string) (state GitState, err error) {
	var changed []string
	var diff string
	git, err := proc.NewGitSession(root)
	if err != nil {
		return GitState{}, err
	}
	// One deadline for the whole collection, submodule walk included: the walk's
	// calls (DirtySubmodules, then each dirty submodule's files) draw on it
	// instead of each starting its own.
	ctx, cancel := proc.WithWalkBudget(ctx)
	defer cancel()
	// base is what the diffs compare the tree to: HEAD, or in a repository with
	// no commits yet the empty tree, so what is staged or modified there is
	// listed and read like any other change instead of being dropped.
	base := "HEAD"
	nameOut, err := runGit(ctx, git, gitListingLimit, append([]string{"diff", base, "--name-status", "-z", "--no-renames"}, toolStateExcludes()...)...)
	headless := false
	if err != nil {
		noHead, headErr := hasNoHead(ctx, git)
		if headErr != nil {
			return GitState{}, fmt.Errorf("%w (and HEAD could not be classified: %v)", err, headErr)
		}
		if !noHead {
			return GitState{}, err
		}
		headless = true
		if base, err = emptyTreeOID(ctx, git); err != nil {
			return GitState{}, err
		}
		nameOut, err = runGit(ctx, git, gitListingLimit, append([]string{"diff", base, "--name-status", "-z", "--no-renames"}, toolStateExcludes()...)...)
		if err != nil {
			return GitState{}, err
		}
	}
	entries, err := parseNameStatus(nameOut)
	if err != nil {
		return GitState{}, err
	}
	// The index is a second view of the change: what is staged is in the next
	// commit whatever the worktree holds now, so a secret staged and then
	// reverted or deleted on disk is in no worktree diff. Its paths join the
	// list and its sections join the diff (appendNewSections).
	// Unmerged paths are left out of the index view (--diff-filter=u): git prints
	// a conflicted path as a `* Unmerged path` stub, which is no diff to parse,
	// and the worktree view already carries it.
	stagedOut, err := runGit(ctx, git, gitListingLimit, append([]string{"diff", "--cached", "--diff-filter=u", base, "--name-status", "-z", "--no-renames"}, toolStateExcludes()...)...)
	if err != nil {
		return GitState{}, err
	}
	staged, err := parseNameStatus(stagedOut)
	if err != nil {
		return GitState{}, err
	}
	entries = append(entries, staged...)
	seen := map[string]struct{}{}
	add := func(path string) {
		// Tool-owned state is not the agent's work; policy.ToolStateDirs
		// is the list the write policy protects, so the two cannot differ.
		if path == "" || policy.IsToolState(path) {
			return
		}
		if _, ok := seen[path]; !ok {
			changed = append(changed, path)
			seen[path] = struct{}{}
		}
	}
	rootFS, err := os.OpenRoot(root)
	if err != nil {
		return GitState{}, err
	}
	defer func() { err = errors.Join(err, rootFS.Close()) }()
	// tracked is the set `git diff HEAD` carries a section for. A path git
	// reports as deleted but that exists in the working tree again (removed
	// from the index, then recreated) is not in it: its section is a deletion,
	// which carries none of the new bytes, so the diff is asked to leave it out
	// and the file is read from disk like any untracked one.
	tracked := map[string]struct{}{}
	addedSet := map[string]struct{}{}
	var recreated []string
	recreatedSet := map[string]struct{}{}
	for _, entry := range entries {
		if policy.IsToolState(entry.path) {
			continue
		}
		add(entry.path)
		if entry.added {
			addedSet[entry.path] = struct{}{}
		}
		if entry.deleted {
			info, serr := rootFS.Lstat(entry.path)
			switch {
			case errors.Is(serr, fs.ErrNotExist), errors.Is(serr, syscall.ENOTDIR):
				// Not there. ENOTDIR is "a parent of it is now a file": the
				// deleted file has no bytes either way, and the parent that
				// replaced its directory is read as the untracked file it is.
			case serr != nil:
				return GitState{}, fmt.Errorf("cannot tell whether deleted %s is back on disk: %v", entry.path, serr)
			case !info.IsDir():
				if _, dup := recreatedSet[entry.path]; !dup {
					recreatedSet[entry.path] = struct{}{}
					recreated = append(recreated, entry.path)
				}
				continue
			}
		}
		tracked[entry.path] = struct{}{}
	}
	untracked, err := runGit(ctx, git, gitListingLimit, "ls-files", "--others", "--exclude-standard", "-z")
	if err != nil {
		return GitState{}, err
	}
	var untrackedNames []string
	for _, name := range strings.Split(string(untracked), "\x00") {
		// A trailing slash is how git lists a repository nested in the tree that
		// is neither ignored nor a submodule: its files are in no listing.
		if strings.HasSuffix(name, "/") {
			return GitState{}, proc.NestedRepositoryError(name)
		}
		if name != "" {
			untrackedNames = append(untrackedNames, name)
			if !policy.IsToolState(name) {
				addedSet[name] = struct{}{}
			}
		}
		add(name)
	}
	// The diff reads pass --ignore-submodules=dirty, so git does not run a
	// status inside each submodule; dirtiness comes from a guarded read of
	// each one, and a dirty submodule is a changed path as it was before.
	dirty, err := git.DirtySubmodules(ctx)
	if err != nil {
		return GitState{}, err
	}
	for _, name := range dirty {
		add(name)
	}
	state.MovedGitlinks, err = git.MovedGitlinks(ctx, headless)
	if err != nil {
		return GitState{}, err
	}
	for _, cached := range []bool{false, true} {
		args := []string{"-c", "core.quotePath=false", "diff"}
		if cached {
			args = append(args, "--cached", "--diff-filter=u")
		}
		args = append(append(args, base), toolStateExcludes()...)
		for _, path := range recreated {
			args = append(args, ":(top,exclude,literal)"+path)
		}
		diffBytes, err := runGit(ctx, git, gitDiffLimit, args...)
		if err != nil {
			return GitState{}, err
		}
		diff = appendNewSections(diff, string(diffBytes))
		if len(diff) > gitDiffLimit {
			return GitState{}, diffTooLargeError{}
		}
	}
	diff, err = attachMissingDiffBytes(ctx, git, root, changed, tracked, dirty, diff)
	if err != nil {
		return GitState{}, err
	}
	toolState, err := collectToolState(ctx, git, rootFS, untrackedNames, headless)
	if err != nil {
		return GitState{}, err
	}
	state.ToolStateDiff, state.ToolStateIndexDiff = toolState.Diff, toolState.IndexDiff
	state.ToolStateBinaryPaths, state.ToolStateUnscanned = toolState.BinaryPaths, toolState.Unscanned
	state.Changed, state.Added, state.Diff = changed, addedSet, diff
	state.Empty = len(changed) == 0 && strings.TrimSpace(diff) == ""
	return state, nil
}

// nameStatus is one path of `git diff --name-status -z`.
type nameStatus struct {
	path    string
	added   bool
	deleted bool
}

// parseNameStatus reads `git diff --name-status -z`: a status word, then one
// path (two for a rename or copy), each NUL-terminated. For a rename (`R*`),
// both the removed source path (`deleted: true`) and the destination path are
// emitted so scope and dependency checks see both ends of the move; for a copy
// (`C*`), only the newly created destination path (`added: true`) is emitted
// because the source file is untouched. A record that stops short or names an
// empty path is an error, never a shorter list.
func parseNameStatus(listing []byte) ([]nameStatus, error) {
	fields := strings.Split(string(listing), "\x00")
	if n := len(fields); n > 0 && fields[n-1] == "" {
		fields = fields[:n-1]
	}
	var out []nameStatus
	for i := 0; i < len(fields); {
		status := fields[i]
		i++
		if status == "" {
			return nil, errors.New("git diff --name-status named a change with no status")
		}
		switch status[0] {
		case 'R':
			if i+2 > len(fields) {
				return nil, fmt.Errorf("git diff --name-status ended inside a %q record", status)
			}
			src, dst := fields[i], fields[i+1]
			i += 2
			if src == "" || dst == "" {
				return nil, fmt.Errorf("git diff --name-status named a %q change with no path", status)
			}
			out = append(out,
				nameStatus{path: src, deleted: true},
				nameStatus{path: dst},
			)
		case 'C':
			if i+2 > len(fields) {
				return nil, fmt.Errorf("git diff --name-status ended inside a %q record", status)
			}
			src, dst := fields[i], fields[i+1]
			i += 2
			if src == "" || dst == "" {
				return nil, fmt.Errorf("git diff --name-status named a %q change with no path", status)
			}
			out = append(out, nameStatus{path: dst, added: true})
		default:
			if i+1 > len(fields) {
				return nil, fmt.Errorf("git diff --name-status ended inside a %q record", status)
			}
			path := fields[i]
			i++
			if path == "" {
				return nil, fmt.Errorf("git diff --name-status named a %q change with no path", status)
			}
			out = append(out, nameStatus{path: path, added: status[0] == 'A', deleted: status[0] == 'D'})
		}
	}
	return out, nil
}

// ToolOwned reports whether a changed path is state a DevCouncil tool wrote,
// which verification never judges. See policy.ToolStateDirs.
func ToolOwned(path string) bool { return policy.IsToolState(path) }

// toolStateExcludes is the pathspec that leaves policy.ToolStateDirs out of a
// diff of the whole tree.
func toolStateExcludes() []string {
	spec := []string{"--", "."}
	for _, dir := range policy.ToolStateDirs {
		spec = append(spec, toolStatePathspec("exclude", dir))
	}
	return spec
}

// emptyTreeOID is the object id of the empty tree in this repository's hash
// format (a sha256 repository has a different one), asked of git rather than
// written down.
func emptyTreeOID(ctx context.Context, git *proc.GitSession) (string, error) {
	out, err := runGit(ctx, git, 1<<10, "hash-object", "-t", "tree", os.DevNull)
	if err != nil {
		return "", fmt.Errorf("reading the empty tree id: %w", err)
	}
	oid := strings.TrimSpace(string(out))
	if n := len(oid); n != 40 && n != 64 {
		return "", fmt.Errorf("git named %q as the empty tree", oid)
	}
	return oid, nil
}

// appendNewSections returns diff followed by each per-file section of extra
// that diff does not already hold byte for byte. A file staged and left alone
// on disk reads the same in both views; keeping one copy stops its findings
// being reported twice, while a file whose index and worktree differ keeps both.
func appendNewSections(diff, extra string) string {
	if extra == "" {
		return diff
	}
	have := map[string]struct{}{}
	for _, sec := range diffSections(diff) {
		have[sec] = struct{}{}
	}
	var b strings.Builder
	b.WriteString(diff)
	if diff != "" && !strings.HasSuffix(diff, "\n") {
		b.WriteByte('\n')
	}
	for _, sec := range diffSections(extra) {
		if _, ok := have[sec]; !ok {
			b.WriteString(sec)
		}
	}
	return b.String()
}

// diffSections splits a git diff into its `diff --git` sections, each kept
// whole with its trailing newline.
func diffSections(diff string) []string {
	var out []string
	for diff != "" {
		next := strings.Index(diff, "\ndiff --git ")
		if next < 0 {
			out = append(out, diff)
			break
		}
		out = append(out, diff[:next+1])
		diff = diff[next+1:]
	}
	return out
}

// probeGit is one small git read whose exit code is the answer, under its own
// gitReadBound (each read of hasNoHead gets the full bound, not a share of one).
func probeGit(ctx context.Context, git *proc.GitSession, args ...string) (proc.GitResult, error) {
	ctx, cancel := context.WithTimeout(ctx, gitReadBound)
	defer cancel()
	res, err := git.Run(ctx, 1<<10, args...)
	if err != nil && res.TimedOut {
		err = fmt.Errorf("%w (per-read bound %s, or the enclosing deadline, expired)", err, gitReadBound)
	}
	return res, err
}

// hasNoHead reports whether the repository has no HEAD commit yet. Only one
// answer is that: git ran, `rev-parse --verify --quiet HEAD` exited 1 with
// nothing on stderr, HEAD is a symbolic ref (`symbolic-ref -q HEAD` names a
// branch), and that branch's ref does not exist (`show-ref --verify --quiet`
// exits 1). Anything else is an error, not "no commits": a lock failure, a
// corrupt repository, a detached HEAD naming a missing object, or a git that
// could not run all exit non-zero too, and reading them as an empty repository
// clears the change list and skips the diff. A true answer is not "nothing to
// read": the caller diffs against the empty tree instead (emptyTreeOID).
func hasNoHead(ctx context.Context, git *proc.GitSession) (bool, error) {
	res, err := probeGit(ctx, git, "rev-parse", "--verify", "--quiet", "HEAD")
	if err == nil {
		return false, nil
	}
	var exit *exec.ExitError
	if !errors.As(err, &exit) || res.ExitCode != 1 || len(bytes.TrimSpace(res.Stderr)) != 0 {
		return false, err
	}
	sym, err := probeGit(ctx, git, "symbolic-ref", "-q", "HEAD")
	if err != nil {
		return false, fmt.Errorf("HEAD does not resolve and is not a branch name: %w", err)
	}
	ref := strings.TrimSpace(string(sym.Stdout))
	if ref == "" {
		return false, errors.New("HEAD does not resolve and symbolic-ref named no branch")
	}
	res, err = probeGit(ctx, git, "show-ref", "--verify", "--quiet", ref)
	if err == nil {
		return false, fmt.Errorf("HEAD does not resolve although %s exists", ref)
	}
	if errors.As(err, &exit) && res.ExitCode == 1 && len(bytes.TrimSpace(res.Stderr)) == 0 {
		return true, nil
	}
	return false, err
}

// Output caps for the git reads verification judges. The diff is what the
// stub and secret scanners read, so a diff that does not fit is refused rather
// than scored on its first bytes: a scan of part of a change must never read
// as a scan of the change.
const (
	gitDiffLimit    = 32 << 20
	gitListingLimit = 8 << 20
)

// ErrGitOutputTruncated is returned when a git read exceeded its output cap.
var ErrGitOutputTruncated = errors.New("git output exceeded the verification cap")

// gitReadBound is the longest one git read of verification may take. It bounds
// each read on its own; the whole collection also draws on the walk budget
// (proc.WithWalkBudget), and gitDiffLimit caps what a read may return, so a
// read that is merely large is refused by size, not by this bound.
const gitReadBound = 60 * time.Second

// runGit runs a git read through the shared proc.GitSession runner, bounded by
// gitReadBound. The diff verification judges comes from git, and a git the
// repository supplies — or a program its .git/config names — could report any
// diff it likes, including none.
func runGit(ctx context.Context, git *proc.GitSession, limit int, args ...string) ([]byte, error) {
	return runGitEnv(ctx, git, limit, gitReadBound, nil, args...)
}

// runGitEnv is runGit with its own time bound and env added to git's
// environment (see proc.GitSession.RunEnv).
func runGitEnv(ctx context.Context, git *proc.GitSession, limit int, bound time.Duration, env []string, args ...string) ([]byte, error) {
	ctx, cancel := context.WithTimeout(ctx, bound)
	defer cancel()
	res, err := git.RunEnv(ctx, limit, env, args...)
	if err != nil {
		if res.TimedOut {
			return nil, fmt.Errorf("%w (per-read bound %s, or the enclosing deadline, expired)", err, bound)
		}
		return nil, err
	}
	if res.Truncated {
		return nil, fmt.Errorf("git %s: %w (%d bytes kept)", strings.Join(args, " "), ErrGitOutputTruncated, limit)
	}
	return res.Stdout, nil
}

// persistBound bounds the store writes that record a run.
const persistBound = 30 * time.Second

// Persist writes the verification run and replaces gaps for the task.
//
// It runs detached from ctx's cancellation, under its own bound. A run that was
// cut short — the host's per-call budget, a cancelled request — is exactly the
// run whose record matters, and writing it on the expired ctx lost it.
//
// The run carries its evidence: each command with exit code, duration and an
// output tail, the run's real start and end, and the rigor account. Gaps are
// stored as the gate mode treats them (DemoteForMode), so a skipped run does
// not leave blocking rows behind for get_gaps to report.
func Persist(ctx context.Context, client *store.Client, taskID string, gaps []Gap, meta runMeta, status string) error {
	if client == nil {
		return nil
	}
	ctx, cancel := context.WithTimeout(context.WithoutCancel(ctx), persistBound)
	defer cancel()
	started, finished := meta.StartedAt, meta.FinishedAt
	if started.IsZero() {
		started = time.Now().UTC()
	}
	if finished.Before(started) {
		finished = started
	}
	stored := DemoteForMode(gaps, meta.GateMode)
	blocking := 0
	for _, g := range stored {
		if g.Blocking {
			blocking++
		}
	}
	runID := "run-" + taskID + "-" + shortHash(started.Format(time.RFC3339Nano)+status)
	rigorApplied := meta.RigorApplied
	if rigorApplied == nil {
		rigorApplied = []string{}
	}
	env, err := json.Marshal(map[string]any{
		"gate_mode":               meta.GateMode,
		"difficulty":              meta.Difficulty,
		"diff_empty":              meta.DiffEmpty,
		"coverage_measured":       meta.CoverageMeasured,
		"coverage_skipped_reason": meta.CoverageSkippedReason,
		"verification_mode":       meta.VerificationMode,
		// Names only, never values: which variables the commands were allowed
		// beyond the base list, and which the repository asked for and was
		// refused.
		"env_scrub":            "allowlist",
		"env_allow_extra":      nonNil(meta.Env.Extra),
		"env_allow_refused":    nonNil(meta.Env.Refused),
		"env_allow_error":      meta.Env.Err,
		"gate_mode_origin":     meta.GateOrigin,
		"gate_mode_error":      meta.GateError,
		"rigor_applied":        rigorApplied,
		"rigor_skipped_reason": meta.RigorSkippedReason,
		// The payload's reasons, not the raw meta list. Verdict adds the
		// synthetic advisory sentence for a demoted test_failed, and that is
		// what ToMCP reports. Storing only meta.DegradedReasons left the
		// record without the reason the caller was shown.
		"degraded_reasons":   verdictReasons(gaps, meta),
		"structural":         meta.Structural,
		"gap_count":          len(stored),
		"blocking_gap_count": blocking,
	})
	if err != nil {
		return fmt.Errorf("run-record: %w", err)
	}
	records := meta.Commands
	if records == nil {
		records = []CommandRecord{}
	}
	cmds, err := json.Marshal(records)
	if err != nil {
		return fmt.Errorf("run-record: %w", err)
	}
	// One transaction: the run is never stored with a status and no gaps, and
	// a failure leaves the task's previous gaps in place.
	if err := client.RecordVerification(ctx, &store.VerificationRun{
		ID:              runID,
		TaskID:          taskID,
		Sandbox:         meta.Sandbox,
		EnvironmentJSON: string(env),
		CommandsJSON:    string(cmds),
		Status:          status,
		StartedAt:       started.Format(time.RFC3339Nano),
		FinishedAt:      finished.Format(time.RFC3339Nano),
	}, taskID, toStoreGaps(stored)); err != nil {
		return fmt.Errorf("verification-record: %w", err)
	}
	return nil
}

func toStoreGaps(gaps []Gap) []store.GapRow {
	out := make([]store.GapRow, 0, len(gaps))
	for _, g := range gaps {
		evidence := g.Evidence
		if evidence == nil {
			evidence = []string{}
		}
		ev, _ := json.Marshal(evidence)
		out = append(out, store.GapRow{
			ID:             g.ID,
			Severity:       g.Severity,
			GapType:        g.GapType,
			TaskID:         g.TaskID,
			Description:    g.Description,
			RecommendedFix: g.RecommendedFix,
			Blocking:       g.Blocking,
			EvidenceJSON:   ev,

			RequirementID:              g.RequirementID,
			AcceptanceCriterionID:      g.AcceptanceCriterionID,
			ExpectedVerificationMethod: g.ExpectedVerificationMethod,
			File:                       g.File,
			Line:                       g.Line,
			SuggestedCommand:           g.SuggestedCommand,
			StdoutPath:                 g.StdoutPath,
			StderrPath:                 g.StderrPath,
		})
	}
	return out
}

func nonNil(s []string) []string {
	if s == nil {
		return []string{}
	}
	return s
}

func shortHash(s string) string {
	sum := sha256.Sum256([]byte(s))
	return hex.EncodeToString(sum[:])[:10]
}

// VerifyTask is the high-level entry used by MCP and CLI.
//
// coveragePath is an optional coverage profile for the same change; empty means
// the diff∩coverage gate does not run, which is reported as
// CoverageSkippedReason rather than as a measured pass. MCP passes empty — its
// tool schema has no field for a path, and inventing one would be a protocol
// change — so today that gate is reachable from `devcouncil verify --coverage`
// and from a library caller that runs its own tests under coverage.
//
// sandbox is refused unless ParseSandbox accepts it, before anything runs or
// is persisted.
func VerifyTask(ctx context.Context, root string, client *store.Client, taskID string, gate GateState, sandbox, coveragePath string) (MCPResult, []Gap, error) {
	resolvedSandbox, err := ParseSandbox(sandbox)
	if err != nil {
		return MCPResult{}, nil, err
	}
	if client == nil {
		return MCPResult{}, nil, ErrStoreUnavailable
	}
	task, err := client.Task(ctx, taskID)
	if err != nil {
		return MCPResult{}, nil, storeReadError{err}
	}
	if task == nil {
		return MCPResult{}, nil, taskNotFoundError{taskID}
	}
	state, gitErr := CollectGitStateReport(ctx, root)
	if gitErr != nil {
		// Not a git repo, git missing or refused, or a read past its cap: the
		// diff-based gates have nothing to judge, and Run reports that as a
		// blocking rigor_check_unavailable gap rather than judging an empty
		// diff as a clean one.
		state = GitState{Empty: true}
	}
	// Read only when the task claims criteria, so a task without any costs no
	// extra store round trip. A read error is carried, not returned: it
	// becomes a blocking gap per criterion, beside everything else this run
	// can still say.
	var linked store.LinkedRequirements
	var linkedErr error
	if len(task.AcceptanceCriterionIDs) > 0 {
		linked, linkedErr = client.Requirements(ctx, taskID)
	}
	// The subject and the reviews are read only for a task that claims an
	// llm_review criterion: naming the working tree stages it into a scratch
	// index, which a task with nothing to review should not pay for.
	var reviews ReviewEvidence
	if linkedErr == nil {
		if ids := ReviewsNeeded(task.AcceptanceCriterionIDs, linked); len(ids) > 0 {
			reviews = LoadReviewEvidence(ctx, root, client, taskID, ids)
			reviews.Recheck = func() (string, error) { return WorkingTreeSubject(ctx, root) }
		}
	}
	envPolicy := LoadEnvPolicy(root)
	verifyCfg := LoadVerificationConfig(root)
	runCmd := RunCommandWithEnvAndTimeout(ctx, root, envPolicy, verifyCfg.Execution.CommandTimeoutDuration())
	if resolvedSandbox == SandboxSeatbeltRO || resolvedSandbox == SandboxBwrapRO {
		runCmd = RunSandboxedCommandWithEnv(ctx, root, envPolicy)
	}
	// Pass every declared ChangeReadOnly file unconditionally into OraclePaths
	// without pre-filtering by existence or regular-file mode. Pre-filtering
	// failed open if an agent deleted a ChangeReadOnly oracle file or swapped it
	// for a symlink prior to verification; unconditional forwarding ensures
	// CaptureOracleSnapshot fails closed with a blocking ORACLE-CAPTURE gap.
	var readOnlyOracles []string
	for _, pf := range task.PlannedFiles {
		if pf.AllowedChange == dc.ChangeReadOnly {
			readOnlyOracles = append(readOnlyOracles, pf.Path)
		}
	}
	var devMapCone *DevMapConeEvidence
	if HasDevMapIndex(root) || devMapEnvOverride().Path != "" {
		dm := DevMapClient(root)
		if dm != nil {
			defer dm.Close()
		}
		devMapCone = CollectDevMapCone(ctx, dm, root, state.Changed, task.PlannedFiles, "")
	}
	in := Input{
		Requirements:       linked,
		RequirementsErr:    linkedErr,
		Reviews:            reviews,
		Root:               root,
		Task:               task,
		Sandbox:            resolvedSandbox,
		OraclePaths:        readOnlyOracles,
		DevMapCone:         devMapCone,
		GateMode:           gate.Mode,
		GateOrigin:         gate.Origin,
		GateConfigPath:     gate.ConfigPath,
		GateConfigError:    gate.Error,
		EnvPolicy:          envPolicy,
		VerificationConfig: verifyCfg,
		Difficulty:         task.Difficulty,
		GitErr:             gitErr,
		AllowNoRigor:       allowNoRigor(),
		RunCommand:         runCmd,
		Rigor:              RigorClient(root),
		CoveragePath:       coveragePath,
		Lappi:              LappiAsker(),
	}
	in.WithGitState(state)
	began := time.Now().UTC()
	gaps, meta := Run(ctx, in)
	meta.StartedAt, meta.FinishedAt = began, time.Now().UTC()
	result := ToMCP(taskID, gaps, meta)
	persistErr := Persist(ctx, client, taskID, gaps, meta, result.Status)
	if persistErr != nil {
		// The verdict is returned with the error so a caller can show it, but
		// as an error: the gates and the task loop read the store, and a run
		// the store never recorded must not be acted on as if it had been.
		return result, gaps, fmt.Errorf("its result was not recorded in the store: %w", persistErr)
	}
	// A pass puts the task in review. It is a person who closes it to done: a
	// verifier proving the diff is not the owner accepting the work. Only a real
	// pass moves it — a skipped, degraded or blocked run does not — and only from
	// in progress, so verifying a task nobody checked out changes nothing.
	if result.Passed && result.Status == "verified" {
		// A verify run names its task by id; one with no item has no card to
		// move, which changes nothing, as for a task nobody checked out.
		if _, err := client.MoveTaskStatus(ctx, taskID, store.StatusInProgress, store.StatusReview); err != nil && !errors.Is(err, store.ErrNoSuchTask) {
			return result, gaps, fmt.Errorf("it passed, but the task could not be moved to review: %w", err)
		}
	}
	return result, gaps, nil
}

// AllowNoRigorEnv is the explicit opt-out for an enforce run without dcverify:
// set to 1, true or yes, a run whose secret and stub scans cannot run is not
// degraded for that alone. It exists for repositories that have chosen to
// verify without the rigor component; the report still says rigor was skipped.
const AllowNoRigorEnv = "DEVCOUNCIL_ALLOW_NO_DCVERIFY"

func allowNoRigor() bool {
	switch strings.ToLower(strings.TrimSpace(os.Getenv(AllowNoRigorEnv))) {
	case "1", "true", "yes":
		return true
	}
	return false
}

// maxCoverageProfileBytes bounds a collected coverage profile copied into the
// verifier's temporary staging file.
const maxCoverageProfileBytes = 64 << 20

// collectCoverageProfile executes the repository-configured coverage command
// under the verifier's command runner, validates that profile_path stays within
// root without following untrusted symlinks, and stages the profile into a
// verifier-owned temporary file for dcverify.
func collectCoverageProfile(
	taskID, root string,
	cfg DiffCoverageConfig,
	run func(string) CommandOutcome,
) (profilePath string, cleanup func(), rec *CommandRecord, gap *Gap, collectErr string) {
	cmd := strings.TrimSpace(cfg.Command)
	rel := strings.TrimSpace(cfg.ProfilePath)
	fail := func(reason, desc, fix string, evidence ...string) (string, func(), *CommandRecord, *Gap, string) {
		c := cmd
		g := &Gap{
			ID:               StableGapID(taskID, "COVERAGE-COLLECT"),
			Severity:         "high",
			GapType:          "coverage_unmeasured",
			TaskID:           taskID,
			Description:      desc,
			Evidence:         evidence,
			RecommendedFix:   fix,
			Blocking:         true,
			SuggestedCommand: strPtr(c),
		}
		return "", nil, rec, g, reason
	}

	if rel == "" {
		reason := "verification.diff_coverage.command is configured without verification.diff_coverage.profile_path"
		return fail(reason,
			"Coverage collection could not run: "+reason+".",
			"Set verification.diff_coverage.profile_path in .devcouncil/config.yaml to the repo-relative profile path written by the coverage command, then re-verify.",
			reason)
	}
	if err := safefile.ValidRepoPath(rel); err != nil {
		reason := fmt.Sprintf("invalid coverage profile_path %q: %v", rel, err)
		return fail(reason,
			"Coverage collection refused an unsafe profile_path: "+reason+".",
			"Set verification.diff_coverage.profile_path to a relative path inside the repository root, then re-verify.",
			reason)
	}
	cleanRel := filepath.ToSlash(filepath.Clean(rel))
	if cleanRel == "." || cleanRel == ".." || strings.HasPrefix(cleanRel, "../") {
		reason := fmt.Sprintf("invalid coverage profile_path %q", rel)
		return fail(reason,
			"Coverage collection refused an unsafe profile_path: "+reason+".",
			"Set verification.diff_coverage.profile_path to a relative file path inside the repository root, then re-verify.",
			reason)
	}
	if root == "" {
		reason := "repository root is empty, so coverage profile_path cannot be validated"
		return fail(reason,
			"Coverage collection could not validate profile_path: "+reason+".",
			"Run verification from a valid repository root, then re-verify.",
			reason)
	}
	rootFS, err := os.OpenRoot(root)
	if err != nil {
		reason := fmt.Sprintf("could not open repository root for coverage profile validation: %v", err)
		return fail(reason,
			"Coverage collection could not open repository root: "+err.Error()+".",
			"Ensure the repository root is readable, then re-verify.",
			reason)
	}
	defer func() { _ = rootFS.Close() }()

	// Pre-run hygiene: refuse pre-existing symlinks/non-regular files at
	// profile_path and remove any stale regular file so a previous run's output
	// cannot masquerade as fresh coverage.
	if info, lerr := rootFS.Lstat(cleanRel); lerr == nil {
		if !info.Mode().IsRegular() {
			reason := fmt.Sprintf("coverage profile_path %q is not a regular file (refusing symlinks and special files)", cleanRel)
			return fail(reason,
				"Coverage collection refused profile_path "+cleanRel+": not a regular file (symlinks and special files are not allowed).",
				"Remove the symlink or special file at "+cleanRel+" and ensure the coverage command writes a regular file inside the repository root, then re-verify.",
				reason)
		}
		if rmErr := rootFS.Remove(cleanRel); rmErr != nil && !errors.Is(rmErr, fs.ErrNotExist) {
			reason := fmt.Sprintf("could not clear stale coverage profile %q: %v", cleanRel, rmErr)
			return fail(reason,
				"Coverage collection could not clear stale profile "+cleanRel+": "+rmErr.Error()+".",
				"Ensure "+cleanRel+" is writable or removable inside the repository root, then re-verify.",
				reason)
		}
	} else if !errors.Is(lerr, fs.ErrNotExist) {
		reason := fmt.Sprintf("coverage profile_path %q failed containment check: %v", cleanRel, lerr)
		return fail(reason,
			"Coverage collection refused profile_path "+cleanRel+": "+lerr.Error()+".",
			"Ensure "+cleanRel+" and its parent directories stay within the repository root without untrusted symlinks, then re-verify.",
			reason)
	}

	if run == nil {
		r := CommandRecord{Command: cmd, ExitCode: -1, Skipped: true, Reason: "command runner unavailable"}
		rec = &r
		reason := "coverage collection command could not run: command runner unavailable"
		return fail(reason,
			"Coverage collection command '"+cmd+"' could not run: command runner unavailable.",
			"Run verification with a command runner enabled, or pass --coverage PATH to `devcouncil verify`, then re-verify.",
			reason)
	}

	began := time.Now()
	outcome := run(cmd)
	r := commandRecord(cmd, outcome, time.Since(began))
	rec = &r

	if outcome.TimedOut {
		why := outcome.Reason
		if why == "" {
			why = "stopped before it finished"
		}
		reason := fmt.Sprintf("coverage collection command timed out (%s)", why)
		return fail(reason,
			"Coverage collection command did not finish: '"+cmd+"' ("+why+").",
			"Fix what hangs or increase execution.command_timeout in .devcouncil/config.yaml, then re-verify.",
			reason, truncate(outcome.Summary, 500))
	}
	if outcome.Skipped {
		why := outcome.Reason
		if why == "" {
			why = "skipped"
		}
		if outcome.SandboxUnavailable {
			c := cmd
			g := &Gap{
				ID:               StableGapID(taskID, "ORACLE-SANDBOX-UNAVAILABLE", cmd),
				Severity:         "critical",
				GapType:          "rigor_check_unavailable",
				TaskID:           taskID,
				Description:      "Read-only verification sandbox unavailable (ORACLE-SANDBOX-UNAVAILABLE); refusing to execute coverage command '" + cmd + "' unsandboxed: " + why + ".",
				Evidence:         []string{"ORACLE-SANDBOX-UNAVAILABLE", why},
				RecommendedFix:   "Install and enable the OS read-only verification sandbox (`bwrap` with user/mount namespaces on Linux, or `/usr/bin/sandbox-exec` on macOS) before re-running verification.",
				Blocking:         true,
				SuggestedCommand: &c,
			}
			return "", nil, rec, g, "coverage collection command skipped: " + why
		}
		reason := fmt.Sprintf("coverage collection command skipped (%s)", why)
		return fail(reason,
			"Coverage collection command '"+cmd+"' was skipped: "+why+".",
			"Fix verification.diff_coverage.command in .devcouncil/config.yaml, then re-verify.",
			reason)
	}
	if outcome.ExitCode != 0 {
		summary := outcome.Summary
		if summary == "" {
			summary = strings.TrimSpace(outcome.Stderr)
		}
		if summary == "" {
			summary = strings.TrimSpace(outcome.Stdout)
		}
		reason := fmt.Sprintf("coverage collection command failed with exit code %d", outcome.ExitCode)
		return fail(reason,
			"Coverage collection command failed: '"+cmd+"' (exit code "+itoa(outcome.ExitCode)+").",
			"Fix the failing tests or coverage command, then re-verify: "+cmd,
			"exit code "+itoa(outcome.ExitCode)+": "+truncate(summary, 500))
	}

	// Post-run validation: verify profile_path exists inside rootFS as a
	// non-empty regular file (no symlinks) and stage a copy into a
	// verifier-owned temp file for dcverify.
	info, err := rootFS.Lstat(cleanRel)
	if err != nil {
		reason := fmt.Sprintf("coverage command exited 0 but did not write profile_path %q: %v", cleanRel, err)
		return fail(reason,
			"Coverage collection command '"+cmd+"' exited 0 but did not write profile_path "+cleanRel+": "+err.Error()+".",
			"Ensure verification.diff_coverage.command writes a valid coverage profile to "+cleanRel+", then re-verify.",
			reason)
	}
	if !info.Mode().IsRegular() {
		reason := fmt.Sprintf("coverage profile_path %q is not a regular file (refusing symlinks and special files)", cleanRel)
		return fail(reason,
			"Coverage collection produced a non-regular file at "+cleanRel+" (symlinks and special files are refused).",
			"Ensure verification.diff_coverage.command writes a regular file directly to "+cleanRel+" inside the repository root, then re-verify.",
			reason)
	}
	f, err := rootFS.Open(cleanRel)
	if err != nil {
		reason := fmt.Sprintf("could not open coverage profile %q inside repository root: %v", cleanRel, err)
		return fail(reason,
			"Coverage collection could not read profile "+cleanRel+": "+err.Error()+".",
			"Ensure "+cleanRel+" is a readable regular file inside the repository root, then re-verify.",
			reason)
	}
	defer func() { _ = f.Close() }()

	fInfo, err := f.Stat()
	if err != nil || !fInfo.Mode().IsRegular() {
		reason := fmt.Sprintf("coverage profile %q is not a readable regular file", cleanRel)
		return fail(reason,
			"Coverage collection refused profile "+cleanRel+": not a readable regular file.",
			"Ensure verification.diff_coverage.command writes a regular file to "+cleanRel+", then re-verify.",
			reason)
	}
	if fInfo.Size() == 0 {
		reason := fmt.Sprintf("coverage profile %q is empty", cleanRel)
		return fail(reason,
			"Coverage collection command '"+cmd+"' wrote an empty profile at "+cleanRel+".",
			"Ensure verification.diff_coverage.command produces non-empty coverage output at "+cleanRel+", then re-verify.",
			reason)
	}
	if fInfo.Size() > maxCoverageProfileBytes {
		reason := fmt.Sprintf("coverage profile %q exceeds size cap (%d bytes)", cleanRel, maxCoverageProfileBytes)
		return fail(reason,
			"Coverage collection profile "+cleanRel+" exceeded the maximum allowed size.",
			"Limit coverage collection to the relevant packages so the profile stays under 64 MiB, then re-verify.",
			reason)
	}

	tmp, err := os.CreateTemp("", "devcouncil-coverage-*.profile")
	if err != nil {
		reason := fmt.Sprintf("could not create verifier temp file for coverage profile: %v", err)
		return fail(reason,
			"Coverage collection could not stage profile "+cleanRel+": "+err.Error()+".",
			"Ensure the host temporary directory is writable, then re-verify.",
			reason)
	}
	tmpPath := tmp.Name()
	if _, err := io.Copy(tmp, io.LimitReader(f, maxCoverageProfileBytes+1)); err != nil {
		_ = tmp.Close()
		_ = os.Remove(tmpPath)
		reason := fmt.Sprintf("could not copy coverage profile %q: %v", cleanRel, err)
		return fail(reason,
			"Coverage collection could not read profile "+cleanRel+": "+err.Error()+".",
			"Ensure "+cleanRel+" is readable, then re-verify.",
			reason)
	}
	if err := tmp.Close(); err != nil {
		_ = os.Remove(tmpPath)
		reason := fmt.Sprintf("could not finalize staged coverage profile: %v", err)
		return fail(reason,
			"Coverage collection could not stage profile "+cleanRel+": "+err.Error()+".",
			"Ensure the host temporary directory is writable, then re-verify.",
			reason)
	}
	return tmpPath, func() { _ = os.Remove(tmpPath) }, rec, nil, ""
}

// hasCodeChanges reports whether changedFiles contains at least one executable
// or source code file (excluding documentation and data files like .md, .txt,
// .json, .yaml, .toml).
func hasCodeChanges(changedFiles []string) bool {
	codeExts := []string{
		".go", ".rs", ".py", ".pyi", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".mts", ".cts",
		".java", ".kt", ".kts", ".scala", ".swift", ".rb", ".php", ".cs", ".c", ".cc", ".cpp",
		".h", ".hpp", ".sh", ".bash", ".zsh", ".ps1", ".pl", ".lua",
	}
	for _, f := range changedFiles {
		lower := strings.ToLower(f)
		for _, ext := range codeExts {
			if strings.HasSuffix(lower, ext) {
				return true
			}
		}
	}
	return false
}
