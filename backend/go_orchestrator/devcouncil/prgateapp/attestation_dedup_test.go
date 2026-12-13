package prgateapp

import (
	"context"
	"crypto/rand"
	"crypto/rsa"
	"crypto/x509"
	"encoding/json"
	"encoding/pem"
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
)

// TestSharedCrossRepoAttestationKATVector pins the deterministic HMAC-SHA256
// attestation signature shared byte-for-byte with Waylode's Rust verify_status.rs.
func TestSharedCrossRepoAttestationKATVector(t *testing.T) {
	att := VerifyAttestation{
		Schema:        AttestationSchemaVersion,
		RepositoryID:  "42",
		CommitSHA:     "1111111111111111111111111111111111111111",
		Outcome:       "passed",
		State:         "settled",
		CriteriaMet:   2,
		CriteriaTotal: 2,
		DegradedCount: 0,
		Criteria: []VerifyAttestationCriterion{
			{Index: 1, Status: "met"},
			{Index: 2, Status: "met"},
		},
		IssuedAt: 1700000000,
	}
	att.Signature = ComputeAttestationSignature(testAppSecret, att)
	if err := ValidateAttestationPrivacy(att); err != nil {
		t.Fatalf("ValidateAttestationPrivacy failed: %v", err)
	}
	if !VerifyAttestationSignature(testAppSecret, att) {
		t.Fatalf("VerifyAttestationSignature failed for valid signature")
	}
	if VerifyAttestationSignature("wrong-secret", att) {
		t.Fatalf("VerifyAttestationSignature accepted wrong secret")
	}
	// Pin exact digest so Rust KAT can assert identical output.
	const wantSig = "sha256=b470dc561ccc521b41f1b860bc6ac848fb0b37a987e204bfafbfe8437261885f"
	if att.Signature != wantSig {
		t.Fatalf("attestation KAT signature:\n got: %s\nwant: %s", att.Signature, wantSig)
	}
}

func TestHTTPGitHubClientIncludesPullRequestsReadAndPRInspection(t *testing.T) {
	privKey, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatalf("generate RSA key: %v", err)
	}
	pemBytes := pem.EncodeToMemory(&pem.Block{
		Type:  "RSA PRIVATE KEY",
		Bytes: x509.MarshalPKCS1PrivateKey(privKey),
	})
	parsedKey, err := ParseRSAPrivateKeyPEM(pemBytes)
	if err != nil {
		t.Fatalf("parse PEM key: %v", err)
	}

	var gotPerms map[string]string
	ghSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodPost && r.URL.Path == "/app/installations/777/access_tokens":
			var body struct {
				Permissions map[string]string `json:"permissions"`
			}
			_ = json.NewDecoder(r.Body).Decode(&body)
			gotPerms = body.Permissions
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(http.StatusCreated)
			_, _ = w.Write([]byte(`{"token":"ghs_scoped_token"}`))
		case r.Method == http.MethodGet && r.URL.Path == "/repos/acme/widget/pulls":
			if r.URL.Query().Get("base") != "main" || r.URL.Query().Get("state") != "open" {
				t.Errorf("unexpected pulls query: %s", r.URL.RawQuery)
			}
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`[{"number":42,"state":"open","base":{"ref":"main","sha":"` + testBaseSHA + `"},"head":{"ref":"feat","sha":"` + testHeadSHA + `"}}]`))
		case r.Method == http.MethodGet && r.URL.Path == "/repos/acme/widget/pulls/42/files":
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`[{"filename":"pkg/a.go","status":"modified","patch":"@@ -1,2 +1,2 @@\n-old\n+new"}]`))
		case r.Method == http.MethodGet && r.URL.Path == "/repos/acme/widget/commits/"+testHeadSHA+"/pulls":
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`[{"number":42,"state":"open","head":{"sha":"` + testHeadSHA + `"}}]`))
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer ghSrv.Close()

	client := &HTTPGitHubClient{
		AppID:      "123456",
		PrivateKey: parsedKey,
		APIBase:    ghSrv.URL,
	}
	tok, err := client.CreateInstallationToken(context.Background(), 777, "widget")
	if err != nil {
		t.Fatalf("CreateInstallationToken: %v", err)
	}
	if gotPerms["pull_requests"] != "read" || gotPerms["contents"] != "read" || gotPerms["checks"] != "write" {
		t.Fatalf("unexpected installation token permissions: %+v", gotPerms)
	}

	prs, err := client.ListOpenPullRequests(context.Background(), tok, "acme", "widget", "refs/heads/main")
	if err != nil || len(prs) != 1 || prs[0].Number != 42 {
		t.Fatalf("ListOpenPullRequests: prs=%+v err=%v", prs, err)
	}
	files, err := client.ListPullRequestFiles(context.Background(), tok, "acme", "widget", 42)
	if err != nil || len(files) != 1 || files[0].Filename != "pkg/a.go" {
		t.Fatalf("ListPullRequestFiles: files=%+v err=%v", files, err)
	}
	cprs, err := client.ListCommitPullRequests(context.Background(), tok, "acme", "widget", testHeadSHA)
	if err != nil || len(cprs) != 1 || cprs[0].Number != 42 {
		t.Fatalf("ListCommitPullRequests: cprs=%+v err=%v", cprs, err)
	}
}

