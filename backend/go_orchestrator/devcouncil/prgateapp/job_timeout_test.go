package prgateapp

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

// ctxGitHub refuses calls made on a finished context, as the HTTP client does.
type ctxGitHub struct {
	*fakeGitHub
}

func (g ctxGitHub) CreateCheckRun(ctx context.Context, token, owner, repo string, req CheckRunRequest) (*CheckRunResponse, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	return g.fakeGitHub.CreateCheckRun(ctx, token, owner, repo, req)
}

func (g ctxGitHub) UpdateCheckRun(ctx context.Context, token, owner, repo string, id int64, req CheckRunRequest) (*CheckRunResponse, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	return g.fakeGitHub.UpdateCheckRun(ctx, token, owner, repo, id, req)
}

// deadlineSuiteRunner uses up the whole job timeout and then reports the way
// CLIRunner does: a suite result, no error, and a verify stage marked timeout.
type deadlineSuiteRunner struct{}

func (deadlineSuiteRunner) Run(ctx context.Context, _ RunRequest) (prgate.Report, error) {
	<-ctx.Done()
	return prgate.Report{}, ctx.Err()
}

func (deadlineSuiteRunner) RunSuite(ctx context.Context, _ RunRequest) (SuiteResult, error) {
	<-ctx.Done()
	return SuiteResult{
		PRGateErr: ctx.Err(),
		Verify: VerifyReport{
			BaseSHA:  testBaseSHA,
			HeadSHA:  testHeadSHA,
			Verdict:  VerifyVerdictDegraded,
			Degraded: []string{"timeout"},
		},
		Dedup: DedupReport{BaseSHA: testBaseSHA, HeadSHA: testHeadSHA},
	}, nil
}

const echoDCRedactEnv = "DEVCOUNCIL_TEST_ECHO_DCREDACT"

// TestMain is the stand-in writeEchoDCRedact makes, when it is started as one.
func TestMain(m *testing.M) {
	if os.Getenv(echoDCRedactEnv) != "" || filepath.Base(os.Args[0]) == "dcredact.exe" {
		os.Exit(echoDCRedact())
	}
	os.Exit(m.Run())
}

// writeEchoDCRedact writes a dcredact stand-in, this test binary started again,
// that answers the redact protocol with its input.
func writeEchoDCRedact(t *testing.T) string {
	t.Helper()
	self, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	bin := filepath.Join(t.TempDir(), testsupport.ExecutableName("dcredact"))
	var program []byte
	if runtime.GOOS == "windows" {
		// It starts no script, so the stand-in is a copy that goes by its name.
		if program, err = os.ReadFile(self); err != nil {
			t.Fatal(err)
		}
	} else {
		// A race-built binary sleeps for a second at exit unless told not to, and
		// one job scrubs enough strings for that to outlast waitIdle.
		program = fmt.Appendf(nil, "#!/bin/sh\nGORACE=\"$GORACE atexit_sleep_ms=0\" %s=1 exec '%s'\n", echoDCRedactEnv, self)
	}
	if err := os.WriteFile(bin, program, 0o700); err != nil {
		t.Fatal(err)
	}
	return bin
}

// echoDCRedact is the stand-in's program. It returns the exit code.
func echoDCRedact() int {
	var req struct {
		Text string `json:"text"`
	}
	if err := json.NewDecoder(os.Stdin).Decode(&req); err != nil {
		fmt.Fprintln(os.Stderr, err)
		return 1
	}
	schema := redact.SchemaVersion
	if err := json.NewEncoder(os.Stdout).Encode(redact.Result{
		OK: true, ID: redact.ComponentID, Component: redact.Identity, SchemaVersion: &schema,
		RedactionRan: true, Text: req.Text, InputBytes: len(req.Text), OutputBytes: len(req.Text),
	}); err != nil {
		fmt.Fprintln(os.Stderr, err)
		return 1
	}
	return 0
}

