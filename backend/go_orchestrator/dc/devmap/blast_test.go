package devmap

import (
	"context"
	"os"
	"strings"
	"testing"
)

const blastHead = "75bdac7d597816b990ff910a198e69784e0326f2"

// blastDoc is the shape `devmap blast --since <rev> --json` emits, with only
// what a decision rests on. The field names are copied from a real run; the
// live contract test below is what keeps them honest.
func blastDoc(unavailable, unattributed string) string {
	return `{
  "change": "HEAD~3..` + blastHead + `",
  "complete": false,
  "changed_files": [{"path": "rust/dc-grep/src/index.rs", "status": {"kind": "modified"}, "ranges": [{"start_line": 1, "end_line": 2, "deletion_only": false}]}],
  "files": [], "modules": [], "owners": [],
  "impacted": [{"distance": 1, "file_path": "rust/dc-grep/src/bin/dcgrep.rs", "qualified_name": "rust/dc-grep/src/bin/dcgrep.rs::rank", "confidence": 0.85}],
  "seeds": [{"changed_lines": 3, "deletion_only": false, "end_line": 9, "file_path": "rust/dc-grep/src/index.rs", "qualified_name": "rust/dc-grep/src/index.rs::open", "start_line": 4}],
  "tests": [{"distance": 0, "path": "rust/dc-grep/src/index.rs"}, {"distance": 2, "path": "rust/dc-grep/tests/walk.rs"}],
  "unattributed": ` + unattributed + `,
  "unavailable": ` + unavailable + `
}`
}

const (
	limitIncomplete = `[{"depth": 3, "kind": "impact_incomplete", "reached": 238}]`
	rangeUnplaced   = `[{"end_line": 53, "path": "rust/dc-grep/src/lib.rs", "start_line": 53, "reason": {"kind": "outside_every_symbol", "lines_away": 18, "nearest_symbol": "rust/dc-grep/src/lib.rs::SCHEMA_VERSION"}}]`
)

func TestBlastDecodesEveryFieldADecisionRestsOn(t *testing.T) {
	b, err := DecodeBlast([]byte(blastDoc(`[{"kind": "change_unattributed", "lines": 16, "ranges": 3}, {"depth": 3, "kind": "impact_incomplete", "reached": 238}]`, rangeUnplaced)))
	if err != nil {
		t.Fatal(err)
	}
	if b.Complete || b.Head() != blastHead {
		t.Errorf("complete=%t head=%q", b.Complete, b.Head())
	}
	if len(b.Seeds) != 1 || b.Seeds[0].QualifiedName != "rust/dc-grep/src/index.rs::open" || b.Seeds[0].StartLine != 4 {
		t.Errorf("seeds = %+v", b.Seeds)
	}
	if len(b.Tests) != 2 || b.Tests[1].Path != "rust/dc-grep/tests/walk.rs" || b.Tests[1].Distance != 2 {
		t.Errorf("tests = %+v", b.Tests)
	}
	if len(b.ChangedFiles) != 1 || b.ChangedFiles[0].Status != "modified" || len(b.Impacted) != 1 || b.Impacted[0].Confidence != 0.85 {
		t.Errorf("changed=%+v impacted=%+v", b.ChangedFiles, b.Impacted)
	}
	if len(b.Unattributed) != 1 || b.Unattributed[0].Reason != "outside_every_symbol" ||
		b.Unattributed[0].NearestSymbol != "rust/dc-grep/src/lib.rs::SCHEMA_VERSION" {
		t.Errorf("unattributed = %+v", b.Unattributed)
	}
	if len(b.Unavailable) != 2 || b.Unavailable[0].Kind != "change_unattributed" || *b.Unavailable[0].Lines != 16 || *b.Unavailable[0].Ranges != 3 {
		t.Fatalf("unavailable = %+v", b.Unavailable)
	}
	if u := b.Unavailable[1]; u.Kind != "impact_incomplete" || *u.Depth != 3 || *u.Reached != 238 || !strings.Contains(string(u.Raw), "impact_incomplete") {
		t.Errorf("impact_incomplete = %+v", u)
	}
}

