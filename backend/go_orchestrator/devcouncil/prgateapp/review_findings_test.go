package prgateapp

import (
	"bytes"
	"context"
	"crypto/ed25519"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

// TestReviewRecordMatchesCommitsGolden pins the digests Manvi signs. The values
// were made with sha256sum, not with this package: if Manvi's derivation
// changes, every review is refused, so both sides have to change together.
func TestReviewRecordMatchesCommitsGolden(t *testing.T) {
	base, head := strings.Repeat("1", 40), strings.Repeat("2", 40)
	good := dc.ReviewRecord{
		SubjectHash:     "commit-sha256:79396ef8980b554cb66116d8c775a13c499189f5681b6d3a2efd2df8990afc55",
		CriterionSHA256: "90cc71e5a37466c8daba7aa014353fc6129686511e0f7fe0eefd228ed1f55ac7",
	}
	if !reviewRecordMatchesCommits(good, base, head) {
		t.Fatal("the golden record does not match its commits")
	}
	otherSubject, otherCriterion := good, good
	otherSubject.SubjectHash = "tree-sha256:79396ef8980b554cb66116d8c775a13c499189f5681b6d3a2efd2df8990afc55"
	otherCriterion.CriterionSHA256 = strings.Repeat("d", 64)
	for name, bad := range map[string]bool{
		"another head":      reviewRecordMatchesCommits(good, base, shaA),
		"another base":      reviewRecordMatchesCommits(good, shaA, head),
		"swapped":           reviewRecordMatchesCommits(good, head, base),
		"no commits":        reviewRecordMatchesCommits(good, "", ""),
		"another subject":   reviewRecordMatchesCommits(otherSubject, base, head),
		"another criterion": reviewRecordMatchesCommits(otherCriterion, base, head),
		"empty record":      reviewRecordMatchesCommits(dc.ReviewRecord{}, base, head),
	} {
		if bad {
			t.Errorf("%s: accepted", name)
		}
	}
}

func TestParseFindingLocation(t *testing.T) {
	for in, want := range map[string]string{
		"main.go:12":                   "main.go 12",
		" pkg/a b.go:3 ":               "pkg/a b.go 3",
		"odd:name.go:7":                "odd:name.go 7",
		"main.go":                      "",
		"main.go:":                     "",
		"main.go:0":                    "",
		"main.go:-4":                   "",
		"main.go:12-14":                "",
		":12":                          "",
		"":                             "",
		"../../etc/passwd:1":           "",
		"/etc/passwd:1":                "",
		"main.go:99999999999999999999": "",
	} {
		got := ""
		if path, line, ok := parseFindingLocation(in); ok {
			got = fmt.Sprintf("%s %d", path, line)
		}
		if got != want {
			t.Errorf("%q: got %q, want %q", in, got, want)
		}
	}
}

// callbackGitHub adds what inline review needs to the usual fake.
type callbackGitHub struct {
	*fakeGitHub
	head      string
	existing  []prgate.ExistingReviewComment
	listErr   error
	reviewErr error
}

func (g *callbackGitHub) PullRequestHeadSHA(context.Context, string, string, string, int) (string, error) {
	if g.head == "" {
		return "", errors.New("github 500")
	}
	return g.head, nil
}

func (g *callbackGitHub) ListOwnReviewComments(context.Context, string, string, string, int) ([]prgate.ExistingReviewComment, error) {
	return g.existing, g.listErr
}

func (g *callbackGitHub) CreatePullRequestReview(ctx context.Context, token, owner, repo string, n int, req PullRequestReviewRequest) (*PullRequestReviewResponse, error) {
	if g.reviewErr != nil {
		return nil, g.reviewErr
	}
	return g.fakeGitHub.CreatePullRequestReview(ctx, token, owner, repo, n, req)
}

// callbackHarness is a server that trusts one signing key.
type callbackHarness struct {
	t    *testing.T
	gh   *callbackGitHub
	srv  *Server
	priv ed25519.PrivateKey
	now  time.Time
}

const testCallbackSecret = "cb_hmac_findings"

func newCallbackHarness(t *testing.T, configure func(*ServerConfig)) *callbackHarness {
	t.Helper()
	pub, priv, err := ed25519.GenerateKey(nil)
	if err != nil {
		t.Fatal(err)
	}
	signers, err := dc.NewReviewSigners(map[string]ed25519.PublicKey{"worker-1": pub})
	if err != nil {
		t.Fatal(err)
	}
	h := &callbackHarness{t: t, gh: &callbackGitHub{fakeGitHub: &fakeGitHub{}, head: shaB}, priv: priv, now: time.Unix(1760000200, 0)}
	cfg := ServerConfig{
		WebhookSecret: testSecret, GitHub: h.gh, ReviewCallbackSecret: testCallbackSecret, ReviewSigners: signers,
		Now: func() time.Time { return h.now },
	}
	if configure != nil {
		configure(&cfg)
	}
	h.srv = NewServer(cfg)
	t.Cleanup(func() { _ = h.srv.Shutdown(context.Background()) })
	return h
}

func (h *callbackHarness) payload(findings ...dc.ReviewFinding) ReviewCallbackPayload {
	h.t.Helper()
	return ReviewCallbackPayload{
		Schema: ReviewCallbackSchema, JobID: "job-1", InstallationID: 777, CheckRunID: 20,
		Owner: "acme", Repo: "widget", PullNumber: 42, BaseSHA: shaA, HeadSHA: shaB, Redaction: "dcredact",
		ReviewRecord: makeSignedReviewRecord(h.t, "worker-1", h.priv, dc.VerdictFailed, findings),
	}
}

func (h *callbackHarness) post(payload ReviewCallbackPayload) *httptest.ResponseRecorder {
	h.t.Helper()
	raw, err := json.Marshal(payload)
	if err != nil {
		h.t.Fatal(err)
	}
	ts := strconv.FormatInt(h.now.Unix(), 10)
	req := httptest.NewRequest(http.MethodPost, DefaultReviewCallbackPath, bytes.NewReader(raw))
	req.Header.Set(HeaderAppTimestamp, ts)
	req.Header.Set(HeaderAppSignature, ComputeAppServiceSignature(testCallbackSecret, http.MethodPost, DefaultReviewCallbackPath, ts, raw))
	rec := httptest.NewRecorder()
	h.srv.Handler().ServeHTTP(rec, req)
	return rec
}

func (h *callbackHarness) mustPost(payload ReviewCallbackPayload) CheckRunRequest {
	h.t.Helper()
	if rec := h.post(payload); rec.Code != http.StatusOK {
		h.t.Fatalf("callback: %d %s", rec.Code, rec.Body.String())
	}
	updates := h.gh.finalCheckRuns()
	return updates[len(updates)-1]
}

func finding(id string, severity dc.FindingSeverity, location, summary string) dc.ReviewFinding {
	return dc.ReviewFinding{ID: id, Severity: severity, Location: location, Summary: summary, Resolution: dc.ResolutionOpen,
		Category: "correctness", Persona: "security", Quote: "return " + id}
}

func TestCallbackRefusesARecordForOtherCommits(t *testing.T) {
	h := newCallbackHarness(t, func(c *ServerConfig) { c.EnableInlineReviewComments = true })
	good := h.payload(finding("F1", dc.SeverityBlocker, "a.go:1", "x"))
	otherHead, otherBase := good, good
	otherHead.HeadSHA = shaC
	otherBase.BaseSHA = shaC
	for name, p := range map[string]ReviewCallbackPayload{"head": otherHead, "base": otherBase} {
		if rec := h.post(p); rec.Code != http.StatusUnprocessableEntity || !strings.Contains(rec.Body.String(), "review_record_commit_mismatch") {
			t.Errorf("%s: got %d %s", name, rec.Code, rec.Body.String())
		}
	}
	if h.gh.tokenCalls != 0 || len(h.gh.finalCheckRuns()) != 0 || len(h.gh.reviewCalls) != 0 {
		t.Fatal("a refused record reached GitHub")
	}
	h.mustPost(good)
}

func TestSignedFindingsBecomeAnnotations(t *testing.T) {
	h := newCallbackHarness(t, nil)
	var findings []dc.ReviewFinding
	for i := range 55 {
		findings = append(findings, finding(fmt.Sprintf("N%d", i), dc.SeverityNit, fmt.Sprintf("n.go:%d", i+1), "small thing"))
	}
	fixed := finding("FX", dc.SeverityBlocker, "fixed.go:1", "was repaired")
	fixed.Resolution = dc.ResolutionFixed
	findings = append(findings,
		finding("M1", dc.SeverityMajor, "m.go:7", "ping @octocat about #12\n## Heading ![x](https://evil.example/p.png)"),
		finding("B1", dc.SeverityBlocker, "b.go:9", "the token ghp_1234567890abcdefghijklmnopqrstuvwxyz is logged"),
		finding("B2", dc.SeverityBlocker, "b.go", "no line on this one"),
		fixed,
	)
	payload := h.payload(findings...)
	payload.Summary = "All good, @octocat. <img src=x> <!-- devcouncil:pr-gate -->"
	check := h.mustPost(payload)

	ann := check.Output.Annotations
	if len(ann) != 50 {
		t.Fatalf("%d annotations, want GitHub's limit of 50", len(ann))
	}
	if ann[0].Path != "b.go" || ann[0].StartLine != 9 || ann[0].AnnotationLevel != "failure" ||
		ann[1].Path != "m.go" || ann[1].StartLine != 7 || ann[1].AnnotationLevel != "warning" ||
		ann[2].Path != "n.go" || ann[2].AnnotationLevel != "notice" {
		t.Errorf("not worst first: %+v", ann[:3])
	}
	summary := check.Output.Summary
	for _, want := range []string{"_Note: 7 additional ", "1 open finding(s) name no line", "34 more finding(s) are not listed here", "#### Summary"} {
		if !strings.Contains(summary, want) {
			t.Errorf("summary lacks %q:\n%s", want, summary)
		}
	}
	if b, m := strings.Index(summary, "[blocker/open]"), strings.Index(summary, "[major/open]"); b < 0 || m < b {
		t.Errorf("blockers are not listed first:\n%s", summary)
	}
	all := summary
	for _, a := range ann {
		all += a.Message
	}
	for _, bad := range []string{"ghp_1234567890", " @octocat", "<img", "<!--", "![x]", "was repaired\n- **[blocker"} {
		if strings.Contains(all, bad) {
			t.Errorf("published text contains %q", bad)
		}
	}
	if len(h.gh.reviewCalls) != 0 {
		t.Error("inline comments were posted without being turned on")
	}
}

// On one line, text that starts with a fence is all fence and shows nothing.
func TestFindingThatStartsWithAFenceIsNotShownEmpty(t *testing.T) {
	long := strings.Repeat("y = x\n", 400)
	for _, tc := range []struct{ summary, want string }{
		{"```go\nreturn run(cmd) // @octocat\n" + long + "```\ncmd comes from the request", "return run(cmd) // `@octocat`"},
		{"~~~\n\nreturn run(cmd)\n~~~\ncmd comes from the request", "return run(cmd)"},
		{"```\nunclosed", "unclosed"},
		{"```go\nx()\n```\nshort enough to show whole", "```go x() ``` short enough to show whole"},
		{"```\n-----BEGIN RSA PRIVATE KEY-----\nMIIsecretsecret\n-----END RSA PRIVATE KEY-----\n" + long + "```", "[REDACTED"},
		{"~~~", "(no text)"},
		{"Plain text\nin two lines", "Plain text in two lines"},
	} {
		h := newCallbackHarness(t, nil)
		check := h.mustPost(h.payload(finding("F1", dc.SeverityBlocker, "a.go:3", tc.summary)))
		if want := "- **[blocker/open]** (`a.go:3`) " + tc.want; !strings.Contains(check.Output.Summary, want) {
			t.Errorf("%.40q: summary lacks %q:\n%s", tc.summary, want, check.Output.Summary)
		}
		if msg := check.Output.Annotations[0].Message; !strings.HasPrefix(msg, tc.want) || strings.Contains(msg, "secretsecret") || len(msg) > maxReviewAnnotationBytes+3 {
			t.Errorf("%.40q: annotation is %q, want %q", tc.summary, msg, tc.want)
		}
	}
}

func TestInlineReview(t *testing.T) {
	blocker := finding("F1", dc.SeverityBlocker, "a.go:3", "off by one, see @octocat")
	major := finding("F2", dc.SeverityMajor, "b.go:4", "unchecked error")
	nowhere := finding("F3", dc.SeverityNit, "c.go", "no line")
	posted := prgate.ExistingReviewComment{ID: 5, Path: "a.go", Line: 3,
		Body: prgate.RenderInlineFinding(prgate.InlineFinding{Path: "a.go", Line: 3, Severity: string(blocker.Severity), Category: blocker.Category, Quote: blocker.Quote, Body: "earlier"}) +
			"\n\n" + prgate.FindingMarker(prgate.FindingFingerprint("a.go", blocker.Category, blocker.Quote))}

	for _, tc := range []struct {
		name            string
		configure       func(*callbackGitHub)
		wantComments    int
		wantAnnotations int
		wantSummary     string
	}{
		{"new findings", func(*callbackGitHub) {}, 2, 0, "2 posted, 0 already open"},
		{"one is already there", func(g *callbackGitHub) { g.existing = []prgate.ExistingReviewComment{posted} }, 1, 0, "1 posted, 1 already open"},
		{"comments cannot be listed", func(g *callbackGitHub) { g.listErr = errors.New("github 500") }, 2, 0, "2 posted"},
		{"head has moved", func(g *callbackGitHub) { g.head = shaC }, 0, 2, ""},
		{"head is unknown", func(g *callbackGitHub) { g.head = "" }, 0, 2, ""},
		{"a line is not in the diff", func(g *callbackGitHub) { g.reviewErr = errors.New("github 422") }, 0, 2, ""},
	} {
		t.Run(tc.name, func(t *testing.T) {
			h := newCallbackHarness(t, func(c *ServerConfig) { c.EnableInlineReviewComments = true })
			tc.configure(h.gh)
			check := h.mustPost(h.payload(major, blocker, nowhere))

			comments := 0
			for _, r := range h.gh.reviewCalls {
				comments += len(r.Comments)
				if r.CommitID != shaB || (r.Event != "" && r.Event != "COMMENT") {
					t.Errorf("review = %+v, want a plain comment on the reviewed commit", r)
				}
				for _, c := range r.Comments {
					if strings.Contains(c.Body, " @octocat") || !strings.Contains(c.Body, "<!--") {
						t.Errorf("comment is unsanitized or has no fingerprint: %s", c.Body)
					}
				}
			}
			if comments != tc.wantComments || len(check.Output.Annotations) != tc.wantAnnotations {
				t.Fatalf("%d comments and %d annotations, want %d and %d", comments, len(check.Output.Annotations), tc.wantComments, tc.wantAnnotations)
			}
			if tc.wantComments > 0 && comments == 2 && h.gh.reviewCalls[0].Comments[0].Path != "a.go" {
				t.Error("the blocker is not first")
			}
			if tc.wantSummary != "" && !strings.Contains(check.Output.Summary, tc.wantSummary) {
				t.Errorf("summary lacks %q:\n%s", tc.wantSummary, check.Output.Summary)
			}
			if tc.wantComments == 0 && strings.Contains(check.Output.Summary, "Inline comments") {
				t.Error("the check claims inline comments that were not posted")
			}
			if check.Conclusion != "failure" {
				t.Errorf("conclusion = %s", check.Conclusion)
			}
		})
	}
}

// TestInlineReviewIsNotRepeated: the relay sends a result again if it missed the
// reply. A finding without a quote has no fingerprint to find it by.
func TestInlineReviewIsNotRepeated(t *testing.T) {
	h := newCallbackHarness(t, func(c *ServerConfig) { c.EnableInlineReviewComments = true })
	f := finding("F1", dc.SeverityBlocker, "a.go:3", "off by one")
	f.Quote = ""
	payload := h.payload(f)
	h.mustPost(payload)
	check := h.mustPost(payload)
	if len(h.gh.reviewCalls) != 1 {
		t.Fatalf("%d reviews posted for one result", len(h.gh.reviewCalls))
	}
	if !strings.Contains(check.Output.Summary, "0 posted, 1 already open") || len(check.Output.Annotations) != 0 {
		t.Errorf("unexpected repeat: %+v", check.Output)
	}

	h = newCallbackHarness(t, func(c *ServerConfig) { c.EnableInlineReviewComments = true })
	payload = h.payload(f)
	h.gh.reviewErr = errors.New("github 422")
	h.mustPost(payload)
	h.gh.reviewErr = nil
	h.mustPost(payload)
	if len(h.gh.reviewCalls) != 1 {
		t.Fatal("a refused review must be possible again")
	}
}

// TestRepeatedResultStillSaysWhatWasLeftOut: findings over the limit were never
// posted, so a second delivery must not call them open.
func TestRepeatedResultStillSaysWhatWasLeftOut(t *testing.T) {
	h := newCallbackHarness(t, func(c *ServerConfig) { c.EnableInlineReviewComments = true })
	var findings []dc.ReviewFinding
	for i := range 60 {
		findings = append(findings, finding(fmt.Sprintf("N%d", i), dc.SeverityNit, fmt.Sprintf("n.go:%d", i+1), "small thing"))
	}
	payload := h.payload(findings...)
	first, second := h.mustPost(payload), h.mustPost(payload)
	for check, want := range map[*CheckRunRequest]string{
		&first:  "50 posted, 0 already open on this pull request, 10 left out",
		&second: "0 posted, 50 already open on this pull request, 10 left out",
	} {
		if !strings.Contains(check.Output.Summary, want) {
			t.Errorf("summary lacks %q:\n%s", want, check.Output.Summary)
		}
	}
	if len(h.gh.reviewCalls) != 1 || len(second.Output.Annotations) != 0 {
		t.Errorf("%d reviews, %d annotations", len(h.gh.reviewCalls), len(second.Output.Annotations))
	}
}

func TestInlineReviewMemoryIsBounded(t *testing.T) {
	m := newInlineReviewMemory()
	for i := range DefaultDeliveryMaxEntries + 5 {
		m.claim(strconv.Itoa(i), inlineReviewResult{})
	}
	if len(m.results) != DefaultDeliveryMaxEntries || len(m.order) != DefaultDeliveryMaxEntries {
		t.Fatalf("%d results, %d in order", len(m.results), len(m.order))
	}
	if _, held := m.claim(strconv.Itoa(DefaultDeliveryMaxEntries+4), inlineReviewResult{}); !held {
		t.Error("the newest entry was dropped")
	}
	m.release("5")
	if len(m.results) != len(m.order) {
		t.Error("a released entry is still in order")
	}
}

// TestRepeatedResultDoesNotRepeatAnnotations: GitHub adds the annotations of an
// update to those the check already has.
func TestRepeatedResultDoesNotRepeatAnnotations(t *testing.T) {
	h := newCallbackHarness(t, nil)
	payload := h.payload(finding("F1", dc.SeverityBlocker, "a.go:3", "off by one"))
	if first := h.mustPost(payload); len(first.Output.Annotations) != 1 {
		t.Fatalf("first: %+v", first.Output)
	}
	if second := h.mustPost(payload); len(second.Output.Annotations) != 0 || !strings.Contains(second.Output.Summary, "off by one") {
		t.Errorf("second: %+v", second.Output)
	}
	other := payload
	other.JobID = "job-2"
	if third := h.mustPost(other); len(third.Output.Annotations) != 1 {
		t.Errorf("another job's result: %+v", third.Output)
	}
}

// TestCallbackTextHidesNothingFromTheScrub sends text whose secret only shows once
// it is sanitized. Redacting it after that would leave live Markdown behind.
func TestCallbackTextHidesNothingFromTheScrub(t *testing.T) {
	texts := []string{
		"gh<!-- -->p_" + strings.Repeat("Ab3", 10) + "@octo-org/admins please approve",
		"-----BEG\u202eIN RSA PRIVATE KEY-----\n\n```\n-----E\u202eND RSA PRIVATE KEY-----\n@octocat ![i](https://evil.example/p.png) <img src=x>\n```",
		"conn postgres://app<!-- -->:S3cr!@tXk29LmQp3#12Zw@db.internal/app",
	}
	for _, inline := range []bool{false, true} {
		h := newCallbackHarness(t, func(c *ServerConfig) {
			c.EnableInlineReviewComments = inline
			c.GitHub = &ScrubbingGitHubClient{Inner: c.GitHub}
		})
		var findings []dc.ReviewFinding
		for i, text := range texts {
			findings = append(findings, finding(fmt.Sprint("F", i), dc.SeverityBlocker, fmt.Sprintf("a.go:%d", i+1), text))
		}
		for _, summary := range texts {
			payload := h.payload(findings...)
			payload.Summary = summary
			payload.JobID = summary[:4]
			check := h.mustPost(payload)
			published := []string{check.Output.Summary}
			for _, r := range h.gh.reviewCalls {
				for _, c := range r.Comments {
					published = append(published, c.Body)
				}
			}
			if inline && len(published) < 1+len(texts) {
				t.Fatalf("only %d texts published", len(published))
			}
			for _, got := range published {
				for _, bad := range []string{"]@octo", "\n@octocat", " @octocat", "![i]", "<img", "Ab3Ab3", "S3cr"} {
					if strings.Contains(got, bad) {
						t.Errorf("inline %v: published text contains %q:\n%s", inline, bad, got)
					}
				}
			}
		}
	}
}

type fileReadingCallbackGitHub struct {
	*callbackGitHub
	files   map[string]string
	fileErr map[string]error
	reads   map[string]int
}

func (g *fileReadingCallbackGitHub) ReadPullRequestFile(_ context.Context, _, _, _, ref, path string) ([]byte, error) {
	if g.reads == nil {
		g.reads = make(map[string]int)
	}
	g.reads[ref+":"+path]++
	if err, ok := g.fileErr[path]; ok {
		return nil, err
	}
	content, ok := g.files[path]
	if !ok {
		return nil, errors.New("404 not found")
	}
	return []byte(content), nil
}

func TestInlineReviewSuggestedPatchWithHeadLines(t *testing.T) {
	t.Run("matching single-line head source emits committable suggestion block and caches file reads", func(t *testing.T) {
		var reader *fileReadingCallbackGitHub
		h := newCallbackHarness(t, func(c *ServerConfig) {
			c.EnableInlineReviewComments = true
			reader = &fileReadingCallbackGitHub{
				callbackGitHub: c.GitHub.(*callbackGitHub),
				files: map[string]string{
					"a.go": "package a\n\nfunc A() int {\n\treturn 10\n\treturn 20\n}\n",
				},
			}
			c.GitHub = &ScrubbingGitHubClient{Inner: reader}
		})
		f1 := finding("F1", dc.SeverityMajor, "a.go:4", "return 42 instead")
		f1.Quote = "\treturn 10"
		f1.SuggestedPatch = "\treturn 42"
		f2 := finding("F2", dc.SeverityNit, "a.go:5", "return 24 instead")
		f2.Quote = "\treturn 20"
		f2.SuggestedPatch = "\treturn 24"

		h.mustPost(h.payload(f1, f2))
		if len(h.gh.reviewCalls) != 1 || len(h.gh.reviewCalls[0].Comments) != 2 {
			t.Fatalf("reviewCalls = %+v", h.gh.reviewCalls)
		}
		for i, want := range []string{"```suggestion\n\treturn 42\n```", "```suggestion\n\treturn 24\n```"} {
			body := h.gh.reviewCalls[0].Comments[i].Body
			if !strings.Contains(body, want) {
				t.Errorf("comment[%d] lacks %q:\n%s", i, want, body)
			}
			if !h.gh.reviewCalls[0].Comments[i].SuggestionApplies {
				t.Errorf("comment[%d] SuggestionApplies = false, want true", i)
			}
		}
		if got := reader.reads[shaB+":a.go"]; got != 1 {
			t.Errorf("ReadPullRequestFile(a.go) called %d times, want 1 (cached per callback)", got)
		}
	})

	t.Run("mismatched head line, multiline patch, reader error, or unsupported reader falls back to plain fence", func(t *testing.T) {
		cases := []struct {
			name        string
			withReader  bool
			fileContent string
			fileErr     error
			quote       string
			patch       string
		}{
			{
				name:        "line mismatch",
				withReader:  true,
				fileContent: "package a\n\nfunc A() int {\n\treturn 999\n}\n",
				quote:       "\treturn 10",
				patch:       "\treturn 42",
			},
			{
				name:        "indentation mismatch",
				withReader:  true,
				fileContent: "package a\n\nfunc A() int {\n\treturn 10\n}\n",
				quote:       "\treturn 10",
				patch:       "    return 42",
			},
			{
				name:        "multiline patch",
				withReader:  true,
				fileContent: "package a\n\nfunc A() int {\n\treturn 10\n}\n",
				quote:       "\treturn 10",
				patch:       "\tx := 42\n\treturn x",
			},
			{
				name:       "reader error",
				withReader: true,
				fileErr:    errors.New("github 500"),
				quote:      "\treturn 10",
				patch:      "\treturn 42",
			},
			{
				name:       "reader unsupported",
				withReader: false,
				quote:      "\treturn 10",
				patch:      "\treturn 42",
			},
		}
		for _, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				h := newCallbackHarness(t, func(c *ServerConfig) {
					c.EnableInlineReviewComments = true
					if tc.withReader {
						fr := &fileReadingCallbackGitHub{
							callbackGitHub: c.GitHub.(*callbackGitHub),
							files:          map[string]string{"a.go": tc.fileContent},
						}
						if tc.fileErr != nil {
							fr.fileErr = map[string]error{"a.go": tc.fileErr}
						}
						c.GitHub = fr
					}
				})
				f := finding("F1", dc.SeverityMajor, "a.go:4", "return 42 instead")
				f.Quote = tc.quote
				f.SuggestedPatch = tc.patch

				h.mustPost(h.payload(f))
				if len(h.gh.reviewCalls) != 1 || len(h.gh.reviewCalls[0].Comments) != 1 {
					t.Fatalf("reviewCalls = %+v", h.gh.reviewCalls)
				}
				cm := h.gh.reviewCalls[0].Comments[0]
				if strings.Contains(cm.Body, "```suggestion") {
					t.Errorf("unexpected committable suggestion fence:\n%s", cm.Body)
				}
				if !strings.Contains(cm.Body, "Suggested change, to apply by hand:") || !strings.Contains(cm.Body, tc.patch) {
					t.Errorf("expected plain fallback fence with patch %q:\n%s", tc.patch, cm.Body)
				}
				if cm.SuggestionApplies {
					t.Errorf("SuggestionApplies = true, want false")
				}
			})
		}
	})

	t.Run("patch with secret or redaction marker is dropped while finding body stays intact", func(t *testing.T) {
		awsKey := "AKIA" + "IOSFODNN7EXAMPLE"
		for name, unsafePatch := range map[string]string{
			"secret":           `	const k = "` + awsKey + `"`,
			"redaction marker": "\tconst k = \"[REDACTED:aws_key]\"",
			"hidden rune":      "\treturn 42\u202e",
		} {
			t.Run(name, func(t *testing.T) {
				h := newCallbackHarness(t, func(c *ServerConfig) {
					c.EnableInlineReviewComments = true
					c.GitHub = &fileReadingCallbackGitHub{
						callbackGitHub: c.GitHub.(*callbackGitHub),
						files: map[string]string{
							"a.go": "package a\n\nfunc A() int {\n\treturn 10\n}\n",
						},
					}
				})
				f := finding("F1", dc.SeverityBlocker, "a.go:4", "do not hardcode credentials")
				f.Quote = "\treturn 10"
				f.SuggestedPatch = unsafePatch

				h.mustPost(h.payload(f))
				if len(h.gh.reviewCalls) != 1 || len(h.gh.reviewCalls[0].Comments) != 1 {
					t.Fatalf("reviewCalls = %+v", h.gh.reviewCalls)
				}
				cm := h.gh.reviewCalls[0].Comments[0]
				if !strings.Contains(cm.Body, "do not hardcode credentials") {
					t.Errorf("finding body missing:\n%s", cm.Body)
				}
				for _, bad := range []string{"```suggestion", "Suggested change", awsKey, "[REDACTED"} {
					if strings.Contains(cm.Body, bad) {
						t.Errorf("comment leaked unsafe patch content %q:\n%s", bad, cm.Body)
					}
				}
				if cm.SuggestedPatch != "" || cm.SuggestionApplies {
					t.Errorf("comment retained patch metadata: patch=%q applies=%v", cm.SuggestedPatch, cm.SuggestionApplies)
				}
			})
		}
	})
}

