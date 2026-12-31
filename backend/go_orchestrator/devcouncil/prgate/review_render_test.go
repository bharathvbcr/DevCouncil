package prgate

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
)

func TestRenderInlineFinding(t *testing.T) {
	cases := []struct {
		name string
		in   InlineFinding
		want string
	}{
		{"everything", InlineFinding{
			Severity: "blocker", Persona: "security, correctness", Category: "auth", Confidence: "HIGH",
			Quote: "x := 1", Body: "**[security, correctness · blocker]** Token is logged.",
		}, "🔴 **Blocker**\n\nToken is logged.\n\n_Reviewer: security, correctness · Category: auth · Confidence: high_"},
		{"body only", InlineFinding{Body: "Check the error"}, "Check the error"},
		{"no text", InlineFinding{Severity: "major", Persona: "security", Body: " **[security · major]** "}, ""},
		{"only a hidden comment", InlineFinding{Severity: "major", Body: "<!-- x -->"}, ""},
		{"major", InlineFinding{Severity: "major", Body: "x"}, "🟠 **Major**\n\nx"},
		{"minor", InlineFinding{Severity: "minor", Body: "x"}, "🟡 **Minor**\n\nx"},
		{"nit", InlineFinding{Severity: "nit", Body: "x"}, "⚪ **Nit**\n\nx"},
		{"unknown severity", InlineFinding{Severity: "odd", Body: "x"}, "⚪ **Odd**\n\nx"},
		{"unknown confidence is dropped", InlineFinding{Confidence: "@octocat", Body: "x"}, "x"},
		{"label without a persona", InlineFinding{Severity: "nit", Body: "**[ · nit]** x"}, "⚪ **Nit**\n\nx"},
		{"label of another severity is kept", InlineFinding{Severity: "nit", Body: "**[a · major]** x"}, "⚪ **Nit**\n\n**[a · major]** x"},
		{"hostile labels", InlineFinding{Severity: "nit**@a", Persona: "<b>@octo</b>\n#1", Category: "GH-12", Body: "x"},
			"⚪ **Nit a**\n\nx\n\n_Reviewer: b octo b 1 · Category: `GH-12`_"},
		{"body is sanitized", InlineFinding{Severity: "nit", Body: "ask @octocat <!-- devcouncil:pr-gate -->\n```go\nx"},
			"⚪ **Nit**\n\nask `@octocat` \n\n```go\nx\n```"},
	}
	for _, tc := range cases {
		got := RenderInlineFinding(tc.in)
		if got != tc.want {
			t.Errorf("%s:\n got %q\nwant %q", tc.name, got, tc.want)
		}
		// So another poster may sanitize again without breaking our own format.
		if again := SanitizeReviewMarkdown(got); again != got {
			t.Errorf("%s: sanitizing the result changed it:\n%q\n%q", tc.name, got, again)
		}
	}
}

func TestRenderInlineFindingBoundsItsLength(t *testing.T) {
	// The characters that grow most when sanitized.
	for _, unit := range []string{"<", "`", "@a ", "#1,", "é", "~~~~"} {
		got := RenderInlineFinding(InlineFinding{Severity: "nit", Body: strings.Repeat(unit, 40_000)})
		if len(got) > 60_000 || !strings.Contains(got, "_(truncated)_") {
			t.Errorf("%q: %d bytes", unit, len(got))
		}
	}
}

func TestFindingFingerprint(t *testing.T) {
	fp := FindingFingerprint("a.go", "auth", "x := f()")
	if !fingerprintRE().MatchString(fp) {
		t.Fatalf("fingerprint = %q", fp)
	}
	if same := FindingFingerprint("a.go", " Auth ", "\tx  :=\n f() "); same != fp {
		t.Errorf("spacing or case changed it: %q", same)
	}
	seen := map[string]bool{fp: true}
	for _, other := range []string{
		FindingFingerprint("b.go", "auth", "x := f()"),
		FindingFingerprint("a.go", "race", "x := f()"),
		FindingFingerprint("a.go", "auth", "x := g()"),
		FindingFingerprint("a.goauth", "", "x := f()"),
	} {
		if seen[other] {
			t.Errorf("collision on %q", other)
		}
		seen[other] = true
	}
	for name, quote := range map[string]string{
		"empty":            "",
		"blank":            " \t\n",
		"already redacted": `key = "[REDACTED:aws]"`,
		"a secret":         `key = "` + "AKIA" + `IOSFODNN7EXAMPLE"`,
	} {
		if got := FindingFingerprint("a.go", "auth", quote); got != "" {
			t.Errorf("%s quote: fingerprint = %q, want none", name, got)
		}
	}
}

