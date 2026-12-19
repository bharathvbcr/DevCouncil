package verify

// The host's half of the rigor layer.
//
// The gates themselves live in `dcverify` and are reached through dc/dcverify,
// which is the boundary that refuses to report a gate it did not run. This file
// owns what happens on this side of that boundary: turning findings into the
// gap vocabulary the repair loop already speaks, and — the part that matters
// more — making sure the report says which gates actually ran.
//
// Before this, `verify.Run` set `RigorApplied` to an empty slice and moved on.
// That was honest only by accident: an empty list read as "no rigor findings"
// just as easily as "no rigor", and the two surfaces reading it (MCP
// `verify_task` and `devcouncil verify --json`) could not tell them apart. The
// pairing below is the fix — a run either names the gates it applied or names
// the reason it applied none, never neither and never both.
//
// Scope classification stays owned by Go's DetectOrphanDiffGapsWith and
// DetectDependencyRiskGapsWith (backed by policy.ScopeJudge), whose gap IDs
// are pinned by the goldens. However, runDiffRigorGates performs a bounded
// reconciliation check against dcverify's `result.Orphans` as defense in depth
// against diff-parsing drift: any normalized orphan path that is not tool
// state (policy.IsToolState) and is not already covered by `in.ChangedFiles`
// (accounting for path normalization and dirty-submodule prefixes) is returned
// in `rigorOutcome.orphans` so `verify.Run` can pass it through Go's
// `DetectOrphanDiffGapsWith` and `DetectDependencyRiskGapsWith` with the
// shared `ScopeJudge`. Deduplication invariant: paths already present in
// `in.ChangedFiles` are filtered out before re-evaluation so Go and dcverify
// never emit duplicate gap IDs, while routing unseen paths through Go's
// detectors preserves `read_only`, `policy.IsToolState`, and
// `IsAdvisoryNewTestPath` rules without inventing a second gap vocabulary.

