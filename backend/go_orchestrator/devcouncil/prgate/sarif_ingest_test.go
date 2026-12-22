package prgate

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

// sarifRunDoc wraps run properties in a one-run SARIF 2.1.0 document.
func sarifRunDoc(runProps string) string {
	return `{"version":"2.1.0","runs":[{"tool":{"driver":{"name":"Semgrep OSS"}},` + runProps + `}]}`
}

func sarifResultJSON(rule, level, uri string, line int) string {
	return fmt.Sprintf(`{"ruleId":%q,"level":%q,"message":{"text":"password=supersecret_token_12345"},"locations":[{"physicalLocation":{"artifactLocation":{"uri":%q},"region":{"startLine":%d}}}]}`, rule, level, uri, line)
}

func sarifEvalInput(t *testing.T, root string, docs ...string) EvalInput {
	t.Helper()
	dir := t.TempDir()
	var paths []string
	for i, doc := range docs {
		p := filepath.Join(dir, fmt.Sprintf("scan%d.sarif", i))
		if err := os.WriteFile(p, []byte(doc), 0o600); err != nil {
			t.Fatal(err)
		}
		paths = append(paths, p)
	}
	return EvalInput{
		Mode:         "enforce",
		BaseSHA:      testBase,
		HeadSHA:      testHead,
		MergeBaseSHA: testBase,
		Range:        cleanRange(), // changes pkg/a.go
		Blast:        cleanBlast(),
		SARIFInputs:  LoadSARIFInputs(root, paths),
	}
}

func setChanged(in *EvalInput, paths ...string) {
	in.Range.ChangedFiles = paths
	in.Blast.ChangedFiles = in.Blast.ChangedFiles[:0]
	for _, p := range paths {
		f := cleanBlast().ChangedFiles[0]
		f.Path = p
		in.Blast.ChangedFiles = append(in.Blast.ChangedFiles, f)
	}
}

func sarifCheck(rep Report) CheckStatus {
	for _, c := range rep.Checks {
		if c.Name == "external_sast" {
			return c
		}
	}
	return CheckStatus{}
}

func TestSARIFFindingsFromSeveralTools(t *testing.T) {
	docs := []string{
		sarifRunDoc(`"results":[` + sarifResultJSON("go.lang.sqli", "error", "backend/db/query.go", 42) + `]`),
		`{"version":"2.1.0","runs":[{"tool":{"driver":{"name":"ruff"}},"results":[` + sarifResultJSON("S603", "warning", "scripts/deploy.py", 19) + `]}]}`,
		`{"version":"2.1.0","runs":[{"tool":{"driver":{"name":"golangci-lint"}},"results":[` + sarifResultJSON("gosec", "note", "./pkg/net/client.go", 88) + `]}]}`,
		// CodeQL: the rule lives in an extension and only its score says high.
		`{"version":"2.1.0","runs":[{"tool":{"driver":{"name":"CodeQL"},"extensions":[{"name":"q","rules":[
			{"id":"go/command-injection","defaultConfiguration":{"level":"warning"},"properties":{"security-severity":"9.3"}}]}]},
			"results":[{"ruleId":"go/command-injection","locations":[{"physicalLocation":{"artifactLocation":{"uri":"cmd/exec.go"},"region":{"startLine":115}}}]}]}]}`,
	}
	in := sarifEvalInput(t, t.TempDir(), docs...)
	setChanged(&in, "backend/db/query.go", "cmd/exec.go", "pkg/net/client.go", "scripts/deploy.py")

	rep := Evaluate(in)
	var got []string
	for _, f := range rep.Findings {
		got = append(got, fmt.Sprintf("%s %s %s %v %s:%d", f.Tool, f.RuleID, f.Severity, f.Blocking, f.Path, f.Line))
	}
	want := []string{
		"codeql go/command-injection high true cmd/exec.go:115",
		"semgrep-oss go.lang.sqli high true backend/db/query.go:42",
		"golangci-lint gosec low false pkg/net/client.go:88",
		"ruff S603 medium false scripts/deploy.py:19",
	}
	if !slices.Equal(got, want) {
		t.Fatalf("findings:\n%s\nwant:\n%s", strings.Join(got, "\n"), strings.Join(want, "\n"))
	}
	if rep.Outcome != OutcomeFailure || rep.ExitCode != ExitFail || rep.Summary.BlockingFindings != 2 || rep.Summary.AdvisoryFindings != 2 {
		t.Fatalf("outcome=%q exit=%d summary=%+v", rep.Outcome, rep.ExitCode, rep.Summary)
	}
	if !slices.Contains(rep.GatesRun, "external_sast") || sarifCheck(rep).Status != verify.CheckStatusFailed {
		t.Fatalf("gates=%v check=%+v", rep.GatesRun, sarifCheck(rep))
	}

	slices.Reverse(in.SARIFInputs)
	if again := Evaluate(in); !slices.Equal(rep.Findings, again.Findings) {
		t.Fatalf("findings depend on input order:\n%+v\n%+v", rep.Findings, again.Findings)
	}

	out, err := RenderScrubbed(context.Background(), rep, nil)
	if err != nil {
		t.Fatal(err)
	}
	for name, text := range map[string]string{
		"json": string(out.JSON), "markdown": out.Markdown, "sarif": string(out.SARIF),
		"annotations": strings.Join(out.Annotations, "\n"),
	} {
		if strings.Contains(text, "supersecret") {
			t.Errorf("%s output carries the tool's message text", name)
		}
	}

	in.Mode, in.Range.GateMode = "advisory", "advisory"
	if rep := Evaluate(in); rep.Outcome != OutcomeSuccess || rep.Summary.BlockingFindings != 0 || len(rep.Findings) != 4 {
		t.Fatalf("advisory mode: outcome=%q summary=%+v", rep.Outcome, rep.Summary)
	}
}

