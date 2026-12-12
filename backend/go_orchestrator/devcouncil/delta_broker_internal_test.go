package devcouncil

import (
	"errors"
	"io"
	"strings"
	"testing"
)

// failAfter yields data and then fails, like a disk read that errors partway
// through the ledger.
type failAfter struct {
	data io.Reader
	err  error
}

func (f *failAfter) Read(p []byte) (int, error) {
	n, err := f.data.Read(p)
	if err == io.EOF {
		return n, f.err
	}
	return n, err
}

// A read that fails partway must fail the load. Indexing the frames read so
// far and carrying on would restart the sequence below frames already on disk.
func TestDeltaLedgerLoadReturnsMidReadFailure(t *testing.T) {
	boom := errors.New("input/output error")
	for name, data := range map[string]string{
		"between lines": `{"seq":1,"space_id":"s"}` + "\n" + `{"seq":2,"space_id":"s"}` + "\n",
		"inside a line": `{"seq":1,"space_id":"s"}` + "\n" + `{"seq":2,"spa`,
		"before any":    "",
	} {
		t.Run(name, func(t *testing.T) {
			l := &DeltaLedger{bySpace: map[string][]DeltaFrame{}, nextSeq: map[string]uint64{}}
			_, err := l.load(&failAfter{data: strings.NewReader(data), err: boom})
			if !errors.Is(err, boom) {
				t.Fatalf("load error = %v, want the read failure", err)
			}
		})
	}
}

func TestDeltaLedgerLoadReportsLineBoundary(t *testing.T) {
	for data, want := range map[string]bool{
		"":                                  true,
		`{"seq":1,"space_id":"s"}` + "\n":   true,
		`{"seq":1,"space_id":"s"}` + "\r\n": true,
		`{"seq":1,"space_id":"s"}`:          false,
		`{"seq":1,"space_id":"s"}` + "\n{":  false,
		"\n":                                true,
	} {
		l := &DeltaLedger{bySpace: map[string][]DeltaFrame{}, nextSeq: map[string]uint64{}}
		got, err := l.load(strings.NewReader(data))
		if err != nil {
			t.Fatalf("load(%q): %v", data, err)
		}
		if got != want {
			t.Errorf("load(%q) ends on a line boundary = %v, want %v", data, got, want)
		}
	}
}

func TestOwnershipPathKey(t *testing.T) {
	for in, want := range map[string]string{
		"":                "",
		".":               ".",
		"./":              ".",
		"a/b.go":          "a/b.go",
		"./a/b.go":        "a/b.go",
		"a//b.go":         "a/b.go",
		"a/./b.go":        "a/b.go",
		"a/x/../b.go":     "a/b.go",
		"a/b.go/":         "a/b.go",
		`a\b.go`:          "a/b.go",
		`.\a\x\..\b.go`:   "a/b.go",
		"../a/b.go":       "../a/b.go",
		"/a/b.go":         "/a/b.go",
		" a/b.go":         " a/b.go",
		"A/b.go":          "A/b.go",
		"a/.../..b/c..go": "a/.../..b/c..go",
	} {
		if got := ownershipPathKey(in); got != want {
			t.Errorf("ownershipPathKey(%q) = %q, want %q", in, got, want)
		}
	}
}

// Every path the publishing peer agrees to digest is already in key form, so
// the digest this side computes for it is the digest the peer sent. The rule
// here is the peer's own (Waylode's validate_rel_path): no backslash, no NUL,
// and no empty, "." or ".." segment.
func TestOwnershipPathKeyLeavesPublishablePathsAlone(t *testing.T) {
	publishable := func(p string) bool {
		if p == "" || strings.ContainsAny(p, "\\\x00") {
			return false
		}
		for _, part := range strings.Split(p, "/") {
			if part == "" || part == "." || part == ".." {
				return false
			}
		}
		return true
	}
	segments := []string{"", ".", "..", "a", "...", ".b", "c.", "d e", "..f", "g.."}
	checked := 0
	for _, x := range segments {
		for _, y := range segments {
			for _, z := range segments {
				for _, p := range []string{x, x + "/" + y, x + "/" + y + "/" + z} {
					if !publishable(p) {
						continue
					}
					checked++
					if got := ownershipPathKey(p); got != p {
						t.Errorf("ownershipPathKey(%q) = %q: a path the peer digests as written was rewritten, so its digest no longer matches", p, got)
					}
				}
			}
		}
	}
	if checked == 0 {
		t.Fatal("no publishable path was checked")
	}
}
