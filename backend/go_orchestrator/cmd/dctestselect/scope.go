package main

import (
	jsonv2 "encoding/json/v2"
	"flag"
	"fmt"
	"io"
	"strings"
)

// scopeCmd answers one question for a run that may leave the full suite out (a
// pull request, a push to an ordinary branch): can the selected phase stand in
// for it? selected-tests.yml runs the full suite unless this exits 0.
//
// Exit 0 only when the plan loads (the same strict read `run` uses) and names
// a selection that is neither everything nor empty, has no deferred full-suite
// commands, every command of which has an argv, from a blast that did not stop
// at its cap. Exit 1, the full suite runs, for everything else: a missing,
// unreadable or foreign plan; "everything", on which the selected phase skips
// and runs nothing; deferred full-suite commands dropped from the fast phase
// alongside another subset; an empty selection, which would pass having run
// nothing; a selected command with no argv; a plan with no blast summary; and a
// blast that reports impact_incomplete or affected_tests_incomplete. BuildPlan
// keeps such a selection on purpose, as a lower bound the full suite gates;
// with no full suite after it, a lower bound is a selection the tool could not
// make. Exit 2 is a usage error, which the workflow also reads as "run the full
// suite". So no answer this command cannot give with confidence lets the full
// suite be skipped.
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
	for _, raw := range plan.Blast.Unavailable {
		var u struct {
			Kind    string   `json:"kind"`
			Reasons []string `json:"reasons"`
		}
		if err := jsonv2.Unmarshal(raw, &u); err != nil {
			return full("a blast limit could not be read (" + err.Error() + ")")
		}
		switch u.Kind {
		case "impact_incomplete", "affected_tests_incomplete":
			if len(u.Reasons) > 0 {
				return full(fmt.Sprintf("the blast walk was incomplete (%s: %s), so the selection is a lower bound", u.Kind, strings.Join(u.Reasons, ", ")))
			}
			return full("the blast stopped at its cap (" + u.Kind + "), so the selection is a lower bound")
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
