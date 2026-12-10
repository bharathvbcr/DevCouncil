package policy

import (
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

func TestFailClosedPOSIXGlobsAndMatchLimit(t *testing.T) {
	root := t.TempDir()
	if err := os.WriteFile(filepath.Join(root, ".env"), []byte("SECRET=1\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, "notes.txt"), []byte("ok\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	fewDir := filepath.Join(root, "few")
	if err := os.MkdirAll(fewDir, 0o755); err != nil {
		t.Fatal(err)
	}
	for i := 0; i < 3; i++ {
		if err := os.WriteFile(filepath.Join(fewDir, fmt.Sprintf("f%02d.txt", i)), []byte("x"), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	manyDir := filepath.Join(root, "many")
	if err := os.MkdirAll(manyDir, 0o755); err != nil {
		t.Fatal(err)
	}
	for i := 0; i < maxGlobMatchesJudged+5; i++ {
		if err := os.WriteFile(filepath.Join(manyDir, fmt.Sprintf("f%04d.txt", i)), []byte("x"), 0o644); err != nil {
			t.Fatal(err)
		}
	}

	gate := CommandGate{HardRules: true, Root: root, GlobalAllowedCommands: []string{"cat *"}}
	task := &dc.Task{ID: "TASK-GLOB", AllowedCommands: []string{"cat *"}}

	// POSIX negation [!x] must be translated to [^x] and catch .env.
	if d := gate.EvaluateCommand("cat .e[!x]v", task); d.Action != Deny || d.Rule != RuleCommandSecretRead {
		t.Errorf("cat .e[!x]v: got (%s, %s: %s), want (deny, %s)", d.Action, d.Rule, d.Reason, RuleCommandSecretRead)
	}

	// POSIX bracket classes like [[:lower:]] cannot be expanded by filepath.Glob and must fail closed.
	if d := gate.EvaluateCommand("cat .[[:lower:]]nv", task); d.Action != Deny || d.Rule != RuleCommandOperandUnverifiable {
		t.Errorf("cat .[[:lower:]]nv: got (%s, %s: %s), want (deny, %s)", d.Action, d.Rule, d.Reason, RuleCommandOperandUnverifiable)
	}

	// Unclosed/malformed unquoted glob must fail closed.
	if d := gate.EvaluateCommand("cat .e[nv", task); d.Action != Deny || d.Rule != RuleCommandOperandUnverifiable {
		t.Errorf("cat .e[nv: got (%s, %s: %s), want (deny, %s)", d.Action, d.Rule, d.Reason, RuleCommandOperandUnverifiable)
	}

	// Globs exceeding maxGlobMatchesJudged must fail closed.
	if d := gate.EvaluateCommand("cat many/*", task); d.Action != Deny || d.Rule != RuleCommandOperandUnverifiable {
		t.Errorf("cat many/* (>%d matches): got (%s, %s: %s), want (deny, %s)", maxGlobMatchesJudged, d.Action, d.Rule, d.Reason, RuleCommandOperandUnverifiable)
	}

	// Normal globs under maxGlobMatchesJudged with no secrets stay allowed.
	if d := gate.EvaluateCommand("cat few/*", task); d.Action != Allow {
		t.Errorf("cat few/*: got (%s, %s: %s), want allow", d.Action, d.Rule, d.Reason)
	}
}

func TestFailClosedCurlAndWgetUnresolvableTargets(t *testing.T) {
	root := t.TempDir()
	if err := os.MkdirAll(filepath.Join(root, "src"), 0o755); err != nil {
		t.Fatal(err)
	}

	task := &dc.Task{
		ID:              "TASK-NET",
		AllowedCommands: []string{"curl *", "wget *"},
		PlannedFiles: []dc.PlannedFile{
			{Path: "src/*", AllowedChange: dc.ChangeCreate},
			{Path: "planned.go", AllowedChange: dc.ChangeCreate},
		},
	}
	fg := FileGate{HardRules: true, Root: root}

	// curl -J / --remote-header-name must be marked Unjudged.
	for _, cmd := range []string{
		`curl -OJ https://example.com/`,
		`curl --remote-header-name -O https://example.com/planned.go`,
	} {
		rs, err := RedirectWritesInRoot(cmd, root)
		if err != nil {
			t.Fatalf("%q: RedirectWritesInRoot error: %v", cmd, err)
		}
		if rs.Unjudged == "" {
			t.Errorf("%q: expected Unjudged != \"\", got %+v", cmd, rs)
		}
	}

	// Unresolvable curl/wget URLs must be marked Opaque.
	for _, cmd := range []string{
		`curl -O "https://example.com/$(echo .env)"`,
		`curl -O https://example.com/`,
		`curl --remote-name-all https://example.com/`,
		`wget -P src "https://example.com/$(echo .env)"`,
	} {
		rs, err := RedirectWritesInRoot(cmd, root)
		if err != nil {
			t.Fatalf("%q: RedirectWritesInRoot error: %v", cmd, err)
		}
		if !rs.Opaque {
			t.Errorf("%q: expected Opaque=true, got %+v", cmd, rs)
		}
	}

	// Literal URLs stay resolved and allowed by FileGate.
	allowed := []struct {
		cmd        string
		wantTarget string
	}{
		{`curl -O https://example.com/planned.go`, "planned.go"},
		{`wget -P src https://example.com/`, "src/index.html"},
		{`wget -P src https://example.com/file.go`, "src/file.go"},
	}
	for _, tc := range allowed {
		rs, err := RedirectWritesInRoot(tc.cmd, root)
		if err != nil {
			t.Fatalf("%q: RedirectWritesInRoot error: %v", tc.cmd, err)
		}
		if rs.Opaque || rs.Unjudged != "" {
			t.Errorf("%q: expected resolved write, got %+v", tc.cmd, rs)
		}
		if len(rs.Targets) != 1 || rs.Targets[0] != tc.wantTarget {
			t.Errorf("%q: Targets = %v, want [%s]", tc.cmd, rs.Targets, tc.wantTarget)
		}
		if d := fg.EvaluateFileChange(tc.wantTarget, task, dc.OpCreate, false); d.Action != Allow {
			t.Errorf("%q target %q: got (%s, %s: %s), want allow", tc.cmd, tc.wantTarget, d.Action, d.Rule, d.Reason)
		}
	}
}

func TestFailClosedHardLinkReads(t *testing.T) {
	root := t.TempDir()
	outside := t.TempDir()
	if err := os.WriteFile(filepath.Join(root, ".env"), []byte("TOKEN=1\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.Link(filepath.Join(root, ".env"), filepath.Join(root, "alias.txt")); err != nil {
		t.Skipf("os.Link unavailable: %v", err)
	}
	if err := os.WriteFile(filepath.Join(outside, "ext.txt"), []byte("ext\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.Link(filepath.Join(outside, "ext.txt"), filepath.Join(root, "ext_link.txt")); err != nil {
		t.Skipf("cross-dir os.Link unavailable: %v", err)
	}
	if err := os.WriteFile(filepath.Join(root, "plain.txt"), []byte("ok\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.Link(filepath.Join(root, "plain.txt"), filepath.Join(root, "plain_link.txt")); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, "single.txt"), []byte("ok\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	fg := FileGate{Root: root, HardRules: true}

	// Hard link to in-repo secret must be denied in both EvaluateRead and ClassifyRead.
	if d := fg.EvaluateRead("alias.txt", nil); d.Action != Deny || d.Rule != RuleSecretRead {
		t.Errorf("EvaluateRead(alias.txt): got (%s, %s: %s), want (deny, %s)", d.Action, d.Rule, d.Reason, RuleSecretRead)
	}
	if got := ClassifyRead(root, "alias.txt"); got != ReadSecretPath {
		t.Errorf("ClassifyRead(alias.txt) = %v, want ReadSecretPath", got)
	}

	// Hard link with a name outside the repo (hardLinkUnknown) must be denied in both.
	if d := fg.EvaluateRead("ext_link.txt", nil); d.Action != Deny || d.Rule != RuleSecretRead {
		t.Errorf("EvaluateRead(ext_link.txt): got (%s, %s: %s), want (deny, %s)", d.Action, d.Rule, d.Reason, RuleSecretRead)
	}
	if got := ClassifyRead(root, "ext_link.txt"); got != ReadSecretPath {
		t.Errorf("ClassifyRead(ext_link.txt) = %v, want ReadSecretPath", got)
	}

	// Single-link normal file and hard link to non-secret in-repo file stay allowed.
	for _, p := range []string{"single.txt", "plain_link.txt"} {
		if d := fg.EvaluateRead(p, nil); d.Action != Allow {
			t.Errorf("EvaluateRead(%q): got (%s, %s: %s), want allow", p, d.Action, d.Rule, d.Reason)
		}
		if got := ClassifyRead(root, p); got != ReadAllowed {
			t.Errorf("ClassifyRead(%q) = %v, want ReadAllowed", p, got)
		}
	}
}

func TestFailClosedUnreadableDirectoriesAndEntryLimit(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("POSIX directory permission modes 0000/0111 are Unix-specific")
	}
	if os.Geteuid() == 0 {
		t.Skip("root bypasses 0000/0111 directory permission checks")
	}

	root := t.TempDir()
	lockedDir := filepath.Join(root, "locked0000")
	execOnlyDir := filepath.Join(root, "exec0111")
	bigDir := filepath.Join(root, "big")
	readableDir := filepath.Join(root, "readable")

	for _, d := range []string{lockedDir, execOnlyDir, bigDir, readableDir} {
		if err := os.MkdirAll(d, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.WriteFile(filepath.Join(lockedDir, "secret.txt"), []byte("x"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(execOnlyDir, "a.go"), []byte("package a\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	for i := 0; i < maxDirEntriesRead+10; i++ {
		if err := os.WriteFile(filepath.Join(bigDir, fmt.Sprintf("f%04d.go", i)), []byte("package big\n"), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	// Pick an entry that appears after maxDirEntriesRead in raw directory order.
	f, err := os.Open(bigDir)
	if err != nil {
		t.Fatal(err)
	}
	rawEntries, err := f.ReadDir(-1)
	f.Close()
	if err != nil {
		t.Fatal(err)
	}
	if len(rawEntries) <= maxDirEntriesRead {
		t.Fatalf("expected >%d entries in bigDir, got %d", maxDirEntriesRead, len(rawEntries))
	}
	overflowName := "big/" + rawEntries[len(rawEntries)-1].Name()

	if err := os.Chmod(lockedDir, 0o000); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.Chmod(lockedDir, 0o755) })

	if err := os.Chmod(execOnlyDir, 0o111); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.Chmod(execOnlyDir, 0o755) })

	fg := FileGate{Root: root, HardRules: true}
	task := &dc.Task{
		ID: "TASK-FS",
		PlannedFiles: []dc.PlannedFile{
			{Path: "locked0000/*", AllowedChange: dc.ChangeModify},
			{Path: "exec0111/*", AllowedChange: dc.ChangeModify},
			{Path: "big/*", AllowedChange: dc.ChangeModify},
			{Path: "readable/**", AllowedChange: dc.ChangeCreate},
		},
	}

	// 0000 directory: resolveExisting must fail closed on EACCES (not peel).
	if _, ok := resolveExisting(filepath.Join(lockedDir, "secret.txt")); ok {
		t.Errorf("resolveExisting succeeded on path inside mode 0000 directory, want false")
	}
	if d := fg.EvaluateFileChange("locked0000/secret.txt", task, dc.OpModify, false); d.Action != Deny {
		t.Errorf("EvaluateFileChange(locked0000/secret.txt): got (%s, %s), want deny", d.Action, d.Rule)
	}
	if d := fg.EvaluateRead("locked0000/secret.txt", task); d.Action != Deny {
		t.Errorf("EvaluateRead(locked0000/secret.txt): got (%s, %s), want deny", d.Action, d.Rule)
	}
	if got := ClassifyRead(root, "locked0000/secret.txt"); got == ReadAllowed {
		t.Errorf("ClassifyRead(locked0000/secret.txt) = ReadAllowed, want non-allowed")
	}

	// 0111 directory: storedName/onDiskSpelling cannot read directory entries and must fail closed.
	if d := fg.EvaluateFileChange("exec0111/a.go", task, dc.OpModify, false); d.Action != Deny {
		t.Errorf("EvaluateFileChange(exec0111/a.go): got (%s, %s), want deny", d.Action, d.Rule)
	}
	if d := fg.EvaluateRead("exec0111/a.go", task); d.Action != Deny {
		t.Errorf("EvaluateRead(exec0111/a.go): got (%s, %s), want deny", d.Action, d.Rule)
	}
	if got := ClassifyRead(root, "exec0111/a.go"); got != ReadSecretPath {
		t.Errorf("ClassifyRead(exec0111/a.go) = %v, want ReadSecretPath", got)
	}

	// Directory with >4,096 entries: entry past maxDirEntriesRead must fail closed.
	if d := fg.EvaluateFileChange(overflowName, task, dc.OpModify, false); d.Action != Deny {
		t.Errorf("EvaluateFileChange(%q): got (%s, %s), want deny", overflowName, d.Action, d.Rule)
	}
	if d := fg.EvaluateRead(overflowName, task); d.Action != Deny {
		t.Errorf("EvaluateRead(%q): got (%s, %s), want deny", overflowName, d.Action, d.Rule)
	}
	if got := ClassifyRead(root, overflowName); got != ReadSecretPath {
		t.Errorf("ClassifyRead(%q) = %v, want ReadSecretPath", overflowName, got)
	}

	// Missing child paths under readable parent directories remain allowed for creation.
	if d := fg.EvaluateFileChange("readable/sub/new.go", task, dc.OpCreate, false); d.Action != Allow {
		t.Errorf("EvaluateFileChange(readable/sub/new.go): got (%s, %s: %s), want allow", d.Action, d.Rule, d.Reason)
	}
}

func TestFailClosedGitApplyDoubleDashAndSiblingCommitAmendPrefix(t *testing.T) {
	_, mainRoot, _, _, _ := setupRegisteredWorktreeEnv(t)

	// git apply -- --check must be marked Unjudged; --check before -- remains allowed.
	if rs, err := RedirectWritesInRoot("git apply -- --check", mainRoot); err != nil {
		t.Fatalf("git apply -- --check: %v", err)
	} else if rs.Unjudged == "" {
		t.Errorf("git apply -- --check: expected Unjudged != \"\", got %+v", rs)
	}
	for _, cmd := range []string{"git apply --check patch.diff", "git apply --check -- patch.diff"} {
		rs, err := RedirectWritesInRoot(cmd, mainRoot)
		if err != nil {
			t.Fatalf("%q: %v", cmd, err)
		}
		if rs.Unjudged != "" {
			t.Errorf("%q: expected Unjudged == \"\", got %q", cmd, rs.Unjudged)
		}
	}

	// Sibling worktree git commit with unambiguous --amend prefixes must be refused via SiblingWrites.Unjudged.
	for _, cmd := range []string{
		"git -C ../wt-b commit --am -m x",
		"git -C ../wt-b commit --ame -m x",
		"git -C ../wt-b commit --amen -m x",
		"git -C ../wt-b commit --amend -m x",
	} {
		rs, err := RedirectWritesInRoot(cmd, mainRoot)
		if err != nil {
			t.Fatalf("%q: %v", cmd, err)
		}
		if len(rs.SiblingWrites) == 0 || rs.SiblingWrites[0].Unjudged == "" {
			t.Errorf("%q: expected sibling Unjudged != \"\", got %+v", cmd, rs.SiblingWrites)
		}
	}

	// Plain commit or --am after -- remains allowed in sibling worktree.
	for _, cmd := range []string{
		"git -C ../wt-b commit -m x",
		"git -C ../wt-b commit -m x -- --am",
	} {
		rs, err := RedirectWritesInRoot(cmd, mainRoot)
		if err != nil {
			t.Fatalf("%q: %v", cmd, err)
		}
		for _, sw := range rs.SiblingWrites {
			if sw.Unjudged != "" {
				t.Errorf("%q: unexpected sibling Unjudged %q", cmd, sw.Unjudged)
			}
		}
	}
}

func TestFailClosedCopyBackupSuffix(t *testing.T) {
	root := t.TempDir()
	if err := os.MkdirAll(filepath.Join(root, "src"), 0o755); err != nil {
		t.Fatal(err)
	}

	task := &dc.Task{
		ID:              "TASK-CP",
		AllowedCommands: []string{"cp *", "mv *"},
		PlannedFiles: []dc.PlannedFile{
			{Path: "src/planned.go", AllowedChange: dc.ChangeModify},
			{Path: "src/a.go", AllowedChange: dc.ChangeModify},
		},
	}
	fg := FileGate{Root: root, HardRules: true}

	// Backup suffix targeting a secret (*.key) must appear in Targets and be denied by FileGate.
	for _, cmd := range []string{
		`cp -b --suffix=.key src/a.go src/planned.go`,
		`cp -b -S .key src/a.go src/planned.go`,
		`cp --backup --suffix=.key src/a.go src/planned.go`,
		`cp --backup=simple --suffix .key src/a.go src/planned.go`,
		`mv -b --suffix=.key src/a.go src/planned.go`,
	} {
		rs, err := RedirectWritesInRoot(cmd, root)
		if err != nil {
			t.Fatalf("%q: %v", cmd, err)
		}
		denied := false
		for _, target := range rs.Targets {
			if d := fg.EvaluateFileChange(target, task, dc.OpModify, false); d.Action == Deny {
				denied = true
				break
			}
		}
		if !denied {
			t.Errorf("%q: expected at least one target in %v to be denied by FileGate", cmd, rs.Targets)
		}
	}

	// Unresolvable backup suffix or numbered backup must be marked Opaque.
	for _, cmd := range []string{
		`cp -b --suffix="$(echo .key)" src/a.go src/planned.go`,
		`cp --backup=numbered src/a.go src/planned.go`,
	} {
		rs, err := RedirectWritesInRoot(cmd, root)
		if err != nil {
			t.Fatalf("%q: %v", cmd, err)
		}
		if !rs.Opaque {
			t.Errorf("%q: expected Opaque=true, got %+v", cmd, rs)
		}
	}

	// Without -b/--backup, -S does not create a backup file.
	rs, err := RedirectWritesInRoot(`cp -S .old src/a.go src/planned.go`, root)
	if err != nil {
		t.Fatalf("cp -S .old: %v", err)
	}
	if rs.Opaque || len(rs.Targets) != 1 || rs.Targets[0] != "src/planned.go" {
		t.Errorf("cp -S .old (without -b): got %+v, want [src/planned.go]", rs)
	}
}