func TestFindingMarkers(t *testing.T) {
	const a, b = "0123456789abcdef", "fedcba9876543210"
	if got := FindingMarker(a); got != "<!-- devcouncil:finding v1 "+a+" -->" {
		t.Errorf("marker = %q", got)
	}
	for _, bad := range []string{"", "0123", strings.ToUpper(a), a + "0", "0123456789abcde>"} {
		if got := FindingMarker(bad); got != "" {
			t.Errorf("FindingMarker(%q) = %q", bad, got)
		}
	}
	for _, tc := range []struct {
		body string
		want []string
	}{
		{"text\n\n" + FindingMarker(a), []string{a}},
		{"text\r\n\r\n" + FindingMarker(a) + "\r\n", []string{a}},
		{"text\n" + FindingMarker(a) + "\n" + FindingMarker(b) + "\n", []string{a, b}},
		{FindingMarker(a) + "\ntext", nil},
		{"text " + FindingMarker(a), nil},
		{"text", nil},
		{"", nil},
	} {
		if got := ParseFindingMarkers(tc.body); !slices.Equal(got, tc.want) {
			t.Errorf("ParseFindingMarkers(%q) = %v, want %v", tc.body, got, tc.want)
		}
	}
}

func TestSelectNewFindings(t *testing.T) {
	fpA := FindingFingerprint("a.go", "auth", "a")
	fpB := FindingFingerprint("a.go", "auth", "b")
	comment := func(fp string, line int) PullRequestReviewComment {
		return PullRequestReviewComment{Path: "a.go", Line: line, Body: "x", Fingerprint: fp}
	}
	posted := func(fp string, line int) ExistingReviewComment {
		return ExistingReviewComment{Path: "a.go", Line: line, Body: "x\n\n" + FindingMarker(fp)}
	}
	cases := []struct {
		name     string
		existing []ExistingReviewComment
		in       []PullRequestReviewComment
		want     []int // lines of the comments still to post
	}{
		{"nothing posted", nil, []PullRequestReviewComment{comment(fpA, 1)}, []int{1}},
		{"already open", []ExistingReviewComment{posted(fpA, 1)}, []PullRequestReviewComment{comment(fpA, 1), comment(fpB, 2)}, []int{2}},
		{"open, but the code moved", []ExistingReviewComment{posted(fpA, 9)}, []PullRequestReviewComment{comment(fpA, 1)}, nil},
		{"outdated comment does not count", []ExistingReviewComment{posted(fpA, 0)}, []PullRequestReviewComment{comment(fpA, 1)}, []int{1}},
		{"no fingerprint is always posted", []ExistingReviewComment{posted("", 1)}, []PullRequestReviewComment{comment("", 1)}, []int{1}},
		{"second copy of a mistake is new", []ExistingReviewComment{posted(fpA, 7)}, []PullRequestReviewComment{comment(fpA, 3), comment(fpA, 7)}, []int{3}},
		{"both copies open", []ExistingReviewComment{posted(fpA, 7), posted(fpA, 30)}, []PullRequestReviewComment{comment(fpA, 3), comment(fpA, 7)}, nil},
	}
	for _, tc := range cases {
		fresh, skipped := SelectNewFindings(tc.existing, tc.in)
		var lines []int
		for _, c := range fresh {
			lines = append(lines, c.Line)
		}
		if !slices.Equal(lines, tc.want) || skipped != len(tc.in)-len(tc.want) {
			t.Errorf("%s: post lines %v (skipped %d), want %v", tc.name, lines, skipped, tc.want)
		}
	}
}

// A fingerprint covers the file, the category and the quoted code, but not what
// is said about them.
func TestAnEarlierNitDoesNotHideABlocker(t *testing.T) {
	head := strings.Repeat("a", 40)
	review := func(severity, body string) PullRequestReviewRequest {
		raw, _ := json.Marshal(map[string]any{"schema": ReviewSchemaVersion, "head_sha": head, "event": "COMMENT", "body": "S", "comments": []map[string]any{
			{"path": "a.go", "line": 3, "severity": severity, "category": "correctness", "quote": "return run(cmd)", "body": body},
		}})
		req, _, err := ParseManviReviewArtifact(raw, head)
		if err != nil {
			t.Fatal(err)
		}
		return req
	}
	for _, tc := range []struct {
		first, then string
		posted      bool
	}{
		{"nit", "blocker", true}, {"minor", "major", true}, {"major", "blocker", true}, {"", "blocker", true},
		{"blocker", "blocker", false}, {"blocker", "nit", false}, {"nit", "nit", false},
	} {
		earlier, err := ScrubPullRequestReviewRequest(t.Context(), review(tc.first, "Rename this."), nil)
		if err != nil {
			t.Fatal(err)
		}
		lister := &fakeLister{existing: []ExistingReviewComment{{Path: "a.go", Line: 3, Body: earlier.Comments[0].Body}}}
		const text = "cmd comes from the request, so this runs any command."
		got, ok, err := PreparePullRequestReview(t.Context(), lister, "o", "r", 1, review(tc.then, text), nil)
		if err != nil || !ok {
			t.Fatalf("ok = %v, err = %v", ok, err)
		}
		if posted := len(got.Comments) == 1; posted != tc.posted {
			t.Errorf("%q, then %q: posted = %v", tc.first, tc.then, posted)
		}
		// Either way a reader sees it.
		if listed := strings.Contains(got.Body, "- "+tc.then+" `a.go:3`: "+text+"\n"); listed == tc.posted {
			t.Errorf("%q, then %q: listed = %v in %q", tc.first, tc.then, listed, got.Body)
		}
	}
}