func TestSARIFAbsentLeavesReportUnchanged(t *testing.T) {
	rep := Evaluate(sarifEvalInput(t, t.TempDir()))
	b, err := json.Marshal(rep)
	if err != nil {
		t.Fatal(err)
	}
	if rep.Outcome != OutcomeSuccess || strings.Contains(string(b), "sast") || strings.Contains(string(b), "rule_id") {
		t.Fatalf("report without --sarif-input mentions it: %s", b)
	}
}

func TestSARIFOnlyChangedFilesBlock(t *testing.T) {
	doc := sarifRunDoc(`"results":[` + strings.Join([]string{
		sarifResultJSON("r1", "error", "pkg/old.go", 1),
		sarifResultJSON("r1", "error", "pkg/old.go", 2),
		sarifResultJSON("r2", "error", "https://example.com/x.go", 3),
		`{"ruleId":"r3","level":"error"}`,
	}, ",") + `]`)
	rep := Evaluate(sarifEvalInput(t, t.TempDir(), doc))
	if rep.Outcome != OutcomeSuccess {
		t.Fatalf("outcome=%q degraded=%+v", rep.Outcome, rep.Degraded)
	}
	if len(rep.Findings) != 2 || rep.Findings[0].Blocking || rep.Findings[1].Blocking || rep.Findings[0].Path != "" || rep.Findings[1].Path != "" {
		t.Fatalf("want two unlocated advisory findings, got %+v", rep.Findings)
	}
	i := slices.IndexFunc(rep.Notices, func(n NoticeItem) bool { return n.Code == noticeSARIFOutsideDiff })
	if i < 0 || !strings.Contains(rep.Notices[i].Message, " 2 result(s)") {
		t.Fatalf("results outside the diff are not counted: %+v", rep.Notices)
	}

	// Any location in a changed file is enough.
	multi := sarifRunDoc(`"results":[{"ruleId":"r","level":"error","locations":[
		{"physicalLocation":{"artifactLocation":{"uri":"pkg/old.go"},"region":{"startLine":1}}},
		{"physicalLocation":{"artifactLocation":{"uri":"pkg/a.go"},"region":{"startLine":7}}}]}]`)
	rep = Evaluate(sarifEvalInput(t, t.TempDir(), multi))
	if len(rep.Findings) != 1 || !rep.Findings[0].Blocking || rep.Findings[0].Path != "pkg/a.go" || rep.Findings[0].Line != 7 {
		t.Fatalf("second location ignored: %+v", rep.Findings)
	}
}