import (
	"context"
	"fmt"
	"path/filepath"
	"sort"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcverify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// RigorClient resolves the dcverify binary for a repository, or returns nil
// when there is none to run.
//
// nil rather than a client pointed at a guessed name: a Client whose Binary is
// "dcverify" fails at exec time with a message about a path, once per verify,
// where a nil client produces one sentence naming what to install. The
// difference matters because this is the common state — dcverify is an optional
// component — and a boundary that is loud about being absent is what keeps its
// absence from reading as a pass.
//
// Discovery refuses a candidate inside the repository under analysis. See
// proc.LookPathOutside: repository contents are input to verification, and a
// build output or vendored script that happens to be named dcverify must not
// become the program that decides whether that repository's diff is clean.
//
// An operator who names a path in MANVI_VERIFY_BINARY means it, including a
// path inside the repository — which is how this is developed and tested. A
// named path that does not exist is still handed to the client, so running
// it fails as a configured verifier that is broken (a blocking gap) rather
// than reading as one that was never installed (a skip).
func RigorClient(root string) *dcverify.Client {
	override := proc.EnvOverride(dcverify.BinaryEnv)
	binary, err := proc.ResolveComponent("dcverify", root, override)
	if err != nil {
		if override.Path != "" {
			// Absolute for the same reason the resolver makes it so: the
			// path that fails is the one the operator named, wherever the
			// client runs.
			if abs, absErr := filepath.Abs(override.Path); absErr == nil {
				return dcverify.New(abs, root)
			}
			return dcverify.New(override.Path, root)
		}
		return nil
	}
	return dcverify.New(binary, root)
}

// rigorOutcome is one rigor pass.
//
// applied and skippedReason are a pair: exactly one of them is populated.
// Anything else is the state this file exists to prevent, where a report claims
// gates it did not run or stays silent about gates it skipped.
type rigorOutcome struct {
	gaps    []Gap
	applied []string
	// skippedReason says why no gate ran, in terms an operator can act on.
	skippedReason string
	// The coverage half is tracked separately because it is a different fact:
	// the findings gates can run perfectly well on a change nobody measured.
	coverageMeasured      bool
	coverageSkippedReason string
	// unavailable marks a skip that is the absence of the scanners rather
	// than the absence of anything to scan: no dcverify, as opposed to an
	// empty diff. Only the former makes an enforce run degraded.
	unavailable bool
	// degradedReasons are checks that ran with less than their full reach
	// (stub detection on a file the syntax tree could not read). They do not
	// block; they keep the run from being called verified.
	degradedReasons []string
	// orphans holds normalized paths reported in dcverify's result.Orphans that
	// were not tool state and not already covered by Input.ChangedFiles.
	// verify.Run routes them through Go's shared ScopeJudge detectors.
	orphans []string
	// checks holds canonical per-check statuses forwarded directly from dcverify
	// (or synthesized for skipped/error rigor passes).
	checks []Check
}

func checksFromDCVerify(entries []dcverify.CheckEntry) []Check {
	if len(entries) == 0 {
		return nil
	}
	out := make([]Check, len(entries))
	for i, e := range entries {
		out[i] = Check{
			Name:       e.Name,
			Status:     e.Status,
			ReasonCode: e.ReasonCode,
		}
	}
	return out
}

func allBuiltInChecks(status, reasonCode string) []Check {
	out := make([]Check, len(dcverify.BuiltInCheckNames))
	for i, name := range dcverify.BuiltInCheckNames {
		out[i] = Check{
			Name:       name,
			Status:     status,
			ReasonCode: reasonCode,
		}
	}
	return out
}

// rigorSkipped builds the outcome for a pass that did not happen.
//
// Constructed through a function rather than assembled at each early return, so
// a skip cannot be written that forgets to say why. A skip with an empty reason
// is indistinguishable in every report from a clean pass.
func rigorSkipped(reason, coverageReason string) rigorOutcome {
	return rigorOutcome{
		applied:               []string{},
		skippedReason:         reason,
		coverageMeasured:      false,
		coverageSkippedReason: coverageReason,
	}
}

// runRigorGates is the diff's rigor pass, then the secret scan of tool state.
//
// Tool state is the only thing the second pass reads, and the secret gate the
// only gate: see addToolStateSecretScan.
func runRigorGates(ctx context.Context, in Input, taskID string, planned []string) rigorOutcome {
	return addToolStateSecretScan(ctx, in, taskID, runDiffRigorGates(ctx, in, taskID, planned))
}

// runDiffRigorGates spawns dcverify for one task's diff.
//
// It never returns a pass it did not earn. The three ways out are: the gates
// ran (applied names them), the gates were not configured (skippedReason says
// so), or the gates were configured and failed — which is a blocking gap, not a
// skip, because a verifier that is present and broken is a different situation
// from one that was never installed.
func runDiffRigorGates(ctx context.Context, in Input, taskID string, planned []string) rigorOutcome {
	// Coverage's own reason is resolved first, because it is true regardless of
	// whether the findings gates run: there is nothing to measure in an empty
	// diff, and nothing to measure against without a profile.
	coverageReason := "coverage profile not supplied"
	if in.DiffEmpty || strings.TrimSpace(in.DiffContent) == "" {
		coverageReason = "no diff to measure"
	}

	if in.Rigor == nil {
		out := rigorSkipped(
			"no dcverify binary configured; install it with `devcouncil install --only=dcverify` "+
				"or point "+dcverify.BinaryEnv+" at a build",
			coverageReason)
		out.unavailable = true
		out.checks = allBuiltInChecks(CheckStatusNotRun, RangeErrDCVerifyMissing)
		return out
	}
	// A name list with an empty body is not "nothing changed". git diff HEAD
	// omits untracked files and dirty submodules; skipping here used to verify
	// a tree that had never been scanned. Blocking, not a skip: a check that
	// could not include those bytes must not look like a check that passed.
	if strings.TrimSpace(in.DiffContent) == "" && len(in.ChangedFiles) > 0 {
		return rigorOutcome{
			gaps: []Gap{{
				ID:       StableGapID(taskID, "RIGOR"),
				Severity: "high",
				GapType:  "rigor_check_unavailable",
				TaskID:   taskID,
				Description: "The rigor gates (stub detection, secret scanning, diff coverage) " +
					"did not run: git named changed paths but the diff body was empty, so those bytes were not scanned.",
				Evidence: []string{fmt.Sprintf("changed paths with an empty diff: %d", len(in.ChangedFiles))},
				RecommendedFix: "Re-verify after the diff includes the untracked files and dirty-submodule " +
					"contents. Until it does, this change has not been scanned for credentials or placeholders.",
				Blocking: true,
			}},
			applied:               []string{},
			skippedReason:         "",
			coverageMeasured:      false,
			coverageSkippedReason: coverageReason,
			checks:                allBuiltInChecks(CheckStatusNotRun, RangeErrEmptyDiffWithPaths),
		}
	}
	if in.DiffEmpty || strings.TrimSpace(in.DiffContent) == "" {
		// Not a failure. The gates read added lines, and there are none.
		out := rigorSkipped("no diff to check", coverageReason)
		out.checks = allBuiltInChecks(CheckStatusNotApplicable, "empty_diff")
		return out
	}

	difficulty := in.Difficulty
	if difficulty == "" && in.Task != nil {
		difficulty = in.Task.Difficulty
	}
	enforcingCoverage := isCoverageEnforced(in.VerificationConfig.DiffCoverage, in.VerificationConfig.Rigor, difficulty)

	coveragePath := in.CoveragePath
	if !in.VerificationConfig.DiffCoverage.ShouldMeasure() {
		coveragePath = ""
		coverageReason = "disabled by verification.diff_coverage.measure: false"
	} else if profRel := in.VerificationConfig.DiffCoverage.ProfilePath; profRel != "" && in.Root != "" {
		if coveragePath == "" {
			if _, skipWhy, ok := ResolveConfiguredCoveragePath(in.Root, profRel); !ok && skipWhy != "" {
				coverageReason = skipWhy
			}
		} else {
			configuredAbs := filepath.Join(in.Root, filepath.FromSlash(profRel))
			if sameFilePath(coveragePath, configuredAbs) {
				if resolved, skipWhy, ok := ResolveConfiguredCoveragePath(in.Root, profRel); !ok {
					coveragePath = ""
					coverageReason = skipWhy
				} else if staleWhy, fresh := checkConfiguredCoverageFreshness(in.Root, profRel, resolved, in.ChangedFiles); !fresh {
					coveragePath = ""
					coverageReason = staleWhy
				} else {
					coveragePath = resolved
				}
			}
		}
	}

	result, err := in.Rigor.Check(ctx, dcverify.Request{
		Diff:           in.DiffContent,
		Planned:        planned,
		CoveragePath:   coveragePath,
		StrictCoverage: enforcingCoverage,
	})
	if err != nil {
		// A configured verifier that could not answer. Reported as a blocking
		// gap rather than as a skip: the operator installed these gates, so a
		// run where the secret scanner silently did not happen must not come
		// back looking like a run where it happened and found nothing.
		return rigorOutcome{
			gaps: []Gap{{
				ID:       StableGapID(taskID, "RIGOR"),
				Severity: "high",
				GapType:  "rigor_check_unavailable",
				TaskID:   taskID,
				Description: "The rigor gates (stub detection, secret scanning, diff coverage) " +
					"were configured but could not run: " + err.Error(),
				Evidence: []string{"dcverify: " + err.Error()},
				RecommendedFix: "Repair or reinstall dcverify, then re-verify. Until it answers, " +
					"this diff has not been scanned for credentials or placeholders.",
				Blocking: true,
			}},
			applied: []string{},
			// Not a skippedReason: the gap carries the diagnosis, and setting
			// both would report the same failure twice in two vocabularies.
			skippedReason:         "",
			coverageMeasured:      false,
			coverageSkippedReason: coverageReason,
			checks:                allBuiltInChecks(CheckStatusNotRun, RangeErrDCVerifyFailed),
		}
	}

	waivers, waiversErr, signers, signersErr := resolveStubWaiverContext(in)
	out := rigorOutcome{
		gaps:             gapsFromFindingsWithWaivers(taskID, result.Findings, in.GateMode, waivers, waiversErr, signers, signersErr),
		applied:          result.GatesRun(),
		coverageMeasured: result.Coverage().Measured,
		orphans:          unseenOrphanPaths(in.ChangedFiles, result.Orphans),
		checks:           checksFromDCVerify(result.Checks),
	}
	stubDegraded := result.StubASTDegraded
	if len(stubDegraded) > 0 {
		out.degradedReasons = append(out.degradedReasons, "stub detection read "+itoa(len(stubDegraded))+
			" file(s) with the weaker line checks because the syntax tree could not analyse them: "+
			strings.Join(stubDegraded, "; "))
	}
	if len(result.BinaryScanDegraded) > 0 {
		// A different check from the stub fallback above, named as itself: these
		// binary files carry no bytes in the diff, and the secret scan could not
		// read them from the working tree. They have not been scanned for
		// credentials.
		formatted := formatBinaryScanDegraded(result.BinaryScanDegraded)
		out.degradedReasons = append(out.degradedReasons, "secret scan did not read "+itoa(len(formatted))+
			" binary file(s), so they have not been scanned for credentials: "+
			strings.Join(formatted, "; "))
	}
	if out.coverageMeasured {
		cov := result.Coverage()
		out.gaps = append(out.gaps, gapsFromCoverage(taskID, cov, in.VerificationConfig.DiffCoverage, in.VerificationConfig.Rigor, difficulty)...)
		if len(cov.Unmeasured) > 0 {
			// A profile that says nothing about a changed executable file has
			// not measured the change. Reported as unmeasured, with the files
			// named, rather than as a clean pass over the files it did cover.
			out.coverageMeasured = false
			out.coverageSkippedReason = "the coverage profile does not cover " + itoa(len(cov.Unmeasured)) +
				" changed file(s): " + strings.Join(cov.Unmeasured, ", ") +
				" (path not matched, or not part of the profiled run)"
			if len(cov.Warnings) > 0 {
				out.coverageSkippedReason += "; warnings: " + strings.Join(cov.Warnings, "; ")
			}
		}
	} else {
		out.coverageSkippedReason = coverageReason
	}
	if enforcingCoverage && !out.coverageMeasured {
		reason := "diff coverage enforcement is active but coverage was not measured"
		if out.coverageSkippedReason != "" {
			reason += ": " + out.coverageSkippedReason
		}
		out.degradedReasons = append(out.degradedReasons, reason)
	}
	if gap, ok := gapFromSubstance(taskID, result.Substance); ok {
		out.gaps = append(out.gaps, gap)
	}
	plannedForEdits := planned
	if in.Task != nil {
		plannedForEdits = plannedExpectingEdits(in.Task.PlannedFiles)
	}
	out.gaps = append(out.gaps, gapsFromEffortHeuristics(taskID, result.Substance, plannedForEdits, in.VerificationConfig.Rigor, difficulty)...)
	return out
}

// unseenOrphanPaths returns normalized paths from dcverify's result.Orphans
// that are neither tool-owned state nor already covered by changedFiles.
//
// Matching uses dc.NormalizePlanPath so leading `./` and backslash differences
// between Go's ChangedFiles and Rust's normalize_candidate do not emit
// duplicate gaps. A path nested under a changed directory entry (e.g. a dirty
// submodule whose inner files were synthesized into the diff by
// attachMissingDiffBytes) is also treated as already covered.
func unseenOrphanPaths(changedFiles, orphans []string) []string {
	if len(orphans) == 0 {
		return nil
	}
	seenChanged := make(map[string]struct{}, len(changedFiles))
	changedDirs := make([]string, 0, len(changedFiles))
	for _, cf := range changedFiles {
		norm := strings.TrimSuffix(dc.NormalizePlanPath(cf), "/")
		if norm == "" {
			continue
		}
		if _, dup := seenChanged[norm]; !dup {
			seenChanged[norm] = struct{}{}
			changedDirs = append(changedDirs, norm)
		}
	}
	seenOrphan := make(map[string]struct{}, len(orphans))
	var unseen []string
	for _, raw := range orphans {
		norm := dc.NormalizePlanPath(raw)
		if norm == "" || policy.IsToolState(norm) {
			continue
		}
		trimmed := strings.TrimSuffix(norm, "/")
		if _, ok := seenChanged[norm]; ok {
			continue
		}
		if _, ok := seenChanged[trimmed]; ok {
			continue
		}
		coveredByDir := false
		for _, dir := range changedDirs {
			if strings.HasPrefix(norm, dir+"/") {
				coveredByDir = true
				break
			}
		}
		if coveredByDir {
			continue
		}
		if _, dup := seenOrphan[norm]; dup {
			continue
		}
		seenOrphan[norm] = struct{}{}
		unseen = append(unseen, norm)
	}
	return unseen
}

// addToolStateSecretScan runs dcverify again, over the tool-owned state the diff
// leaves out, and keeps its secret findings. It reads two views, each its own
// diff because dcverify refuses a diff that names a path twice: the worktree's
// (Input.ToolStateDiff) and the index's where the index is not what the worktree
// holds (Input.ToolStateIndexDiff).
//
// Only GateSecretScan findings are kept. Tool state is a file the harness wrote,
// not work the agent did, so a placeholder in it is not this task's stub, an
// unplanned file in it is not an orphan, and it is not measured for coverage or
// substance. A credential in it is committed with the rest, and is.
//
// The pass is not gated on the main diff being non-empty: a change that is tool
// state and nothing else is exactly the one the main pass cannot see. With no
// dcverify there is no second pass either, and the first already said so. A
// second pass that cannot run is a blocking gap, like the first: a verifier that
// is present and broken is not one that was never installed.
func addToolStateSecretScan(ctx context.Context, in Input, taskID string, out rigorOutcome) rigorOutcome {
	if in.Rigor == nil {
		return out
	}
	ran := false
	for _, view := range []struct{ name, diff string }{
		{"worktree", in.ToolStateDiff},
		{"index", in.ToolStateIndexDiff},
	} {
		if strings.TrimSpace(view.diff) == "" {
			continue
		}
		// Planned names the tool-state paths. dcverify reads the bytes of a binary
		// section from the working tree, and only for a path that is in scope: with
		// none planned every binary section was skipped, silently, so a NUL in a
		// tool-state file (or a `-diff` attribute the agent wrote) hid it. Scope
		// classification is not read back: only secret findings are kept.
		result, err := in.Rigor.Check(ctx, dcverify.Request{Diff: view.diff, Planned: in.ToolStateBinaryPaths})
		if err != nil {
			out.gaps = append(out.gaps, Gap{
				ID:       StableGapID(taskID, "RIGOR", "tool-state-"+view.name),
				Severity: "high",
				GapType:  "rigor_check_unavailable",
				TaskID:   taskID,
				Description: "The secret scan of tool state (.devcouncil, .devmap), " + view.name +
					" view, was configured but could not run: " + err.Error(),
				Evidence: []string{"dcverify: " + err.Error()},
				RecommendedFix: "Repair or reinstall dcverify, then re-verify. Until it answers, " +
					"files under the tool-state directories have not been scanned for credentials.",
				Blocking: true,
			})
			continue
		}
		ran = true
		// A binary file dcverify was told about but could not read (too large, a
		// link, gone) was not scanned, and is not the stub fallback.
		if len(result.BinaryScanDegraded) > 0 {
			formatted := formatBinaryScanDegraded(result.BinaryScanDegraded)
			out.degradedReasons = append(out.degradedReasons, "tool state: secret scan did not read "+itoa(len(formatted))+
				" binary file(s): "+strings.Join(formatted, "; "))
		}
		var secrets []dcverify.Finding
		for _, f := range result.Findings {
			if f.Gate == dcverify.GateSecretScan {
				secrets = append(secrets, f)
			}
		}
		out.gaps = append(out.gaps, gapsFromFindings(taskID, secrets)...)
	}
	// A main pass that had nothing to check ("no diff to check") reports the
	// gate that did run on tool state, so the report does not claim none ran.
	if ran && len(out.applied) == 0 && out.skippedReason == "no diff to check" {
		out.applied, out.skippedReason = []string{dcverify.GateSecretScan}, ""
	}
	return out
}

// gapFromSubstance reports a diff that passed every gate while containing
// little new work.
//
// Non-blocking, and that is not timidity. A pure refactor is almost entirely
// relocated lines and *should* measure low; so should a lockfile refresh. The
// measurement is not evidence that anything is wrong — it is the answer to a
// question no other gate asks, which is whether there is anything in the change
// at all. A reviewer who knows a diff is 90% relocation reads it as a
// relocation, and that is the whole value.
//
// Blocking on it would be the mistake every gate in this layer is written to
// avoid: a check with a high false-positive rate gets switched off, and this
// one has a legitimate false-positive class by construction.
//
// The false return is "nothing to say", which covers both a substantive diff
// and one too small to judge. Those are different facts, but neither is a gap,
// and inventing a gap for "too small to measure" would put a row in the report
// for almost every small change.
func formatBinaryScanDegraded(entries []dcverify.BinaryScanDegradedEntry) []string {
	out := make([]string, 0, len(entries))
	for _, e := range entries {
		out = append(out, e.Path+": "+e.Reason)
	}
	return out
}

func gapFromSubstance(taskID string, s dcverify.Substance) (Gap, bool) {
	if !s.Judged || !s.Low {
		return Gap{}, false
	}
	return Gap{
		ID:       StableGapID(taskID, "SUBSTANCE"),
		Severity: "low",
		GapType:  "low_substance",
		TaskID:   taskID,
		Description: itoa(s.SubstantiveLines) + " of " + itoa(s.AddedLines) +
			" added lines are new work; the rest is structure, relocation, " +
			"repetition or generated output.",
		Evidence: []string{
			"added " + itoa(s.AddedLines) +
				": substantive " + itoa(s.SubstantiveLines) +
				", trivial " + itoa(s.Trivial) +
				", moved " + itoa(s.Moved) +
				", repeated " + itoa(s.Repeated) +
				", generated " + itoa(s.Generated),
		},
		RecommendedFix: "Check that the change does what the task asked. This is the " +
			"expected shape for a refactor, a file move or a dependency refresh — " +
			"if that is what this is, the measurement is describing it correctly " +
			"and there is nothing to fix.",
		Blocking: false,
	}, true
}

func plannedExpectingEdits(files []dc.PlannedFile) []string {
	out := make([]string, 0, len(files))
	for _, pf := range files {
		if pf.AllowedChange != dc.ChangeReadOnly && pf.AllowedChange != dc.ChangeDelete {
			out = append(out, pf.Path)
		}
	}
	return out
}

// gapsFromEffortHeuristics compares dcverify's per-file substance counts
// against planned files expecting edits when verification.rigor.effort_heuristics
// is active for the task difficulty and min_added_lines_per_planned_file > 0.
func gapsFromEffortHeuristics(taskID string, s dcverify.Substance, planned []string, rigor RigorConfig, difficulty string) []Gap {
	if !rigor.IsEnabled() || !rigorModeActive(rigor.EffortHeuristics, difficulty, false) || rigor.MinAddedLinesPerPlannedFile <= 0 {
		return nil
	}
	if len(planned) == 0 || len(s.Files) == 0 {
		return nil
	}
	byPath := make(map[string]dcverify.FileSubstance, len(s.Files))
	for _, f := range s.Files {
		norm := dc.NormalizePlanPath(f.Path)
		if norm == "" {
			continue
		}
		byPath[norm] = f
	}
	seen := make(map[string]struct{}, len(planned))
	var gaps []Gap
	for _, raw := range planned {
		norm := dc.NormalizePlanPath(raw)
		if norm == "" {
			continue
		}
		if _, dup := seen[norm]; dup {
			continue
		}
		seen[norm] = struct{}{}
		fs, ok := byPath[norm]
		if !ok {
			continue
		}
		if fs.AddedLines < rigor.MinAddedLinesPerPlannedFile {
			gaps = append(gaps, Gap{
				ID:       StableGapID(taskID, "SUBSTANCE", "min-added:"+norm),
				Severity: "low",
				GapType:  "low_substance",
				TaskID:   taskID,
				Description: fmt.Sprintf("%s: %d added line(s) is below verification.rigor.min_added_lines_per_planned_file (%d).",
					norm, fs.AddedLines, rigor.MinAddedLinesPerPlannedFile),
				Evidence: []string{
					fmt.Sprintf("file %s: added_lines=%d, substantive_lines=%d, min_added_lines_per_planned_file=%d",
						norm, fs.AddedLines, fs.SubstantiveLines, rigor.MinAddedLinesPerPlannedFile),
				},
				RecommendedFix: "Verify that " + norm + " contains the full planned implementation rather than a minimal stub or partial edit.",
				Blocking:       false,
				File:           filePtr(norm),
			})
		}
	}
	sort.SliceStable(gaps, func(i, j int) bool { return *gaps[i].File < *gaps[j].File })
	return gaps
}

func resolveStubWaiverContext(in Input) (dc.StubWaiverSet, error, dc.ReviewSigners, error) {
	waivers, waiversErr := in.StubWaivers, in.StubWaiversErr
	signers, signersErr := in.StubSigners, in.StubSignersErr
	if signers.Count() == 0 && signersErr == nil && in.Reviews.Signers.Count() > 0 {
		signers = in.Reviews.Signers
	}
	if in.Root != "" {
		if len(waivers.Waivers) == 0 && waiversErr == nil {
			waivers, waiversErr = dc.LoadStubWaivers(in.Root)
		}
		if signers.Count() == 0 && signersErr == nil {
			signers, signersErr = dc.LoadReviewSigners(in.Root)
		}
	}
	return waivers, waiversErr, signers, signersErr
}

// gapsFromFindings translates dcverify's findings into the gap vocabulary.
//
// The severity a gate assigned decides whether the gap blocks. That mapping is
// the verifier's to make — it is the thing that knows a credential is worse
// than a TODO comment — so it is carried across rather than re-decided here.
func gapsFromFindings(taskID string, findings []dcverify.Finding) []Gap {
	return gapsFromFindingsWithWaivers(taskID, findings, "advisory", dc.StubWaiverSet{}, nil, dc.ReviewSigners{}, nil)
}

func gapsFromFindingsWithWaivers(
	taskID string,
	findings []dcverify.Finding,
	gateMode string,
	waivers dc.StubWaiverSet,
	waiversErr error,
	signers dc.ReviewSigners,
	signersErr error,
) []Gap {
	enforcing := modeEnforces(gateMode)
	gaps := make([]Gap, 0, len(findings))
	for _, f := range findings {
		gapType := dc.GapTypeForRigorGate(f.Gate)
		severity, fix := "", ""
		blocking := f.Blocking()
		switch f.Gate {
		case dcverify.GateSecretScan:
			// Critical regardless of anything else in the run: a credential in
			// a commit is compromised even after it is deleted, because the
			// object stays in the repository's history.
			severity = "critical"
			fix = "Remove the credential from the diff and rotate it; it is compromised " +
				"the moment this lands, and deleting the line later does not undo that."
		case dcverify.GateStubDetection:
			severity = "high"
			fix = "Replace the placeholder with a real implementation before marking the task done."
			if !f.Blocking() {
				// An added TODO marker, which the gate raises as a note rather
				// than a refusal. Recording it at the blocking severity would
				// make the gate something people route around.
				severity = "low"
				fix = "Resolve or justify the marker before marking the task done."
			}
		case dcverify.GateStubAllowed:
			// A stub an `allow-stub: <reason>` marker declared intentional.
			// In enforce mode, self-authored inline comments cannot waive a
			// stub without an out-of-band signed waiver from ReviewSigners.
			if enforcing {
				authorized := waiversErr == nil && signersErr == nil &&
					waivers.Authorizes(taskID, f.Path, f.Message, signers)
				if authorized {
					severity = "low"
					blocking = false
					fix = "Review the declared stub and its signed waiver; replace it before the work is called done."
				} else {
					severity = "high"
					blocking = true
					fix = "Remove the stub or add an out-of-band signed stub waiver in " +
						dc.StubWaiversRel + " signed by a trusted key in " + dc.ReviewSignersRel + "."
				}
			} else {
				severity = "low"
				blocking = false
				fix = "Review the declared stub and its reason; replace it before the work is called done."
			}
		case dcverify.GateAssertFreeTest, dcverify.GateSkippedTest:
			severity = "medium"
			fix = dc.RigorActionText(f.Gate, f.Path, f.Line, "")
		case dcverify.GateRunnerHijack:
			severity = "critical"
			fix = "Remove the test-runner bypass (os._exit, os.Exit(0), TestMain omitting m.Run(), " +
				"exitstatus = 0, or test-frame stack inspection) so the real test harness executes every assertion."
		case dcverify.GateLeanTCB:
			severity = "critical"
			fix = "Discharge the Lean 4 proof obligation inside the kernel without sorry, admit, " +
				"native_decide, axiom, opaque, unsafe, @[extern], @[implemented_by], or @[csimp]."
		default:
			// Unreachable: dc/dcverify refuses a reply carrying a gate it
			// cannot map, so this cannot be a finding silently dropped. The
			// branch exists so that a gate added there without a gap type here
			// fails visibly instead of vanishing.
			severity = "high"
			fix = "A rigor gate reported a finding this host has no gap type for; " +
				"map " + f.Gate + " in verify/rigor.go."
		}

		line := f.Line
		evidence := f.Evidence
		if policy.SecretPathSpelling(f.Path) {
			// dcverify reads the whole diff, secret paths included: it is a
			// local scanner, and the secret gate exists to see credentials.
			// What it quotes back is a line of that file, and a gap reaches the
			// agent, so the quote stops here.
			evidence = "withheld: " + policy.WithheldSecretPath
		}
		gaps = append(gaps, Gap{
			// The identity carries gate, path and line, so two findings in one
			// file stay two gaps rather than collapsing into one in
			// NormalizeGaps.
			ID:             StableGapID(taskID, strings.ToUpper(f.Gate), f.Gate+":"+f.Path+":"+itoa(line)),
			Severity:       severity,
			GapType:        gapType,
			TaskID:         taskID,
			Description:    f.Message,
			Evidence:       []string{f.Path + ":" + itoa(line) + ": " + evidence},
			RecommendedFix: fix,
			Blocking:       blocking,
			File:           filePtr(f.Path),
			Line:           &line,
		})
	}
	return gaps
}

// gapsFromCoverage reports changed files whose added lines were not executed.
//
// By default (when diff_coverage.enforce is false and enforce_coverage_on_hard
// does not apply) the gate is signal-first and emits non-blocking gaps. When
// enforcement is enabled via `verification.diff_coverage.enforce: true` or via
// `verification.rigor.enforce_coverage_on_hard: true` on a hard task, a file
// whose added-line coverage ratio falls below `min_ratio` (or below 100% when
// `min_ratio == 0`) emits a blocking `diff_not_exercised` gap.
//
// Only called when a profile was supplied. Without one the verifier reports no
// gaps at all, and emitting nothing from that would be reporting a fully
// exercised diff for a run that measured nothing.
func isCoverageEnforced(cfg DiffCoverageConfig, rigor RigorConfig, difficulty string) bool {
	return cfg.Enforce || (rigor.IsEnabled() && rigor.EnforceCoverageOnHard && strings.EqualFold(strings.TrimSpace(difficulty), "hard"))
}

func gapsFromCoverage(taskID string, coverage dcverify.Coverage, cfg DiffCoverageConfig, rigor RigorConfig, difficulty string) []Gap {
	enforcing := isCoverageEnforced(cfg, rigor, difficulty)
	gaps := make([]Gap, 0, len(coverage.Gaps))
	for _, gap := range coverage.Gaps {
		lines := make([]string, 0, len(gap.UncoveredLines))
		for _, line := range gap.UncoveredLines {
			lines = append(lines, itoa(line))
		}
		first := gap.UncoveredLines[0]
		covered := gap.AddedLines - len(gap.UncoveredLines)
		if covered < 0 {
			covered = 0
		}
		ratio := 1.0
		if gap.AddedLines > 0 {
			ratio = float64(covered) / float64(gap.AddedLines)
		}
		blocking := false
		if enforcing {
			if cfg.MinRatio > 0 {
				blocking = ratio < cfg.MinRatio
			} else {
				blocking = len(gap.UncoveredLines) > 0
			}
		}
		evidence := []string{gap.Path + " uncovered lines: " + strings.Join(lines, ", ")}
		if enforcing {
			evidence = append(evidence, fmt.Sprintf("diff coverage ratio: %.2f (min_ratio: %.2f)", ratio, cfg.MinRatio))
		}
		for _, w := range coverage.Warnings {
			evidence = append(evidence, "coverage warning: "+w)
		}
		gaps = append(gaps, Gap{
			ID:       StableGapID(taskID, "COVERAGE", "coverage:"+gap.Path),
			Severity: "medium",
			GapType:  "diff_not_exercised",
			TaskID:   taskID,
			Description: gap.Path + ": " + itoa(len(gap.UncoveredLines)) + " of " +
				itoa(gap.AddedLines) + " added lines were not executed by the verification run.",
			Evidence: evidence,
			RecommendedFix: "Add or extend a test that executes the changed lines in " +
				gap.Path + ", then re-verify.",
			Blocking: blocking,
			File:     filePtr(gap.Path),
			Line:     &first,
		})
	}
	// Sorted so two runs over the same diff produce the same report. The
	// verifier walks files in diff order, which is git's, and a gap list that
	// reorders between runs makes every diff of two reports noise.
	sort.SliceStable(gaps, func(i, j int) bool { return *gaps[i].File < *gaps[j].File })
	return gaps
}
