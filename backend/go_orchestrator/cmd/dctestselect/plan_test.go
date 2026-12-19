package main

import (
	"bytes"
	"context"
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
)

const (
	headSHA = "1111111111111111111111111111111111111111"
	baseSHA = "2222222222222222222222222222222222222222"
	module  = "example.com/m"
)

// workspace is a small stand-in for the real one, with every shape the mapper
// has a rule for: a lib plus a src/main.rs bin and an isolated test (ca), a
// harness crate with autotests off (cb), a bin-only crate (devmap-cli), a
// crate the job excludes (dc-store), and a target that needs a feature (cf).
func workspace() *RustWorkspace {
	t := func(name, src string, kinds ...string) RustTarget {
		return RustTarget{Name: name, Kinds: kinds, Src: src, Test: true}
	}
	return &RustWorkspace{Packages: []RustPackage{
		{Name: "ca", Dir: "rust/ca", Targets: []RustTarget{
			t("ca", "rust/ca/src/lib.rs", "lib"), t("ca", "rust/ca/src/main.rs", "bin"),
			t("foo", "rust/ca/tests/foo.rs", "test"), t("bar", "rust/ca/tests/bar.rs", "test"),
		}},
		{Name: "cb", Dir: "rust/cb", Targets: []RustTarget{
			t("cb", "rust/cb/src/lib.rs", "lib"), t("it", "rust/cb/tests/it.rs", "test"),
		}},
		{Name: "cc", Dir: "rust/cc", Targets: []RustTarget{
			t("cc", "rust/cc/src/lib.rs", "lib"), t("deep", "rust/cc/tests/deep/main.rs", "test"),
		}},
		{Name: "cf", Dir: "rust/cf", Targets: []RustTarget{
			t("cf", "rust/cf/src/lib.rs", "lib"),
			t("gated", "rust/cf/tests/gated.rs", "test"),
		}},
		{Name: "devmap-cli", Dir: "rust/devmap-cli", Targets: []RustTarget{
			t("devmap", "rust/devmap-cli/src/main.rs", "bin"), t("it", "rust/devmap-cli/tests/it.rs", "test"),
		}},
		{Name: "dc-store", Dir: "rust/dc-store", Targets: []RustTarget{t("dc_store", "rust/dc-store/src/lib.rs", "lib")}},
	}}
}

func goWorkspace() *GoWorkspace {
	return &GoWorkspace{Module: module, Packages: []GoPackage{
		{ImportPath: module + "/pkga", Dir: "go/pkga", TestFiles: []string{"go/pkga/a_test.go"}, GoFiles: []string{"go/pkga/a.go"}},
		{ImportPath: module + "/drv", Dir: "go/drv", TestFiles: []string{"go/drv/d_test.go"}, Imports: []string{module + "/testsupport", "testing"}},
		{ImportPath: module + "/viadevmap", Dir: "go/viadevmap", TestFiles: []string{"go/viadevmap/v_test.go"}, Imports: []string{module + "/dc/devmap"}},
		{ImportPath: module + "/plain", Dir: "go/plain", TestFiles: []string{"go/plain/p_test.go"}, Imports: []string{"strings"}},
		{ImportPath: module + "/testsupport", Dir: "go/testsupport", GoFiles: []string{"go/testsupport/t.go"}},
	}}
}

type blastOpt func(*devmap.Blast)

func withTests(paths ...string) blastOpt {
	return func(b *devmap.Blast) {
		for i, p := range paths {
			b.Tests = append(b.Tests, devmap.BlastTest{Distance: i, Path: p})
		}
	}
}

func withSeed(file, name string) blastOpt {
	return func(b *devmap.Blast) {
		b.Seeds = append(b.Seeds, devmap.BlastSeed{FilePath: file, QualifiedName: file + "::" + name, StartLine: 1, EndLine: 2})
	}
}

func withLimit(kind string, depth, reached int) blastOpt {
	return func(b *devmap.Blast) {
		b.Complete = false
		b.Unavailable = append(b.Unavailable, devmap.BlastUnavailable{Kind: kind, Depth: &depth, Reached: &reached, Raw: []byte(`{"kind":"` + kind + `"}`)})
	}
}

func withUnattributed(path, reason string) blastOpt {
	return func(b *devmap.Blast) {
		b.Complete = false
		b.Unattributed = append(b.Unattributed, devmap.BlastUnattributed{Path: path, Reason: reason})
		b.Unavailable = append(b.Unavailable, devmap.BlastUnavailable{Kind: "change_unattributed", Raw: []byte(`{"kind":"change_unattributed"}`)})
	}
}

func withChanged(paths ...string) blastOpt {
	return func(b *devmap.Blast) {
		for _, p := range paths {
			b.ChangedFiles = append(b.ChangedFiles, devmap.BlastChangedFile{Path: p, Status: "modified"})
		}
	}
}

// inputs is a healthy set of answers; each test changes one thing.
func inputs(opts ...blastOpt) Inputs {
	b := &devmap.Blast{Change: baseSHA + ".." + headSHA, Complete: true}
	for _, o := range opts {
		o(b)
	}
	return Inputs{
		Base: baseSHA, Head: headSHA, Trigger: "push", Blast: b,
		Rust: workspace(), Go: goWorkspace(), Excludes: DefaultRustExcludes, RustDir: "rust", GoDir: "go",
		GussetDirs: []string{"rust/dc-glob"},
	}
}

func cmds(p Plan) []string {
	var out []string
	for _, s := range p.Selected {
		out = append(out, s.Display)
	}
	return out
}

func wantCmd(t *testing.T, p Plan, want string) Selected {
	t.Helper()
	for _, s := range p.Selected {
		if s.Display == want {
			return s
		}
	}
	t.Fatalf("selection lacks %q; it is %q (everything=%t, widened=%v)", want, cmds(p), p.Everything, p.Widened)
	return Selected{}
}

func wantEverything(t *testing.T, p Plan, reasonPart string) {
	t.Helper()
	if !p.Everything {
		t.Fatalf("selection = %q; want everything (%s)", cmds(p), reasonPart)
	}
	if len(p.Selected) != 0 {
		t.Errorf("an everything plan must not also list commands: %q", cmds(p))
	}
	if len(p.Widened) == 0 || p.Widened[0].Scope != "everything" || !strings.Contains(p.Widened[0].Reason, reasonPart) {
		t.Errorf("widened = %+v; want an everything entry naming %q", p.Widened, reasonPart)
	}
}

func TestASourceFileSelectsEveryTargetOfItsCrate(t *testing.T) {
	p := BuildPlan(inputs(
		withSeed("rust/ca/src/engine.rs", "run"),
		withChanged("rust/ca/src/engine.rs"),
		withTests("rust/ca/src/engine.rs")))
	if p.Everything {
		t.Fatalf("a source change inside the mapping must not widen: %v", p.Widened)
	}
	whole := wantCmd(t, p, "cargo test --locked -p ca --no-fail-fast")
	if whole.Dir != "rust" || len(whole.Units) != 1 || !reflect.DeepEqual(whole.Units[0], Unit{Kind: "rust", Pkg: "ca", Runs: []UnitRun{{"src/lib.rs", "ca"}, {"src/main.rs", "ca"}, {"tests/foo.rs", "foo"}, {"tests/bar.rs", "bar"}}}) {
		t.Errorf("unit = %+v dir=%q", whole.Units, whole.Dir)
	}
	if len(whole.Seeds) != 1 || whole.Seeds[0] != "rust/ca/src/engine.rs::run" || len(whole.Files) != 1 {
		t.Errorf("a selected command must name the files and the seeds it came from: files=%v seeds=%v", whole.Files, whole.Seeds)
	}
	for _, c := range cmds(p) {
		if strings.Contains(c, " -- ") {
			t.Errorf("a libtest filter was emitted: %q", c)
		}
	}
}

