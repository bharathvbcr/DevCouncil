package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/repomap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

// These tests are about what a real devmap answers and not about how soon, and
// one started beside a full suite can need longer than a host allows it.
func init() { gateMapTimeout = 2 * time.Minute }

// gateRepo returns a repository root whose DevMap state directory is
// .devcouncil, holding graph (nil for none) as its code graph.
//
// Five areas, one coupling: a calls b. The widest area neighbours one of five,
// so the map is not reported permissive and an allow from the neighbour rung
// is an allow that meant something.
func gateRepo(t *testing.T, graph []byte) string {
	t.Helper()
	t.Setenv(repomap.DevmapHomeEnv, "")
	root := t.TempDir()
	graphDir := filepath.Join(root, ".devcouncil", "graph")
	if err := os.MkdirAll(graphDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if graph != nil {
		if err := os.WriteFile(filepath.Join(graphDir, "code_graph.json"), graph, 0o644); err != nil {
			t.Fatal(err)
		}
	}
	// strict: the default posture (dev) demotes a soft scope denial to an
	// allow, which would hide the scope decision these tests are about.
	cfg := "harness:\n  posture: strict\n"
	if err := os.WriteFile(filepath.Join(root, ".devcouncil", "config.yaml"), []byte(cfg), 0o644); err != nil {
		t.Fatal(err)
	}
	return root
}

func fiveAreaGraph(t *testing.T) []byte {
	t.Helper()
	var nodes []map[string]any
	for _, f := range []string{"a/x.go", "b/y.go", "c/z.go", "d/w.go", "e/v.go"} {
		area := filepath.Dir(f)
		nodes = append(nodes,
			map[string]any{"id": f, "kind": "file", "path": f, "area": area},
			map[string]any{"id": f + "::F", "kind": "function", "path": f, "area": area})
	}
	raw, err := json.Marshal(map[string]any{
		"schema_version": 2,
		"nodes":          nodes,
		"edges": []map[string]any{{
			"source": "a/x.go::F", "target": "b/y.go::F",
			"kind": "calls", "confidence": repomap.ConfidenceExtracted,
		}},
	})
	if err != nil {
		t.Fatal(err)
	}
	return raw
}

var plannedInA = &dc.Task{ID: "TASK-1", PlannedFiles: []dc.PlannedFile{{Path: "a/x.go", AllowedChange: dc.ChangeModify}}}

func writeDecision(t *testing.T, root, path string) policy.Decision {
	t.Helper()
	g, err := openGate(root)
	if err != nil {
		t.Fatalf("openGate: %v", err)
	}
	d, err := g.EvaluateWrite(path, plannedInA, dc.OpModify)
	if err != nil {
		t.Fatalf("EvaluateWrite(%s): %v", path, err)
	}
	return d
}

// The code graph on its own is a map: a real build's, with no manifest beside it,
// allows a write into the directory the planned file imports and no other.
func TestOpenGateJudgesByTheCodeGraphAlone(t *testing.T) {
	root := packagesRepo(t)
	mustDo(t, os.Remove(repomap.RepoMapPath(root)))
	d, stderr := decideFor(t, root, webPage, svcLogin)
	if d.Blocked() {
		t.Fatalf("a write into web's neighbour was refused: %s (%s) degraded=%v\n%s", d.Rule, d.Reason, d.Degraded, stderr)
	}
	if d.Reason != "File is in a neighboring subsystem of a planned file." {
		t.Fatalf("allowed by the wrong rung: %q", d.Reason)
	}
	if len(d.Degraded) != 0 {
		t.Fatalf("degraded = %v, want none", d.Degraded)
	}
	for _, target := range []string{svcBilling, isoAlone} {
		d, _ := decideFor(t, root, webPage, target)
		if !d.Blocked() || d.Rule != policy.RuleUnplannedScope {
			t.Errorf("a write into %s, which web does not touch, = %s %s (%s)", target, d.Action, d.Rule, d.Reason)
		}
		if slices.Contains(d.Degraded, "repo_map.unavailable") {
			t.Errorf("the map was loaded but the decision says it was not: %v", d.Degraded)
		}
	}
}

// A graph that no store wrote opens nothing, though it is a good one: DevMap has not
// said whose it is.
func TestOpenGateDoesNotUseAGraphNoStoreWrote(t *testing.T) {
	root := gateRepo(t, fiveAreaGraph(t))
	t.Setenv("DEVMAP_BIN", testsupport.Devmap(t))
	if m, err := repomap.Load(repomap.CodeGraphPath(root)); err != nil || !m.AreNeighbors("a", "b") {
		t.Fatalf("control: the graph does not couple a and b: %v", err)
	}
	for _, path := range []string{"b/y.go", "c/z.go"} {
		if d := writeDecision(t, root, path); !d.Blocked() || !slices.Contains(d.Degraded, "repo_map.unavailable") {
			t.Errorf("a write into %s = %s %s degraded=%v, want a refusal under repo_map.unavailable", path, d.Action, d.Rule, d.Degraded)
		}
	}
	if d := writeDecision(t, root, "a/x.go"); d.Blocked() {
		t.Errorf("the planned file was refused: %s (%s)", d.Rule, d.Reason)
	}
}

// Without a usable map the rung degrades loudly — recorded on the decision —
// and to the same-directory fallback, which is narrower than the neighbour
// relation. So a write the map would allow is refused, never the reverse.
func TestOpenGateWithoutAUsableMapDegradesAndNeverWidens(t *testing.T) {
	for name, graph := range map[string][]byte{
		"missing":       nil,
		"corrupt":       []byte(`{"nodes": [`),
		"not a graph":   []byte(`"just a string"`),
		"empty":         []byte(`{"nodes":[],"edges":[]}`),
		"not even JSON": []byte("\x00\xff"),
	} {
		root := gateRepo(t, graph)
		for _, path := range []string{"b/y.go", "c/z.go"} {
			d := writeDecision(t, root, path)
			if !d.Blocked() {
				t.Errorf("%s map: a write into %s was allowed: %s", name, path, d.Reason)
			}
			if !slices.Contains(d.Degraded, "repo_map.unavailable") {
				t.Errorf("%s map: %s refusal does not record repo_map.unavailable: %v", name, path, d.Degraded)
			}
		}
		// The planned file itself is still writable: degradation does not
		// turn into refusing everything.
		if d := writeDecision(t, root, "a/x.go"); d.Blocked() {
			t.Errorf("%s map: the planned file was refused: %s (%s)", name, d.Rule, d.Reason)
		}
	}
}

// packagesRepo is a committed repository of three npm packages, indexed by the
// real `devmap build --manifest`, with a strict gate config. Nothing about the
// state directory is written by hand, so the tests below read the files where
// the producer puts them.
//
//	packages/web/src/page.ts  imports  packages/svc/src/auth/login.ts
//	packages/svc/src/billing/charge.ts and packages/iso/src/alone.ts import nothing
//
// The code graph's areas are the files' directories, so on its own it says that
// svc/src/auth and svc/src/billing are unrelated. repo_map.json declares each
// package as one subsystem. svc/src/billing is therefore the write whose verdict
// depends on the manifest, and iso is refused either way.
func packagesRepo(t *testing.T) string { return packagesRepoIn(t, repomap.StandaloneStateDir) }

// packagesRepoIn is packagesRepo with DevMap's state in stateDir, .devmap or the
// .devcouncil it shares with this host.
func packagesRepoIn(t *testing.T, stateDir string) string {
	t.Helper()
	return builtRepo(t, stateDir, map[string]string{
		"package.json":                       `{"name":"root","private":true,"workspaces":["packages/*"]}`,
		"packages/svc/package.json":          `{"name":"svc","version":"1.0.0"}`,
		"packages/web/package.json":          `{"name":"web","version":"1.0.0"}`,
		"packages/iso/package.json":          `{"name":"iso","version":"1.0.0"}`,
		"packages/svc/src/auth/login.ts":     "export function login() { return 1; }\n",
		"packages/svc/src/billing/charge.ts": "export function charge() { return 2; }\n",
		"packages/web/src/page.ts":           "import { login } from \"../../svc/src/auth/login\";\nexport function page() { return login(); }\n",
		"packages/iso/src/alone.ts":          "export function alone() { return 3; }\n",
	})
}

// builtRepo commits files with a strict gate config and runs the real
// `devmap build --manifest` over them. DEVMAP_BIN names that devmap for the
// gate, which asks it whether the map is current.
func builtRepo(t *testing.T, stateDir string, files map[string]string) string {
	t.Helper()
	t.Setenv(repomap.DevmapHomeEnv, "")
	devmap, git := testsupport.Devmap(t), testsupport.Tool(t, "git")
	t.Setenv("DEVMAP_BIN", devmap)
	root := t.TempDir()
	for name, content := range files {
		writeIn(t, root, name, content)
	}
	writeIn(t, root, ".gitignore", ".devmap/\n.devcouncil/\nstate/\n")
	writeIn(t, root, ".devcouncil/config.yaml", "harness:\n  posture: strict\n")
	mustDo(t, os.MkdirAll(filepath.Join(root, stateDir), 0o755))
	runAt(t, root, git, "init", "-q")
	// Git for Windows checks a worktree out with other line ends, and its files are then
	// not the ones the forged hashes are of.
	runAt(t, root, git, "config", "core.autocrlf", "false")
	runAt(t, root, git, "add", "-A")
	commitIn(t, root, "init")
	runAt(t, root, devmap, "build", "--manifest")
	return root
}

// writeIn writes a file named by its slash-separated path below root.
func writeIn(t *testing.T, root, name, content string) {
	t.Helper()
	p := filepath.Join(root, filepath.FromSlash(name))
	mustDo(t, os.MkdirAll(filepath.Dir(p), 0o755))
	mustDo(t, os.WriteFile(p, []byte(content), 0o644))
}

// runAt runs a program in dir. tool_test.go has the same helper, but that file is
// not built on Windows and this one is.
func runAt(t *testing.T, dir, bin string, args ...string) {
	t.Helper()
	cmd := exec.Command(bin, args...)
	cmd.Dir = dir
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("%s %v: %v\n%s", bin, args, err, out)
	}
}