func TestAttestationRelayUploadAndLookupEndToEnd(t *testing.T) {
	now := time.Unix(1700000100, 0)
	relayHandler := NewAttestationRelayHandler(testAppSecret)
	relayHandler.Now = func() time.Time { return now }
	relaySrv := httptest.NewServer(relayHandler)
	defer relaySrv.Close()

	client := &RelayAttestationClient{
		BaseURL:      relaySrv.URL,
		ServiceToken: testAppSecret,
		Now:          func() time.Time { return now },
	}

	att := VerifyAttestation{
		Schema:        AttestationSchemaVersion,
		RepositoryID:  "42",
		CommitSHA:     testHeadSHA,
		Outcome:       "passed",
		State:         "settled",
		CriteriaMet:   3,
		CriteriaTotal: 3,
		DegradedCount: 0,
		Criteria: []VerifyAttestationCriterion{
			{Index: 1, Status: "met"},
			{Index: 2, Status: "met"},
			{Index: 3, Status: "met"},
		},
		IssuedAt: now.Unix(),
	}
	att.Signature = ComputeAttestationSignature(testAppSecret, att)

	if err := client.UploadAttestation(context.Background(), att); err != nil {
		t.Fatalf("UploadAttestation failed: %v", err)
	}

	got, found, err := client.LookupAttestation(context.Background(), "42", testHeadSHA)
	if err != nil || !found || got == nil {
		t.Fatalf("LookupAttestation failed: found=%v att=%+v err=%v", found, got, err)
	}
	if !got.IsSettledPassed("42", testHeadSHA) {
		t.Fatalf("expected settled passed attestation, got %+v", got)
	}

	// Missing commit SHA returns found=false, err=nil.
	_, found, err = client.LookupAttestation(context.Background(), "42", testBaseSHA)
	if err != nil || found {
		t.Fatalf("expected not found for different SHA, got found=%v err=%v", found, err)
	}

	// Tampered signature is rejected on upload.
	badSig := att
	badSig.Signature = "sha256=" + strings.Repeat("0", 64)
	if err := client.UploadAttestation(context.Background(), badSig); err == nil {
		t.Fatalf("expected upload rejection for invalid attestation signature")
	}

	// Non-fixed-vocabulary free text is rejected by privacy validation.
	hostile := att
	hostile.Criteria = []VerifyAttestationCriterion{{Index: 1, Status: "AWS_SECRET=123"}}
	hostile.Signature = ComputeAttestationSignature(testAppSecret, hostile)
	if err := client.UploadAttestation(context.Background(), hostile); err == nil {
		t.Fatalf("expected privacy validation rejection for free text in criterion status")
	}
}