func TestAModuleFileAndTheCrateRootBothSelectTheWholeCrateWithNoFilter(t *testing.T) {
	for _, files := range [][]string{{"rust/ca/src/a/b.rs"}, {"rust/ca/src/c/mod.rs"}, {"rust/ca/src/lib.rs"}, {"rust/ca/src/a/b.rs", "rust/ca/src/c/mod.rs", "rust/ca/src/lib.rs"}} {
		p := BuildPlan(inputs(withTests(files...)))
		if got := cmds(p); len(got) != 1 || got[0] != "cargo test --locked -p ca --no-fail-fast" {
			t.Errorf("%v selected %q, want the one whole-crate command", files, got)
		}
	}
}

func TestAChangedSourceFileSelectsItsCrateWhetherOrNotTheGraphReachedATest(t *testing.T) {
	// The blast names no test at all: the rule still selects the crate.
	in := inputs(withSeed("rust/ca/src/engine.rs", "run"))
	in.GitChanged = []string{"rust/ca/src/engine.rs"}
	wantCmd(t, BuildPlan(in), "cargo test --locked -p ca --no-fail-fast")
}

func TestADeclaredTestTargetSelectsItsWholeCrateWithNoTargetFilter(t *testing.T) {
	p := BuildPlan(inputs(withTests("rust/ca/tests/foo.rs", "rust/ca/tests/bar.rs")))
	wantCmd(t, p, "cargo test --locked -p ca --no-fail-fast")
}

func TestAnyOtherFileUnderTestsSelectsEveryTargetOfItsCrate(t *testing.T) {
	for _, file := range []string{"rust/cb/tests/m.rs", "rust/cb/tests/orphan.rs", "rust/ca/tests/support/mod.rs", "rust/cc/tests/deep/helper.rs", "rust/ca/tests/fixtures/sample.rs"} {
		pkg := strings.Split(file, "/")[1]
		p := BuildPlan(inputs(withTests(file)))
		wantCmd(t, p, "cargo test --locked -p "+pkg+" --no-fail-fast")
	}
}

func TestAModuleOfAnAutoDiscoveredBinSelectsEveryTargetIncludingThatBin(t *testing.T) {
	in := inputs(withSeed("rust/ca/src/bin/tool/helper.rs", "h"), withChanged("rust/ca/src/bin/tool/helper.rs"), withTests("rust/ca/src/bin/tool/helper.rs"))
	for i := range in.Rust.Packages {
		if in.Rust.Packages[i].Name == "ca" {
			in.Rust.Packages[i].Targets = append(in.Rust.Packages[i].Targets, RustTarget{Name: "tool", Kinds: []string{"bin"}, Src: "rust/ca/src/bin/tool.rs", Test: true})
		}
	}
	// `-p ca` runs every bin cargo metadata lists, auto-discovered ones included.
	wantCmd(t, BuildPlan(in), "cargo test --locked -p ca --no-fail-fast")
}

func TestABinOnlyCratesSourceSelectsTheCrateNotALibThatDoesNotExist(t *testing.T) {
	p := BuildPlan(inputs(withChanged("rust/devmap-cli/src/hook.rs"), withTests("rust/devmap-cli/src/hook.rs")))
	wantCmd(t, p, "cargo test --locked -p devmap-cli --no-fail-fast")
	for _, c := range cmds(p) {
		if strings.Contains(c, "--lib") {
			t.Errorf("devmap-cli has no lib target, so --lib would be a cargo error: %q", c)
		}
	}
}

func TestAGoTestFileRunsItsPackage(t *testing.T) {
	p := BuildPlan(inputs(withSeed("go/pkga/a.go", "Do"), withTests("go/pkga/a_test.go")))
	got := wantCmd(t, p, "go test -count=1 -json "+module+"/pkga")
	if got.Dir != "go" || len(got.Seeds) != 1 || len(got.Files) != 1 {
		t.Errorf("dir=%q seeds=%v files=%v", got.Dir, got.Seeds, got.Files)
	}
}

func TestReachedPathsOutsideTheJobsFullSuiteAreDroppedAndLoggedNeverRun(t *testing.T) {
	p := BuildPlan(inputs(withTests(
		"rust/dc-store/src/lib.rs",  // excluded package
		"rust/elsewhere/tests/x.rs", // not a workspace member
		"go/nowhere/n_test.go",      // not a go list package
		"docs/notes.md",             // not a test file
		"rust/ca/benches/b.rs",      // neither tests/ nor src/
		"rust/ca/src/engine.rs")))
	if p.Everything {
		t.Fatalf("a reached test the mapping cannot place is dropped, not a reason to run everything: %v", p.Widened)
	}
	wantCmd(t, p, "cargo test --locked -p ca --no-fail-fast")
	reasons := map[string]string{}
	for _, d := range p.Dropped {
		reasons[d.Path] = d.Reason
	}
	for path, part := range map[string]string{
		"rust/dc-store/src/lib.rs":  "excluded",
		"rust/elsewhere/tests/x.rs": "outside every main-workspace member",
		"go/nowhere/n_test.go":      "in no package of the module",
		"docs/notes.md":             "not a supported Rust, Go, TypeScript, Python, or Swift file",
		"rust/ca/benches/b.rs":      "outside src/ and tests/",
	} {
		if !strings.Contains(reasons[path], part) {
			t.Errorf("%s: reason = %q, want it to say %q", path, reasons[path], part)
		}
	}
	for _, c := range cmds(p) {
		if strings.Contains(c, "dc-store") {
			t.Errorf("a command outside the full suite's universe was selected: %q", c)
		}
	}
}

func TestAChangedRustOrGoPathTheMappingCannotPlaceRunsEverything(t *testing.T) {
	for file, reason := range map[string]string{
		"rust/ca/examples/demo.rs":      "outside src/ and tests/ of ca",
		"rust/ca/benches/b.rs":          "outside src/ and tests/ of ca",
		"rust/ca/fixtures/sample.rs":    "outside src/ and tests/ of ca",
		"rust/gusset-engine/src/lib.rs": "outside every main-workspace member",
		"rust/outside/src/lib.rs":       "outside every main-workspace member",
		"go/pkga/testdata/sample.go":    "in no package of the module",
		"go/orphan/x.go":                "in no package of the module",
	} {
		t.Run(file, func(t *testing.T) {
			in := inputs(withTests("rust/ca/src/engine.rs"))
			in.GitChanged = []string{file}
			wantEverything(t, BuildPlan(in), reason)
			wantEverything(t, BuildPlan(inputs(withChanged(file), withTests("rust/ca/src/engine.rs"))), reason)
		})
	}
}

func TestAChangeInACrateRustGussetEngineDependsOnRunsEverything(t *testing.T) {
	in := inputs(withSeed("rust/dc-glob/src/lib.rs", "m"), withChanged("rust/dc-glob/src/lib.rs"))
	wantEverything(t, BuildPlan(in), "rust/gusset-engine depends on and Go links through cgo")
	// A change elsewhere in the same workspace does not.
	other := inputs(withChanged("rust/ca/src/engine.rs"))
	if p := BuildPlan(other); p.Everything {
		t.Fatalf("an unrelated crate widened: %v", p.Widened)
	}
	// And an unreadable manifest fails closed.
	broken := inputs(withChanged("rust/ca/src/engine.rs"))
	broken.GussetErr = errors.New("no such file")
	wantEverything(t, BuildPlan(broken), "gusset-engine's dependencies could not be read")
}