func TestBlastDecodesNonSymbolKind(t *testing.T) {
	doc := blastDoc("[]", `[
		{"end_line": 3, "path": "rust/dc-grep/src/lib.rs", "start_line": 1, "reason": {"kind": "outside_every_symbol", "non_symbol_kind": "whitespace"}},
		{"end_line": 6, "path": "rust/dc-grep/src/lib.rs", "start_line": 4, "reason": {"kind": "outside_every_symbol", "non_symbol_kind": "comment"}},
		{"end_line": 9, "path": "rust/dc-grep/src/lib.rs", "start_line": 7, "reason": {"kind": "outside_every_symbol", "non_symbol_kind": "import"}}
	]`)
	b, err := DecodeBlast([]byte(doc))
	if err != nil {
		t.Fatal(err)
	}
	want := []string{"whitespace", "comment", "import"}
	if len(b.Unattributed) != len(want) {
		t.Fatalf("len(unattributed) = %d, want %d", len(b.Unattributed), len(want))
	}
	for i, w := range want {
		if b.Unattributed[i].NonSymbolKind != w {
			t.Errorf("unattributed[%d].NonSymbolKind = %q, want %q", i, b.Unattributed[i].NonSymbolKind, w)
		}
	}
}

// Go fills an absent field with its zero value and says nothing, so a blast
// with no `unavailable` key would decode to "nothing is missing". Every key a
// decision rests on is required, and null is absent.
func TestBlastWithoutItsCompletenessEnvelopeIsRefused(t *testing.T) {
	for _, key := range []string{"change", "complete", "changed_files", "seeds", "impacted", "tests", "unattributed", "unavailable"} {
		for _, replace := range []string{"", "null"} {
			doc := blastDoc(limitIncomplete, "[]")
			needle := `"` + key + `":`
			at := strings.Index(doc, needle)
			if at < 0 {
				t.Fatalf("fixture lacks %s", key)
			}
			// Cut the key's whole value out of the document.
			end := at + len(needle)
			depth := 0
			for ; end < len(doc); end++ {
				c := doc[end]
				if c == '[' || c == '{' {
					depth++
				}
				if c == ']' || c == '}' {
					depth--
				}
				if depth == 0 && (c == ',' || c == '}') {
					break
				}
			}
			mutated := doc[:at] + replaceWith(key, replace) + doc[end:]
			if _, err := DecodeBlast([]byte(mutated)); err == nil {
				t.Errorf("a blast with %s %q decoded", key, replace)
			}
		}
	}
}

func replaceWith(key, replace string) string {
	if replace == "" {
		return `"x_` + key + `": 0`
	}
	return `"` + key + `": null`
}

func TestBlastRefusesAnythingThatIsNotAnIdentifiedRepositoryPath(t *testing.T) {
	for name, mutate := range map[string]func(string) string{
		"absolute test": func(d string) string { return strings.Replace(d, `"rust/dc-grep/tests/walk.rs"`, `"/etc/passwd"`, 1) },
		"dotdot test": func(d string) string {
			return strings.Replace(d, `"rust/dc-grep/tests/walk.rs"`, `"rust/../../x.rs"`, 1)
		},
		"backslash test": func(d string) string { return strings.Replace(d, `"rust/dc-grep/tests/walk.rs"`, `"rust\\x.rs"`, 1) },
		"empty seed":     func(d string) string { return strings.Replace(d, `"rust/dc-grep/src/index.rs::open"`, `""`, 1) },
		"empty changed": func(d string) string {
			return strings.Replace(d, `"path": "rust/dc-grep/src/index.rs", "status"`, `"path": "", "status"`, 1)
		},
		"no status": func(d string) string { return strings.Replace(d, `"status": {"kind": "modified"}`, `"status": {}`, 1) },
		"kindless limit": func(d string) string {
			return strings.Replace(d, `"kind": "impact_incomplete"`, `"what": "impact_incomplete"`, 1)
		},
		"not an object":     func(string) string { return `[1]` },
		"not json":          func(string) string { return `devmap: error` },
		"empty":             func(string) string { return `` },
		"negative distance": func(d string) string { return strings.Replace(d, `"distance": 2`, `"distance": -2`, 1) },
	} {
		if _, err := DecodeBlast([]byte(mutate(blastDoc(limitIncomplete, "[]")))); err == nil {
			t.Errorf("%s decoded", name)
		}
	}
	// Unattributed entries carry their own checks.
	if _, err := DecodeBlast([]byte(blastDoc(limitIncomplete, `[{"path": "a.rs", "start_line": 1, "end_line": 1}]`))); err == nil {
		t.Error("an unattributed range with no reason decoded")
	}
	if _, err := DecodeBlast([]byte(blastDoc(limitIncomplete, `[{"path": "a.rs", "start_line": 0, "end_line": 0, "reason": {"kind": "file_renamed", "from": "../escape.rs"}}]`))); err == nil {
		t.Error("a file_renamed entry with traversal from path decoded")
	}
}