func TestPRVerifyAndPreCIDedupCheckRuns(t *testing.T) {
	now := time.Unix(1700000200, 0)
	relayHandler := NewAttestationRelayHandler(testAppSecret)
	relayHandler.Now = func() time.Time { return now }
	relaySrv := httptest.NewServer(relayHandler)
	defer relaySrv.Close()

	attClient := &RelayAttestationClient{
		BaseURL:      relaySrv.URL,
		ServiceToken: testAppSecret,
		Now:          func() time.Time { return now },
	}

	// Upload a valid settled passed attestation for testHeadSHA.
	att := VerifyAttestation{
		Schema:        AttestationSchemaVersion,
		RepositoryID:  "42",
		CommitSHA:     testHeadSHA,
		Outcome:       "passed",
		State:         "settled",
		CriteriaMet:   2,
		CriteriaTotal: 2,
		DegradedCount: 0,
		IssuedAt:      now.Unix(),
	}
	att.Signature = ComputeAttestationSignature(testAppSecret, att)
	if err := attClient.UploadAttestation(context.Background(), att); err != nil {
		t.Fatalf("upload attestation: %v", err)
	}

	// Sibling PR #99 has the exact same patch as PR #42 (patch-ID duplicate + file overlap).
	gh := &fakeGitHub{
		openPRs: []PullRequestSummary{
			{Number: 42, Base: GitCommitRef{Ref: "main", SHA: testBaseSHA}, Head: GitCommitRef{SHA: testHeadSHA}},
			{Number: 99, Base: GitCommitRef{Ref: "main", SHA: testBaseSHA}, Head: GitCommitRef{SHA: "3333333333333333333333333333333333333333"}},
		},
		prFiles: map[int][]PullRequestFile{
			42: {{Filename: "pkg/bridge.go", Patch: "@@ -1,3 +1,4 @@\n+func Bridge() {}\n"}},
			99: {{Filename: "pkg/bridge.go", Patch: "@@ -10,3 +10,4 @@\n+func Bridge() {}\n"}},
		},
	}
	runner := &fakeRunner{report: passingReport()}
	srv := NewServer(ServerConfig{
		WebhookSecret:     testSecret,
		GitHub:            gh,
		Attestations:      attClient,
		AttestationSecret: testAppSecret,
		Runner:            runner,
	})
	defer srv.Shutdown(context.Background())

	body := makePRPayload(t, false, "public")
	sig := ComputeWebhookSignature(testSecret, body)
	rec := postWebhook(srv.Handler(), body, sig, "deliv-pr-dedup-verify", "pull_request")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d (%s)", rec.Code, rec.Body.String())
	}
	waitIdle(t, srv)

	dedup, ok := gh.createdCheckRunByName(DedupCheckRunName)
	if !ok {
		t.Fatalf("expected %s Check Run to be posted", DedupCheckRunName)
	}
	if dedup.Conclusion != "failure" {
		t.Fatalf("expected %s conclusion failure on duplicate+overlap, got %q", DedupCheckRunName, dedup.Conclusion)
	}
	if !strings.Contains(dedup.Output.Summary, "PR #42 duplicates open PR #99") || !strings.Contains(dedup.Output.Summary, "pkg/bridge.go") {
		t.Fatalf("unexpected dedup summary: %s", dedup.Output.Summary)
	}

	verify, ok := gh.createdCheckRunByName(VerifyCheckRunName)
	if !ok {
		t.Fatalf("expected %s Check Run to be posted", VerifyCheckRunName)
	}
	if verify.Conclusion != "success" {
		t.Fatalf("expected %s conclusion success for settled passed attestation, got %q (%s)", VerifyCheckRunName, verify.Conclusion, verify.Output.Summary)
	}
}