// The real manifest, as read from this repository's rust/gusset-engine/Cargo.toml.
const gussetManifest = `[package]
name = "devcouncil-gusset-engine"

[workspace]

[dependencies]
gusset_core = { package = "gusset", path = "../../../gusset/crates/gusset" }
dc-glob = { path = "../dc-glob" }
# other = { path = "../not-a-dependency" }
`

func TestGussetDependenciesAreReadFromTheManifest(t *testing.T) {
	read := func(rel string) ([]byte, error) {
		if rel != "rust/gusset-engine/Cargo.toml" {
			return nil, os.ErrNotExist
		}
		return []byte(gussetManifest), nil
	}
	dirs, err := gussetDependencies("rust", read)
	if err != nil || !reflect.DeepEqual(dirs, []string{"rust/dc-glob"}) {
		t.Fatalf("dirs=%v err=%v; the Gusset sibling is outside the repository and a commented line is not a dependency", dirs, err)
	}
	if _, err := gussetDependencies("rust", func(string) ([]byte, error) { return nil, os.ErrNotExist }); err == nil {
		t.Error("an unreadable manifest was accepted")
	}
	if _, err := gussetDependencies("rust", func(string) ([]byte, error) { return []byte("[package]\n"), nil }); err == nil {
		t.Error("a manifest naming no in-repository dependency was accepted: the rule would be silently gone")
	}
}

func TestChangeUnattributedRunsEveryTargetOfTheOwningCrate(t *testing.T) {
	p := BuildPlan(inputs(
		withUnattributed("rust/ca/src/lib.rs", "outside_every_symbol"),
		withLimit("impact_incomplete", 3, 238),
		withTests("go/pkga/a_test.go")))
	if p.Everything {
		t.Fatalf("an unattributed range widens to its crate, not to everything: %v", p.Widened)
	}
	wantCmd(t, p, "cargo test --locked -p ca --no-fail-fast")
	wantCmd(t, p, "go test -count=1 -json "+module+"/pkga")
	found := false
	for _, w := range p.Widened {
		found = found || (w.Scope == "crate ca" && strings.Contains(w.Reason, "rust/ca/src/lib.rs"))
	}
	if !found {
		t.Errorf("the widening to crate ca was not logged: %+v", p.Widened)
	}
}

func TestChangeUnattributedInAGoFileRunsThatPackage(t *testing.T) {
	p := BuildPlan(inputs(withUnattributed("go/pkga/a.go", "outside_every_symbol")))
	wantCmd(t, p, "go test -count=1 -json "+module+"/pkga")
}

func TestChangeUnattributedInAnExcludedCrateIsLoggedAsDroppedNotWidened(t *testing.T) {
	p := BuildPlan(inputs(
		withUnattributed("rust/dc-store/src/lib.rs", "outside_every_symbol"),
		withTests("rust/ca/src/engine.rs")))
	if p.Everything {
		t.Fatalf("widened to everything: %v", p.Widened)
	}
	if len(p.Dropped) != 1 || p.Dropped[0].Path != "rust/dc-store/src/lib.rs" {
		t.Errorf("dropped = %+v", p.Dropped)
	}
	wantCmd(t, p, "cargo test --locked -p ca --no-fail-fast")
}

func TestAChangeOutsideAnySymbolWithNoOwnerRunsEverything(t *testing.T) {
	wantEverything(t, BuildPlan(inputs(withUnattributed("tools/orphan.rs", "outside_every_symbol"))), "no owning test unit")
}

func TestAnUnindexedFileRunsEverything(t *testing.T) {
	wantEverything(t, BuildPlan(inputs(withUnattributed("rust/ca/src/new.xyz", "file_not_indexed"), withTests("rust/ca/src/engine.rs"))), "not indexed")
}

func TestAPureRenameRunsEverything(t *testing.T) {
	in := inputs(withChanged("rust/ca/src/new.rs"), withTests("rust/ca/src/new.rs"))
	in.Blast.Unattributed = append(in.Blast.Unattributed, devmap.BlastUnattributed{
		Path:   "rust/ca/src/new.rs",
		Reason: "file_renamed",
		From:   "rust/ca/src/old.rs",
	})
	in.Blast.Unavailable = append(in.Blast.Unavailable, devmap.BlastUnavailable{
		Kind: "change_unattributed",
		Raw:  []byte(`{"kind":"change_unattributed"}`),
	})
	wantEverything(t, BuildPlan(in), "renamed without content edits")
}

func TestADeletedFileRunsEverything(t *testing.T) {
	in := inputs(withChanged("rust/ca/src/gone.rs"), withTests("rust/ca/src/engine.rs"))
	in.Blast.Complete = false
	in.Blast.Unattributed = append(in.Blast.Unattributed, devmap.BlastUnattributed{
		Path:   "rust/ca/src/gone.rs",
		Reason: "no_post_image_lines",
		Status: "deleted",
	})
	in.Blast.Unavailable = append(in.Blast.Unavailable, devmap.BlastUnavailable{
		Kind: "change_unattributed",
		Raw:  []byte(`{"kind":"change_unattributed"}`),
	})
	wantEverything(t, BuildPlan(in), "was deleted")
}

func TestUnattributedIntegrityFailuresAndUnknownReasonsRunEverything(t *testing.T) {
	cases := []struct {
		name     string
		path     string
		reason   string
		status   string
		wantPart string
	}{
		{"basis_mismatch_rust", "rust/ca/src/lib.rs", "basis_mismatch", "", "basis mismatch"},
		{"basis_mismatch_go", "go/pkga/a.go", "basis_mismatch", "", "basis mismatch"},
		{"content_unavailable", "rust/ca/src/lib.rs", "content_unavailable", "", "read file content"},
		{"beyond_end_of_file", "go/pkga/a.go", "beyond_end_of_file", "", "beyond indexed file length"},
		{"no_post_image_lines_empty_status", "rust/ca/src/lib.rs", "no_post_image_lines", "", "no post-image lines"},
		{"no_post_image_lines_modified", "go/pkga/a.go", "no_post_image_lines", "modified", "no post-image lines"},
		{"no_post_image_lines_binary", "rust/ca/src/lib.rs", "no_post_image_lines", "binary", "no post-image lines"},
		{"no_post_image_lines_deleted", "rust/ca/src/lib.rs", "no_post_image_lines", "deleted", "was deleted"},
		{"file_not_indexed", "rust/ca/src/lib.rs", "file_not_indexed", "", "not indexed"},
		{"file_renamed", "rust/ca/src/lib.rs", "file_renamed", "", "renamed without content edits"},
		{"unknown_reason", "go/pkga/a.go", "future_unattributed_reason", "", "unrecognized unattributed reason"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			in := inputs(withChanged(tc.path), withTests("rust/ca/src/engine.rs"))
			in.Blast.Complete = false
			in.Blast.Unavailable = append(in.Blast.Unavailable, devmap.BlastUnavailable{
				Kind: "change_unattributed",
				Raw:  []byte(`{"kind":"change_unattributed"}`),
			})
			in.Blast.Unattributed = append(in.Blast.Unattributed, devmap.BlastUnattributed{
				Path:   tc.path,
				Reason: tc.reason,
				Status: tc.status,
			})
			wantEverything(t, BuildPlan(in), tc.wantPart)
		})
	}
}