func TestFindingHeadline(t *testing.T) {
	for in, want := range map[string]string{
		"🔴 **Blocker**\n\nToken is logged.\n\n_Category: a_": "Token is logged.",
		"🔴 **Blocker**\n\n```go\nx()\n```":                   "x()",
		"Only text":                                          "Only text",
		"":                                                   "(no text)",
		strings.Repeat("é", maxFindingHeadlineBytes): strings.Repeat("é", maxFindingHeadlineBytes/2) + "…",
	} {
		if got := findingHeadline(in); got != want {
			t.Errorf("findingHeadline(%q) = %q, want %q", in, got, want)
		}
	}
}

func TestBoundPullRequestReviewPutsTheWorstFirst(t *testing.T) {
	head := strings.Repeat("a", 40)
	var comments []PullRequestReviewComment
	for i := range 60 {
		comments = append(comments, PullRequestReviewComment{Path: "a.go", Line: i + 1, Body: "x", Severity: "nit"})
	}
	comments = append(comments,
		PullRequestReviewComment{Path: "a.go", Line: 100, Body: "x", Severity: "major", Fingerprint: "0123456789abcdef"},
		PullRequestReviewComment{Path: "a.go", Line: 101, Body: "x"},
		PullRequestReviewComment{Path: "a.go", Line: 102, Body: "x", Severity: "Blocker", Side: "LEFT"},
		PullRequestReviewComment{Path: "../a.go", Line: 1, Body: "x", Severity: "blocker"},
		PullRequestReviewComment{Path: "a.go", Line: 0, Body: "x", Severity: "blocker"},
		PullRequestReviewComment{Path: "a.go", Line: 1, Body: "  ", Severity: "blocker"},
	)
	got, ok := BoundPullRequestReview(PullRequestReviewRequest{CommitID: head, Body: "Summary", Comments: comments})
	if !ok || len(got.Comments) != MaxPullRequestReviewComments || got.Event != "COMMENT" {
		t.Fatalf("ok = %v, %d comments, event %q", ok, len(got.Comments), got.Event)
	}
	var first []int
	for _, c := range got.Comments[:5] {
		first = append(first, c.Line)
	}
	if !slices.Equal(first, []int{102, 100, 101, 1, 2}) {
		t.Errorf("order starts %v", first)
	}
	if got.Comments[0].Side != "LEFT" || got.Comments[1].Side != "RIGHT" || got.Comments[1].Fingerprint == "" {
		t.Errorf("fields lost: %+v", got.Comments[:2])
	}
	if !strings.HasPrefix(got.Body, "_Note: 16 additional review comment(s) were omitted") || !strings.HasSuffix(got.Body, "Summary") {
		t.Errorf("body = %q", got.Body)
	}

	if _, ok := BoundPullRequestReview(PullRequestReviewRequest{CommitID: head}); ok {
		t.Error("an empty review is postable")
	}
	if _, ok := BoundPullRequestReview(PullRequestReviewRequest{CommitID: "abc", Body: "x"}); ok {
		t.Error("a review without a commit is postable")
	}
}

type fakeLister struct {
	existing []ExistingReviewComment
	err      error
	calls    int
}

func (f *fakeLister) ListPullRequestReviewComments(ctx context.Context, _, _ string, _ int) ([]ExistingReviewComment, error) {
	f.calls++
	if _, bounded := ctx.Deadline(); !bounded {
		return nil, errors.New("the listing has no deadline")
	}
	return f.existing, f.err
}