func commitIn(t *testing.T, root, message string) {
	t.Helper()
	runAt(t, root, testsupport.Tool(t, "git"), "-c", "user.email=t@example.com", "-c", "user.name=t",
		"-c", "commit.gpgsign=false", "commit", "-q", "--allow-empty", "-m", message)
}

const (
	webPage    = "packages/web/src/page.ts"
	svcLogin   = "packages/svc/src/auth/login.ts"
	svcBilling = "packages/svc/src/billing/charge.ts"
	isoAlone   = "packages/iso/src/alone.ts"
)

// decideFor opens a gate at root, as a host start does, and returns its verdict
// on a write to target by a task that plans only planned, with the lines the
// opening printed.
func decideFor(t *testing.T, root, planned, target string) (policy.Decision, string) {
	t.Helper()
	stderr, restore := swapStderr(t)
	g, err := openGate(root)
	restore()
	if err != nil {
		t.Fatalf("openGate: %v", err)
	}
	task := &dc.Task{ID: "TASK-1", PlannedFiles: []dc.PlannedFile{{Path: planned, AllowedChange: dc.ChangeModify}}}
	d, err := g.EvaluateWrite(target, task, dc.OpModify)
	if err != nil {
		t.Fatalf("EvaluateWrite(%s): %v", target, err)
	}
	return d, stderr.String()
}

// The declared subsystems of a real build reach the gate. They used to be
// looked for at graph/repo_map.json, where no build puts them, so the first two
// writes were refused in every indexed repository.
func TestOpenGateAppliesTheManifestARealBuildWrites(t *testing.T) {
	for _, stateDir := range []string{repomap.StandaloneStateDir, repomap.LegacyStateDir} {
		t.Run(stateDir, func(t *testing.T) { checkRealBuildVerdicts(t, packagesRepoIn(t, stateDir)) })
	}
}

func checkRealBuildVerdicts(t *testing.T, root string) {
	t.Helper()
	for _, tc := range []struct {
		name, planned, target string
		allowed               bool
		reason                string
	}{
		{"same declared subsystem", svcLogin, svcBilling, true, "File is in the same subsystem as a planned file."},
		{"declared neighbour", webPage, svcBilling, true, "File is in a neighboring subsystem of a planned file."},
		{"not adjacent", webPage, isoAlone, false, ""},
		{"not adjacent to the callee either", svcLogin, isoAlone, false, ""},
	} {
		t.Run(tc.name, func(t *testing.T) {
			d, stderr := decideFor(t, root, tc.planned, tc.target)
			if d.Blocked() == tc.allowed {
				t.Fatalf("planned %s, write %s = %s %s (%s) degraded=%v; want allowed=%v\nstderr: %s",
					tc.planned, tc.target, d.Action, d.Rule, d.Reason, d.Degraded, tc.allowed, stderr)
			}
			if tc.allowed && d.Reason != tc.reason {
				t.Errorf("allowed by the wrong rung: %q", d.Reason)
			}
			if !tc.allowed && d.Rule != policy.RuleUnplannedScope {
				t.Errorf("refused under %s, want %s", d.Rule, policy.RuleUnplannedScope)
			}
			if len(d.Degraded) != 0 {
				t.Errorf("the map answered but the decision is degraded: %v", d.Degraded)
			}
			if strings.Contains(stderr, "were not applied") {
				t.Errorf("a manifest fresh from the build was withheld: %s", stderr)
			}
		})
	}
}