func TestSARIFDedupUsesPathBeforeRedaction(t *testing.T) {
	doc := sarifRunDoc(`"results":[` + strings.Join([]string{
		sarifResultJSON("secret", "error", ".env.production", 3),
		sarifResultJSON("secret", "error", ".env.staging", 3),
		sarifResultJSON("secret", "error", "./.env.staging", 3),
	}, ",") + `]`)
	in := sarifEvalInput(t, t.TempDir(), doc, doc)
	setChanged(&in, ".env.production", ".env.staging")
	rep := Evaluate(in)
	if len(rep.Findings) != 2 || rep.Summary.BlockingFindings != 2 {
		t.Fatalf("want one finding per file, got %+v", rep.Findings)
	}
	for _, f := range rep.Findings {
		if f.Path != policy.WithheldSecretPath {
			t.Fatalf("path %q not withheld", f.Path)
		}
	}
}

func TestSARIFUnusableInputDegrades(t *testing.T) {
	over := make([]string, MaxSARIFResultsPerFile+1)
	for i := range over {
		over[i] = sarifResultJSON("r", "note", "pkg/a.go", i+1)
	}
	// The blocking result sits past the cap.
	over[len(over)-1] = sarifResultJSON("r", "error", "pkg/a.go", 1)

	cases := map[string]struct{ doc, code string }{
		"malformed":              {`{not json`, DegradedSARIFParseFailed},
		"empty":                  {``, DegradedSARIFParseFailed},
		"trailing data":          {sarifRunDoc(`"results":[]`) + `{}`, DegradedSARIFParseFailed},
		"no runs array":          {`{"version":"2.1.0"}`, DegradedSARIFParseFailed},
		"other version":          {`{"version":"1.0.0","runs":[]}`, DegradedSARIFUnsupportedVersion},
		"oversize":               {strings.Repeat(" ", MaxSARIFInputBytes+1), DegradedSARIFTooLarge},
		"over result cap":        {sarifRunDoc(`"results":[` + strings.Join(over, ",") + `]`), DegradedSARIFTooManyResults},
		"no run":                 {`{"version":"2.1.0","runs":[]}`, DegradedSARIFRunIncomplete},
		"missing results":        {sarifRunDoc(`"columnKind":"utf16CodeUnits"`), DegradedSARIFRunIncomplete},
		"null results":           {sarifRunDoc(`"results":null`), DegradedSARIFRunIncomplete},
		"failed execution":       {sarifRunDoc(`"invocations":[{"executionSuccessful":true},{"executionSuccessful":false}],"results":[]`), DegradedSARIFRunIncomplete},
		"external result file":   {sarifRunDoc(`"results":[],"externalPropertyFileReferences":{"results":[{"location":{"uri":"r.sarif-external-properties"}}]}`), DegradedSARIFRunIncomplete},
		"external driver":        {sarifRunDoc(`"results":[],"externalPropertyFileReferences":{"driver":{"location":{"uri":"d"}}}`), DegradedSARIFRunIncomplete},
		"inline external result": {`{"version":"2.1.0","inlineExternalProperties":[{"results":[]}],"runs":[{"results":[]}]}`, DegradedSARIFRunIncomplete},
	}
	for name, tc := range cases {
		t.Run(name, func(t *testing.T) {
			rep := Evaluate(sarifEvalInput(t, t.TempDir(), tc.doc))
			if rep.Outcome != OutcomeError || rep.ExitCode != ExitError {
				t.Fatalf("outcome=%q exit=%d, want error", rep.Outcome, rep.ExitCode)
			}
			want := DegradedItem{Code: tc.code, Path: "scan0.sarif", Message: FixedDegradedMessage(tc.code)}
			if len(rep.Degraded) != 1 || rep.Degraded[0] != want || want.Message == FixedDegradedMessage("") {
				t.Fatalf("degraded=%+v want %+v", rep.Degraded, want)
			}
			if c := sarifCheck(rep); c.Status != verify.CheckStatusNotRun || c.Reason != tc.code {
				t.Fatalf("check=%+v", c)
			}
		})
	}

	in := sarifEvalInput(t, t.TempDir())
	in.SARIFInputs = LoadSARIFInputs("", []string{filepath.Join(t.TempDir(), "absent.sarif"), t.TempDir()})
	rep := Evaluate(in)
	if rep.Outcome != OutcomeError || len(rep.Degraded) != 2 || rep.Degraded[0].Code != DegradedSARIFUnreadable || rep.Degraded[1].Code != DegradedSARIFUnreadable {
		t.Fatalf("missing file and directory: outcome=%q degraded=%+v", rep.Outcome, rep.Degraded)
	}

	// A bad report must not mask a blocking finding from a good one.
	good := sarifRunDoc(`"results":[` + sarifResultJSON("r", "error", "pkg/a.go", 1) + `]`)
	rep = Evaluate(sarifEvalInput(t, t.TempDir(), `{`, good))
	if rep.Outcome != OutcomeFailure || rep.ExitCode != ExitFail || len(rep.Degraded) != 1 {
		t.Fatalf("outcome=%q exit=%d degraded=%+v, want failure", rep.Outcome, rep.ExitCode, rep.Degraded)
	}
}

