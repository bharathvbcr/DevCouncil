package prgateapp

import (
	"context"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

// gateProgressPlan is what the pr-gate check says will happen. Publishing is
// left out: the check is replaced by its result at that moment.
var gateProgressPlan = []prgate.ProgressStage{
	prgate.StagePrepare, prgate.StageDuplicates, prgate.StageRigor, prgate.StageMap, prgate.StageEvaluate,
}

func workingProgress(headSHA string, plan ...prgate.ProgressStage) prgate.ProgressState {
	return prgate.ProgressState{
		HeadSHA: headSHA,
		Kind:    prgate.ProgressWorking,
		Style:   prgate.ProgressAnimated,
		Plan:    plan,
		Current: plan[0],
	}
}

// progressSummary renders state for a check summary, or returns fallback if it
// cannot: a check with plain text is better than no check.
func progressSummary(state prgate.ProgressState, fallback string) string {
	body, err := prgate.RenderProgressBody(state)
	if err != nil {
		return fallback
	}
	return body
}

func buildInProgressPRGateCheckRun(state prgate.ProgressState) CheckRunRequest {
	return CheckRunRequest{
		Name:    CheckRunName,
		HeadSHA: state.HeadSHA,
		Status:  "in_progress",
		Output: CheckRunOutput{
			Title:   "DevCouncil PR Gate: running verification",
			Summary: progressSummary(state, "Static verification (secret scan, anti-stub rigor, DevMap blast qualification) is in progress."),
		},
	}
}

// startGateProgress keeps the in_progress pr-gate check showing the stage the
// run is at. The check must already exist with state in it, so that the
// reporter's first write has nothing to say. The caller must Close the reporter
// before completing the check. It returns nil, a working no-op, with no check.
func (s *Server) startGateProgress(token string, job prGateJob, checkRunID int64, state prgate.ProgressState) *prgate.ProgressReporter {
	if checkRunID <= 0 {
		return nil
	}
	shown := buildInProgressPRGateCheckRun(state).Output.Summary
	sink := func(ctx context.Context, state prgate.ProgressState) error {
		req := buildInProgressPRGateCheckRun(state)
		if req.Output.Summary == shown {
			return nil
		}
		if _, err := s.cfg.GitHub.UpdateCheckRun(ctx, token, job.owner, job.repoName, checkRunID, req); err != nil {
			return err
		}
		shown = req.Output.Summary
		return nil
	}
	// Under the server's context, not the job's: ending the job must not cut a
	// write short, because GitHub may still apply it after the final one.
	return prgate.NewProgressReporter(s.baseCtx, state, sink, prgate.ReporterOptions{
		MinInterval: s.progressInterval,
		OnError: func(err error) {
			s.logger().Warn("progress update failed", "check", CheckRunName, "owner", job.owner, "repo", job.repoName, "error", err)
		},
	})
}