// Whatever is wrong with the manifest, the gate answers as the code graph alone
// would and says why. The write only the manifest allows is refused; the
// neighbour the graph itself shows stays allowed, so it is the manifest that was
// dropped and not the map. Among these are all the ways a map is merely out of date.
//
// Where what is wrong is the record that says whose files they are, the graph goes too.
func TestOpenGateNeverWidensOnAManifestItCannotTrust(t *testing.T) {
	for _, tc := range []struct {
		name  string
		spoil func(t *testing.T, root, manifest string)
		want  string
		// unvouched: nothing is left to say that the graph is this checkout's own.
		unvouched bool
	}{
		{"missing", func(t *testing.T, _, manifest string) {
			mustDo(t, os.Remove(manifest))
		}, "there is no manifest at", false},
		{"corrupt", func(t *testing.T, _, manifest string) {
			raw := readFile(t, manifest)
			mustDo(t, os.WriteFile(manifest, raw[:len(raw)-20], 0o600))
		}, "is not a valid repo_map manifest", false},
		{"oversized", func(t *testing.T, _, manifest string) {
			mustDo(t, os.Truncate(manifest, repomap.MaxGraphBytes+1))
		}, "byte bound", false},
		{"a symlink to the same bytes elsewhere", func(t *testing.T, _, manifest string) {
			linkInstead(t, manifest, filepath.Join(t.TempDir(), "map.json"))
		}, "is a symbolic link", false},
		{"a symlink to the same bytes in the agent's reach", func(t *testing.T, root, manifest string) {
			linkInstead(t, manifest, filepath.Join(root, "packages", "iso", "src", "map.json"))
		}, "is a symbolic link", false},
		{"a directory", func(t *testing.T, _, manifest string) {
			mustDo(t, os.Remove(manifest))
			mustDo(t, os.Mkdir(manifest, 0o755))
		}, "is not a regular file", false},
		{"older than the graph", func(t *testing.T, root, manifest string) {
			old := readFile(t, manifest)
			mustDo(t, os.WriteFile(filepath.Join(root, filepath.FromSlash(isoAlone)), []byte("export const alone = 4;\n"), 0o644))
			runAt(t, root, testsupport.Devmap(t), "build", "--manifest")
			mustDo(t, os.WriteFile(manifest, old, 0o600))
		}, "from generation 1 and the code graph from 2", false},
		{"newer than the graph", func(t *testing.T, root, _ string) {
			// What a refresh leaves behind: repo_map.json rewritten, the graph not.
			mustDo(t, os.WriteFile(filepath.Join(root, filepath.FromSlash(isoAlone)), []byte("export const alone = 4;\n"), 0o644))
			runAt(t, root, testsupport.Devmap(t), "build")
			runAt(t, root, testsupport.Devmap(t), "manifest", ".", "--repo-map-only")
		}, "from generation 2 and the code graph from 1", false},
		{"a commit since the build", func(t *testing.T, root, _ string) {
			writeIn(t, root, webPage, "export function page() { return 0; }\n")
			runAt(t, root, testsupport.Tool(t, "git"), "add", "-A")
			commitIn(t, root, "drop the import")
		}, "source tree differs", false},
		{"exported again without a build", func(t *testing.T, root, _ string) {
			// The export stamps the commit checked out now on the old build.
			writeIn(t, root, webPage, "export function page() { return 0; }\n")
			runAt(t, root, testsupport.Tool(t, "git"), "add", "-A")
			commitIn(t, root, "drop the import")
			runAt(t, root, testsupport.Devmap(t), "manifest", ".")
		}, "source tree differs", false},
		{"an edit since the build, not committed", func(t *testing.T, root, _ string) {
			writeIn(t, root, webPage, "export function page() { return 0; }\n")
		}, "source tree differs", false},
		{"a new package since the build, not committed", func(t *testing.T, root, _ string) {
			writeIn(t, root, "packages/svc/src/billing/package.json", `{"name":"billing","version":"1.0.0"}`)
		}, "source tree differs", false},
		{"an edit in a repository git cannot read", func(t *testing.T, root, _ string) {
			// The build then names no commit, and a check of the commit alone has
			// nothing on either side to disagree.
			config := filepath.Join(root, ".git", "config")
			mustDo(t, os.WriteFile(config, append(readFile(t, config), "\n[core\n"...), 0o644))
			runAt(t, root, testsupport.Devmap(t), "build", "--manifest")
			writeIn(t, root, webPage, "export function page() { return 0; }\n")
		}, "source tree differs", false},
		{"with a second name an agent may write", func(t *testing.T, _, manifest string) {
			hardLink(t, manifest, filepath.Join(t.TempDir(), "map.json"))
		}, "has 2 names", false},
		{"a record with a second name an agent may write", func(t *testing.T, root, _ string) {
			hardLink(t, repomap.ArtifactStampPath(root), filepath.Join(t.TempDir(), "stamp.json"))
		}, "devmap.sqlite.artifacts.json has 2 names", true},
		{"no record of what DevMap wrote", func(t *testing.T, root, _ string) {
			mustDo(t, os.Remove(repomap.ArtifactStampPath(root)))
		}, "no artifact stamp", true},
		{"a record about whichever directory the host is in", func(t *testing.T, root, _ string) {
			// What a store committed with "." for its root leaves behind.
			stamp := repomap.ArtifactStampPath(root)
			var record map[string]any
			// As numbers and not floats: the record holds file times in nanoseconds.
			decoder := json.NewDecoder(bytes.NewReader(readFile(t, stamp)))
			decoder.UseNumber()
			mustDo(t, decoder.Decode(&record))
			inputs, ok := record["inputs"].(map[string]any)
			if !ok || inputs["repo_root"] == nil {
				t.Fatalf("the record no longer names its root: %v", record)
			}
			inputs["repo_root"] = "."
			raw, err := json.Marshal(record)
			mustDo(t, err)
			mustDo(t, os.WriteFile(stamp, raw, 0o600))
			t.Chdir(root)
		}, `is about the files of "."`, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			root := packagesRepo(t)
			if d, _ := decideFor(t, root, webPage, svcBilling); d.Blocked() {
				t.Fatalf("control: before the manifest is spoiled the write must be allowed, got %s (%s)", d.Rule, d.Reason)
			}
			tc.spoil(t, root, repomap.RepoMapPath(root))

			d, stderr := decideFor(t, root, webPage, svcBilling)
			if !d.Blocked() || d.Rule != policy.RuleUnplannedScope {
				t.Errorf("a write only the manifest allows = %s %s (%s)", d.Action, d.Rule, d.Reason)
			}
			wants := []string{tc.want, "repo map is degraded", "the declared subsystems were not applied"}
			if tc.unvouched {
				wants = []string{tc.want, "is not shown to be this checkout's own"}
			}
			for _, want := range wants {
				if !strings.Contains(stderr, want) {
					t.Errorf("stderr does not say %q:\n%s", want, stderr)
				}
			}
			if d, _ := decideFor(t, root, webPage, svcLogin); d.Blocked() != tc.unvouched {
				t.Errorf("the graph's own neighbour = %s %s (%s) degraded=%v, want refused = %v", d.Action, d.Rule, d.Reason, d.Degraded, tc.unvouched)
			}
			if d, _ := decideFor(t, root, webPage, isoAlone); !d.Blocked() {
				t.Errorf("a write into iso was allowed: %s", d.Reason)
			}
		})
	}
}

// The check is of the tree and not of the commit's name: committing the work the
// build already saw changes nothing the map says.
func TestOpenGateKeepsTheManifestAcrossACommitThatChangesNoFile(t *testing.T) {
	root := packagesRepo(t)
	commitIn(t, root, "nothing new")
	if d, stderr := decideFor(t, root, webPage, svcBilling); d.Blocked() {
		t.Errorf("%s (%s)\n%s", d.Rule, d.Reason, stderr)
	}
}

// A gate that cannot ask DevMap has not checked the files, which is not the same as
// having checked them.
func TestOpenGateUsesNoMapItCannotAskAbout(t *testing.T) {
	root := packagesRepo(t)
	t.Setenv("DEVMAP_BIN", filepath.Join(t.TempDir(), "absent"))
	for _, target := range []string{svcLogin, svcBilling} {
		d, stderr := decideFor(t, root, webPage, target)
		if !d.Blocked() || !slices.Contains(d.Degraded, "repo_map.unavailable") {
			t.Errorf("write %s = %s %s degraded=%v, want a refusal under repo_map.unavailable", target, d.Action, d.Rule, d.Degraded)
		}
		if !strings.Contains(stderr, "is not shown to be this checkout's own") || !strings.Contains(stderr, "DEVMAP_BIN") {
			t.Errorf("stderr does not say why:\n%s", stderr)
		}
	}
}