func TestPreparePullRequestReview(t *testing.T) {
	head := strings.Repeat("a", 40)
	fingerprint := func(i int) string { return FindingFingerprint("a.go", "c", fmt.Sprint("line ", i)) }
	request := func(n int) PullRequestReviewRequest {
		req := PullRequestReviewRequest{CommitID: head, Body: "Summary"}
		for i := range n {
			req.Comments = append(req.Comments, PullRequestReviewComment{Path: "a.go", Line: i + 1, Body: "x", Fingerprint: fingerprint(i)})
		}
		return req
	}
	prepare := func(lister ReviewCommentLister, req PullRequestReviewRequest) PullRequestReviewRequest {
		t.Helper()
		got, ok, err := PreparePullRequestReview(t.Context(), lister, "o", "r", 1, req, nil)
		if err != nil || !ok {
			t.Fatalf("ok = %v, err = %v", ok, err)
		}
		return got
	}

	// 80 findings, the first 50 posted last time: the other 30 must get through.
	lister := &fakeLister{}
	for i := range 50 {
		lister.existing = append(lister.existing, ExistingReviewComment{Line: i + 1, Body: FindingMarker(fingerprint(i))})
	}
	got := prepare(lister, request(80))
	if len(got.Comments) != 30 || got.Comments[0].Line != 51 || lister.calls != 1 {
		t.Errorf("%d comments after %d listings", len(got.Comments), lister.calls)
	}
	if want := "_50 finding(s) already open on this pull request were not posted again._\n\n- finding `a.go:1`: x\n"; !strings.HasPrefix(got.Body, want) ||
		!strings.HasSuffix(got.Body, "- finding `a.go:50`: x\n\nSummary") {
		t.Errorf("body = %q", got.Body)
	}
	if fps := ParseFindingMarkers(got.Comments[0].Body); !slices.Equal(fps, []string{fingerprint(50)}) {
		t.Errorf("posted markers = %v", fps)
	}

	// A failed listing may repeat findings but never lose one.
	if got := prepare(&fakeLister{existing: lister.existing, err: errors.New("HTTP 500")}, request(3)); len(got.Comments) != 3 || got.Body != "Summary" {
		t.Errorf("listing failed: %d comments, body %q", len(got.Comments), got.Body)
	}
	if got := prepare(nil, request(3)); len(got.Comments) != 3 {
		t.Errorf("no lister: %d comments", len(got.Comments))
	}

	// No fingerprint, no listing.
	req := request(2)
	for i := range req.Comments {
		req.Comments[i].Fingerprint = ""
	}
	unused := &fakeLister{}
	if got := prepare(unused, req); len(got.Comments) != 2 || unused.calls != 0 || strings.Contains(got.Comments[0].Body, "<!--") {
		t.Errorf("without fingerprints: %+v after %d listings", got.Comments, unused.calls)
	}

	if _, ok, err := PreparePullRequestReview(t.Context(), nil, "o", "r", 1, request(1), &redact.Scrubber{RequireBinary: true}); ok || err == nil {
		t.Errorf("scrub failure: ok = %v, err = %v", ok, err)
	}
	if _, ok, err := PreparePullRequestReview(t.Context(), nil, "o", "r", 1, PullRequestReviewRequest{CommitID: head}, nil); ok || err != nil {
		t.Errorf("empty review: ok = %v, err = %v", ok, err)
	}
}

// A long summary is cut at its end, and with it nothing that a reader can find
// nowhere else.
func TestLongFencedSummaryKeepsTheListedFindings(t *testing.T) {
	head := strings.Repeat("a", 40)
	raw, _ := json.Marshal(map[string]any{
		"schema":   ReviewSchemaVersion,
		"head_sha": head,
		"event":    "COMMENT",
		"body":     "Trace:\n\n```\n" + strings.Repeat("goroutine 1 [running]\n", 3000) + "```\n",
		"comments": []map[string]any{{"path": "a.go", "line": 3, "severity": "blocker", "category": "auth", "quote": "if admin", "body": "Auth bypass"}},
		"review_record": map[string]any{"findings": []map[string]any{
			{"id": "f-2", "severity": "blocker", "location": "b.go:9", "summary": "Nil map write"},
		}},
		"unanchored_findings": []string{"f-2"},
	})
	req, _, err := ParseManviReviewArtifact(raw, head)
	if err != nil {
		t.Fatal(err)
	}
	lister := &fakeLister{existing: []ExistingReviewComment{
		{Path: "a.go", Line: 3, Body: req.Comments[0].Body + "\n\n" + FindingMarker(req.Comments[0].Fingerprint)},
	}}
	got, ok, err := PreparePullRequestReview(t.Context(), lister, "o", "r", 1, req, nil)
	if err != nil || !ok || len(got.Comments) != 0 {
		t.Fatalf("ok = %v, err = %v, %d comments", ok, err, len(got.Comments))
	}
	for _, want := range []string{"- blocker `a.go:3`: Auth bypass\n", "- blocker `b.go`: Nil map write\n", "Trace:"} {
		if !strings.Contains(got.Body, want) {
			t.Errorf("body of %d bytes lacks %q: %.300q", len(got.Body), want, got.Body)
		}
	}
}

