package devmap

import (
	"context"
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

func TestBlastDecodesFullReportFieldsAndValidatesPaths(t *testing.T) {
	fullDoc := `{
  "change": "HEAD~1..` + blastHead + `",
  "complete": true,
  "changed_files": [{"path": "pkg/a.go", "status": {"kind": "modified"}}],
  "seeds": [
    {"file_path": "pkg/a.go", "qualified_name": "pkg/a.go::Run", "start_line": 10, "end_line": 25, "changed_lines": 7, "deletion_only": false},
    {"file_path": "pkg/a.go", "qualified_name": "pkg/a.go::Old", "start_line": 30, "end_line": 35, "changed_lines": 2, "deletion_only": true}
  ],
  "impacted": [{"distance": 1, "file_path": "cmd/main.go", "qualified_name": "cmd/main.go::main"}],
  "files": [
    {"path": "pkg/a.go", "symbols": 2, "nearest_distance": 0, "changed": true},
    {"path": "cmd/main.go", "symbols": 1, "nearest_distance": 1, "changed": false}
  ],
  "modules": [
    {"path": ".", "files": 1, "symbols": 1, "nearest_distance": 0, "changed": true, "test_signal": "changed"},
    {"path": "pkg", "files": 1, "symbols": 2, "nearest_distance": 0, "changed": true, "test_signal": "stale"},
    {"path": "cmd", "files": 1, "symbols": 1, "nearest_distance": 1, "changed": false, "test_signal": "none"}
  ],
  "tests": [{"distance": 1, "path": "pkg/a_test.go"}],
  "owners": [{"name": "Alice", "email": "alice@example.com"}],
  "unattributed": [],
  "unavailable": []
}`
	b, err := DecodeBlast([]byte(fullDoc))
	if err != nil {
		t.Fatalf("DecodeBlast(full): %v", err)
	}
	if len(b.Seeds) != 2 || b.Seeds[0].ChangedLines != 7 || b.Seeds[0].DeletionOnly || !b.Seeds[1].DeletionOnly || b.Seeds[1].ChangedLines != 2 {
		t.Fatalf("seeds = %+v", b.Seeds)
	}
	if len(b.Files) != 2 || b.Files[0].Path != "pkg/a.go" || !b.Files[0].Changed || b.Files[1].NearestDistance != 1 {
		t.Fatalf("files = %+v", b.Files)
	}
	if len(b.Modules) != 3 || b.Modules[0].Path != "." || b.Modules[0].TestSignal != "changed" || b.Modules[1].TestSignal != "stale" {
		t.Fatalf("modules = %+v", b.Modules)
	}
	if len(b.Owners) != 1 || b.Owners[0].Name != "Alice" || b.Owners[0].Email != "alice@example.com" {
		t.Fatalf("owners = %+v", b.Owners)
	}

	// Reject invalid paths in files, modules, and impacted, or missing test_signal.
	for name, mutate := range map[string]func(string) string{
		"escaping file":   func(s string) string { return strings.Replace(s, `"path": "cmd/main.go"`, `"path": "../escape.go"`, 1) },
		"escaping module": func(s string) string { return strings.Replace(s, `"path": "cmd"`, `"path": "/etc"`, 1) },
		"empty signal":    func(s string) string { return strings.Replace(s, `"test_signal": "stale"`, `"test_signal": ""`, 1) },
		"neg changed":     func(s string) string { return strings.Replace(s, `"changed_lines": 7`, `"changed_lines": -1`, 1) },
	} {
		if _, err := DecodeBlast([]byte(mutate(fullDoc))); err == nil {
			t.Errorf("%s unexpectedly decoded", name)
		}
	}
}

func TestBlastDecodesFilesModulesOwnersAndSeedDetails(t *testing.T) {
	doc := `{
  "change": "HEAD~1..` + blastHead + `",
  "complete": true,
  "changed_files": [{"path": "pkg/a/core.go", "status": {"kind": "modified"}}],
  "seeds": [
    {"qualified_name": "pkg/a/core.go::Run", "file_path": "pkg/a/core.go", "start_line": 10, "end_line": 25, "changed_lines": 7, "deletion_only": false},
    {"qualified_name": "pkg/a/core.go::Old", "file_path": "pkg/a/core.go", "start_line": 30, "end_line": 35, "changed_lines": 2, "deletion_only": true}
  ],
  "impacted": [
    {"qualified_name": "pkg/b/handler.go::Serve", "file_path": "pkg/b/handler.go", "distance": 1}
  ],
  "files": [
    {"path": "pkg/a/core.go", "symbols": 2, "nearest_distance": 0, "changed": true},
    {"path": "pkg/b/handler.go", "symbols": 1, "nearest_distance": 1, "changed": false}
  ],
  "modules": [
    {"path": "pkg/a", "files": 1, "symbols": 2, "nearest_distance": 0, "changed": true, "test_signal": "changed"},
    {"path": "pkg/b", "files": 1, "symbols": 1, "nearest_distance": 1, "changed": false, "test_signal": "stale"},
    {"path": ".", "files": 1, "symbols": 1, "nearest_distance": 2, "changed": false, "test_signal": "none"}
  ],
  "tests": [{"path": "pkg/a/core_test.go", "distance": 1}],
  "owners": [{"name": "Alice Dev", "email": "alice@example.com"}],
  "unattributed": [],
  "unavailable": []
}`
	b, err := DecodeBlast([]byte(doc))
	if err != nil {
		t.Fatalf("DecodeBlast failed: %v", err)
	}
	if len(b.Seeds) != 2 || b.Seeds[0].ChangedLines != 7 || b.Seeds[0].DeletionOnly || b.Seeds[1].ChangedLines != 2 || !b.Seeds[1].DeletionOnly {
		t.Fatalf("seeds = %+v", b.Seeds)
	}
	if len(b.Files) != 2 || b.Files[0].Path != "pkg/a/core.go" || !b.Files[0].Changed || b.Files[1].NearestDistance != 1 {
		t.Fatalf("files = %+v", b.Files)
	}
	if len(b.Modules) != 3 || b.Modules[0].TestSignal != "changed" || b.Modules[1].TestSignal != "stale" || b.Modules[2].Path != "." || b.Modules[2].TestSignal != "none" {
		t.Fatalf("modules = %+v", b.Modules)
	}
	if len(b.Owners) != 1 || b.Owners[0].Name != "Alice Dev" || b.Owners[0].Email != "alice@example.com" {
		t.Fatalf("owners = %+v", b.Owners)
	}
}

func TestBlastRefusesInvalidFilesModulesAndImpactedPaths(t *testing.T) {
	baseDoc := func(files, modules, impacted string) string {
		return `{
  "change": "HEAD~1..` + blastHead + `",
  "complete": true,
  "changed_files": [],
  "seeds": [],
  "impacted": ` + impacted + `,
  "files": ` + files + `,
  "modules": ` + modules + `,
  "tests": [],
  "owners": [],
  "unattributed": [],
  "unavailable": []
}`
	}
	cases := map[string]string{
		"traversal file":      baseDoc(`[{"path":"../secret.go","symbols":1,"nearest_distance":0,"changed":true}]`, `[]`, `[]`),
		"absolute file":       baseDoc(`[{"path":"/etc/passwd","symbols":1,"nearest_distance":0,"changed":true}]`, `[]`, `[]`),
		"backslash file":      baseDoc(`[{"path":"pkg\\a.go","symbols":1,"nearest_distance":0,"changed":true}]`, `[]`, `[]`),
		"negative file dist":  baseDoc(`[{"path":"pkg/a.go","symbols":1,"nearest_distance":-1,"changed":true}]`, `[]`, `[]`),
		"traversal module":    baseDoc(`[]`, `[{"path":"pkg/../etc","files":1,"symbols":1,"nearest_distance":0,"changed":true,"test_signal":"none"}]`, `[]`),
		"dot-prefix module":   baseDoc(`[]`, `[{"path":"./pkg","files":1,"symbols":1,"nearest_distance":0,"changed":true,"test_signal":"none"}]`, `[]`),
		"absolute module":     baseDoc(`[]`, `[{"path":"/etc","files":1,"symbols":1,"nearest_distance":0,"changed":true,"test_signal":"none"}]`, `[]`),
		"empty module":        baseDoc(`[]`, `[{"path":"","files":1,"symbols":1,"nearest_distance":0,"changed":true,"test_signal":"none"}]`, `[]`),
		"traversal impacted":  baseDoc(`[]`, `[]`, `[{"file_path":"../x.go","qualified_name":"x::F","distance":1}]`),
		"negative impacted":   baseDoc(`[]`, `[]`, `[{"file_path":"pkg/x.go","qualified_name":"x::F","distance":-1}]`),
		"empty impacted name": baseDoc(`[]`, `[]`, `[{"file_path":"pkg/x.go","qualified_name":"","distance":1}]`),
	}
	for name, doc := range cases {
		if b, err := DecodeBlast([]byte(doc)); err == nil {
			t.Errorf("%s decoded unexpectedly: %+v", name, b)
		}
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