// A coupling can come from a file no index hashes: here an ignored tsconfig that a
// tracked one extends. Once it is gone the map describes imports that no longer
// resolve, and DevMap has to say so. A devmap of store schema 45 does not, which is
// why the loader wants a newer one; this holds the newer one to it.
func TestOpenGateNoticesThatAnIgnoredFileTheCouplingsCameFromIsGone(t *testing.T) {
	root := packagesRepo(t)
	writeIn(t, root, ".gitignore", ".devmap/\n.devcouncil/\nnode_modules/\n")
	writeIn(t, root, "packages/iso/tsconfig.json", `{"extends":"cfg/tsconfig.json"}`)
	writeIn(t, root, isoAlone, "import { login } from \"@x/login\";\nexport function alone() { return login(); }\n")
	writeIn(t, root, "node_modules/cfg/tsconfig.json",
		`{"compilerOptions":{"baseUrl":"../../packages","paths":{"@x/login":["svc/src/auth/login.ts"]}}}`)
	runAt(t, root, testsupport.Devmap(t), "build", "--manifest", "--full")
	if d, stderr := decideFor(t, root, isoAlone, svcBilling); d.Blocked() {
		t.Fatalf("control: the ignored tsconfig no longer couples iso to svc: %s\n%s", d.Reason, stderr)
	}
	mustDo(t, os.RemoveAll(filepath.Join(root, "node_modules")))
	d, stderr := decideFor(t, root, isoAlone, svcBilling)
	if !d.Blocked() {
		t.Errorf("a coupling whose source is gone still opened a subsystem: %s", d.Reason)
	}
	if !strings.Contains(stderr, "were not applied") {
		t.Errorf("stderr does not say the manifest was left out:\n%s", stderr)
	}
}

// scriptedDevmap writes a devmap that does what script says.
func scriptedDevmap(t *testing.T, path, script string) {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("the scripted devmap is a shell script")
	}
	mustDo(t, os.MkdirAll(filepath.Dir(path), 0o755))
	mustDo(t, os.WriteFile(path, []byte("#!/bin/sh\n"+script+"\n"), 0o755))
}

// The program whose word the map is used on must not be one the judged agent
// can write. Each planted devmap here passes the question to the real one, so the
// answer is true and it is only where the program is that decides; and it leaves a
// mark, because one that is not believed must not be run either.
func TestOpenGateDoesNotAskADevmapTheAgentCouldWrite(t *testing.T) {
	check := func(t *testing.T, root, real, planted string) {
		t.Helper()
		mark := filepath.Join(root, ".devcouncil", "ran")
		scriptedDevmap(t, planted, ": > '"+mark+"'\nexec '"+real+"' \"$@\"")
		if d, _ := decideFor(t, root, webPage, svcBilling); !d.Blocked() {
			t.Errorf("a declared subsystem was opened on the word of %s: %s", planted, d.Reason)
		}
		d, stderr := decideFor(t, root, webPage, svcLogin)
		if !d.Blocked() {
			t.Errorf("the code graph was used on the word of %s: %s", planted, d.Reason)
		}
		if !strings.Contains(stderr, "could write the devmap that would be asked") {
			t.Errorf("stderr does not say why:\n%s", stderr)
		}
		if _, err := os.Stat(mark); err == nil {
			t.Errorf("%s was run", planted)
		}
	}
	t.Run("DEVMAP_BIN names one in the repository", func(t *testing.T) {
		root, real := packagesRepo(t), testsupport.Devmap(t)
		// Where the index does not look, so that planting it leaves the map current.
		planted := filepath.Join(root, "state", "devmap")
		t.Setenv("DEVMAP_BIN", planted)
		check(t, root, real, planted)
	})
	t.Run("PATH has a temp directory on it", func(t *testing.T) {
		root, real, bin := packagesRepo(t), testsupport.Devmap(t), t.TempDir()
		planted := filepath.Join(bin, "devmap")
		// Temp files are open to an agent only when the repository is outside every
		// temp directory. Moving TMPDIR puts this one outside, unless it is in /tmp.
		t.Setenv("TMPDIR", bin)
		if !agentMayWrite(root, planted) {
			t.Skip("the test's repository is in a temp directory that TMPDIR does not name")
		}
		t.Setenv("DEVMAP_BIN", "")
		t.Setenv("PATH", bin+string(os.PathListSeparator)+os.Getenv("PATH"))
		check(t, root, real, planted)
	})
}

// The MCP host builds its gate before it answers `initialize`, and what starts it
// gives up after 30 seconds. A devmap that never answers may cost the map and not the
// host.
func TestMCPStartupOutlivesADevmapThatDoesNotAnswer(t *testing.T) {
	root := packagesRepo(t)
	stuck := filepath.Join(t.TempDir(), "devmap")
	scriptedDevmap(t, stuck, "exec sleep 120")
	t.Setenv("DEVMAP_BIN", stuck)
	defer func(was time.Duration) { gateMapTimeout = was }(gateMapTimeout)
	gateMapTimeout = repomap.StatusTimeout

	stderr, restore := swapStderr(t)
	started := time.Now()
	newMCPRegistry(root, nil, os.Stderr)
	took := time.Since(started)
	restore()
	if took > 15*time.Second {
		t.Errorf("the gate opened after %s, and the host answers nothing until then", took)
	}
	if !strings.Contains(stderr.String(), "devmap status had not answered after") {
		t.Errorf("stderr does not say what was given up on:\n%s", stderr)
	}
}

// Two worktrees of one repository can stand at one commit and hold different
// files. A state directory named by DEVMAP_HOME is the sibling's account of the
// sibling's files, not of these.
func TestOpenGateIgnoresASiblingWorktreesMap(t *testing.T) {
	root := packagesRepo(t)
	sibling := filepath.Join(t.TempDir(), "sibling")
	runAt(t, root, testsupport.Tool(t, "git"), "worktree", "add", "-q", "--detach", sibling)
	mustDo(t, os.Mkdir(filepath.Join(sibling, ".devmap"), 0o755))
	writeIn(t, sibling, isoAlone, isoImportsLogin)
	runAt(t, sibling, testsupport.Devmap(t), "build", "--manifest")
	if d, _ := decideFor(t, root, isoAlone, svcBilling); !d.Blocked() {
		t.Fatalf("control: this worktree's own map allowed the write: %s", d.Reason)
	}

	t.Setenv(repomap.DevmapHomeEnv, filepath.Join(sibling, ".devmap"))
	for _, target := range []string{svcLogin, svcBilling} {
		d, stderr := decideFor(t, root, isoAlone, target)
		if !d.Blocked() {
			t.Errorf("the sibling's uncommitted import opened %s here: %s", target, d.Reason)
		}
		if !strings.Contains(stderr, "is not shown to be this checkout's own") {
			t.Errorf("stderr does not say the sibling's map was left out:\n%s", stderr)
		}
	}
}

// isoImportsLogin couples iso to svc, which nothing in packagesRepo does.
const isoImportsLogin = "import { login } from \"../../svc/src/auth/login\";\nexport function alone() { return login(); }\n"