func TestVerifyFailsClosedOnMissingDegradedOrMismatchedAttestation(t *testing.T) {
	const shaA = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
	const shaB = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"

	cases := []struct {
		name          string
		att           *VerifyAttestation
		found         bool
		lookupErr     error
		wantInSummary string
	}{
		{
			name:          "external_pr_missing_attestation",
			found:         false,
			wantInSummary: "Pull requests opened outside Waylode",
		},
		{
			name: "degraded_attestation",
			att: &VerifyAttestation{
				Schema:        AttestationSchemaVersion,
				RepositoryID:  "42",
				CommitSHA:     testHeadSHA,
				Outcome:       "passed",
				State:         "settled",
				CriteriaMet:   2,
				CriteriaTotal: 2,
				DegradedCount: 1,
				IssuedAt:      1700000000,
			},
			found:         true,
			wantInSummary: "degraded=1",
		},
		{
			name: "mismatched_sha_attestation",
			att: &VerifyAttestation{
				Schema:        AttestationSchemaVersion,
				RepositoryID:  "42",
				CommitSHA:     shaA,
				Outcome:       "passed",
				State:         "settled",
				CriteriaMet:   2,
				CriteriaTotal: 2,
				DegradedCount: 0,
				IssuedAt:      1700000000,
			},
			found:         true,
			wantInSummary: "commit SHA mismatch",
		},
		{
			name:          "relay_error",
			lookupErr:     errors.New("relay timeout"),
			wantInSummary: "relay lookup failed",
		},
		{
			name: "invalid_signature",
			att: &VerifyAttestation{
				Schema:        AttestationSchemaVersion,
				RepositoryID:  "42",
				CommitSHA:     testHeadSHA,
				Outcome:       "passed",
				State:         "settled",
				CriteriaMet:   2,
				CriteriaTotal: 2,
				DegradedCount: 0,
				IssuedAt:      1700000000,
				Signature:     "sha256=" + strings.Repeat("f", 64),
			},
			found:         true,
			wantInSummary: "signature mismatch",
		},
	}

	_ = shaB
	for i, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if tc.att != nil && tc.att.Signature == "" {
				tc.att.Signature = ComputeAttestationSignature(testAppSecret, *tc.att)
			}
			stub := &stubAttestationClient{att: tc.att, found: tc.found, err: tc.lookupErr}
			gh := &fakeGitHub{}
			runner := &fakeRunner{report: passingReport()}
			srv := NewServer(ServerConfig{
				WebhookSecret:     testSecret,
				GitHub:            gh,
				Attestations:      stub,
				AttestationSecret: testAppSecret,
				Runner:            runner,
			})
			defer srv.Shutdown(context.Background())

			body := makePRPayload(t, false, "public")
			sig := ComputeWebhookSignature(testSecret, body)
			rec := postWebhook(srv.Handler(), body, sig, "deliv-verify-fail-"+string(rune('a'+i)), "pull_request")
			if rec.Code != http.StatusAccepted {
				t.Fatalf("expected 202, got %d", rec.Code)
			}
			waitIdle(t, srv)

			verify, ok := gh.createdCheckRunByName(VerifyCheckRunName)
			if !ok {
				t.Fatalf("expected %s Check Run", VerifyCheckRunName)
			}
			if verify.Conclusion != "failure" {
				t.Fatalf("expected conclusion failure (never neutral/success), got %q", verify.Conclusion)
			}
			if !strings.Contains(verify.Output.Summary, tc.wantInSummary) {
				t.Fatalf("expected summary to contain %q, got:\n%s", tc.wantInSummary, verify.Output.Summary)
			}
		})
	}
}