func TestBlastDecodesNoPostImageLinesStatusAndFileRenamedFrom(t *testing.T) {
	unattrib := `[
		{"path": "rust/ca/src/gone.rs", "start_line": 0, "end_line": 0, "reason": {"kind": "no_post_image_lines", "status": "deleted"}},
		{"path": "assets/logo.png", "start_line": 0, "end_line": 0, "reason": {"kind": "no_post_image_lines", "status": "binary"}},
		{"path": "rust/ca/src/new.rs", "start_line": 0, "end_line": 0, "reason": {"kind": "file_renamed", "from": "rust/ca/src/old.rs"}}
	]`
	b, err := DecodeBlast([]byte(blastDoc(`[{"kind": "change_unattributed", "lines": 3, "ranges": 3}]`, unattrib)))
	if err != nil {
		t.Fatal(err)
	}
	if len(b.Unattributed) != 3 {
		t.Fatalf("unattributed = %+v", b.Unattributed)
	}
	if got := b.Unattributed[0]; got.Reason != "no_post_image_lines" || got.Status != "deleted" {
		t.Errorf("deleted entry = %+v", got)
	}
	if got := b.Unattributed[1]; got.Reason != "no_post_image_lines" || got.Status != "binary" {
		t.Errorf("binary entry = %+v", got)
	}
	if got := b.Unattributed[2]; got.Reason != "file_renamed" || got.From != "rust/ca/src/old.rs" {
		t.Errorf("renamed entry = %+v", got)
	}
}

func TestAnUnknownLimitKindDecodesAndIsKeptVerbatim(t *testing.T) {
	b, err := DecodeBlast([]byte(blastDoc(`[{"kind": "a_kind_from_a_newer_devmap", "extra": 7}]`, "[]")))
	if err != nil {
		t.Fatalf("a producer upgrade must not fail the decode: %v", err)
	}
	if len(b.Unavailable) != 1 || b.Unavailable[0].Kind != "a_kind_from_a_newer_devmap" || !strings.Contains(string(b.Unavailable[0].Raw), `"extra": 7`) {
		t.Errorf("unavailable = %+v", b.Unavailable)
	}
}

func TestBlastHeadIsTheFullCommitAfterTheRangeOrEmpty(t *testing.T) {
	for change, want := range map[string]string{
		"HEAD~3.." + blastHead:             blastHead,
		blastHead + ".." + blastHead:       blastHead,
		"rust/dc-store/src/lib.rs:1-300":   "",
		"HEAD~3..HEAD":                     "",
		"a.." + strings.ToUpper(blastHead): "",
		"":                                 "",
	} {
		if got := (&Blast{Change: change}).Head(); got != want {
			t.Errorf("Head(%q) = %q, want %q", change, got, want)
		}
	}
}