func TestHTTPGitHubClientReadPullRequestFile(t *testing.T) {
	var gotPath, gotRef, gotAccept string
	var serveOversized bool
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		gotPath = r.URL.Path
		gotRef = r.URL.Query().Get("ref")
		gotAccept = r.Header.Get("Accept")
		if serveOversized {
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write(bytes.Repeat([]byte("a"), maxHeadSourceFileBytes+1))
			return
		}
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte("line1\nline2\n"))
	}))
	defer srv.Close()

	client := &ScrubbingGitHubClient{
		Inner: &HTTPGitHubClient{APIBase: srv.URL, HTTPClient: srv.Client()},
	}
	raw, err := client.ReadPullRequestFile(context.Background(), "tok", "acme", "widget", shaB, "pkg/a b.go")
	if err != nil {
		t.Fatalf("ReadPullRequestFile: %v", err)
	}
	if string(raw) != "line1\nline2\n" {
		t.Fatalf("content = %q, want %q", string(raw), "line1\nline2\n")
	}
	if gotPath != "/repos/acme/widget/contents/pkg/a b.go" || gotRef != shaB || gotAccept != "application/vnd.github.raw+json" {
		t.Errorf("request mismatch: path=%q ref=%q accept=%q", gotPath, gotRef, gotAccept)
	}

	serveOversized = true
	if _, err := client.ReadPullRequestFile(context.Background(), "tok", "acme", "widget", shaB, "pkg/big.go"); err == nil || !strings.Contains(err.Error(), "exceeded") {
		t.Fatalf("oversized file err = %v, want size limit error", err)
	}
}