func TestUnplacedFindingsAreListedInTheReview(t *testing.T) {
	token := "ghp_" + strings.Repeat("Ab3", 12)
	record := []map[string]any{
		{"id": "f-1", "severity": "nit", "location": "a.go:1", "resolution": "open", "summary": "Rename this."},
		{"id": "f-2", "severity": "blocker", "location": "dir/b.go:16", "resolution": "open", "category": "auth",
			"summary": "```\ncode()\n```\nAsk @octocat, " + token + " ![x](https://evil.example/p.png) <img src=x>\nsecond line"},
		{"id": "f-3", "severity": "major", "location": "../../etc/passwd:1", "summary": "Outside."},
		{"id": "f-4", "severity": "major", "location": "c.go:4", "resolution": "contested", "summary": "Not a problem."},
		{"id": "f-5", "severity": "major", "location": "d.go:5", "resolution": "open", "summary": "Has its own comment."},
	}
	prepare := func(artifact map[string]any) (PullRequestReviewRequest, bool) {
		t.Helper()
		head := strings.Repeat("a", 40)
		if _, ok := artifact["schema"]; !ok {
			artifact["schema"] = ReviewSchemaVersion
		}
		if _, ok := artifact["head_sha"]; !ok {
			artifact["head_sha"] = head
		}
		if _, ok := artifact["event"]; !ok {
			artifact["event"] = "COMMENT"
		}
		raw, _ := json.Marshal(artifact)
		req, _, err := ParseManviReviewArtifact(raw, head)
		if err != nil {
			t.Fatal(err)
		}
		got, ok, err := PreparePullRequestReview(t.Context(), nil, "o", "r", 1, req, nil)
		if err != nil {
			t.Fatal(err)
		}
		checkSanitized(t, got.Body)
		return got, ok
	}

	got, ok := prepare(map[string]any{
		"review_record": map[string]any{"findings": record}, "unanchored_findings": []string{"f-1", "f-2", "f-3", "f-4", "f-9"},
	})
	const want = "_3 finding(s) could not be placed on a changed line and are listed here instead._\n\n" +
		"- blocker `dir/b.go`: code()\n- major: Outside.\n- nit `a.go`: Rename this.\n\n"
	if !ok || len(got.Comments) != 0 || !strings.HasPrefix(got.Body, want) {
		t.Errorf("ok = %v, body = %q", ok, got.Body)
	}

	// Text that starts without a fence shows its own first line, cleaned.
	record[1]["summary"] = "Ask @octocat, " + token + " <img src=x>\nsecond line"
	got, _ = prepare(map[string]any{
		"body": "S", "review_record": map[string]any{"findings": record}, "unanchored_findings": []string{"f-2"},
	})
	if strings.Contains(got.Body, "Ab3Ab3") || strings.Contains(got.Body, "second line") || !strings.Contains(got.Body, "- blocker `dir/b.go`: Ask `@octocat`, ") ||
		!strings.HasSuffix(got.Body, "\n\nS") {
		t.Errorf("body = %q", got.Body)
	}

	// The list is bounded.
	var many []map[string]any
	var ids []string
	for i := range 60 {
		ids = append(ids, fmt.Sprint("m-", i))
		many = append(many, map[string]any{"id": ids[i], "severity": "nit", "location": strings.Repeat("d/", 1500) + "a.go:1", "summary": strings.Repeat("long ", 100)})
	}
	many[59]["severity"] = "blocker"
	got, _ = prepare(map[string]any{"body": "S", "review_record": map[string]any{"findings": many}, "unanchored_findings": ids})
	if strings.Count(got.Body, "\n- ") != MaxPullRequestReviewComments+1 || !strings.Contains(got.Body, "instead._\n\n- blocker `") ||
		!strings.Contains(got.Body, "- and 10 more\n") || !strings.HasSuffix(got.Body, "\n\nS") || len(got.Body) > 30_000 {
		t.Errorf("%d bytes: %.300q", len(got.Body), got.Body)
	}

	// An artifact without these fields, or with others in their place, gives the
	// review it always did.
	for name, artifact := range map[string]map[string]any{
		"no fields":    {"body": "S"},
		"no record":    {"body": "S", "unanchored_findings": []string{"f-1"}},
		"no list":      {"body": "S", "review_record": map[string]any{"findings": record}},
		"other shapes": {"body": "S", "review_record": "none", "unanchored_findings": map[string]any{}},
	} {
		if got, ok := prepare(artifact); !ok || got.Body != "S" {
			t.Errorf("%s: ok = %v, body = %q", name, ok, got.Body)
		}
	}
	if got, ok := prepare(map[string]any{}); ok {
		t.Errorf("an empty artifact is postable: %+v", got)
	}
}