func TestClientBlastAsksForTheRevisionAsOneArgumentAndDecodes(t *testing.T) {
	c := fake(t, map[string]string{"blast": blastDoc(limitIncomplete, "[]")})
	b, err := c.Blast(context.Background(), "origin/main")
	if err != nil {
		t.Fatal(err)
	}
	if len(b.Seeds) != 1 || b.Unavailable[0].Kind != "impact_incomplete" {
		t.Errorf("blast = %+v", b)
	}
}

func TestClientBlastRefusesARevisionThatCouldBeAFlag(t *testing.T) {
	c := fake(t, map[string]string{"blast": blastDoc(limitIncomplete, "[]")})
	for _, since := range []string{"", "-x", "--at", "a\nb"} {
		if _, err := c.Blast(context.Background(), since); err == nil {
			t.Errorf("Blast(%q) ran", since)
		}
	}
}

func TestClientBlastFailsRatherThanReturningAnEmptyAnswer(t *testing.T) {
	// A producer that answers with something else is an error, not an empty blast.
	c := fake(t, map[string]string{"blast": `{"seeds": []}`})
	if _, err := c.Blast(context.Background(), "HEAD~1"); err == nil {
		t.Error("a blast with no envelope was accepted")
	}
	c = fake(t, map[string]string{"blast": `devmap: no index`})
	if _, err := c.Blast(context.Background(), "HEAD~1"); err == nil {
		t.Error("unparseable output was accepted")
	}
}

func TestBlastImpactedConfidenceValidation(t *testing.T) {
	for _, valid := range []string{"0", "0.25", "1"} {
		doc := strings.Replace(blastDoc(limitIncomplete, "[]"), `"confidence": 0.85`, `"confidence": `+valid, 1)
		b, err := DecodeBlast([]byte(doc))
		if err != nil {
			t.Errorf("valid confidence %s failed: %v", valid, err)
			continue
		}
		if len(b.Impacted) != 1 {
			t.Fatalf("impacted = %+v", b.Impacted)
		}
	}
	// Legacy host-contract-v2 producers omit per-row confidence; decode cleanly as 1.0.
	omitted := strings.Replace(blastDoc(limitIncomplete, "[]"), `, "confidence": 0.85`, ``, 1)
	b, err := DecodeBlast([]byte(omitted))
	if err != nil {
		t.Fatalf("omitted confidence should decode cleanly for v2 compatibility: %v", err)
	}
	if len(b.Impacted) != 1 || b.Impacted[0].Confidence != 1.0 {
		t.Errorf("omitted confidence decoded as %+v, want Confidence=1.0", b.Impacted)
	}
	for name, mutate := range map[string]func(string) string{
		"null confidence": func(d string) string {
			return strings.Replace(d, `"confidence": 0.85`, `"confidence": null`, 1)
		},
		"non-numeric confidence": func(d string) string {
			return strings.Replace(d, `"confidence": 0.85`, `"confidence": "high"`, 1)
		},
		"negative confidence": func(d string) string {
			return strings.Replace(d, `"confidence": 0.85`, `"confidence": -0.01`, 1)
		},
		"greater than one": func(d string) string {
			return strings.Replace(d, `"confidence": 0.85`, `"confidence": 1.01`, 1)
		},
	} {
		if _, err := DecodeBlast([]byte(mutate(blastDoc(limitIncomplete, "[]")))); err == nil {
			t.Errorf("%s decoded", name)
		}
	}
}