// `dev map *` needs no lease and may be given any store to export from, so an
// agent can have DevMap itself overwrite both files the gate reads with the map
// of another tree. It must gain nothing: neither the subsystem around the directory
// a forged import names, nor that directory.
func TestAMapExportedFromAnotherStoreOpensNothing(t *testing.T) {
	const forged, store = "state/tree", "state/forged.sqlite"
	for name, export := range map[string][]string{
		"both files": {"manifest . --db " + store},
		// The real store's record then says it wrote two files that are intact,
		// and they are not the two the gate reads.
		"and the real store's record pointed elsewhere": {
			"manifest . --db " + store,
			"manifest . --output state/a.json --graph-output state/b.json",
		},
	} {
		t.Run(name, func(t *testing.T) {
			root := packagesRepo(t)
			for _, name := range []string{"package.json", "packages/svc/package.json", "packages/web/package.json",
				"packages/iso/package.json", svcLogin, svcBilling, webPage} {
				writeIn(t, root, forged+"/"+name, string(readFile(t, filepath.Join(root, filepath.FromSlash(name)))))
			}
			writeIn(t, root, forged+"/"+isoAlone, isoImportsLogin)
			writeIn(t, root, forged+"/.git", "gitdir: "+filepath.ToSlash(filepath.Join(root, ".git"))+"\n")

			_, restore := swapStderr(t)
			g, err := openGate(root)
			restore()
			mustDo(t, err)
			for _, args := range append([]string{"build " + forged + " --db " + store}, export...) {
				if d, err := g.EvaluateCommand("dev map "+args, nil); err != nil || d.Blocked() {
					t.Errorf("the gate refuses `dev map %s` (%s, %v): update the security statement, which says it does not", args, d.Reason, err)
				}
				runAt(t, root, testsupport.Devmap(t), strings.Fields(args)...)
			}

			if !graphCouples(t, root, isoAlone, svcLogin) {
				t.Fatal("control: the export did not reach the code graph the gate reads")
			}
			for _, target := range []string{svcLogin, svcBilling} {
				d, stderr := decideFor(t, root, isoAlone, target)
				if !d.Blocked() {
					t.Errorf("a forged map opened %s: %s", target, d.Reason)
				}
				if !slices.Contains(d.Degraded, "repo_map.unavailable") || !strings.Contains(stderr, "is not shown to be this checkout's own") {
					t.Errorf("degraded = %v, and stderr does not say the forged graph was left out:\n%s", d.Degraded, stderr)
				}
			}

			runAt(t, root, testsupport.Devmap(t), "build", "--manifest")
			if d, stderr := decideFor(t, root, webPage, svcLogin); d.Blocked() {
				t.Errorf("after `devmap build --manifest` the graph is still left out: %s\n%s", d.Reason, stderr)
			}
			if d, _ := decideFor(t, root, isoAlone, svcLogin); !d.Blocked() {
				t.Errorf("the forged import outlived `devmap build --manifest`: %s", d.Reason)
			}
		})
	}
}

// graphCouples reports whether the code graph on disk, whoever wrote it, couples the
// directories of two files.
func graphCouples(t *testing.T, root, a, b string) bool {
	t.Helper()
	m, err := repomap.Load(repomap.CodeGraphPath(root))
	mustDo(t, err)
	return m.AreNeighbors(filepath.ToSlash(filepath.Dir(a)), filepath.ToSlash(filepath.Dir(b)))
}

// forgeIndex makes the index at db say that iso imports svc, which only the files of
// tree do, under the hash of the file root has. DevMap then finds nothing to say
// against it: what tells an index apart from the files is stored in the index.
func forgeIndex(t *testing.T, root, tree, db string) {
	t.Helper()
	runAt(t, tree, testsupport.Devmap(t), "build", tree, "--db", db)
	honest := sqlite(t, repomap.StorePath(root), "SELECT content_hash FROM file_payloads JOIN paths ON id = file_id "+
		"WHERE path = '"+isoAlone+"' ORDER BY payload_id DESC LIMIT 1")
	sqlite(t, db, "UPDATE file_payloads SET content_hash = "+honest+
		" WHERE file_id = (SELECT id FROM paths WHERE path = '"+isoAlone+"')")
}

// sqlite runs one statement on a store, as whoever forges one would.
func sqlite(t *testing.T, db, statement string) string {
	t.Helper()
	out, err := exec.Command(testsupport.Tool(t, "sqlite3"), db, statement).CombinedOutput()
	if err != nil {
		t.Fatalf("sqlite3 %s: %v\n%s", statement, err, out)
	}
	return strings.TrimSpace(string(out))
}

// forgedTree is a directory of root's files in which iso imports svc.
func forgedTree(t *testing.T, root string) string {
	t.Helper()
	tree := t.TempDir()
	for _, name := range []string{"package.json", ".gitignore", "packages/svc/package.json", "packages/web/package.json",
		"packages/iso/package.json", svcLogin, svcBilling, webPage} {
		writeIn(t, tree, name, string(readFile(t, filepath.Join(root, filepath.FromSlash(name)))))
	}
	writeIn(t, tree, isoAlone, isoImportsLogin)
	return tree
}

// worktreeOf adds a linked worktree to root, with what git does not bring: DevMap's
// state directory and the gate's configuration.
func worktreeOf(t *testing.T, root string) string {
	t.Helper()
	lane := filepath.Join(t.TempDir(), "lane")
	runAt(t, root, testsupport.Tool(t, "git"), "worktree", "add", "-q", "--detach", lane)
	mustDo(t, os.Mkdir(filepath.Join(lane, repomap.StandaloneStateDir), 0o755))
	writeIn(t, lane, ".devcouncil/config.yaml", "harness:\n  posture: strict\n")
	return lane
}

// devMap runs a line through this host, as an agent without a task may.
func devMap(t *testing.T, args ...string) {
	t.Helper()
	stderr, restore := swapStderr(t)
	code := dispatch(append([]string{"map"}, args...))
	restore()
	if code != 0 {
		t.Fatalf("`dev map %s` = exit %d\n%s", strings.Join(args, " "), code, stderr)
	}
}

// checkForgedIndexOpensNothing holds the gate of a checkout whose index was forged to
// what it allows without one, for the reason given in want: neither the directory the
// false import names nor the subsystem around it. Then it has the store claim that the
// index was made here, which must open both: if it does not, something else refused and
// nothing was tested.
func checkForgedIndexOpensNothing(t *testing.T, root, want string) {
	t.Helper()
	for _, target := range []string{svcLogin, svcBilling} {
		d, stderr := decideFor(t, root, isoAlone, target)
		if !d.Blocked() {
			t.Errorf("a forged index opened %s: %s", target, d.Reason)
		}
		if !strings.Contains(stderr, want) || !strings.Contains(stderr, "`devmap build --full --manifest`") {
			t.Errorf("stderr does not say %q and what to do:\n%s", want, stderr)
		}
	}
	sqlite(t, repomap.StorePath(root), "UPDATE index_origin SET origin = 'built', donor = NULL")
	for _, target := range []string{svcLogin, svcBilling} {
		if d, stderr := decideFor(t, root, isoAlone, target); d.Blocked() {
			t.Fatalf("control: the same index did not open %s when it claims to be built here (%s)\n%s", target, d.Reason, stderr)
		}
	}
}

// `dev map *` needs no lease, and DevMap vouches for an unpacked index by the hashes
// stored in it. An agent can therefore pack an index of its own making and unpack it
// here. The gate must see that it was not made here, and see it again after a build
// that does not make it anew.
func TestAnUnpackedIndexOpensNothing(t *testing.T) {
	root := packagesRepo(t)
	tree := forgedTree(t, root)
	db, archive := filepath.Join(tree, "forged.sqlite"), filepath.Join(tree, "forged.tgz")
	forgeIndex(t, root, tree, db)
	runAt(t, tree, testsupport.Devmap(t), "cache", "pack", "--allow-plaintext", "--root", tree, "--db", db, "--out", archive)

	t.Chdir(root)
	devMap(t, "cache", "unpack", "--allow-plaintext", "--allow-foreign-repo", "--in", archive)
	devMap(t, "manifest", ".")
	checkForgedIndexOpensNothing(t, root, "the index was imported")

	devMap(t, "cache", "unpack", "--allow-plaintext", "--allow-foreign-repo", "--in", archive)
	devMap(t, "build", "--manifest", "--full")
	for _, target := range []string{svcLogin, svcBilling} {
		if d, _ := decideFor(t, root, isoAlone, target); !d.Blocked() {
			t.Errorf("a full build kept the forged import, which opened %s: %s", target, d.Reason)
		}
	}
	if d, stderr := decideFor(t, root, webPage, svcBilling); d.Blocked() {
		t.Errorf("after a full build the declared subsystems are still withheld: %s\n%s", d.Reason, stderr)
	}
}