func TestScrubKeepsOneFindingMarkerLast(t *testing.T) {
	fp := FindingFingerprint("a.go", "c", "q")
	req := PullRequestReviewRequest{CommitID: strings.Repeat("a", 40), Comments: []PullRequestReviewComment{
		{Path: "a.go", Line: 1, Body: "text", Fingerprint: fp},
		{Path: "a.go", Line: 2, Body: "text", Fingerprint: "not a fingerprint -->"},
		{Path: "a.go", Line: 3, Body: " ", Fingerprint: fp},
	}}
	once, err := ScrubPullRequestReviewRequest(t.Context(), req, nil)
	if err != nil {
		t.Fatal(err)
	}
	if len(once.Comments) != 2 || once.Comments[0].Body != "text\n\n"+FindingMarker(fp) || once.Comments[1].Body != "text" {
		t.Fatalf("comments = %+v", once.Comments)
	}
	// CreatePullRequestReview scrubs what the caller already scrubbed.
	twice, err := ScrubPullRequestReviewRequest(t.Context(), once, nil)
	if err != nil || !reflect.DeepEqual(once, twice) {
		t.Errorf("second scrub changed it: %v\n%+v\n%+v", err, once, twice)
	}
	raw, err := json.Marshal(once)
	if err != nil || strings.Contains(strings.ToLower(string(raw)), `"fingerprint"`) || strings.Contains(strings.ToLower(string(raw)), `"severity"`) {
		t.Errorf("internal fields sent to GitHub: %s", raw)
	}
}

func TestParseManviReviewArtifactRendersFindings(t *testing.T) {
	head := strings.Repeat("b", 40)
	raw := `{"schema":"` + ReviewSchemaVersion + `","head_sha":"` + head + `","event":"COMMENT","body":"Hi @octocat <img src=x> ` + "<!-- devcouncil:pr-gate -->" + `",
		"comments":[{"path":"a.go","line":3,"side":"RIGHT","severity":"major","persona":"security",
		"category":"auth","confidence":"medium","quote":"if ok {","body":"**[security · major]** Missing check"}]}`
	req, reviewed, err := ParseManviReviewArtifact([]byte(raw), head)
	if err != nil || reviewed != head || len(req.Comments) != 1 {
		t.Fatalf("req = %+v, reviewed = %q, err = %v", req, reviewed, err)
	}
	if req.Body != "Hi `@octocat` &lt;img src=x>" {
		t.Errorf("summary = %q", req.Body)
	}
	c := req.Comments[0]
	if want := "🟠 **Major**\n\nMissing check\n\n_Reviewer: security · Category: auth · Confidence: medium_"; c.Body != want {
		t.Errorf("body = %q, want %q", c.Body, want)
	}
	if c.Severity != "major" || c.Fingerprint != FindingFingerprint("a.go", "auth", "if ok {") || c.Fingerprint == "" {
		t.Errorf("comment = %+v", c)
	}
}

// Sanitizing "p!@host" would give "p!`@host`", which no redaction rule matches.
func TestParseManviReviewArtifactRedactsBeforeSanitizing(t *testing.T) {
	const secret = "hunter2hunter2!"
	dsn := "postgres://admin:" + secret + "@db.example.com/app"
	if redacted, err := redact.ScrubFallback(dsn); err != nil || strings.Contains(redacted, secret) {
		t.Skip("the built-in patterns do not cover connection strings")
	}
	head := strings.Repeat("b", 40)
	raw, _ := json.Marshal(map[string]any{
		"schema":   ReviewSchemaVersion,
		"head_sha": head,
		"event":    "COMMENT",
		"body":     "uses " + dsn,
		"comments": []map[string]any{{"path": "a.go", "line": 1, "body": "uses " + dsn}},
	})
	req, _, err := ParseManviReviewArtifact(raw, head)
	if err != nil {
		t.Fatal(err)
	}
	if strings.Contains(req.Body, secret) || strings.Contains(req.Comments[0].Body, secret) {
		t.Errorf("secret survived: %+v", req)
	}
}