func TestSARIFCompletedScanWithoutResultsPasses(t *testing.T) {
	doc := "\xef\xbb\xbf" + sarifRunDoc(`"invocations":[{"executionSuccessful":true}],"results":[]`)
	rep := Evaluate(sarifEvalInput(t, t.TempDir(), doc))
	if rep.Outcome != OutcomeSuccess || sarifCheck(rep).Status != verify.CheckStatusPassed {
		t.Fatalf("outcome=%q degraded=%+v check=%+v", rep.Outcome, rep.Degraded, sarifCheck(rep))
	}
}

func TestSARIFInactiveResults(t *testing.T) {
	cases := map[string]struct {
		props string
		want  int
	}{
		"live":                  {`"level":"error"`, 1},
		"pass":                  {`"kind":"pass"`, 0},
		"not applicable":        {`"kind":"notApplicable"`, 0},
		"gone since baseline":   {`"baselineState":"absent"`, 0},
		"suppressed":            {`"suppressions":[{"kind":"inSource"}]`, 0},
		"suppression accepted":  {`"suppressions":[{"kind":"external","status":"accepted"}]`, 0},
		"suppression rejected":  {`"suppressions":[{"kind":"external","status":"rejected"}]`, 1},
		"one still in review":   {`"suppressions":[{"status":"accepted"},{"status":"underReview"}]`, 1},
		"empty suppression set": {`"suppressions":[]`, 1},
	}
	for name, tc := range cases {
		got, err := ParseSARIF("", []byte(sarifRunDoc(`"results":[{"ruleId":"r",`+tc.props+`}]`)))
		if err != nil || len(got) != tc.want {
			t.Errorf("%s: %d results (err %v), want %d", name, len(got), err, tc.want)
		}
	}
}

func TestSARIFRuleAndSeverity(t *testing.T) {
	const doc = `{"version":"2.1.0","runs":[{"tool":{"driver":{"name":"x","rules":[
		{"id":"E1","defaultConfiguration":{"level":"error"}},
		{"id":"S1","properties":{"security-severity":7.5}},
		{"id":"S2","properties":{"security-severity":"5.0"}}]}},"results":[%s]}]}`
	cases := map[string][2]string{ // result -> rule ID, severity
		`{"ruleId":"E1"}`:                {"E1", "high"},
		`{"ruleId":"E1","level":"note"}`: {"E1", "low"},
		`{"ruleId":"E1/sub"}`:            {"E1/sub", "high"},
		`{"ruleIndex":0}`:                {"E1", "high"},
		`{"ruleIndex":99}`:               {"unknown", "medium"},
		`{"rule":{"id":"S1"}}`:           {"S1", "high"},
		`{"ruleId":"S2"}`:                {"S2", "medium"},
		`{"ruleId":"other"}`:             {"other", "medium"},
		`{"ruleId":"a|b\n<script>"}`:     {"abscript", "medium"},
		`{"ruleId":"x","properties":{"security-severity":"9"}}`:        {"x", "high"},
		`{"ruleId":"x","properties":{"security-severity":"\u0039.1"}}`: {"x", "high"},
		`{"ruleId":"x","properties":{"security-severity":null}}`:       {"x", "medium"},
		`{"ruleId":"x","properties":{"security-severity":[9]}}`:        {"x", "medium"},
	}
	for res, want := range cases {
		got, err := ParseSARIF("", []byte(fmt.Sprintf(doc, res)))
		if err != nil || len(got) != 1 {
			t.Fatalf("%s: %v %v", res, got, err)
		}
		if got[0].RuleID != want[0] || got[0].Severity != want[1] {
			t.Errorf("%s: got %s/%s want %s/%s", res, got[0].RuleID, got[0].Severity, want[0], want[1])
		}
	}
}