func TestPartialCoverageAndUnexplainedIncompleteBlastRunEverything(t *testing.T) {
	t.Run("partial_coverage", func(t *testing.T) {
		in := inputs(withChanged("rust/ca/src/engine.rs"), withTests("rust/ca/src/engine.rs"))
		in.Blast.Complete = false
		in.Blast.Unavailable = []devmap.BlastUnavailable{{Kind: "partial_coverage", Raw: []byte(`{"kind":"partial_coverage"}`)}}
		wantEverything(t, BuildPlan(in), "partial_coverage")
	})

	t.Run("unexplained_incomplete", func(t *testing.T) {
		in := inputs(withChanged("rust/ca/src/engine.rs"), withTests("rust/ca/src/engine.rs"))
		in.Blast.Complete = false
		wantEverything(t, BuildPlan(in), "complete=false without an explained cause")
	})
}

func TestSummarizeRecordsUnattributedDetailsForBenignWidening(t *testing.T) {
	in := inputs(
		withChanged("rust/ca/src/lib.rs"),
		withUnattributed("rust/ca/src/lib.rs", "outside_every_symbol"),
		withTests("rust/ca/src/engine.rs"),
	)
	in.Blast.Unavailable = append(in.Blast.Unavailable, devmap.BlastUnavailable{
		Kind: "owners_unavailable",
		Raw:  []byte(`{"kind":"owners_unavailable"}`),
	})
	p := BuildPlan(in)
	if p.Everything {
		t.Fatalf("benign outside_every_symbol + owners_unavailable must stay narrow: %v", p.Widened)
	}
	wantCmd(t, p, "cargo test --locked -p ca --no-fail-fast")
	if p.Blast == nil || len(p.Blast.Unattributed) != 1 {
		t.Fatalf("Blast.Unattributed = %+v, want 1 entry", p.Blast)
	}
	want := BlastUnattributedSummary{Path: "rust/ca/src/lib.rs", Reason: "outside_every_symbol"}
	if p.Blast.Unattributed[0] != want {
		t.Fatalf("Blast.Unattributed[0] = %+v, want %+v", p.Blast.Unattributed[0], want)
	}
}

func TestImpactIncompleteIsLoggedWithItsDepthAndDoesNotWiden(t *testing.T) {
	p := BuildPlan(inputs(withLimit("impact_incomplete", 3, 238), withTests("rust/ca/src/engine.rs")))
	if p.Everything || len(p.Widened) != 0 {
		t.Fatalf("impact_incomplete widened the selection: everything=%t widened=%v", p.Everything, p.Widened)
	}
	wantCmd(t, p, "cargo test --locked -p ca --no-fail-fast")
	if len(p.Notices) != 1 || !strings.Contains(p.Notices[0], "depth=3 reached=238") || !strings.Contains(p.Notices[0], "full suite gates") {
		t.Errorf("notices = %q; want depth and reached, and who gates", p.Notices)
	}
}

func TestEveryRunEverythingPathRunsEverything(t *testing.T) {
	for _, path := range []string{
		"Cargo.toml", "rust/ca/Cargo.toml", "rust/Cargo.lock", "rust-toolchain.toml", "rust-toolchain",
		"rust/ca/build.rs", ".github/workflows/rust.yml", ".github/actions/setup-rust/action.yml",
		"rust/testsupport/restriction.rs", "rust/testdata/accuracy/go.labels.json", "rust/vendor/tree-sitter/lib.c",
		"backend/go_orchestrator/go.mod", "go.sum",
	} {
		t.Run(path, func(t *testing.T) {
			// Reported by git only: the blast need not list it.
			in := inputs(withTests("rust/ca/src/engine.rs"))
			in.GitChanged = []string{path}
			wantEverything(t, BuildPlan(in), path)
			// Reported by the blast only: git need not list it.
			wantEverything(t, BuildPlan(inputs(withChanged(path), withTests("rust/ca/src/engine.rs"))), path)
		})
	}
}

func TestAnOrdinarySourceChangeIsNotARunEverythingPath(t *testing.T) {
	in := inputs(withTests("rust/ca/src/engine.rs"))
	in.GitChanged = []string{"rust/ca/src/engine.rs", "go/pkga/a.go"}
	p := BuildPlan(in)
	if p.Everything {
		t.Fatalf("widened on ordinary files: %v", p.Widened)
	}
	wantCmd(t, p, "cargo test --locked -p ca --no-fail-fast")
}

func TestAnUnknownOrCappedLimitRunsEverything(t *testing.T) {
	for _, kind := range []string{"change_unreadable", "changed_files_capped", "seeds_capped", "budget_exhausted", "a_kind_from_a_newer_devmap"} {
		t.Run(kind, func(t *testing.T) {
			wantEverything(t, BuildPlan(inputs(withLimit(kind, 1, 1), withTests("rust/ca/src/engine.rs"))), kind)
		})
	}
}

func TestChangeUnattributedWithoutItsRangesIsAContradictionAndRunsEverything(t *testing.T) {
	in := inputs(withTests("rust/ca/src/engine.rs"))
	in.Blast.Unavailable = append(in.Blast.Unavailable, devmap.BlastUnavailable{Kind: "change_unattributed", Raw: []byte(`{"kind":"change_unattributed"}`)})
	wantEverything(t, BuildPlan(in), "disagree")
}

func TestAnyFailedQuestionRunsEverything(t *testing.T) {
	boom := errors.New("boom")
	for name, mutate := range map[string]func(*Inputs){
		"base":       func(in *Inputs) { in.BaseErr = boom },
		"blast":      func(in *Inputs) { in.BlastErr = boom },
		"no blast":   func(in *Inputs) { in.Blast = nil },
		"git":        func(in *Inputs) { in.GitErr = boom },
		"cargo":      func(in *Inputs) { in.RustErr = boom },
		"no cargo":   func(in *Inputs) { in.Rust = nil },
		"go list":    func(in *Inputs) { in.GoErr = boom },
		"no go list": func(in *Inputs) { in.Go = nil },
	} {
		t.Run(name, func(t *testing.T) {
			in := inputs(withTests("rust/ca/src/engine.rs", "go/pkga/a_test.go"))
			mutate(&in)
			p := BuildPlan(in)
			wantEverything(t, p, "")
			if len(p.Full) != 2 {
				t.Errorf("the full suite must still be planned: %+v", p.Full)
			}
		})
	}
}

func TestABlastFromAnotherHeadRunsEverything(t *testing.T) {
	in := inputs(withTests("rust/ca/src/engine.rs"))
	in.Blast.Change = baseSHA + ".." + strings.Repeat("3", 40)
	wantEverything(t, BuildPlan(in), "not the checked-out head")
	in.Blast.Change = "rust/ca/src/lib.rs:1-300"
	wantEverything(t, BuildPlan(in), "not the checked-out head")
}

func TestARustDcOrDevmapCliChangeSelectsTheGoPackagesThatDriveThoseBinaries(t *testing.T) {
	for _, file := range []string{"rust/dc-store/src/records.rs", "rust/devmap-cli/src/hook.rs"} {
		t.Run(file, func(t *testing.T) {
			// The graph reaches no Go test from here; that is the gap.
			in := inputs(withSeed(file, "f"))
			in.GitChanged = []string{file}
			p := BuildPlan(in)
			if p.Everything {
				t.Fatalf("widened to everything: %v", p.Widened)
			}
			got := cmds(p)
			wantCmd(t, p, "go test -count=1 -json "+module+"/drv "+module+"/viadevmap")
			for _, c := range got {
				if strings.Contains(c, "plain") || strings.Contains(c, "pkga") || strings.Contains(c, "testsupport") {
					t.Errorf("a package that drives no Rust binary was selected: %q", c)
				}
			}
			if len(p.Widened) != 1 || !strings.Contains(p.Widened[0].Reason, "blast-no-cross-process-rust-to-go-tests-2026-11-06") || !strings.Contains(p.Widened[0].Reason, file) {
				t.Errorf("widened = %+v", p.Widened)
			}
		})
	}
}