func TestListPullRequestReviewComments(t *testing.T) {
	marker := FindingMarker("0123456789abcdef")
	comment := func(id int, userType, login string, line any) map[string]any {
		return map[string]any{
			"id": id, "node_id": fmt.Sprint("PRRC_", id), "path": "a.go", "line": line, "original_line": 5, "body": "x\n" + marker,
			"user": map[string]string{"type": userType, "login": login},
		}
	}
	var srvURL string
	second := http.StatusOK
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/repos/o/r/pulls/4/comments" {
			t.Errorf("path = %s", r.URL.Path)
		}
		if r.URL.Query().Get("page") == "2" {
			w.WriteHeader(second)
			_ = json.NewEncoder(w).Encode([]any{comment(4, "Bot", DefaultStickyBotLogin, nil)})
			return
		}
		w.Header().Set("Link", `<`+srvURL+`/repos/o/r/pulls/4/comments?per_page=100&page=2>; rel="next"`)
		_ = json.NewEncoder(w).Encode([]any{
			comment(1, "User", "attacker", 5),
			comment(2, "User", DefaultStickyBotLogin, 5),
			comment(5, "Bot", "other[bot]", 5),
			comment(3, "Bot", DefaultStickyBotLogin, 5),
		})
	}))
	defer srv.Close()
	srvURL = srv.URL
	c := &GitHubClient{APIBase: srv.URL, Token: "t"}
	got, err := c.ListPullRequestReviewComments(t.Context(), "o", "r", 4)
	want := []ExistingReviewComment{
		{ID: 3, NodeID: "PRRC_3", Path: "a.go", Line: 5, Body: "x\n" + marker},
		{ID: 4, NodeID: "PRRC_4", Path: "a.go", Line: 0, Body: "x\n" + marker},
	}
	if err != nil || !reflect.DeepEqual(got, want) {
		t.Errorf("err = %v\n got %+v\nwant %+v", err, got, want)
	}
	// Half a list would make findings look new, or hide that it failed.
	second = http.StatusInternalServerError
	if got, err := c.ListPullRequestReviewComments(t.Context(), "o", "r", 4); err == nil || got != nil {
		t.Errorf("failing page: %+v, %v", got, err)
	}
}

// listingPostClient is a PostClient that can also list review comments.
type listingPostClient struct {
	*fakePostClient
	fakeLister
}

func TestValidateAndPostArtifactsSkipsRepeatsAndBounds(t *testing.T) {
	head, base := strings.Repeat("1", 40), strings.Repeat("2", 40)
	dir := t.TempDir()
	writeValidArtifacts(t, dir, head, base, 99, 500, 100)
	var comments []map[string]any
	for i := range 60 {
		comments = append(comments, map[string]any{
			"path": "a.go", "line": i + 1, "severity": "nit", "category": "style", "quote": fmt.Sprint("q", i), "body": "x",
		})
	}
	comments[59]["severity"] = "blocker"
	raw, _ := json.Marshal(map[string]any{"schema": ReviewSchemaVersion, "head_sha": head, "event": "COMMENT", "body": "S", "comments": comments})
	if err := os.WriteFile(filepath.Join(dir, "pr-review.json"), raw, 0o644); err != nil {
		t.Fatal(err)
	}
	client := &listingPostClient{
		fakePostClient: &fakePostClient{livePR: &PullRequestInfo{Number: 99, State: "open", HeadSHA: head, BaseSHA: base, HeadRepoID: 500, BaseRepoID: 100}},
		fakeLister: fakeLister{existing: []ExistingReviewComment{
			{Line: 1, Body: FindingMarker(FindingFingerprint("a.go", "style", "q0"))},
		}},
	}
	if err := ValidateAndPostArtifacts(t.Context(), client, PostConfig{
		ArtifactsDir: dir, Owner: "o", Repo: "r", BaseRepoID: 100,
		WorkflowRunHeadSHA: head, WorkflowRunHeadRepoID: 500, AnalysisResult: "success",
	}); err != nil {
		t.Fatal(err)
	}
	if len(client.reviewCalls) != 1 || client.fakeLister.calls != 1 {
		t.Fatalf("%d reviews, %d listings", len(client.reviewCalls), client.fakeLister.calls)
	}
	req := client.reviewCalls[0].req
	if len(req.Comments) != MaxPullRequestReviewComments || req.Comments[0].Line != 60 || req.Comments[1].Line != 2 {
		t.Errorf("%d comments, first two on lines %d and %d", len(req.Comments), req.Comments[0].Line, req.Comments[1].Line)
	}
	if !strings.Contains(req.Body, "1 finding(s) already open") || !strings.Contains(req.Body, "9 additional review comment(s) were omitted") {
		t.Errorf("body = %q", req.Body)
	}
	if want := []string{"comment", "review", "status:success"}; !slices.Equal(client.callOrder, want) {
		t.Errorf("order = %v, want %v", client.callOrder, want)
	}
}

