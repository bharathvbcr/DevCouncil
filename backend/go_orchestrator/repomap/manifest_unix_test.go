//go:build !windows

package repomap

import (
	"context"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"syscall"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

// Opening a FIFO nobody writes to blocks, and the manifest is opened while a
// session starts.
func TestLoadForRootDoesNotHangOnAFIFOManifest(t *testing.T) {
	root := pairRoot(t)
	if err := os.Remove(RepoMapPath(root)); err != nil {
		t.Fatal(err)
	}
	if err := syscall.Mkfifo(RepoMapPath(root), 0o600); err != nil {
		t.Skipf("no FIFO here: %v", err)
	}
	type result struct {
		m   *Map
		err error
	}
	done := make(chan result, 1)
	go func() {
		m, err := loadPair(root)
		done <- result{m, err}
	}()
	select {
	case r := <-done:
		if r.err != nil {
			t.Fatal(r.err)
		}
		mentions(t, "the FIFO", r.m.Degraded(), "is not a regular file")
	case <-time.After(30 * time.Second):
		t.Fatal("LoadForRoot is still blocked on a FIFO after 30s")
	}
}

// A devmap that answers badly is not one that answered yes. The reply is a real
// one from a real build, spoiled one field at a time, so the control shows that
// the unspoiled reply is believed.
func TestLoadForRootBelievesOnlyAWholeAndCurrentStatus(t *testing.T) {
	t.Setenv(DevmapHomeEnv, "")
	devmap := testsupport.Devmap(t)
	root := t.TempDir()
	for _, name := range []string{"svc/a/a.ts", "svc/b/b.ts"} {
		if err := os.MkdirAll(filepath.Join(root, filepath.Dir(name)), 0o755); err != nil {
			t.Fatal(err)
		}
		writeText(t, filepath.Join(root, name), "export const x = 1;\n")
	}
	writeText(t, filepath.Join(root, "package.json"), `{"name":"root","private":true,"workspaces":["svc"]}`)
	writeText(t, filepath.Join(root, "svc", "package.json"), `{"name":"svc","version":"1.0.0"}`)
	run := func(args ...string) string {
		t.Helper()
		cmd := exec.Command(devmap, append(args, "--root", root)...)
		cmd.Dir = root
		out, err := cmd.Output()
		if err != nil {
			t.Fatalf("devmap %v: %v", args, err)
		}
		return string(out)
	}
	run("build", "--manifest")
	real := run("status", "--json", "--summary", "--no-daemon")

	fake := filepath.Join(t.TempDir(), "devmap")
	reply := fake + ".reply"
	t.Setenv("DEVMAP_BIN", fake)
	sameArea := func(t *testing.T, script string) (bool, []string) {
		t.Helper()
		if err := os.WriteFile(fake, []byte("#!/bin/sh\n"+script+"\n"), 0o755); err != nil {
			t.Fatal(err)
		}
		m, err := loadPatiently(t, root)
		if err != nil {
			t.Fatal(err)
		}
		a, _ := m.AreaForPath("svc/a/a.ts")
		b, _ := m.AreaForPath("svc/b/b.ts")
		return a == b, m.Degraded()
	}

	writeText(t, reply, real)
	if same, degraded := sameArea(t, "cat '"+reply+"'"); !same {
		t.Fatalf("control: the real reply was not believed: %v", degraded)
	}
	for _, tc := range []struct {
		name, reply, script, want string
	}{
		{"not fresh", edited(t, real, "is_fresh", false), "", "does not call the index current"},
		{"tree not walked", edited(t, real, "source_freshness_verified", nil), "", "does not call the index current"},
		{"an older devmap without the fields", `{"generation_id":1}`, "", "does not call the index current"},
		{"files changed since", edited(t, real, "artifacts.current", false), "", "does not call the files current"},
		{"code graph changed since", edited(t, real, "artifacts.outputs.code_graph", false), "", "does not call the files current"},
		{"repo map not recorded", edited(t, real, "artifacts.outputs.repo_map", nil), "", "does not call the files current"},
		{"another generation", edited(t, real, "generation_id", 2), "", "generation 2 and the files are from 1"},
		{"a devmap that does not compare every input", edited(t, real, "expected_schema_version", minStatusSchema-1), "", "speaks store schema 47"},
		{"a devmap that does not say its schema", edited(t, real, "expected_schema_version", nil), "", "speaks store schema 0"},
		{"an imported index", edited(t, real, "index_origin.kind", "imported"), "", "the index was imported"},
		{"an index of unknown origin", edited(t, real, "index_origin.kind", "unrecorded"), "", "does not say where its index was made"},
		{"a kind of index this does not know", edited(t, real, "index_origin.kind", "grafted"), "", "the index was grafted"},
		{"a devmap that does not say where the index was made", edited(t, real, "index_origin", nil), "", "install a newer devmap"},
		{"an index of another checkout", edited(t, real, "index_origin.repo_root", t.TempDir()), "", "the index is of the files of"},
		{"an index of a relative checkout", edited(t, real, "index_origin.repo_root", "."), "", "the index is of the files of"},
		{"a seed that names no donor", edited(t, real, "index_origin.kind", "seeded"), "", "names no store it was copied from"},
		{"null", "null", "", "does not call the index current"},
		{"not JSON", "current", "", "in the expected form"},
		{"nothing", "", "", "in the expected form"},
		{"a failure that prints a good reply", real, "cat '" + reply + "'; echo refused >&2; exit 3", "refused"},
		{"a reply without end", real, "cat '" + reply + "'; dd if=/dev/zero bs=1048576 count=2 2>/dev/null", "more than"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			writeText(t, reply, tc.reply)
			script := tc.script
			if script == "" {
				script = "cat '" + reply + "'"
			}
			same, degraded := sameArea(t, script)
			if same {
				t.Error("the declared subsystem was applied")
			}
			if !strings.Contains(strings.Join(degraded, "\n"), tc.want) {
				t.Errorf("%q is not in %v", tc.want, degraded)
			}
		})
	}
}

// A caller that is done waiting gets the graph's own map, and is not held for the
// rest of what a devmap may take.
func TestLoadForRootContextStopsAskingWithItsCaller(t *testing.T) {
	root := pairRoot(t)
	stuck := filepath.Join(t.TempDir(), "devmap")
	if err := os.WriteFile(stuck, []byte("#!/bin/sh\nexec sleep 120\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("DEVMAP_BIN", stuck)
	ctx, cancel := context.WithCancel(t.Context())
	time.AfterFunc(200*time.Millisecond, cancel)
	started := time.Now()
	m, err := LoadForRootContext(ctx, root, nil)
	if err != nil {
		t.Fatal(err)
	}
	// Well under StatusTimeout, which is what would end the wait otherwise.
	if took := time.Since(started); took > StatusTimeout-time.Second {
		t.Errorf("returned %s after a caller that gave up after 200ms", took)
	}
	if applied(t, m) {
		t.Error("the declared subsystem was applied")
	}
	mentions(t, "the wait that was given up", m.Degraded(), "devmap status had not answered after", "context canceled")
}
