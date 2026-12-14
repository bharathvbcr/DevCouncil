package verify

import (
	"reflect"
	"testing"
)

func TestParseNameStatusRenameEmitsSourceAndDestination(t *testing.T) {
	listing := []byte("R100\x00unplanned.go\x00planned.go\x00M\x00other.go\x00")
	got, err := parseNameStatus(listing)
	if err != nil {
		t.Fatalf("parseNameStatus: %v", err)
	}
	want := []nameStatus{
		{path: "unplanned.go", deleted: true},
		{path: "planned.go"},
		{path: "other.go"},
	}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("parseNameStatus = %+v, want %+v", got, want)
	}
}

func TestParseNameStatusCopyEmitsDestinationOnly(t *testing.T) {
	listing := []byte("C100\x00src.go\x00dst.go\x00")
	got, err := parseNameStatus(listing)
	if err != nil {
		t.Fatalf("parseNameStatus: %v", err)
	}
	want := []nameStatus{
		{path: "dst.go", added: true},
	}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("parseNameStatus = %+v, want %+v", got, want)
	}
}

func TestParseNameStatusRenameRejectsEmptyPaths(t *testing.T) {
	for _, tc := range []struct {
		name    string
		listing []byte
	}{
		{name: "empty source", listing: []byte("R100\x00\x00dst.go\x00")},
		{name: "empty destination", listing: []byte("R085\x00src.go\x00\x00")},
		{name: "truncated", listing: []byte("R100\x00src.go\x00")},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if _, err := parseNameStatus(tc.listing); err == nil {
				t.Fatalf("expected error for %s", tc.name)
			}
		})
	}
}

func TestUnseenOrphanPathsNormalizationAndExclusions(t *testing.T) {
	changed := []string{
		"./src/already.go",
		`pkg\win\file.go`,
		"vendor/sub",
	}
	orphans := []string{
		"src/already.go",         // matches ./src/already.go
		"pkg/win/file.go",        // matches pkg\win\file.go
		"vendor/sub/nested.go",   // child of dirty submodule vendor/sub
		".devcouncil/state.json", // tool state
		".devmap/graph.db",       // tool state
		"./src/missed.go",        // unseen
		"src/missed.go",          // duplicate of ./src/missed.go
		`deps\go.mod`,            // unseen with backslashes
		"",                       // empty
	}
	got := unseenOrphanPaths(changed, orphans)
	want := []string{"src/missed.go", "deps/go.mod"}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("unseenOrphanPaths = %v, want %v", got, want)
	}
}