func TestMergeGroupChecksRequestedVerifiesAllConstituentsAndDedup(t *testing.T) {
	const (
		mgHeadSHA = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
		pr10SHA   = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
		pr11SHA   = "cccccccccccccccccccccccccccccccccccccccc"
	)

	now := time.Unix(1700000300, 0)
	relayHandler := NewAttestationRelayHandler(testAppSecret)
	relayHandler.Now = func() time.Time { return now }
	relaySrv := httptest.NewServer(relayHandler)
	defer relaySrv.Close()

	attClient := &RelayAttestationClient{
		BaseURL:      relaySrv.URL,
		ServiceToken: testAppSecret,
		Now:          func() time.Time { return now },
	}

	uploadPass := func(sha string) {
		att := VerifyAttestation{
			Schema:        AttestationSchemaVersion,
			RepositoryID:  "42",
			CommitSHA:     sha,
			Outcome:       "passed",
			State:         "settled",
			CriteriaMet:   1,
			CriteriaTotal: 1,
			DegradedCount: 0,
			IssuedAt:      now.Unix(),
		}
		att.Signature = ComputeAttestationSignature(testAppSecret, att)
		if err := attClient.UploadAttestation(context.Background(), att); err != nil {
			t.Fatalf("uploadPass(%s): %v", sha, err)
		}
	}

	// Only PR #10 has a passed attestation; PR #11 is missing.
	uploadPass(pr10SHA)

	mgEvent := MergeGroupEvent{
		Action: "checks_requested",
		MergeGroup: MergeGroupBody{
			HeadSHA: mgHeadSHA,
			HeadRef: "refs/heads/gh-readonly-queue/main/pr-10-11",
			BaseSHA: testBaseSHA,
			BaseRef: "refs/heads/main",
			HeadCommit: &MergeGroupCommit{
				ID:      mgHeadSHA,
				Message: "Merge pull request #10 and #11 into main",
			},
		},
		Repository: RepositoryBody{
			ID:         42,
			Name:       "widget",
			FullName:   "acme/widget",
			Private:    false,
			Visibility: "public",
			CloneURL:   "https://github.com/acme/widget.git",
			Owner:      AccountOwner{ID: 1001, Login: "acme", Type: "Organization"},
		},
		Installation: InstallationRef{ID: 777},
	}
	payload, err := json.Marshal(mgEvent)
	if err != nil {
		t.Fatalf("marshal merge_group: %v", err)
	}
	sig := ComputeWebhookSignature(testSecret, payload)

	gh := &fakeGitHub{
		openPRs: []PullRequestSummary{
			{Number: 10, Base: GitCommitRef{Ref: "main"}, Head: GitCommitRef{SHA: pr10SHA}},
			{Number: 11, Base: GitCommitRef{Ref: "main"}, Head: GitCommitRef{SHA: pr11SHA}},
		},
		prFiles: map[int][]PullRequestFile{
			10: {{Filename: "pkg/a.go", Patch: "@@ -1 +1 @@\n+a\n"}},
			11: {{Filename: "pkg/b.go", Patch: "@@ -1 +1 @@\n+b\n"}},
		},
	}
	runner := &fakeRunner{report: passingReport()}
	srv := NewServer(ServerConfig{
		WebhookSecret:     testSecret,
		GitHub:            gh,
		Attestations:      attClient,
		AttestationSecret: testAppSecret,
		Runner:            runner,
	})
	defer srv.Shutdown(context.Background())

	// 1. Partial attestations: PR #10 passed, PR #11 missing -> devcouncil/verify MUST fail.
	rec := postWebhook(srv.Handler(), payload, sig, "deliv-mg-partial", "merge_group")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202 for merge_group checks_requested, got %d (%s)", rec.Code, rec.Body.String())
	}
	waitIdle(t, srv)

	dedup, ok := gh.createdCheckRunByName(DedupCheckRunName)
	if !ok || dedup.Conclusion != "success" || dedup.HeadSHA != mgHeadSHA {
		t.Fatalf("expected clean dedup check run on merge_group head, got ok=%v %+v", ok, dedup)
	}
	verify, ok := gh.createdCheckRunByName(VerifyCheckRunName)
	if !ok || verify.Conclusion != "failure" || verify.HeadSHA != mgHeadSHA {
		t.Fatalf("expected failure verify check run when one constituent PR lacks attestation, got ok=%v %+v", ok, verify)
	}

	// 2. Upload PR #11's passed attestation -> now ALL constituents pass -> devcouncil/verify MUST succeed.
	uploadPass(pr11SHA)
	gh.mu.Lock()
	gh.createCalls = nil
	gh.updateCalls = nil
	gh.mu.Unlock()

	rec2 := postWebhook(srv.Handler(), payload, sig, "deliv-mg-all-pass", "merge_group")
	if rec2.Code != http.StatusAccepted {
		t.Fatalf("expected 202, got %d", rec2.Code)
	}
	waitIdle(t, srv)

	verify2, ok := gh.createdCheckRunByName(VerifyCheckRunName)
	if !ok || verify2.Conclusion != "success" {
		t.Fatalf("expected success verify check run when all constituents pass, got ok=%v %+v", ok, verify2)
	}
}

type stubAttestationClient struct {
	att   *VerifyAttestation
	found bool
	err   error
}

func (s *stubAttestationClient) LookupAttestation(_ context.Context, _, _ string) (*VerifyAttestation, bool, error) {
	return s.att, s.found, s.err
}
