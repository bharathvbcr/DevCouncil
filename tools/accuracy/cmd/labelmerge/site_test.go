package main

import (
	"strings"
	"testing"
)

// Recall is counted per site (owner ruling 2026-11-29): a labeller emits one
// row per call site with `site` = `<rel>:<start>-<end>`, and the merge keys
// recall on it.

func sited(caller, name, truth, site string) string {
	return `{"language":"go","construct":"plain","caller":"` + caller + `","name":"` + name +
		`","truth":"` + truth + `","site":"` + site + `"}`
}

// Two calls of one name in one function are two sites, both kept. Keyed on
// (caller, name) + truth they were one "duplicate" and the file was refused.
func TestTwoCallsOfOneNameAtTwoSitesAreBothKept(t *testing.T) {
	dir := write(t, map[string]string{
		"labels-go.json": `{"recall":[` + sited("a.go::F", "G", "a.go::G", "a.go:10-13") + `,` +
			sited("a.go::F", "G", "a.go::G", "a.go:20-23") + `]}`,
	})
	out, counts, err := Merge(dir, Options{})
	if err != nil {
		t.Fatal(err)
	}
	if counts["go"] != 2 || !strings.Contains(string(out), "a.go:10-13") || !strings.Contains(string(out), "a.go:20-23") {
		t.Fatalf("counts=%v\n%s", counts, out)
	}
}

// One site says one thing: two rows at the same site in one file are refused,
// even when they name different truths (which (caller, name) + truth allowed).
func TestTwoRowsAtOneSiteInOneFileAreRefused(t *testing.T) {
	for name, second := range map[string]string{
		"other truth": sited("a.go::F", "G", "a.go::H", "a.go:10-13"),
		"other name":  sited("a.go::F", "H", "a.go::H", "a.go:10-13"),
		"same row":    sited("a.go::F", "G", "a.go::G", "a.go:10-13"),
	} {
		dir := write(t, map[string]string{
			"labels-go.json": `{"recall":[` + sited("a.go::F", "G", "a.go::G", "a.go:10-13") + `,` + second + `]}`,
		})
		if out, _, err := Merge(dir, Options{}); err == nil {
			t.Errorf("%s: two rows at site a.go:10-13 were merged:\n%s", name, out)
		} else if !strings.Contains(err.Error(), "a.go:10-13") {
			t.Errorf("%s: error %q does not name the site", name, err)
		}
	}
}

// Across rounds a site is compared like any other: equal rows are one entry,
// different rows are a conflict naming both files.
func TestOneSiteAcrossRoundsIsKeptOnceOrRefused(t *testing.T) {
	row := sited("a.go::F", "G", "a.go::G", "a.go:10-13")
	dir := write(t, map[string]string{
		"labels-go.json":    `{"recall":[` + row + `]}`,
		"labels-go-r2.json": `{"recall":[` + row + `]}`,
	})
	if _, counts, err := Merge(dir, Options{}); err != nil || counts["go"] != 1 {
		t.Fatalf("identical site across rounds: counts=%v err=%v", counts, err)
	}
	dir = write(t, map[string]string{
		"labels-go.json":    `{"recall":[` + row + `]}`,
		"labels-go-r2.json": `{"recall":[` + sited("a.go::F", "G", "a.go::H", "a.go:10-13") + `]}`,
	})
	_, _, err := Merge(dir, Options{})
	if err == nil {
		t.Fatal("one site labelled with two truths in two rounds was merged")
	}
	for _, want := range []string{"labels-go.json", "labels-go-r2.json", "a.go:10-13"} {
		if !strings.Contains(err.Error(), want) {
			t.Errorf("error %q does not name %q", err, want)
		}
	}
}

// A language's recall is counted one way: per site or per (caller, name). A
// sited row beside an unsited one, in one file or across rounds, would count
// one call twice, so it is refused.
func TestSitedAndUnsitedRecallInOneLanguageAreRefused(t *testing.T) {
	unsited := `{"language":"go","construct":"plain","caller":"a.go::F","name":"G","truth":"a.go::G"}`
	for name, files := range map[string]map[string]string{
		"one file": {"labels-go.json": `{"recall":[` + sited("a.go::F", "G", "a.go::G", "a.go:10-13") + `,` + unsited + `]}`},
		"two rounds": {
			"labels-go.json":    `{"recall":[` + sited("a.go::F", "G", "a.go::G", "a.go:10-13") + `]}`,
			"labels-go-r2.json": `{"recall":[` + unsited + `]}`,
		},
	} {
		if out, _, err := Merge(write(t, files), Options{}); err == nil {
			t.Errorf("%s: sited and unsited go recall merged:\n%s", name, out)
		}
	}
	// Another language may still be unsited.
	files := map[string]string{
		"labels-go.json":     `{"recall":[` + sited("a.go::F", "G", "a.go::G", "a.go:10-13") + `]}`,
		"labels-python.json": `{"recall":[{"language":"python","construct":"plain","caller":"a.py::f","name":"g","truth":"a.py::g"}]}`,
	}
	if _, _, err := Merge(write(t, files), Options{}); err != nil {
		t.Errorf("a sited language beside an unsited one was refused: %v", err)
	}
}

// A site is `<rel>:<start>-<end>` in the caller's own file, with start < end.
func TestAMalformedSiteIsRefused(t *testing.T) {
	for name, row := range map[string]string{
		"no range":       sited("a.go::F", "G", "a.go::G", "a.go"),
		"empty range":    sited("a.go::F", "G", "a.go::G", "a.go:13-13"),
		"reversed range": sited("a.go::F", "G", "a.go::G", "a.go:13-10"),
		"not a number":   sited("a.go::F", "G", "a.go::G", "a.go:1x-13"),
		"negative":       sited("a.go::F", "G", "a.go::G", "a.go:-1-13"),
		"other file":     sited("a.go::F", "G", "a.go::G", "b.go:10-13"),
		"empty":          sited("a.go::F", "G", "a.go::G", ""),
		"not a string":   `{"language":"go","construct":"plain","caller":"a.go::F","name":"G","truth":"a.go::G","site":10}`,
	} {
		if out, _, err := Merge(write(t, map[string]string{"labels-go.json": `{"recall":[` + row + `]}`}), Options{}); err == nil {
			t.Errorf("%s: site accepted:\n%s", name, out)
		}
	}
	// A file-level caller is its own file.
	ok := sited("a.go", "G", "a.go::G", "a.go:10-13")
	if _, _, err := Merge(write(t, map[string]string{"labels-go.json": `{"recall":[` + ok + `]}`}), Options{}); err != nil {
		t.Errorf("a file-level caller's site was refused: %v", err)
	}
}