func TestBlastDecodesWalkCaveats(t *testing.T) {
	base := blastDoc("[]", "[]")
	withCaveats := strings.Replace(base, `"unavailable": []`, `"unavailable": [],
  "walk_caveats": [
    {"kind": "isolated_seeds", "message": "2 indexed seed(s) have no inbound callers", "seed_count": 2},
    {"kind": "unresolved_namesakes", "message": "ambiguous helper name"}
  ]`, 1)
	b, err := DecodeBlast([]byte(withCaveats))
	if err != nil {
		t.Fatalf("DecodeBlast with walk_caveats failed: %v", err)
	}
	if len(b.WalkCaveats) != 2 {
		t.Fatalf("walk_caveats = %+v, want 2 entries", b.WalkCaveats)
	}
	if b.WalkCaveats[0].Kind != "isolated_seeds" || b.WalkCaveats[0].SeedCount == nil || *b.WalkCaveats[0].SeedCount != 2 {
		t.Errorf("walk_caveats[0] = %+v", b.WalkCaveats[0])
	}
	if b.WalkCaveats[1].Kind != "unresolved_namesakes" || b.WalkCaveats[1].SeedCount != nil || b.WalkCaveats[1].Message != "ambiguous helper name" {
		t.Errorf("walk_caveats[1] = %+v", b.WalkCaveats[1])
	}
	// Omitting walk_caveats remains valid (Rust skips serializing empty vecs).
	plain, err := DecodeBlast([]byte(base))
	if err != nil {
		t.Fatalf("DecodeBlast without walk_caveats failed: %v", err)
	}
	if len(plain.WalkCaveats) != 0 {
		t.Errorf("expected empty walk_caveats, got %+v", plain.WalkCaveats)
	}
}

func TestBlastDecodesTheProducersReasonAndFound(t *testing.T) {
	const reason = "inbound walk stopped at depth 3"
	b, err := DecodeBlast([]byte(blastDoc(`[
    {"kind": "impact_incomplete", "depth": 3, "reached": 42, "reason": "`+reason+`"},
    {"kind": "affected_tests_incomplete", "found": 2, "reason": "`+reason+`"},
    {"kind": "impact_incomplete", "depth": 3, "reached": 10},
    {"kind": "affected_tests_incomplete", "found": 0, "reason": null}
  ]`, "[]")))
	if err != nil {
		t.Fatal(err)
	}
	u := b.Unavailable
	if len(u) != 4 || u[0].Reason != reason || u[0].Found != nil || *u[0].Reached != 42 {
		t.Fatalf("impact_incomplete = %+v", u)
	}
	if u[1].Reason != reason || u[1].Found == nil || *u[1].Found != 2 {
		t.Errorf("affected_tests_incomplete = %+v", u[1])
	}
	if u[2].Reason != "" || u[2].Found != nil {
		t.Errorf("an entry without a reason decoded as %+v", u[2])
	}
	if u[3].Reason != "" || u[3].Found == nil || *u[3].Found != 0 {
		t.Errorf("a null reason decoded as %+v", u[3])
	}
	// The classification carries both to whoever prints the signal.
	sigs := b.ClassifyCompleteness().Signals
	if len(sigs) != 4 || sigs[0].Reason != reason || sigs[1].Reason != reason || sigs[1].Found == nil || *sigs[1].Found != 2 {
		t.Errorf("signals = %+v", sigs)
	}
}

// The reason only explains a limit, so a producer that spells it another way
// must cost the explanation, never the limit or the whole answer.
func TestAReasonOfAnotherShapeLosesTheExplanationNotTheLimit(t *testing.T) {
	b, err := DecodeBlast([]byte(blastDoc(`[
    {"kind": "impact_incomplete", "depth": 3, "reached": 1, "reason": {"code": 7}},
    {"kind": "new_future_limit", "found": "many", "reason": ["a", "b"]}
  ]`, "[]")))
	if err != nil {
		t.Fatal(err)
	}
	for i, kind := range []string{"impact_incomplete", "new_future_limit"} {
		if u := b.Unavailable[i]; u.Kind != kind || u.Reason != "" || u.Found != nil || len(u.Raw) == 0 {
			t.Errorf("unavailable[%d] = %+v", i, u)
		}
	}
	if sig := b.ClassifyCompleteness().Signals[1]; sig.Class != BlastSignalHardFailure {
		t.Errorf("the unknown limit classified as %+v, want a hard failure", sig)
	}
}

