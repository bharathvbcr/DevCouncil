package prgate

import (
	"os"
	"path/filepath"
	"testing"
)

func TestParseUnifiedZeroHunks(t *testing.T) {
	diff := `diff --git a/pkg/a.go b/pkg/a.go
index 1111111..2222222 100644
--- a/pkg/a.go
+++ b/pkg/a.go
@@ -10,3 +10,4 @@ func Foo() {
@@ -42 +43,0 @@ func Bar() {
@@ -50,0 +51,2 @@ func Baz() {
diff --git a/pkg/del.go b/pkg/del.go
deleted file mode 100644
--- a/pkg/del.go
+++ /dev/null
@@ -1,5 +0,0 @@
`
	got := ParseUnifiedZeroHunks(diff)
	ranges := got["pkg/a.go"]
	want := []LineRange{
		{Start: 10, End: 12},
		{Start: 42, End: 42},
		{Start: 50, End: 50},
	}
	if len(ranges) != len(want) {
		t.Fatalf("pkg/a.go ranges = %+v, want %+v", ranges, want)
	}
	for i := range want {
		if ranges[i] != want[i] {
			t.Fatalf("ranges[%d] = %+v, want %+v", i, ranges[i], want[i])
		}
	}
	if _, ok := got["pkg/del.go"]; ok {
		t.Fatalf("deleted file should not have ranges, got %+v", got["pkg/del.go"])
	}
}

func TestLoadPeerSeedsManifestAndCap(t *testing.T) {
	dir := t.TempDir()
	manifestPath := filepath.Join(dir, "peers.json")
	content := `{
  "peers": [
    {"ref": "refs/pull/1/head", "changed_files": ["pkg/a.go"], "seeds": [{"file_path": "pkg/a.go", "qualified_name": "pkg.Foo", "start_line": 10, "end_line": 20}]},
    {"ref": "refs/pull/2/head", "changed_files": ["pkg/b.go"]},
    {"ref": "refs/pull/3/head", "changed_files": ["pkg/c.go"]}
  ]
}`
	if err := os.WriteFile(manifestPath, []byte(content), 0o600); err != nil {
		t.Fatal(err)
	}

	peers, trunc, err := LoadPeerSeedsManifest(manifestPath, 2)
	if err != nil {
		t.Fatalf("LoadPeerSeedsManifest error: %v", err)
	}
	if !trunc || len(peers) != 2 {
		t.Fatalf("got len=%d trunc=%t, want len=2 trunc=true", len(peers), trunc)
	}
	if len(peers[0].Seeds) != 1 || peers[0].Seeds[0].QualifiedName != "pkg.Foo" {
		t.Fatalf("unexpected seeds: %+v", peers[0].Seeds)
	}
}

func TestParseCSVRefsDeduplicates(t *testing.T) {
	got := ParseCSVRefs(" refs/pull/1/head, , refs/pull/2/head , refs/pull/1/head ")
	if len(got) != 2 || got[0] != "refs/pull/1/head" || got[1] != "refs/pull/2/head" {
		t.Fatalf("ParseCSVRefs = %v", got)
	}
}