// TestJobTimeoutStillPublishesFinalCheckRuns covers a gate that consumes the
// whole job timeout: without a context of its own, the final update is sent on
// an expired one and devcouncil/pr-gate stays in_progress forever.
func TestJobTimeoutStillPublishesFinalCheckRuns(t *testing.T) {
	for _, tc := range []struct {
		name           string
		runner         Runner
		scrubber       *redact.Scrubber
		wantVerifyText string
	}{
		{
			name:           "runner returns the deadline error",
			runner:         &fakeRunner{block: make(chan struct{})},
			wantVerifyText: "failed to complete cleanly",
		},
		{
			// dcredact runs under a context too, so an expired one would replace
			// both reports with "egress scrubbing failed".
			name:           "suite returns a timeout report through dcredact",
			runner:         deadlineSuiteRunner{},
			scrubber:       &redact.Scrubber{Client: redact.New(writeEchoDCRedact(t)), RequireBinary: true},
			wantVerifyText: "`timeout`",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			gh := &fakeGitHub{}
			srv := NewServer(ServerConfig{
				WebhookSecret: testSecret,
				GitHub:        ctxGitHub{gh},
				Runner:        tc.runner,
				Scrubber:      tc.scrubber,
				JobTimeout:    300 * time.Millisecond,
			})
			defer srv.Shutdown(context.Background())

			body := makePRPayload(t, false, "public")
			sig := ComputeWebhookSignature(testSecret, body)
			if rec := postWebhook(srv.Handler(), body, sig, "delivery-timeout", "pull_request"); rec.Code != http.StatusAccepted {
				t.Fatalf("expected 202, got %d (%s)", rec.Code, rec.Body.String())
			}
			waitIdle(t, srv)

			completed := gh.allCompletedCheckRuns()
			for name, want := range map[string]string{
				CheckRunName:       "failure",
				VerifyCheckRunName: "failure",
				DedupCheckRunName:  "success",
			} {
				cr, ok := completed[name]
				if !ok {
					t.Fatalf("%s was never completed; got %+v", name, completed)
				}
				if cr.Conclusion != want {
					t.Errorf("%s concluded %q, want %q", name, cr.Conclusion, want)
				}
				if text := cr.Output.Title + cr.Output.Summary; strings.Contains(text, "crubbing failed") {
					t.Errorf("%s reports a scrubbing failure instead of its result: %s", name, text)
				}
			}
			if got := completed[VerifyCheckRunName].Output.Summary; !strings.Contains(got, tc.wantVerifyText) {
				t.Errorf("verify summary = %q, want it to contain %q", got, tc.wantVerifyText)
			}

			// The result reached GitHub, so the delivery is spent.
			if rec := postWebhook(srv.Handler(), body, sig, "delivery-timeout", "pull_request"); rec.Header().Get("X-DevCouncil-Duplicate") != "true" {
				t.Errorf("a published delivery was released for retry: %d %s", rec.Code, rec.Body.String())
			}
		})
	}
}

// TestForcedShutdownAbortsPublication pins the other side: the publish context
// is still the server's, so a Shutdown that ran out of time stops it.
func TestForcedShutdownAbortsPublication(t *testing.T) {
	gh := &fakeGitHub{}
	started := make(chan struct{})
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        ctxGitHub{gh},
		Runner:        startedRunner{started},
	})
	body := makePRPayload(t, false, "public")
	postWebhook(srv.Handler(), body, ComputeWebhookSignature(testSecret, body), "delivery-shutdown", "pull_request")
	<-started

	expired, cancel := context.WithCancel(context.Background())
	cancel()
	if err := srv.Shutdown(expired); err == nil {
		t.Fatal("Shutdown must report that it did not drain")
	}
	waitIdle(t, srv)
	if completed := gh.allCompletedCheckRuns(); len(completed) != 0 {
		t.Fatalf("published after a forced shutdown: %+v", completed)
	}
}

type startedRunner struct{ started chan struct{} }

func (r startedRunner) Run(ctx context.Context, _ RunRequest) (prgate.Report, error) {
	close(r.started)
	<-ctx.Done()
	return prgate.Report{}, ctx.Err()
}

// TestTimedOutReviewDispatchCompletesItsCheckRun covers the metered review's own
// in_progress check when the job timeout expires during the dispatch call.
func TestTimedOutReviewDispatchCompletesItsCheckRun(t *testing.T) {
	gh := &fakeGitHub{}
	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        ctxGitHub{gh},
		ReviewDispatcher: reviewDispatchFunc(func(ctx context.Context, _ ReviewDispatchRequest) error {
			<-ctx.Done()
			return ctx.Err()
		}),
	})
	defer srv.Shutdown(context.Background())

	ctx, cancel := context.WithTimeout(context.Background(), 200*time.Millisecond)
	defer cancel()
	srv.maybeDispatchManviReview(ctx, "ghs_install_tok", prGateJob{
		deliveryID: "delivery-dispatch-timeout", eventType: "pull_request",
		baseSHA: testBaseSHA, headSHA: testHeadSHA, pullNumber: 42, owner: "acme", repoName: "widget",
		installation: InstallationRef{ID: 77}, repository: RepositoryBody{FullName: "acme/widget"},
	}, &EntitlementResult{Allowed: true, Review: &ReviewEntitlement{
		Allowed:        true,
		BudgetEnvelope: BudgetEnvelope{MaxSpendNanoUSD: 1, EnvelopeToken: "gpbe_signed"},
		EgressConsent:  EgressConsent{Approved: true, Provider: EgressProviderAWSBedrock},
	}})

	if cr, ok := gh.allCompletedCheckRuns()[ManviReviewCheckRunName]; !ok || cr.Conclusion != "failure" {
		t.Fatalf("the review check must be completed as failure, got ok=%v %+v", ok, cr)
	}
}