func TestBlastReasonTextIsOneBoundedPrintableLine(t *testing.T) {
	for in, want := range map[string]string{
		"":                          "",
		" \n\t ":                    "",
		"stopped at depth 3":        "stopped at depth 3",
		"a\r\n::error::b\x1b[31m c": "a ::error::b [31m c",
		"a\xffb\u202ec\x00d":        "a b c d",
		strings.Repeat("é", maxBlastReasonRunes):     strings.Repeat("é", maxBlastReasonRunes),
		strings.Repeat("é", maxBlastReasonRunes+500): strings.Repeat("é", maxBlastReasonRunes) + "...",
	} {
		if got := BlastReasonText(in); got != want {
			t.Errorf("BlastReasonText(%q) = %q, want %q", in, got, want)
		}
	}
}

func TestClientBlastPassesADepthOnlyWhenOneIsAsked(t *testing.T) {
	for _, tc := range []struct {
		name string
		ask  func(*Client) (*Blast, error)
		want string
	}{
		{"Blast", func(c *Client) (*Blast, error) { return c.Blast(context.Background(), "HEAD~1") }, "blast --since HEAD~1"},
		{"zero", func(c *Client) (*Blast, error) { return c.BlastWithDepth(context.Background(), "HEAD~1", 0) }, "blast --since HEAD~1"},
		{"five", func(c *Client) (*Blast, error) { return c.BlastWithDepth(context.Background(), "HEAD~1", 5) }, "blast --since HEAD~1 --depth 5"},
		{"max", func(c *Client) (*Blast, error) {
			return c.BlastWithDepth(context.Background(), "HEAD~1", MaxBlastDepth)
		}, "blast --since HEAD~1 --depth 64"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			c, argv := recording(t, map[string]string{"blast": blastDoc(limitIncomplete, "[]")})
			if _, err := tc.ask(c); err != nil {
				t.Fatal(err)
			}
			call := strings.Join(find(t, invocations(t, argv), "blast"), " ")
			if !strings.Contains(call, tc.want) || strings.Contains(call, "--depth") != strings.Contains(tc.want, "--depth") {
				t.Errorf("argv %q, want it to hold %q", call, tc.want)
			}
		})
	}
}

func TestClientBlastRefusesADepthTheProducerWould(t *testing.T) {
	c, argv := recording(t, map[string]string{"blast": blastDoc(limitIncomplete, "[]")})
	for _, depth := range []int{-1, MaxBlastDepth + 1} {
		if _, err := c.BlastWithDepth(context.Background(), "HEAD~1", depth); err == nil || !strings.Contains(err.Error(), "--depth") {
			t.Errorf("BlastWithDepth(%d) err = %v, want a refusal naming --depth", depth, err)
		}
	}
	if _, err := os.Stat(argv); !os.IsNotExist(err) {
		t.Errorf("devmap ran for a refused depth (stat err = %v)", err)
	}
}

// rollUpDoc is blastDoc with its empty files, modules and seeds replaced.
func rollUpDoc(files, modules, seeds string) string {
	doc := blastDoc("[]", "[]")
	doc = strings.Replace(doc, `"files": [], "modules": [],`, `"files": `+files+`, "modules": `+modules+`,`, 1)
	at := strings.Index(doc, `"seeds": `)
	end := at + strings.Index(doc[at:], "\n")
	return doc[:at] + `"seeds": ` + seeds + "," + doc[end:]
}