func TestSARIFPathResolution(t *testing.T) {
	root := filepath.Join(t.TempDir(), "my repo")
	if err := os.Mkdir(root, 0o755); err != nil {
		t.Fatal(err)
	}
	link := filepath.Join(t.TempDir(), "link")
	if err := os.Symlink(root, link); err != nil {
		t.Skipf("symlink: %v", err)
	}
	slash := filepath.ToSlash(root)
	fileURI := "file:///" + strings.TrimPrefix(strings.ReplaceAll(slash, " ", "%20"), "/")
	run := &sarifIngestRun{OriginalURIBaseIDs: map[string]sarifIngestArtifactLocation{
		"%SRCROOT%": {URI: fileURI + "/"},
		"WEB":       {URI: "web/", URIBaseID: "%SRCROOT%"},
		"MOUNT":     {URI: "file:///src/"},
		"LOOP":      {URIBaseID: "LOOP"},
	}}
	run.Artifacts = append(run.Artifacts, struct {
		Location sarifIngestArtifactLocation `json:"location"`
	}{sarifIngestArtifactLocation{URI: "pkg/indexed.go"}})
	zero, nine := 0, 9

	cases := []struct {
		loc  sarifIngestArtifactLocation
		want string
	}{
		{sarifIngestArtifactLocation{URI: "pkg/a.go"}, "pkg/a.go"},
		{sarifIngestArtifactLocation{URI: "./pkg//a%20b.go"}, "pkg/a b.go"},
		{sarifIngestArtifactLocation{URI: `pkg\win\a.go`}, "pkg/win/a.go"},
		{sarifIngestArtifactLocation{URI: fileURI + "/pkg/a.go"}, "pkg/a.go"},
		{sarifIngestArtifactLocation{URI: strings.Replace(fileURI, "file://", "file://localhost", 1) + "/pkg/a.go"}, "pkg/a.go"},
		{sarifIngestArtifactLocation{URI: slash + "/pkg/a.go"}, "pkg/a.go"},
		{sarifIngestArtifactLocation{URI: "a.go", URIBaseID: "WEB"}, "web/a.go"},
		{sarifIngestArtifactLocation{URI: "a.go", URIBaseID: "MOUNT"}, "a.go"},
		{sarifIngestArtifactLocation{URI: "a.go", URIBaseID: "LOOP"}, "a.go"},
		{sarifIngestArtifactLocation{URI: "a.go", URIBaseID: "UNDEFINED"}, "a.go"},
		{sarifIngestArtifactLocation{Index: &zero}, "pkg/indexed.go"},
		{sarifIngestArtifactLocation{Index: &nine}, ""},
		{sarifIngestArtifactLocation{}, ""},
		// Outside the repository: not a repo path under any spelling.
		{sarifIngestArtifactLocation{URI: "file:///etc/passwd"}, ""},
		{sarifIngestArtifactLocation{URI: "/etc/passwd"}, ""},
		{sarifIngestArtifactLocation{URI: fileURI + "-other/a.go"}, ""},
		{sarifIngestArtifactLocation{URI: fileURI + "/../a.go"}, ""},
		{sarifIngestArtifactLocation{URI: fileURI + "/"}, ""},
		{sarifIngestArtifactLocation{URI: "file://server/share/a.go"}, ""},
		{sarifIngestArtifactLocation{URI: "https://example.com/a.go"}, ""},
		{sarifIngestArtifactLocation{URI: "../a.go"}, ""},
		{sarifIngestArtifactLocation{URI: "%2e%2e/a.go"}, ""},
		{sarifIngestArtifactLocation{URI: "a%0Ab.go"}, ""},
	}
	for _, r := range []string{root, link} {
		resolver := newSARIFPathResolver(r)
		for _, tc := range cases {
			if got := resolver.resolve(run, tc.loc); got != tc.want {
				t.Errorf("root %s: resolve(%+v) = %q, want %q", r, tc.loc, got, tc.want)
			}
		}
	}

	win := sarifPathResolver{roots: []string{"C:/work/repo"}}
	for uri, want := range map[string]string{
		"file:///c:/work/repo/pkg/a.go": "pkg/a.go",
		"file://C:/work/repo/pkg/a.go":  "pkg/a.go",
		"file:///C%3A/work/repo/a.go":   "a.go",
		`C:\work\repo\a.go`:             "a.go",
		"D:/work/repo/a.go":             "",
	} {
		if got := win.repoPath(uri); got != want {
			t.Errorf("repoPath(%q) = %q, want %q", uri, got, want)
		}
	}
}
