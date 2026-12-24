package main

import (
	jsonv2 "encoding/json/v2"
	"flag"
	"fmt"
	"io"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
)

// scopeCmd answers one question for a run that may leave the full suite out (a
// pull request, a push to an ordinary branch): can the selected phase stand in
// for it? selected-tests.yml runs the full suite unless this exits 0.
//
// Exit 0 only when the plan loads (the same strict read `run` uses) and names
// a selection that is neither everything nor empty, has no deferred full-suite
// commands, every command of which has an argv, and any blast incompleteness is
// fully explained by benign owners_unavailable or outside_every_symbol entries.
// Exit 1, the full suite runs, for everything else: a missing, unreadable or
// foreign plan; "everything", on which the selected phase skips and runs
// nothing; deferred full-suite commands dropped from the fast phase alongside
// another subset; an empty selection, which would pass having run nothing; a
// selected command with no argv; a plan with no blast summary; and any blast
// with cap limits (impact_incomplete, affected_tests_incomplete),
// partial_coverage, attribution integrity failures, mismatched
// change_unattributed state, unknown unavailable/unattributed kinds, or
// unexplained complete=false. Exit 2 is a usage error, which the workflow also
// reads as "run the full suite". So no answer this command cannot give with
// confidence lets the full suite be skipped.
func scopeCmd(args []string, stdout io.Writer) (int, error) {
	fs := flag.NewFlagSet("scope", flag.ContinueOnError)
	planPath := fs.String("plan", "plan.json", "the plan to judge")
	if err := fs.Parse(args); err != nil {
		return 2, nil
	}
	if fs.NArg() != 0 {
		return 2, fmt.Errorf("scope takes no arguments, got %q", fs.Args())
	}
	full := func(why string) (int, error) {
		fmt.Fprintln(stdout, annotate("notice", "the full suite runs: "+why))
		return 1, nil
	}
	plan, _, err := loadPlan(*planPath)
	switch {
	case err != nil:
		return full("the plan is unusable (" + err.Error() + ")")
	case plan.Everything:
		return full("the selection is everything")
	case len(plan.DeferredFull) > 0:
		return full("the selection deferred full suite(s) (" + strings.Join(plan.DeferredFull, ", ") + ") to the full phase")
	case len(plan.Selected) == 0:
		return full("the selection is empty, and a phase that runs nothing proves nothing")
	case plan.Blast == nil:
		return full("the plan has no blast summary")
	}
	unavailable := make([]devmap.BlastUnavailable, 0, len(plan.Blast.Unavailable))
	for _, raw := range plan.Blast.Unavailable {
		var u struct {
			Kind string `json:"kind"`
		}
		if err := jsonv2.Unmarshal(raw, &u); err != nil {
			return full("a blast limit could not be read (" + err.Error() + ")")
		}
		if u.Kind == "" {
			return full("a blast limit could not be read (missing kind)")
		}
		reason, found := devmap.DecodeBlastDetail(raw)
		unavailable = append(unavailable, devmap.BlastUnavailable{Kind: u.Kind, Found: found, Reason: reason, Raw: raw})
	}
	unattributed := make([]devmap.BlastUnattributed, 0, len(plan.Blast.Unattributed))
	for _, u := range plan.Blast.Unattributed {
		if u.Path == "" {
			return full("an unattributed blast entry is missing its path")
		}
		unattributed = append(unattributed, devmap.BlastUnattributed{
			Path:          u.Path,
			Reason:        u.Reason,
			Status:        u.Status,
			NonSymbolKind: u.NonSymbolKind,
		})
	}
	cls := devmap.ClassifyBlastCompleteness(plan.Blast.Complete, unavailable, unattributed, plan.Blast.SeedsTotal > 0)
	if cls.UnattributedMismatch {
		return full("the blast's change_unattributed and unattributed entries disagree")
	}
	for _, sig := range cls.Signals {
		switch sig.Class {
		case devmap.BlastSignalOwnersUnavailable, devmap.BlastSignalOutsideEverySymbol:
			// Benign: ownership is unused for selection and outside_every_symbol
			// is widened to its owning crate/package.
		case devmap.BlastSignalCapLimit:
			limit := sig.RawKind
			if why := devmap.BlastReasonText(sig.Reason); why != "" {
				limit += ": " + why
			}
			return full("the blast stopped at its cap (" + limit + "), so the selection is a lower bound")
		default:
			return full(describeScopeBlastRejection(sig))
		}
	}
	for _, s := range plan.Selected {
		if len(s.Argv) == 0 {
			return full("a selected command (" + s.Display + ") has no argv")
		}
	}
	fmt.Fprintln(stdout, annotate("notice", fmt.Sprintf("the selection (%d command(s)) stands in for the full suite on this run; main, train/**, the nightly schedule and manual dispatch run the full suite", len(plan.Selected))))
	return 0, nil
}

func describeScopeBlastRejection(sig devmap.BlastSignal) string {
	switch sig.Kind {
	case devmap.BlastSignalKindPartialCoverage:
		return "the blast had partial_coverage, so the selection is a lower bound"
	case devmap.BlastSignalKindIncompleteUnexplained:
		return "the blast reported complete=false without an explained cause"
	case devmap.BlastSignalKindUnknownUnavailable:
		return "the blast reported an unrecognized limit (" + sig.RawKind + ")"
	case devmap.BlastSignalKindUnknownUnattributed:
		return "the blast reported an unrecognized unattributed reason (" + sig.RawKind + ") for " + sig.Path
	default:
		if sig.Path != "" {
			return "the blast has an unattributed integrity failure (" + sig.RawKind + ") for " + sig.Path
		}
		return "the blast is incomplete (" + string(sig.Kind) + ")"
	}
}