func TestBlastDecodesFileAndModuleRollUpsAndSeedDetail(t *testing.T) {
	b, err := DecodeBlast([]byte(rollUpDoc(
		`[{"path":"pkg/a/core.go","symbols":2,"nearest_distance":0,"changed":true},{"path":"main.go","symbols":1,"nearest_distance":2,"changed":false}]`,
		`[{"path":"pkg/a","files":1,"symbols":2,"nearest_distance":0,"changed":true,"test_signal":"stale"},
		  {"path":".","files":1,"symbols":1,"nearest_distance":2,"changed":false,"test_signal":"none"},
		  {"path":"c","files":1,"symbols":1,"nearest_distance":2,"changed":false,"test_signal":"changed"},
		  {"path":"d","files":1,"symbols":0,"nearest_distance":0,"changed":true,"test_signal":"na"},
		  {"path":"e","files":1,"symbols":1,"nearest_distance":1,"changed":false,"test_signal":"a_later_signal"},
		  {"path":"f","files":1,"symbols":1,"nearest_distance":1,"changed":false}]`,
		`[{"qualified_name":"pkg/a/core.go::Old","file_path":"pkg/a/core.go","start_line":3,"end_line":5,"changed_lines":2,"deletion_only":true}]`)))
	if err != nil {
		t.Fatal(err)
	}
	if len(b.Files) != 2 || b.Files[0] != (BlastFile{Path: "pkg/a/core.go", Symbols: 2, Changed: true}) || b.Files[1].NearestDistance != 2 {
		t.Errorf("files = %+v", b.Files)
	}
	want := []string{"pkg/a=stale", ".=none", "c=changed", "d=na", "e=unavailable", "f=unavailable"}
	var got []string
	for _, m := range b.Modules {
		got = append(got, m.Path+"="+m.TestSignal)
	}
	if strings.Join(got, " ") != strings.Join(want, " ") {
		t.Errorf("modules = %v, want %v", got, want)
	}
	if len(b.Seeds) != 1 || b.Seeds[0].ChangedLines != 2 || !b.Seeds[0].DeletionOnly {
		t.Errorf("seeds = %+v", b.Seeds)
	}
}

func TestBlastDecodesWithoutTheRollUps(t *testing.T) {
	doc := strings.Replace(blastDoc("[]", "[]"), `"files": [], "modules": [],`, "", 1)
	doc = strings.Replace(doc, `"changed_lines": 3, "deletion_only": false, "end_line": 9`, `"end_line": 9`, 1)
	if strings.Contains(doc, `"modules"`) || strings.Contains(doc, `"changed_lines"`) {
		t.Fatalf("the fixture still holds the optional keys:\n%s", doc)
	}
	b, err := DecodeBlast([]byte(doc))
	if err != nil {
		t.Fatal(err)
	}
	if b.Files != nil || b.Modules != nil || b.Seeds[0].ChangedLines != 0 {
		t.Errorf("files=%+v modules=%+v seeds=%+v", b.Files, b.Modules, b.Seeds)
	}
}

func TestBlastRefusesUnusableRollUps(t *testing.T) {
	file := func(path, tail string) string {
		return rollUpDoc(`[{"path":"`+path+`","changed":true,`+tail+`}]`, "[]", "[]")
	}
	module := func(path, tail string) string {
		return rollUpDoc("[]", `[{"path":"`+path+`","test_signal":"none",`+tail+`}]`, "[]")
	}
	const ok = `"symbols":1,"nearest_distance":0`
	for name, doc := range map[string]string{
		"file traversal":           file("../x.go", ok),
		"file absolute":            file("/etc/passwd", ok),
		"file backslash":           file(`pkg\\a.go`, ok),
		"file at root dir":         file(".", ok),
		"file negative symbols":    file("a.go", `"symbols":-1,"nearest_distance":0`),
		"file negative distance":   file("a.go", `"symbols":1,"nearest_distance":-1`),
		"module traversal":         module("pkg/../etc", ok),
		"module dot prefix":        module("./pkg", ok),
		"module absolute":          module("/etc", ok),
		"module empty":             module("", ok),
		"module negative distance": module("pkg", `"files":1,"nearest_distance":-1`),
		"module negative files":    module("pkg", `"files":-1,"nearest_distance":0`),
		"seed negative lines":      rollUpDoc("[]", "[]", `[{"qualified_name":"a.go::F","file_path":"a.go","changed_lines":-1}]`),
	} {
		if b, err := DecodeBlast([]byte(doc)); err == nil {
			t.Errorf("%s decoded: %+v", name, b)
		} else if strings.Contains(err.Error(), "unparseable") {
			t.Errorf("%s: the fixture is not valid JSON: %v", name, err)
		}
	}
}