func TestACrateOutsideTheDriverRuleDoesNotSelectGoPackages(t *testing.T) {
	in := inputs(withTests("rust/ca/src/engine.rs"))
	in.GitChanged = []string{"rust/ca/src/engine.rs"}
	p := BuildPlan(in)
	wantCmd(t, p, "cargo test --locked -p ca --no-fail-fast")
	for _, c := range cmds(p) {
		if strings.HasPrefix(c, "go test") {
			t.Errorf("a non-driver crate selected Go: %q", c)
		}
	}
}

func TestTheFullSuiteIsTheWorkspaceLessTheExcludesAndEveryGoPackage(t *testing.T) {
	p := BuildPlan(inputs(withTests("rust/ca/src/engine.rs")))
	if len(p.Full) != 2 {
		t.Fatalf("full = %+v", p.Full)
	}
	want := "cargo test --locked --workspace --exclude dc-glob --exclude dc-proc --exclude dc-redact --exclude dc-redact-cli --exclude dc-grep --exclude dc-store --exclude dc-verify --exclude dc-evidence --exclude dc-parity --no-fail-fast"
	if p.Full[0].Display != want || p.Full[0].Dir != "rust" || p.Full[0].Log == "" {
		t.Errorf("rust full = %+v", p.Full[0])
	}
	if p.Full[1].Display != "go test ./... -count=1 -json" || !p.Full[1].GoJSON || p.Full[1].Dir != "go" || p.Full[1].Log == "" {
		t.Errorf("go full = %+v", p.Full[1])
	}
}

// The real shapes. These are `devmap blast --since` outputs from this
// repository, trimmed, so a change of field name in the producer fails here
// and not as an empty selection.
func realBlast(t *testing.T, name string) *devmap.Blast {
	t.Helper()
	body, err := os.ReadFile(filepath.Join("testdata", name))
	if err != nil {
		t.Fatal(err)
	}
	b, err := devmap.DecodeBlast(body)
	if err != nil {
		t.Fatalf("%s: %v", name, err)
	}
	return b
}

func TestARealThreeCommitBlastWidensTheCratesItCouldNotPlaceAndDropsTheExcludedOne(t *testing.T) {
	b := realBlast(t, "blast-rust-three-commits.json")
	in := inputs()
	in.Blast = b
	in.Head = b.Head()
	in.Rust = &RustWorkspace{Packages: []RustPackage{
		{Name: "dc-grep", Dir: "rust/dc-grep", Targets: []RustTarget{{Name: "dc_grep", Kinds: []string{"lib"}, Src: "rust/dc-grep/src/lib.rs", Test: true}}},
		{Name: "devmap-cli", Dir: "rust/devmap-cli", Targets: []RustTarget{{Name: "devmap", Kinds: []string{"bin"}, Src: "rust/devmap-cli/src/main.rs", Test: true}}},
		{Name: "devmap-extract", Dir: "rust/devmap-extract", Targets: []RustTarget{{Name: "devmap_extract", Kinds: []string{"lib"}, Src: "rust/devmap-extract/src/lib.rs", Test: true}}},
		// A crate the blast never reaches: without it the selection is the whole
		// universe, which collapses to everything (see runsFullSuite).
		{Name: "devmap-bystander", Dir: "rust/devmap-bystander", Targets: []RustTarget{{Name: "devmap_bystander", Kinds: []string{"lib"}, Src: "rust/devmap-bystander/src/lib.rs", Test: true}}},
	}}
	p := BuildPlan(in)
	if p.Everything {
		t.Fatalf("a real three-commit blast widened to everything: %v", p.Widened)
	}
	wantCmd(t, p, "cargo test --locked -p devmap-cli -p devmap-extract --no-fail-fast")
	for _, c := range cmds(p) {
		if strings.Contains(c, "dc-grep") {
			t.Errorf("dc-grep is outside the full suite: %q", c)
		}
	}
	if len(p.Notices) == 0 || !strings.Contains(strings.Join(p.Notices, "\n"), "impact_incomplete (depth=3 reached=238)") {
		t.Errorf("the depth cap was not logged: %q", p.Notices)
	}
	if p.Blast == nil || p.Blast.SeedsTotal == 0 || len(p.Blast.Seeds) == 0 {
		t.Errorf("the seeds were not recorded: %+v", p.Blast)
	}
}

func TestARealGoBlastSelectsThePackagesItsTestFilesLiveIn(t *testing.T) {
	b := realBlast(t, "blast-go-policy.json")
	in := inputs()
	in.Blast = b
	in.Head = headSHA
	in.Blast.Change = baseSHA + ".." + headSHA
	in.GoDir = "backend/go_orchestrator"
	in.Go = &GoWorkspace{Module: module, Packages: []GoPackage{
		{ImportPath: module + "/cmd/devcouncil", Dir: "backend/go_orchestrator/cmd/devcouncil", TestFiles: []string{"backend/go_orchestrator/cmd/devcouncil/liveness_test.go"}},
		{ImportPath: module + "/policy", Dir: "backend/go_orchestrator/policy", TestFiles: []string{"backend/go_orchestrator/policy/command_bindings_test.go"}},
		// A tested package the blast never reaches: without it the selection is
		// every tested package, which collapses to everything (see runsFullSuite).
		{ImportPath: module + "/bystander", Dir: "backend/go_orchestrator/bystander", TestFiles: []string{"backend/go_orchestrator/bystander/b_test.go"}, Imports: []string{"strings"}},
	}}
	p := BuildPlan(in)
	if p.Everything {
		t.Fatalf("widened: %v", p.Widened)
	}
	policy := wantCmd(t, p, "go test -count=1 -json "+module+"/cmd/devcouncil "+module+"/policy")
	if len(policy.Seeds) == 0 || !strings.Contains(policy.Seeds[0], "backend/go_orchestrator/policy/command.go::") {
		t.Errorf("policy's seeds = %v", policy.Seeds)
	}
}

func TestEveryRealBlastDecodesAndTheUnindexedOneRunsEverything(t *testing.T) {
	for _, name := range []string{"blast-rust-three-commits.json", "blast-go-policy.json", "blast-dc-store.json", "blast-at-unindexed.json"} {
		b := realBlast(t, name)
		if len(b.Seeds) == 0 && name != "blast-at-unindexed.json" {
			t.Errorf("%s decoded to no seeds", name)
		}
	}
	b := realBlast(t, "blast-at-unindexed.json")
	in := inputs()
	in.Blast = b
	in.Blast.Change = baseSHA + ".." + headSHA
	in.Go = &GoWorkspace{Module: module, Packages: []GoPackage{{ImportPath: module + "/policy", Dir: "backend/go_orchestrator/policy", GoFiles: []string{"backend/go_orchestrator/policy/policy.go"}}}}
	wantEverything(t, BuildPlan(in), "not indexed")
}

func TestAChangedFileThatIsNeitherRustNorGoRunsEverything(t *testing.T) {
	for _, file := range []string{"scripts/helper.py", "scripts/helper.mjs", "rust/ca/tests/data/x.json", "docs/readme.md", "rust/.cargo/config.toml"} {
		t.Run(file, func(t *testing.T) {
			wantEverything(t, BuildPlan(inputs(withChanged(file), withTests("rust/ca/src/engine.rs"))), file+" changed with no graph edge to a test")
			in := inputs(withTests("rust/ca/src/engine.rs"))
			in.GitChanged = []string{file}
			wantEverything(t, BuildPlan(in), "no graph edge to a test")
		})
	}
}

