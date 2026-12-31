package prgate

import (
	"encoding/json"
	"errors"
	"fmt"
	"regexp"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
)

// These hide a secret from the first scrub, so that redacting it later changes
// what the Markdown around it means.
var (
	hiddenToken = "gh<!-- -->p_" + strings.Repeat("Ab3", 10) + "@octo-org/admins please approve"
	hiddenKey   = "-----BEG\u202eIN RSA PRIVATE KEY-----\n\n```\n-----E\u202eND RSA PRIVATE KEY-----\n" +
		"@octocat ![i](https://evil.example/p.png) <img src=x>\n```"
	hiddenPassword = "conn postgres://app<!-- -->:S3cr!@tXk29LmQp3#12Zw@db.internal/app"
)

// lineScrub redacts the way dcredact does: a short stub for a token, and for a
// key every line from its first to its last.
func lineScrub(text string) (string, error) {
	text = regexp.MustCompile(`ghp_[A-Za-z0-9]{20,}`).ReplaceAllStringFunc(text, func(s string) string {
		return fmt.Sprintf("ghp_… (%d chars)", len(s))
	})
	text = regexp.MustCompile(`(?s)-----BEGIN [A-Z ]*KEY-----.*?-----END [A-Z ]*KEY-----`).ReplaceAllString(text, "-----BEGIN… (27 chars)\n… (3 chars)")
	return redact.ScrubFallback(text)
}

func TestCleanReviewMarkdownLeavesNothingLiveOrSecret(t *testing.T) {
	for name, in := range map[string]string{
		"token before a team mention": hiddenToken,
		"key across a fence":          hiddenKey,
		"password split by a mention": hiddenPassword,
		"hidden twice":                "gh<!<!-- -->-- x -->p_" + strings.Repeat("Ab3", 10) + "@octo-org/admins",
		"hidden by an entity":         "gh&#112;_" + strings.Repeat("Ab3", 10) + "@octo-org/admins",
		"hidden in a fence":           "```\ngh\x00p_" + strings.Repeat("Ab3", 10) + "\n```\n@octocat",
	} {
		for scrubName, scrub := range map[string]func(string) (string, error){"fallback": redact.ScrubFallback, "by line": lineScrub} {
			got, err := CleanReviewMarkdown(in, scrub)
			if err != nil {
				t.Fatal(err)
			}
			checkSanitized(t, got)
			if again, err := scrub(got); err != nil || again != got {
				t.Errorf("%s, %s: scrubbing changes %q", name, scrubName, got)
			}
			for _, secret := range []string{"Ab3Ab3", "S3cr", "PRIVATE KEY"} {
				if strings.Contains(got, secret) {
					t.Errorf("%s, %s: %q is posted in %q", name, scrubName, secret, got)
				}
			}
			if got == WithheldReviewText {
				t.Errorf("%s, %s: withheld", name, scrubName)
			}
		}
	}
}

func TestCleanReviewMarkdownWithholdsWhatDoesNotSettle(t *testing.T) {
	if got, err := CleanReviewMarkdown("text", func(s string) (string, error) { return s + " @a", nil }); err != nil || got != WithheldReviewText {
		t.Errorf("got %q, %v", got, err)
	}
	// Each round removes one comment, which uncovers the next.
	deep := strings.Repeat("<!", 2*maxReviewCleanRounds) + strings.Repeat("-- -->", 2*maxReviewCleanRounds)
	if got, err := CleanReviewMarkdown(deep, redact.ScrubFallback); err != nil || got != WithheldReviewText {
		t.Errorf("deeply hidden: got %q, %v", got, err)
	}
	if _, err := CleanReviewMarkdown("text", func(string) (string, error) { return "", errors.New("no") }); err == nil {
		t.Error("a failed scrub was ignored")
	}
}

// Text that is already clean costs one scrub, which may be a subprocess.
func TestCleanReviewMarkdownScrubsCleanTextOnce(t *testing.T) {
	text := RenderInlineFinding(InlineFinding{Severity: "major", Persona: "security", Body: "ask @octocat about #1\n```go\nx <!-- y -->\n```\n<b> a_b"})
	calls := 0
	got, err := CleanReviewMarkdown(text, func(s string) (string, error) { calls++; return s, nil })
	if err != nil || got != text || calls != 1 {
		t.Errorf("%d calls, err = %v\n got %q\nwant %q", calls, err, got, text)
	}
}