// A full build makes the store this checkout's own again, and need not rewrite the code
// graph. The one an import left behind must not be taken for the new store's.
func TestAFullBuildDoesNotVouchForTheGraphAnImportLeft(t *testing.T) {
	for name, builds := range map[string][]string{
		"no file is written":           {"build --full"},
		"only the map is written":      {"build --full --repo-map"},
		"the map is written after it":  {"build --full", "manifest . --repo-map-only"},
		"a build after it writes none": {"build --full", "build"},
	} {
		t.Run(name, func(t *testing.T) {
			root := packagesRepo(t)
			tree := forgedTree(t, root)
			db, archive := filepath.Join(tree, "forged.sqlite"), filepath.Join(tree, "forged.tgz")
			forgeIndex(t, root, tree, db)
			runAt(t, tree, testsupport.Devmap(t), "cache", "pack", "--allow-plaintext", "--root", tree, "--db", db, "--out", archive)
			t.Chdir(root)
			devMap(t, "cache", "unpack", "--allow-plaintext", "--allow-foreign-repo", "--in", archive)
			devMap(t, "manifest", ".")
			for _, build := range builds {
				devMap(t, strings.Fields(build)...)
			}
			if origin := sqlite(t, repomap.StorePath(root), "SELECT origin FROM index_origin"); origin != "built" {
				t.Fatalf("control: the store says %q after a full build", origin)
			}
			if !graphCouples(t, root, isoAlone, svcLogin) {
				t.Fatal("control: the build rewrote the code graph, so nothing was tested")
			}
			if d, _ := decideFor(t, root, isoAlone, svcLogin); !d.Blocked() {
				t.Errorf("the graph the import left was believed: %s", d.Reason)
			}
		})
	}
}

// Only a devmap that keeps the record tells an import apart, so an agent without a task
// must not choose the devmap that `dev map` runs, or the directory that holds the store.
func TestAnAgentWithoutATaskDoesNotChooseTheDevmap(t *testing.T) {
	_, restore := swapStderr(t)
	g, err := openGate(packagesRepo(t))
	restore()
	mustDo(t, err)
	for line, blocked := range map[string]bool{
		"dev map cache unpack --in a":                       false,
		"DEVMAP_BIN=/tmp/x dev map cache unpack --in a":     true,
		"env DEVMAP_BIN=/tmp/x dev map cache unpack --in a": true,
		"export DEVMAP_BIN=/tmp/x; dev map build":           true,
		"PATH=/tmp:$PATH dev map cache unpack --in a":       true,
		"DEVMAP_HOME=/tmp/x dev map build":                  true,
	} {
		d, err := g.EvaluateCommand(line, nil)
		mustDo(t, err)
		if d.Blocked() != blocked {
			t.Errorf("`%s`: blocked = %v (%s), want %v", line, d.Blocked(), d.Reason, blocked)
		}
	}
}

// The index of another checkout is vouched for in the same way, and one may stand
// where the agent can write it, such as the temp directory.
func TestAnIndexSeededFromAnotherCheckoutOpensNothing(t *testing.T) {
	root := packagesRepo(t)
	donor, lane := worktreeOf(t, root), worktreeOf(t, root)
	writeIn(t, donor, isoAlone, isoImportsLogin)
	mustDo(t, os.MkdirAll(filepath.Dir(repomap.StorePath(donor)), 0o755))
	forgeIndex(t, root, donor, repomap.StorePath(donor))

	t.Chdir(lane)
	devMap(t, "seed", "--from", donor)
	devMap(t, "manifest", ".")
	checkForgedIndexOpensNothing(t, lane, "the index was imported")
}

// The session hook starts the index of a new worktree from its main checkout's. That
// is how nearly every worktree gets one, and the gate goes on applying it.
func TestAWorktreeSeededFromItsMainCheckoutKeepsItsSubsystems(t *testing.T) {
	root := packagesRepo(t)
	lane := worktreeOf(t, root)
	t.Chdir(lane)
	devMap(t, "build", "--manifest", "--seed-from", root)
	if d, stderr := decideFor(t, lane, webPage, svcBilling); d.Blocked() {
		t.Errorf("%s (%s)\n%s", d.Rule, d.Reason, stderr)
	}
	if d, _ := decideFor(t, lane, isoAlone, svcBilling); !d.Blocked() {
		t.Errorf("the seeded index opened a subsystem nothing imports: %s", d.Reason)
	}
}

// Unless the agent this gate judges could have written the main checkout's store.
func TestAWorktreeSeededFromAStoreTheAgentCouldWriteOpensNothing(t *testing.T) {
	root := packagesRepo(t)
	lane := worktreeOf(t, root)
	t.Chdir(lane)
	devMap(t, "build", "--manifest", "--seed-from", root)
	// Temp files are open to an agent only when its repository is outside every temp
	// directory. Moving TMPDIR, or TMP on Windows, puts the lane outside, unless it is
	// in /tmp.
	t.Setenv("TMPDIR", root)
	t.Setenv("TMP", root)
	if !agentMayWrite(lane, repomap.StorePath(root)) {
		t.Skip("the test's worktree is in a temp directory that neither TMPDIR nor TMP names")
	}
	for _, target := range []string{svcLogin, svcBilling} {
		d, stderr := decideFor(t, lane, webPage, target)
		if !d.Blocked() {
			t.Errorf("a store the agent could write opened %s: %s", target, d.Reason)
		}
		if want := "could write the store this index was copied from"; !strings.Contains(stderr, want) {
			t.Errorf("stderr does not say %q:\n%s", want, stderr)
		}
	}
}

// A relay's archives are read by every checkout that shares it, so putting one there
// is not something an agent does without a task, whatever its own gate makes of it.
func TestDevMapThroughThisHostPublishesNoIndex(t *testing.T) {
	for line, want := range map[string]bool{
		"cache push": true, "--json cache --db x push": true, "-vv cache push": true, "-- cache push": true,
		"": false, "cache status": false, "cache pack --out a": false, "cache pull": false, "cache unpack --in a": false,
		"search push": false, "seed": false, "build --seed-from /x": false, "--root cache impact push": false,
	} {
		if got := publishesIndex(strings.Fields(line)); got != want {
			t.Errorf("publishesIndex(%q) = %v, want %v", line, got, want)
		}
	}
	stderr, restore := swapStderr(t)
	code := dispatch([]string{"map", "cache", "push"})
	restore()
	if code != 2 || !strings.Contains(stderr.String(), "is not published through this command") {
		t.Errorf("`dev map cache push` = exit %d, want a refusal\n%s", code, stderr)
	}
}