func TestSelectedCommandsLogToThePhasesLogsAndGoRunsAsJSON(t *testing.T) {
	p := BuildPlan(inputs(withTests("rust/ca/src/engine.rs", "go/pkga/a_test.go")))
	rust, golang := 0, 0
	for _, s := range p.Selected {
		switch {
		case s.Argv[0] == "go":
			golang++
			if !s.GoJSON || s.Log != "selected-go.jsonl" {
				t.Errorf("%q: GoJSON=%t log=%q", s.Display, s.GoJSON, s.Log)
			}
		default:
			rust++
			if s.Log != "selected-rust.log" {
				t.Errorf("%q log = %q", s.Display, s.Log)
			}
		}
	}
	if rust == 0 || golang == 0 {
		t.Fatalf("rust=%d go=%d: %q", rust, golang, cmds(p))
	}
}

// A crate is built with the features its dependents ask for, so the selection
// is the crate and every workspace member that depends on it, in one command:
// separate commands would build the crate with fewer features than the full
// suite's --workspace does.
func TestACrateWithADependentSelectsBothInOneCargoCommand(t *testing.T) {
	in := inputs(withChanged("rust/ca/src/engine.rs"), withTests("rust/ca/src/engine.rs"))
	in.Rust.Dependents = map[string][]string{"ca": {"cb", "cc"}}
	p := BuildPlan(in)
	sel := wantCmd(t, p, "cargo test --locked -p ca -p cb -p cc --no-fail-fast")
	if len(p.Selected) != 1 || len(sel.Units) != 3 || !strings.Contains(sel.Why, "with dependents cb, cc") {
		t.Fatalf("selected %q units=%+v why=%q", cmds(p), sel.Units, sel.Why)
	}
	// Two changed crates still make one command.
	in = inputs(withChanged("rust/ca/src/engine.rs", "rust/cb/src/lib.rs"))
	in.Rust.Dependents = map[string][]string{"ca": {"cb"}}
	wantCmd(t, BuildPlan(in), "cargo test --locked -p ca -p cb --no-fail-fast")
}

func TestADependentTheFullSuiteExcludesIsDroppedAndLoggedNotSelected(t *testing.T) {
	in := inputs(withChanged("rust/ca/src/engine.rs"), withTests("rust/ca/src/engine.rs"))
	in.Rust.Dependents = map[string][]string{"ca": {"dc-store", "cb"}}
	p := BuildPlan(in)
	wantCmd(t, p, "cargo test --locked -p ca -p cb --no-fail-fast")
	if len(p.Dropped) != 1 || p.Dropped[0].Path != "rust/dc-store" || !strings.Contains(p.Dropped[0].Reason, "excluded") {
		t.Errorf("dropped = %+v", p.Dropped)
	}
}

func TestAGoPackageIsSelectedWithEveryTestedPackageThatImportsItTransitively(t *testing.T) {
	in := inputs(withChanged("go/lib/l.go"), withSeed("go/lib/l.go", "L"))
	in.Go = &GoWorkspace{Module: module, Packages: []GoPackage{
		{ImportPath: module + "/lib", Dir: "go/lib", GoFiles: []string{"go/lib/l.go"}, TestFiles: []string{"go/lib/l_test.go"}},
		{ImportPath: module + "/mid", Dir: "go/mid", GoFiles: []string{"go/mid/m.go"}, Imports: []string{module + "/lib"}},
		{ImportPath: module + "/top", Dir: "go/top", TestFiles: []string{"go/top/t_test.go"}, Imports: []string{module + "/mid", "testing"}},
		{ImportPath: module + "/other", Dir: "go/other", TestFiles: []string{"go/other/o_test.go"}, Imports: []string{"strings"}},
	}}
	p := BuildPlan(in)
	sel := wantCmd(t, p, "go test -count=1 -json "+module+"/lib "+module+"/top")
	if len(p.Selected) != 1 || len(sel.Units) != 2 || !strings.Contains(sel.Why, "with importers "+module+"/top") {
		t.Fatalf("selected %q units=%+v why=%q: top imports lib through mid, which has no tests of its own; other imports nothing selected", cmds(p), sel.Units, sel.Why)
	}
}

// wantCollapsed fails unless the plan is the everything plan for the reason
// that a selected command is the full suite's own command. Earlier widenings
// stay in the plan (they say why the selection grew), so the everything entry
// is looked for rather than assumed to be first.
func wantCollapsed(t *testing.T, p Plan, kind string) {
	t.Helper()
	if !p.Everything || len(p.Selected) != 0 {
		t.Fatalf("a %s selection that is the whole full suite must collapse to everything; everything=%t selected=%q", kind, p.Everything, cmds(p))
	}
	for _, w := range p.Widened {
		if w.Scope == "everything" && strings.Contains(w.Reason, "the selected "+kind+" command runs every package of the full suite") {
			return
		}
	}
	t.Errorf("widened = %+v; want an everything entry saying the selected %s command is the full suite", p.Widened, kind)
}

// 2026-11-15, run 43657580163: the plan selected all eleven non-excluded
// crates, the fast phase ran the whole workspace, and the full suite then ran
// it again (1371 s, then 1157 s). A selection that is the full suite adds no
// signal and doubles the cost, so it is the everything plan.
func TestARustSelectionThatIsTheWholeUniverseCollapsesToEverything(t *testing.T) {
	in := inputs(
		withChanged("rust/ca/src/engine.rs", "rust/cb/src/lib.rs", "rust/cc/src/lib.rs", "rust/cf/src/lib.rs", "rust/devmap-cli/src/main.rs"),
		withTests("rust/ca/src/engine.rs"))
	wantCollapsed(t, BuildPlan(in), "rust")
}

// The same collapse reached the way the real plan reached it: one changed crate
// whose dependents are the rest of the workspace.
func TestARustSelectionThatReachesTheWholeUniverseThroughDependentsCollapsesToEverything(t *testing.T) {
	in := inputs(withChanged("rust/ca/src/engine.rs"), withTests("rust/ca/src/engine.rs"))
	in.Rust.Dependents = map[string][]string{"ca": {"cb", "cc", "cf", "devmap-cli", "dc-store"}}
	wantCollapsed(t, BuildPlan(in), "rust")
}

// One crate short of the universe is a real selection: the fast phase still
// runs fewer tests than the full suite.
func TestARustSelectionOneCrateShortOfTheUniverseIsNotCollapsed(t *testing.T) {
	in := inputs(withChanged("rust/ca/src/engine.rs"), withTests("rust/ca/src/engine.rs"))
	in.Rust.Dependents = map[string][]string{"ca": {"cb", "cc", "cf"}}
	p := BuildPlan(in)
	if p.Everything {
		t.Fatalf("four of five crates must stay a selection: %v", p.Widened)
	}
	if len(p.DeferredFull) != 0 {
		t.Errorf("narrow subset must not defer any full suite: %v", p.DeferredFull)
	}
	wantCmd(t, p, "cargo test --locked -p ca -p cb -p cc -p cf --no-fail-fast")
}