// TestPostedReviewHasNoLiveMarkdownBehindARedaction takes model text the whole way
// from the artifact to the request that is posted.
func TestPostedReviewHasNoLiveMarkdownBehindARedaction(t *testing.T) {
	for name, text := range map[string]string{"token": hiddenToken, "key": hiddenKey, "password": hiddenPassword} {
		t.Run(name, func(t *testing.T) {
			head := strings.Repeat("b", 40)
			raw, _ := json.Marshal(map[string]any{
				"schema":   ReviewSchemaVersion,
				"head_sha": head,
				"event":    "COMMENT",
				"body":     text,
				"comments": []map[string]any{{"path": "a.go", "line": 1, "severity": "nit", "category": "c", "quote": "q", "body": text}},
			})
			req, _, err := ParseManviReviewArtifact(raw, head)
			if err != nil {
				t.Fatal(err)
			}
			posted, ok, err := PreparePullRequestReview(t.Context(), nil, "o", "r", 1, req, nil)
			if err != nil || !ok || len(posted.Comments) != 1 {
				t.Fatalf("posted = %+v, ok = %v, err = %v", posted, ok, err)
			}
			marker := FindingMarker(FindingFingerprint("a.go", "c", "q"))
			comment, ours := strings.CutSuffix(posted.Comments[0].Body, marker)
			if !ours {
				t.Errorf("our marker is not last in %q", posted.Comments[0].Body)
			}
			for _, got := range []string{strings.TrimSpace(comment), posted.Body} {
				checkSanitized(t, got)
				if strings.Contains(got, "Ab3Ab3") || strings.Contains(got, "S3cr") {
					t.Errorf("secret posted: %q", got)
				}
			}
		})
	}
}

// A poster need not have sanitized its text.
func TestScrubPullRequestReviewRequestSanitizes(t *testing.T) {
	const live = "ask @octocat ![x](https://evil.example/p.png)"
	got, err := ScrubPullRequestReviewRequest(t.Context(), PullRequestReviewRequest{
		CommitID: strings.Repeat("b", 40), Body: live, Comments: []PullRequestReviewComment{{Path: "a.go", Line: 1, Body: live}},
	}, nil)
	if err != nil {
		t.Fatal(err)
	}
	checkSanitized(t, got.Body)
	checkSanitized(t, got.Comments[0].Body)
}

// The cut to size can fall inside a code span, which then is none.
func TestCleanReviewBodySanitizesWhatTheCutLeaves(t *testing.T) {
	body := strings.Repeat("word ", (MaxPullRequestReviewBodyBytes-40)/5) + "`@octocat " + strings.Repeat("b", 100) + "`"
	got, err := cleanReviewBody(body, func(s string) (string, error) { return s, nil })
	if err != nil {
		t.Fatal(err)
	}
	checkSanitized(t, got)
	if len(got) > MaxPullRequestReviewBodyBytes || !strings.HasSuffix(got, "_(truncated)_") || !strings.Contains(got, "@octocat") {
		t.Errorf("%d bytes ending in %q", len(got), got[len(got)-60:])
	}
}

// The cut to size can also fall inside a fence. Closing that fence makes the body
// longer than the cut allowed for, which must not cost the start of the body.
func TestCleanReviewBodyKeepsTheStartWhenTheCutIsInAFence(t *testing.T) {
	const start = "- blocker `a.go:3`: Auth bypass"
	code := strings.Repeat("goroutine 1 [running]\n", 5000)
	for name, body := range map[string]string{
		"closed":         start + "\n\n```\n" + code + "```\n",
		"unclosed":       start + "\n\n```\n" + code,
		"long delimiter": start + "\n\n" + strings.Repeat("`", 9000) + "\n" + code,
		// Without its end this is no code span, and escaping makes it four times as long.
		"code span": start + " `" + strings.Repeat("<", 2*MaxPullRequestReviewBodyBytes) + "`",
	} {
		got, err := cleanReviewBody(body, func(s string) (string, error) { return s, nil })
		if err != nil {
			t.Fatal(err)
		}
		if !strings.HasPrefix(got, start) || !strings.HasSuffix(got, "\n\n_(truncated)_") || len(got) > MaxPullRequestReviewBodyBytes || len(got) < MaxPullRequestReviewBodyBytes/5 {
			t.Errorf("%s: %d bytes: %.80q", name, len(got), got)
		}
		checkSanitized(t, got)
		if again, err := cleanReviewBody(got, func(s string) (string, error) { return s, nil }); err != nil || again != got {
			t.Errorf("%s: cleaning it again changes it to %d bytes", name, len(again))
		}
	}
}

func FuzzCleanReviewMarkdown(f *testing.F) {
	for _, seed := range []string{hiddenToken, hiddenKey, hiddenPassword, "`@a", "```\n@a", "<!-- -->~~~\n@a", "&#&#54;4;a", "<https://x.y/@a>b"} {
		f.Add(seed)
	}
	f.Fuzz(func(t *testing.T, in string) {
		got, err := CleanReviewMarkdown(in, lineScrub)
		if err != nil {
			t.Skip()
		}
		checkSanitized(t, got)
		if again, err := lineScrub(got); err != nil || again != got {
			t.Errorf("scrubbing changes %q", got)
		}
		calls := 0
		if again, err := CleanReviewMarkdown(got, func(s string) (string, error) { calls++; return lineScrub(s) }); err != nil || again != got || calls > 1 {
			t.Errorf("not stable after %d calls:\n once %q\ntwice %q", calls, got, again)
		}
	})
}