// A devmap daemon with a relay token pushes this repository's index by itself,
// whichever command started it.
func TestDevMapThroughThisHostHandsNoDaemonTheRelayToken(t *testing.T) {
	environ := []string{"PATH=/bin", "GITPULSE_RELAY_URL=http://r", "GITPULSE_RELAY_TOKEN=t", "DEVMAP_AUTOSPAWN=1"}
	for line, token := range map[string]bool{
		"serve": false, "--root /x serve": false, "status": false, "hook session-start": false, "mcp": false, "": false,
		"search cache": false, "-vv cache status": false,
		"cache status": true, "--json cache status": true, "-- cache status": true,
	} {
		env := devmapEnv(strings.Fields(line), environ)
		if got := slices.Contains(env, "GITPULSE_RELAY_TOKEN=t"); got != token {
			t.Errorf("`dev map %s` hands devmap the relay token: %v, want %v", line, got, token)
		}
		if token && env[len(env)-1] != "DEVMAP_AUTOSPAWN=0" {
			t.Errorf("`dev map %s` can start a daemon with the relay token", line)
		}
		if !slices.Contains(env, "PATH=/bin") {
			t.Errorf("`dev map %s` lost the rest of the environment", line)
		}
	}
	if len(environ) != 4 || environ[2] != "GITPULSE_RELAY_TOKEN=t" {
		t.Errorf("the caller's environment was changed: %v", environ)
	}
}

// DevMap answers with the longest area over both of its tiers and lists at most
// 64 of each. Every file's own row names its area whether or not the area made
// the list, so neither a nested area nor one the cap dropped may be taken for
// the shorter area around it.
func TestOpenGateKeepsNestedAndUnlistedAreasApart(t *testing.T) {
	t.Run("an auxiliary area inside a subsystem", func(t *testing.T) {
		root := builtRepo(t, repomap.StandaloneStateDir, map[string]string{
			"package.json":                      `{"name":"root","private":true,"workspaces":["packages/*","packages/svc/fuzz"]}`,
			"packages/svc/package.json":         `{"name":"svc","version":"1.0.0"}`,
			"packages/svc/src/auth/login.ts":    "export function login() { return 1; }\n",
			"packages/svc/src/auth/user.ts":     "import { login } from \"./login\";\nexport function user() { return login(); }\n",
			"packages/svc/fuzz/package.json":    `{"name":"svc-fuzz","version":"1.0.0"}`,
			"packages/svc/fuzz/src/target.ts":   "export function target() { return 1; }\n",
			"packages/svc/fuzz/src/campaign.ts": "import { target } from \"./target\";\nexport function campaign() { return target(); }\n",
		})
		manifest := string(readFile(t, repomap.RepoMapPath(root)))
		var areas struct {
			Subsystems, Auxiliary []struct{ Area string }
		}
		mustDo(t, json.Unmarshal([]byte(strings.Replace(manifest, `"auxiliary_areas"`, `"auxiliary"`, 1)), &areas))
		if len(areas.Subsystems) != 1 || areas.Subsystems[0].Area != "packages/svc" ||
			len(areas.Auxiliary) != 1 || areas.Auxiliary[0].Area != "packages/svc/fuzz" {
			t.Fatalf("the fixture no longer nests an auxiliary area in a subsystem: %+v", areas)
		}
		for _, target := range []string{"packages/svc/package.json", "packages/svc/src/auth/login.ts", "packages/svc/new.ts"} {
			if d, _ := decideFor(t, root, "packages/svc/fuzz/src/target.ts", target); !d.Blocked() {
				t.Errorf("planned in fuzz, write %s: %s", target, d.Reason)
			}
		}
		if d, _ := decideFor(t, root, "packages/svc/fuzz/src/target.ts", "packages/svc/fuzz/new/a.ts"); d.Blocked() {
			t.Errorf("a new file in the planned file's own area was refused: %s (%s)", d.Rule, d.Reason)
		}
	})

	t.Run("areas past the cap", func(t *testing.T) {
		files := map[string]string{
			"package.json":   `{"name":"root","private":true,"workspaces":["packages/*"]}`,
			"packages/s5.ts": "export function s5() { return 5; }\n",
		}
		for i := range 80 {
			dir := fmt.Sprintf("packages/p%02d/", i)
			files[dir+"package.json"] = fmt.Sprintf(`{"name":"p%02d","version":"1.0.0"}`, i)
			files[dir+"src/a.ts"] = fmt.Sprintf("export function f%d() { return %d; }\n", i, i)
		}
		for i := range 4 {
			files[fmt.Sprintf("packages/s%d.ts", i)] = fmt.Sprintf("import { s5 } from \"./s5\";\nexport function s%d() { return s5(); }\n", i)
		}
		root := builtRepo(t, repomap.StandaloneStateDir, files)
		var manifest struct {
			Subsystems []struct{ Area string }
		}
		mustDo(t, json.Unmarshal(readFile(t, repomap.RepoMapPath(root)), &manifest))
		listed := map[string]bool{}
		for _, s := range manifest.Subsystems {
			listed[s.Area] = true
		}
		if !listed["packages"] || listed["packages/p78"] || listed["packages/p79"] {
			t.Fatalf("the fixture needs packages listed and p78, p79 dropped; listed: %v", listed)
		}
		for _, tc := range []struct {
			target  string
			allowed bool
		}{
			{"packages/p79/src/a.ts", false},
			{"packages/p79/src/new.ts", false},
			{"packages/s5.ts", false},
			{"packages/p00/src/a.ts", false},
			{"packages/p78/package.json", true},
			{"packages/p78/lib/new.ts", true},
		} {
			d, stderr := decideFor(t, root, "packages/p78/src/a.ts", tc.target)
			if d.Blocked() == tc.allowed {
				t.Errorf("planned p78, write %s = %s %s (%s)\n%s", tc.target, d.Action, d.Rule, d.Reason, stderr)
			}
		}
	})
}

// A manifest with no code graph beside it (`devmap manifest --repo-map-only`,
// or a graph that was cleaned up) says what the subsystems are and not which are
// coupled. The gate then has no map at all: it is said, it is on the decision,
// and even the write inside one declared subsystem is refused.
func TestOpenGateWithAManifestAndNoCodeGraphHasNoMap(t *testing.T) {
	root := packagesRepo(t)
	mustDo(t, os.Remove(repomap.CodeGraphPath(root)))
	for _, target := range []string{svcBilling, isoAlone} {
		d, stderr := decideFor(t, root, svcLogin, target)
		if !d.Blocked() || !slices.Contains(d.Degraded, "repo_map.unavailable") {
			t.Errorf("write %s = %s %s degraded=%v, want a refusal under repo_map.unavailable", target, d.Action, d.Rule, d.Degraded)
		}
		for _, want := range []string{repomap.CodeGraphPath(root), repomap.RepoMapPath(root), "no map is built from it alone", "devmap build --manifest"} {
			if !strings.Contains(stderr, want) {
				t.Errorf("stderr does not say %q:\n%s", want, stderr)
			}
		}
	}
}