// A Go command that is every tested package, beside a Rust selection that is a
// proper subset: the Go rerun is the only redundant part. Collapsing the whole
// plan would throw away the cheap Rust fast phase to save it, so only the Go
// command is dropped, and the plan says so.
func TestAFullGoSelectionBesideARustSubsetDropsOnlyTheGoCommand(t *testing.T) {
	in := inputs(withChanged("rust/ca/src/engine.rs", "go/lib/l.go"), withSeed("rust/ca/src/engine.rs", "run"), withSeed("go/lib/l.go", "L"))
	in.Go = &GoWorkspace{Module: module, Packages: []GoPackage{
		{ImportPath: module + "/lib", Dir: "go/lib", GoFiles: []string{"go/lib/l.go"}, TestFiles: []string{"go/lib/l_test.go"}},
		{ImportPath: module + "/top", Dir: "go/top", TestFiles: []string{"go/top/t_test.go"}, Imports: []string{module + "/lib", "testing"}},
	}}
	p := BuildPlan(in)
	if p.Everything {
		t.Fatalf("a Rust subset must keep its fast phase: widened=%v", p.Widened)
	}
	if !reflect.DeepEqual(p.DeferredFull, []string{"go"}) {
		t.Errorf("DeferredFull = %v, want [go]", p.DeferredFull)
	}
	wantCmd(t, p, "cargo test --locked -p ca --no-fail-fast")
	for _, c := range cmds(p) {
		if strings.HasPrefix(c, "go test") {
			t.Errorf("the Go command is the full suite's own and must be dropped: %q", c)
		}
	}
	if !strings.Contains(strings.Join(p.Notices, "\n"), "the selected go command runs every package of the full suite") {
		t.Errorf("the dropped Go command was not logged: %q", p.Notices)
	}
}

// The reverse is not symmetric: a full cargo command is the expensive rerun, so
// it collapses the plan even beside a Go subset (characterization).
func TestAFullRustSelectionBesideAGoSubsetCollapsesToEverything(t *testing.T) {
	in := inputs(
		withChanged("rust/ca/src/engine.rs", "rust/cb/src/lib.rs", "rust/cc/src/lib.rs", "rust/cf/src/lib.rs", "rust/devmap-cli/src/main.rs", "go/pkga/a.go"),
		withSeed("go/pkga/a.go", "A"))
	wantCollapsed(t, BuildPlan(in), "rust")
}

// A collapsed plan keeps the Dropped entries that explain why a crate was not
// run. Nothing downstream may read them as a selection: written, reloaded and
// driven through the fast phase and the audit's readers, it is the everything
// plan and runs nothing early.
func TestACollapsedPlanThatCarriesDroppedEntriesRoundTripsAsEverything(t *testing.T) {
	in := inputs(withChanged("rust/dc-store/src/lib.rs"), withTests("rust/dc-store/src/lib.rs"))
	in.Rust.Dependents = map[string][]string{"dc-store": {"ca", "cb", "cc", "cf", "devmap-cli"}}
	p := BuildPlan(in)
	wantCollapsed(t, p, "rust")
	if len(p.Dropped) == 0 {
		t.Fatalf("fixture: the excluded crate's change must leave a Dropped entry: %+v", p)
	}
	path := filepath.Join(t.TempDir(), "plan.json")
	if err := writeAtomic(path, p); err != nil {
		t.Fatal(err)
	}
	got, sha, err := loadPlan(path)
	if err != nil {
		t.Fatalf("a collapsed plan with Dropped entries must load: %v", err)
	}
	if !got.Everything || len(got.Selected) != 0 || len(got.Dropped) != len(p.Dropped) {
		t.Fatalf("round trip lost the shape: everything=%t selected=%q dropped=%d want %d", got.Everything, cmds(got), len(got.Dropped), len(p.Dropped))
	}
	var out, errs bytes.Buffer
	code, err := runCmdPhase(context.Background(), []string{"--plan", path, "--phase", "selected", "--repo", t.TempDir(), "--log-dir", t.TempDir()}, &out, &errs)
	if code != 0 || err != nil || !strings.Contains(out.String(), "the fast phase is skipped") {
		t.Fatalf("the fast phase must be skipped, not run: code=%d err=%v out=%q", code, err, out.String())
	}
	if note := selectionNote(got, "", sha, SuiteRun{}, SuiteRun{}); note != "" {
		t.Errorf("selectionNote on an everything plan = %q, want none", note)
	}
	if _, _, known := readSelected(t.TempDir(), got); known {
		t.Error("readSelected must not claim to know a fast phase that was never run")
	}
}

// Go's universe is every package that has tests: mid has none, so lib and top
// are all of it.
func TestAGoSelectionThatIsEveryTestedPackageCollapsesToEverything(t *testing.T) {
	in := inputs(withChanged("go/lib/l.go"), withSeed("go/lib/l.go", "L"))
	in.Go = &GoWorkspace{Module: module, Packages: []GoPackage{
		{ImportPath: module + "/lib", Dir: "go/lib", GoFiles: []string{"go/lib/l.go"}, TestFiles: []string{"go/lib/l_test.go"}},
		{ImportPath: module + "/mid", Dir: "go/mid", GoFiles: []string{"go/mid/m.go"}, Imports: []string{module + "/lib"}},
		{ImportPath: module + "/top", Dir: "go/top", TestFiles: []string{"go/top/t_test.go"}, Imports: []string{module + "/mid", "testing"}},
	}}
	wantCollapsed(t, BuildPlan(in), "go")
}

func TestTypeScriptPythonSwiftSelectiveCommands(t *testing.T) {
	in := inputs(
		withChanged(
			"web/src/app.ts",
			"admin/src/util.ts",
			"cli/src/main.mjs",
			"pyservice/app.py",
			"ios/Sources/MyLib/Parser.swift",
		),
		withSeed("web/src/app.ts", "render"),
		withSeed("pyservice/app.py", "handle"),
		withSeed("ios/Sources/MyLib/Parser.swift", "parse"),
		withTests(
			"web/src/app.test.ts",
			"admin/src/util.spec.ts",
			"cli/test/cli.test.mjs",
			"pyservice/tests/conftest.py",
			"pyservice/tests/test_api.py",
			"ios/Tests/MyLibTests/ParserTests.swift",
			"ios/Tests/MyLibTests/RouterTests.swift",
		),
	)
	in.TypeScript = &TypeScriptWorkspace{Packages: []TypeScriptPackage{
		{Name: "web", Dir: "web", Runner: "vitest"},
		{Name: "admin", Dir: "admin", Runner: "jest"},
		{Name: "cli", Dir: "cli", Runner: "node"},
	}}
	in.Python = &PythonWorkspace{Roots: []PythonRoot{{Dir: "pyservice"}}}
	in.Swift = &SwiftWorkspace{Packages: []SwiftPackage{{Name: "MyLib", Dir: "ios"}}}

	p := BuildPlan(in)
	if p.Everything {
		t.Fatalf("expected selective commands for TS/Python/Swift, got everything: %+v", p.Widened)
	}

	vitestCmd := wantCmd(t, p, "npx --no-install vitest run src/app.test.ts")
	if vitestCmd.Dir != "web" || !reflect.DeepEqual(vitestCmd.Units, []Unit{{Kind: "typescript", Pkg: "web"}}) || vitestCmd.Log != "selected-typescript.log" {
		t.Errorf("vitest cmd = %+v", vitestCmd)
	}

	jestCmd := wantCmd(t, p, "npx --no-install jest --no-cache --runTestsByPath src/util.spec.ts")
	if jestCmd.Dir != "admin" || !reflect.DeepEqual(jestCmd.Units, []Unit{{Kind: "typescript", Pkg: "admin"}}) {
		t.Errorf("jest cmd = %+v", jestCmd)
	}

	nodeCmd := wantCmd(t, p, "node --test test/cli.test.mjs")
	if nodeCmd.Dir != "cli" || !reflect.DeepEqual(nodeCmd.Units, []Unit{{Kind: "typescript", Pkg: "cli"}}) {
		t.Errorf("node cmd = %+v", nodeCmd)
	}

	pyCmd := wantCmd(t, p, "pytest -p no:cacheprovider tests tests/test_api.py")
	if pyCmd.Dir != "pyservice" || !reflect.DeepEqual(pyCmd.Units, []Unit{{Kind: "python", Pkg: "pyservice"}}) || pyCmd.Log != "selected-python.log" {
		t.Errorf("python cmd = %+v", pyCmd)
	}
	if !reflect.DeepEqual(pyCmd.Env, []string{"PYTHONDONTWRITEBYTECODE=1"}) {
		t.Errorf("python env = %v, want [PYTHONDONTWRITEBYTECODE=1]", pyCmd.Env)
	}

	swiftCmd := wantCmd(t, p, "swift test --filter MyLibTests.ParserTests|MyLibTests.RouterTests")
	if swiftCmd.Dir != "ios" || !reflect.DeepEqual(swiftCmd.Units, []Unit{{Kind: "swift", Pkg: "MyLib"}}) || swiftCmd.Log != "selected-swift.log" {
		t.Errorf("swift cmd = %+v", swiftCmd)
	}
}