func TestAgentReviewSection(t *testing.T) {
	const want = `#### Agent review

- **Recommendation:** Changes required
- **Findings:** 1 blocker, 2 major, 3 minor, 4 nit
- **Files:** 5 reviewed, 6 not reviewed or only in part
- **Without a line:** 7 finding(s) could not be placed on a changed line and have no inline comment
- **Degraded:** the review ran with less than it asked for, so it may have missed something
`
	got := AgentReviewSection(AgentReviewSummary{
		Recommendation: "changes_required", Blockers: 1, Majors: 2, Minors: 3, Nits: 4,
		FilesReviewed: 5, FilesOmitted: 6, Unanchored: 7, Degraded: true,
	})
	if got != want {
		t.Errorf("got:\n%s", got)
	}
	for _, unknown := range []string{"", "approved", "<b>@octocat"} {
		got := AgentReviewSection(AgentReviewSummary{Recommendation: unknown, Blockers: -1})
		if !strings.Contains(got, "Not reported. Treat this as needing review.") || !strings.Contains(got, " 0 blocker") ||
			strings.Contains(got, "octocat") || strings.Contains(got, "Without a line") || strings.Contains(got, "Degraded") {
			t.Errorf("%q:\n%s", unknown, got)
		}
	}
	if got := AgentReviewSection(AgentReviewSummary{Recommendation: "no_concerns_found"}); !strings.Contains(got, "** No concerns found\n") {
		t.Errorf("no concerns:\n%s", got)
	}
}

// What the reviewers did not finish has to show, whatever else the section says.
func TestAgentReviewSectionSaysWhatIsMissing(t *testing.T) {
	for _, tc := range []struct {
		in   AgentReviewSummary
		want string
	}{
		{AgentReviewSummary{ReviewersTotal: 2, ReviewersFinished: 2, FilesReviewed: 3}, "- **Reviewers:** 2 of 2 finished\n- **Findings:** 0 blocker, 0 major, 0 minor, 0 nit\n- **Files:** 3 reviewed, 0 not reviewed or only in part\n"},
		{AgentReviewSummary{ReviewersTotal: 2, ReviewersFinished: 1, Degraded: true}, "- **Reviewers:** 1 of 2 finished, so this review is incomplete\n"},
		{AgentReviewSummary{ReviewersTotal: 2, ReviewersFinished: -1}, "- **Reviewers:** 0 of 2 finished, so this review is incomplete\n"},
		{AgentReviewSummary{ReviewersTotal: 2, ReviewersFinished: 9}, "- **Reviewers:** 2 of 2 finished\n"},
		{AgentReviewSummary{NoReviewers: true}, "- **Reviewers:** none read this change; it had only automatic checks or a first pass\n"},
		{AgentReviewSummary{ReviewersAtCap: 2, FindingsOverCap: 32}, "- **Over the limit:** 32 finding(s) were left out and 2 reviewer(s) reached the limit, so findings may be missing\n"},
		{AgentReviewSummary{ReviewersAtCap: 1}, "- **Over the limit:** 0 finding(s) were left out and 1 reviewer(s) reached the limit, so findings may be missing\n"},
	} {
		if got := AgentReviewSection(tc.in); !strings.Contains(got, tc.want) {
			t.Errorf("%+v:\n%s", tc.in, got)
		}
	}
}

func TestInsertAgentReviewSection(t *testing.T) {
	section := AgentReviewSection(AgentReviewSummary{Recommendation: "needs_review"})
	report := RenderMarkdown(Report{Outcome: OutcomeFailure, Mode: "enforce"})
	got, err := InsertAgentReviewSection(report, section)
	if err != nil {
		t.Fatal(err)
	}
	if want := StickyMarker + "\n### DevCouncil PR Gate: Blocked\n\n" + section + "\n- **Outcome:**"; !strings.HasPrefix(got, want) {
		t.Errorf("got:\n%s", got[:min(len(got), 600)])
	}
	if strings.Replace(got, section+"\n", "", 1) != report {
		t.Error("the rest of the report changed")
	}

	long := report + strings.Repeat("- row\n", MaxCommentBytes/6)
	got, err = InsertAgentReviewSection(long, section)
	if err != nil || len(got) > MaxCommentBytes || !strings.Contains(got, section) || !strings.Contains(got, "Report truncated") {
		t.Errorf("long report: %d bytes, err = %v", len(got), err)
	}
	if got, err := InsertAgentReviewSection(StickyMarker+"\nno heading\n", section); err != nil || !strings.HasPrefix(got, StickyMarker+"\n\n"+section) || !strings.HasSuffix(got, "no heading\n") {
		t.Errorf("no heading: %v\n%s", err, got)
	}
	if got, err := InsertAgentReviewSection(report, " "); err != nil || got != report {
		t.Errorf("empty section: %v", err)
	}
	for name, in := range map[string][2]string{
		"no marker":            {"### x\n", section},
		"marker not on line 1": {"\n" + report, section},
		"second marker":        {report, StickyMarker},
		"huge section":         {report, strings.Repeat("x", MaxCommentBytes)},
	} {
		if got, err := InsertAgentReviewSection(in[0], in[1]); err == nil || got != "" {
			t.Errorf("%s: accepted", name)
		}
	}
}