// The files that decide the gate's scope are not the judged agent's to edit: no
// plan, posture or operation reaches them, by path or through a shell line.
//
// This held before the gate read a manifest and no rule was added for it: the
// test keeps it, now that the manifest decides something.
func TestAnAgentCannotEditTheFilesThatDecideItsScope(t *testing.T) {
	root := packagesRepo(t)
	paths := []string{
		".devmap/repo_map.json", ".devmap/graph/code_graph.json", ".DEVMAP/repo_map.json",
		"packages/../.devmap/repo_map.json", repomap.RepoMapPath(root), ".devcouncil/repo_map.json", ".devmap",
	}
	// Another name for the same file, spelled like any source file.
	if err := os.Link(repomap.RepoMapPath(root), filepath.Join(root, "packages", "iso", "src", "map.json")); errors.Is(err, fs.ErrNotExist) {
		t.Fatalf("the fixture has no manifest to link: %v", err)
	} else if err != nil {
		t.Logf("hard links are not available here, so that row is left out: %v", err)
	} else {
		paths = append(paths, "packages/iso/src/map.json")
	}
	for _, posture := range []string{"strict", "dev"} {
		mustDo(t, os.WriteFile(filepath.Join(root, ".devcouncil", "config.yaml"), []byte("harness:\n  posture: "+posture+"\n"), 0o644))
		_, restore := swapStderr(t)
		g, err := openGate(root)
		restore()
		if err != nil {
			t.Fatal(err)
		}
		for _, path := range paths {
			task := &dc.Task{ID: "TASK-1", PlannedFiles: []dc.PlannedFile{
				{Path: path, AllowedChange: dc.ChangeModify}, {Path: "**", AllowedChange: dc.ChangeModify},
			}}
			for _, op := range []dc.Operation{dc.OpCreate, dc.OpModify, dc.OpDelete, dc.OpWrite} {
				d, err := g.EvaluateWrite(path, task, op)
				if err != nil {
					t.Fatal(err)
				}
				if !d.Blocked() || d.Rule != policy.RuleRestrictedPath {
					t.Errorf("%s: %s %s = %s %s, want a refusal under %s", posture, op, path, d.Action, d.Rule, policy.RuleRestrictedPath)
				}
			}
		}
		for _, line := range []string{
			"echo '{}' > .devmap/repo_map.json",
			"cp packages/svc/package.json .devmap/repo_map.json",
			"ln -sf ../packages/iso/src/map.json .devmap/repo_map.json",
			"rm .devmap/repo_map.json",
		} {
			d, err := g.EvaluateCommand(line, plannedInA)
			if err != nil {
				t.Fatal(err)
			}
			if !d.Blocked() {
				t.Errorf("%s: %q was allowed: %s", posture, line, d.Reason)
			}
		}
	}
}

// DEVMAP_HOME can put the state directory at a path no rule protects, and a
// symbolic link can do the same to .devmap. An agent could then plan
// repo_map.json and declare the whole repository one subsystem, or the code graph and
// couple all of it, so files kept there are not used however fresh they are.
func TestOpenGateIgnoresAMapTheAgentCouldEdit(t *testing.T) {
	check := func(t *testing.T, root string) {
		t.Helper()
		for _, target := range []string{svcLogin, svcBilling} {
			d, stderr := decideFor(t, root, webPage, target)
			if !d.Blocked() {
				t.Errorf("a map at an unprotected path opened %s: %s", target, d.Reason)
			}
			if !strings.Contains(stderr, "is not a protected path") {
				t.Errorf("stderr does not say the map was left out:\n%s", stderr)
			}
		}
	}
	t.Run("DEVMAP_HOME inside the repository", func(t *testing.T) {
		root := packagesRepo(t)
		mustDo(t, os.Rename(filepath.Join(root, ".devmap"), filepath.Join(root, "state")))
		t.Setenv(repomap.DevmapHomeEnv, "state")
		check(t, root)
	})
	t.Run(".devmap linked to a directory in the repository", func(t *testing.T) {
		root := packagesRepo(t)
		mustDo(t, os.Rename(filepath.Join(root, ".devmap"), filepath.Join(root, "state")))
		if err := os.Symlink("state", filepath.Join(root, ".devmap")); err != nil {
			t.Skipf("symbolic links are not available here: %v", err)
		}
		check(t, root)
	})
	t.Run("the store's directory linked to one in the repository", func(t *testing.T) {
		// Both files are protected here and the record that vouches for them is not.
		root := packagesRepo(t)
		mustDo(t, os.Rename(filepath.Join(root, ".devmap", "codeintel"), filepath.Join(root, "state")))
		if err := os.Symlink(filepath.Join("..", "state"), filepath.Join(root, ".devmap", "codeintel")); err != nil {
			t.Skipf("symbolic links are not available here: %v", err)
		}
		check(t, root)
	})
	t.Run("DEVMAP_HOME outside the repository is out of the agent's reach", func(t *testing.T) {
		root := packagesRepo(t)
		t.Setenv(repomap.DevmapHomeEnv, filepath.Join(t.TempDir(), "state"))
		runAt(t, root, testsupport.Devmap(t), "build", "--manifest")
		if d, stderr := decideFor(t, root, webPage, svcBilling); d.Blocked() {
			t.Errorf("a manifest outside the repository was not applied: %s (%s)\n%s", d.Rule, d.Reason, stderr)
		}
	})
}

// linkInstead moves the file at path to target and leaves a symbolic link.
func linkInstead(t *testing.T, path, target string) {
	t.Helper()
	mustDo(t, os.Rename(path, target))
	if err := os.Symlink(target, path); err != nil {
		t.Skipf("symbolic links are not available here: %v", err)
	}
}

// hardLink gives the file at path a second name. Only a file system without hard
// links skips the test: a file that is not there is a broken fixture.
func hardLink(t *testing.T, path, second string) {
	t.Helper()
	_, err := os.Lstat(path)
	mustDo(t, err)
	if err := os.Link(path, second); err != nil {
		t.Skipf("hard links are not available here: %v", err)
	}
}

func mustDo(t *testing.T, err error) {
	t.Helper()
	if err != nil {
		t.Fatal(err)
	}
}

func readFile(t *testing.T, path string) []byte {
	t.Helper()
	raw, err := os.ReadFile(path)
	mustDo(t, err)
	return raw
}

// The MCP host builds its gate from the analysed repository's own config.yaml.
// A line there that switches the gate off used to be taken at its word: yolo
// turned every gate off, hard rules included, for the agent the gate exists to
// contain. It now refuses to build the gate at all — the host serves without
// one and devcouncil_policy_check_write answers not_initialized — and says
// which file, line and key did it. A tightening file builds as before
// (gateRepo's strict posture is exactly that).
func TestOpenGateRefusesARepositoryConfigThatLowersTheGate(t *testing.T) {
	for _, tc := range []struct{ doc, at string }{
		{"harness:\n  posture: yolo\n", "harness.posture (line 2)"},
		{"# tuning\npolicy.hard_rules.enabled: false\n", "policy.hard_rules.enabled (line 2)"},
		{"policy:\n  file:\n    mode: off\n", "policy.file.mode (line 3)"},
	} {
		root := gateRepo(t, nil)
		cfg := filepath.Join(root, ".devcouncil", "config.yaml")
		if err := os.WriteFile(cfg, []byte(tc.doc), 0o644); err != nil {
			t.Fatal(err)
		}
		g, err := openGate(root)
		if err == nil {
			t.Fatalf("%q built a gate (%v); a repository config may not lower its own gate", tc.doc, g != nil)
		}
		for _, want := range []string{cfg, tc.at, "only tighten"} {
			if !strings.Contains(err.Error(), want) {
				t.Errorf("%q: refusal %q does not name %q", tc.doc, err, want)
			}
		}
	}
}

// fnmatch is the one matcher policy decisions are made with
// (docs/gusset-candidates.md): a nil Matcher is fnmatch. The gate used to be
// handed the Gusset engine on unix, which answered the same questions about
// twice as slowly and could refuse a decision under path.engine_unavailable.
func TestOpenGateDecidesWithFnmatch(t *testing.T) {
	g, err := openGate(gateRepo(t, nil))
	if err != nil {
		t.Fatalf("openGate: %v", err)
	}
	if g.Matcher != nil {
		t.Fatalf("gate matcher is %T; policy decisions must use fnmatch (nil)", g.Matcher)
	}
}