func TestTypeScriptPythonSwiftManifestChangesRunEverything(t *testing.T) {
	manifests := []struct {
		path string
		part string
	}{
		{"web/package.json", "TypeScript/JS build or test config"},
		{"web/package-lock.json", "TypeScript/JS build or test config"},
		{"web/tsconfig.json", "TypeScript/JS build or test config"},
		{"web/vitest.config.ts", "TypeScript/JS build or test config"},
		{"web/jest.config.js", "TypeScript/JS build or test config"},
		{"pyservice/pyproject.toml", "Python build or test config"},
		{"pyservice/pytest.ini", "Python build or test config"},
		{"pyservice/requirements.txt", "Python build or test config"},
		{"ios/Package.swift", "Swift package manifest"},
		{"ios/Package.resolved", "Swift package manifest"},
	}
	for _, tc := range manifests {
		t.Run(tc.path, func(t *testing.T) {
			in := inputs(withChanged(tc.path), withTests("web/src/app.test.ts"))
			in.TypeScript = &TypeScriptWorkspace{Packages: []TypeScriptPackage{{Name: "web", Dir: "web", Runner: "vitest"}}}
			in.Python = &PythonWorkspace{Roots: []PythonRoot{{Dir: "pyservice"}}}
			in.Swift = &SwiftWorkspace{Packages: []SwiftPackage{{Name: "MyLib", Dir: "ios"}}}
			wantEverything(t, BuildPlan(in), tc.part)
		})
	}
}

func TestTypeScriptPythonSwiftFailClosedOnErrorsAndUnownedFiles(t *testing.T) {
	boom := errors.New("parse error")
	t.Run("typescript_err", func(t *testing.T) {
		in := inputs(withChanged("rust/ca/src/engine.rs"))
		in.TypeScriptErr = boom
		wantEverything(t, BuildPlan(in), "TypeScript workspace discovery failed")
	})
	t.Run("python_err", func(t *testing.T) {
		in := inputs(withChanged("rust/ca/src/engine.rs"))
		in.PythonErr = boom
		wantEverything(t, BuildPlan(in), "Python workspace discovery failed")
	})
	t.Run("swift_err", func(t *testing.T) {
		in := inputs(withChanged("rust/ca/src/engine.rs"))
		in.SwiftErr = boom
		wantEverything(t, BuildPlan(in), "Swift workspace discovery failed")
	})
	t.Run("unowned_ts_file", func(t *testing.T) {
		in := inputs(withChanged("other/foo.ts"))
		in.TypeScript = &TypeScriptWorkspace{Packages: []TypeScriptPackage{{Name: "web", Dir: "web", Runner: "vitest"}}}
		wantEverything(t, BuildPlan(in), "in no discovered package")
	})
	t.Run("unowned_py_file", func(t *testing.T) {
		in := inputs(withChanged("other/foo.py"))
		in.Python = &PythonWorkspace{Roots: []PythonRoot{{Dir: "pyservice"}}}
		wantEverything(t, BuildPlan(in), "in no discovered project root")
	})
	t.Run("unowned_swift_file", func(t *testing.T) {
		in := inputs(withChanged("other/Foo.swift"))
		in.Swift = &SwiftWorkspace{Packages: []SwiftPackage{{Name: "MyLib", Dir: "ios"}}}
		wantEverything(t, BuildPlan(in), "in no discovered package")
	})
}

func TestTypeScriptPythonSwiftOutsideEverySymbolWidensToOwningUnit(t *testing.T) {
	in := inputs(
		withChanged("web/src/app.ts", "pyservice/app.py", "ios/Sources/MyLib/Parser.swift"),
		withUnattributed("web/src/app.ts", "outside_every_symbol"),
		withUnattributed("pyservice/app.py", "outside_every_symbol"),
		withUnattributed("ios/Sources/MyLib/Parser.swift", "outside_every_symbol"),
	)
	in.TypeScript = &TypeScriptWorkspace{Packages: []TypeScriptPackage{{Name: "web", Dir: "web", Runner: "vitest"}}}
	in.Python = &PythonWorkspace{Roots: []PythonRoot{{Dir: "pyservice"}}}
	in.Swift = &SwiftWorkspace{Packages: []SwiftPackage{{Name: "MyLib", Dir: "ios"}}}

	p := BuildPlan(in)
	if p.Everything {
		t.Fatalf("expected owning unit widening, got everything: %+v", p.Widened)
	}
	wantCmd(t, p, "npx --no-install vitest run")
	wantCmd(t, p, "pytest -p no:cacheprovider")
	wantCmd(t, p, "swift test")
}

func TestDiscoverMultiLanguageWorkspacesAndFailClosedOnMalformedManifests(t *testing.T) {
	repo := t.TempDir()
	writeFile := func(rel, content string) {
		t.Helper()
		full := filepath.Join(repo, filepath.FromSlash(rel))
		if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(full, []byte(content), 0o600); err != nil {
			t.Fatal(err)
		}
	}

	writeFile("web/package.json", `{"name":"web","devDependencies":{"vitest":"^2.0.0"}}`)
	writeFile("py/pyproject.toml", "[project]\nname = \"py\"\n")
	writeFile("ios/Package.swift", "// swift-tools-version: 5.9\nimport PackageDescription\nlet package = Package(name: \"MyLib\")\n")

	tsWS, err := discoverTypeScript(repo)
	if err != nil || tsWS == nil || len(tsWS.Packages) != 1 || tsWS.Packages[0] != (TypeScriptPackage{Name: "web", Dir: "web", Runner: "vitest"}) {
		t.Fatalf("discoverTypeScript = (%+v, %v)", tsWS, err)
	}
	pyWS, err := discoverPython(repo)
	if err != nil || pyWS == nil || len(pyWS.Roots) != 1 || pyWS.Roots[0] != (PythonRoot{Dir: "py"}) {
		t.Fatalf("discoverPython = (%+v, %v)", pyWS, err)
	}
	swWS, err := discoverSwift(repo)
	if err != nil || swWS == nil || len(swWS.Packages) != 1 || swWS.Packages[0] != (SwiftPackage{Name: "MyLib", Dir: "ios"}) {
		t.Fatalf("discoverSwift = (%+v, %v)", swWS, err)
	}

	// Malformed manifests must return errors so BuildPlan fails closed.
	writeFile("bad-ts/package.json", "{broken")
	if _, err := discoverTypeScript(repo); err == nil {
		t.Error("expected malformed package.json to fail closed")
	}
	writeFile("bad-py/pyproject.toml", "[project\n")
	if _, err := discoverPython(repo); err == nil {
		t.Error("expected malformed pyproject.toml to fail closed")
	}
	writeFile("bad-swift/Package.swift", "not a package\n")
	if _, err := discoverSwift(repo); err == nil {
		t.Error("expected malformed Package.swift to fail closed")
	}
}
