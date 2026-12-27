//go:build !windows

package repomap

import (
	"context"
	"errors"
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
	answer := func(t *testing.T, script string) {
		t.Helper()
		if err := os.WriteFile(fake, []byte("#!/bin/sh\n"+script+"\n"), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	sameArea := func(t *testing.T) (bool, []string) {
		t.Helper()
		m, err := loadPatiently(t, root)
		if err != nil {
			t.Fatal(err)
		}
		a, _ := m.AreaForPath("svc/a/a.ts")
		b, _ := m.AreaForPath("svc/b/b.ts")
		return a == b, m.Degraded()
	}

	// What a gate that judges an agent gets, one that could write none of the files.
	judging := func(t *testing.T) (*Map, error) {
		t.Helper()
		ctx, cancel := context.WithTimeout(t.Context(), 2*time.Minute)
		defer cancel()
		return LoadForRootContext(ctx, root, func(string) bool { return false })
	}

	writeText(t, reply, real)
	answer(t, "cat '"+reply+"'")
	if same, degraded := sameArea(t); !same {
		t.Fatalf("control: the real reply was not believed: %v", degraded)
	}
	if m, err := judging(t); err != nil || len(m.Degraded()) != 0 {
		t.Fatalf("control: the real reply was not believed about the code graph: map %v err %v", m, err)
	}
	// own: the reply still shows whose the code graph is, though not that it is current.
	const own, notOwn = true, false
	for _, tc := range []struct {
		name, reply, script, want string
		graph                     bool
	}{
		{"not fresh", edited(t, real, "is_fresh", false), "", "does not call the index current", own},
		{"tree not walked", edited(t, real, "source_freshness_verified", nil), "", "does not call the index current", own},
		{"an older devmap without the fields", `{"generation_id":1}`, "", "does not call the index current", notOwn},
		{"files changed since", edited(t, real, "artifacts.current", false), "", "does not call the files current", own},
		{"code graph changed since", edited(t, real, "artifacts.outputs.code_graph", false), "", "does not call the files current", notOwn},
		{"repo map not recorded", edited(t, real, "artifacts.outputs.repo_map", nil), "", "does not call the files current", own},
		{"another generation", edited(t, real, "generation_id", 2), "", "generation 2 and the files are from 1", own},
		{"a devmap that does not compare every input", edited(t, real, "expected_schema_version", minStatusSchema-1), "", "speaks store schema 47", own},
		{"a devmap that does not say its schema", edited(t, real, "expected_schema_version", nil), "", "speaks store schema 0", own},
		{"an imported index", edited(t, real, "index_origin.kind", "imported"), "", "the index was imported", notOwn},
		{"an index of unknown origin", edited(t, real, "index_origin.kind", "unrecorded"), "", "does not say where its index was made", notOwn},
		{"a kind of index this does not know", edited(t, real, "index_origin.kind", "grafted"), "", "the index was grafted", notOwn},
		{"a devmap that does not say where the index was made", edited(t, real, "index_origin", nil), "", "install a newer devmap", notOwn},
		{"an index of another checkout", edited(t, real, "index_origin.repo_root", t.TempDir()), "", "the index is of the files of", notOwn},
		{"an index of a relative checkout", edited(t, real, "index_origin.repo_root", "."), "", "the index is of the files of", notOwn},
		{"a seed that names no donor", edited(t, real, "index_origin.kind", "seeded"), "", "names no store it was copied from", notOwn},
		{"null", "null", "", "does not call the index current", notOwn},
		{"not JSON", "current", "", "in the expected form", notOwn},
		{"nothing", "", "", "in the expected form", notOwn},
		{"a failure that prints a good reply", real, "cat '" + reply + "'; echo refused >&2; exit 3", "refused", notOwn},
		{"a reply without end", real, "cat '" + reply + "'; dd if=/dev/zero bs=1048576 count=2 2>/dev/null", "more than", notOwn},
	} {
		t.Run(tc.name, func(t *testing.T) {
			writeText(t, reply, tc.reply)
			script := tc.script
			if script == "" {
				script = "cat '" + reply + "'"
			}
			answer(t, script)
			same, degraded := sameArea(t)
			if same {
				t.Error("the declared subsystem was applied")
			}
			if !strings.Contains(strings.Join(degraded, "\n"), tc.want) {
				t.Errorf("%q is not in %v", tc.want, degraded)
			}
			m, err := judging(t)
			switch {
			case tc.graph && err != nil:
				t.Errorf("a code graph of this checkout's own was refused: %v", err)
			case tc.graph:
				if a, _ := m.AreaForPath("svc/a/a.ts"); a != "svc/a" {
					t.Errorf("the map puts svc/a/a.ts in %q, want the graph's own svc/a", a)
				}
			case m != nil || !errors.Is(err, ErrUnvouched):
				t.Errorf("map %v err %v, want no map and ErrUnvouched", m, err)
			}
		})
	}

	// The reply is about the file DevMap looked at. One with the same number and other
	// contents is not it.
	t.Run("another file under the same number", func(t *testing.T) {
		writeText(t, reply, real)
		answer(t, "cat '"+reply+"'")
		f, err := os.OpenFile(CodeGraphPath(root), os.O_APPEND|os.O_WRONLY, 0)
		if err != nil {
			t.Fatal(err)
		}
		_, err = f.WriteString("\n")
		if err := errors.Join(err, f.Close()); err != nil {
			t.Fatal(err)
		}
		if same, degraded := sameArea(t); same || !strings.Contains(strings.Join(degraded, "\n"), "is not the file read") {
			t.Errorf("declared subsystem applied = %v, degraded %v", same, degraded)
		}
		if m, err := judging(t); m != nil || !errors.Is(err, ErrUnvouched) || !strings.Contains(err.Error(), "is not the file read") {
			t.Errorf("map %v err %v, want no map and ErrUnvouched", m, err)
		}
	})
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
