package repocache

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
)

func gitIn(t testing.TB, dir string, args ...string) string {
	t.Helper()
	cmd := exec.Command("git", args...)
	cmd.Dir = dir
	cmd.Env = append(os.Environ(),
		"GIT_AUTHOR_NAME=Test", "GIT_AUTHOR_EMAIL=test@example.com",
		"GIT_COMMITTER_NAME=Test", "GIT_COMMITTER_EMAIL=test@example.com",
		"GIT_CONFIG_NOSYSTEM=1", "GIT_CONFIG_GLOBAL=/dev/null",
	)
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	out, err := cmd.Output()
	if err != nil {
		t.Fatalf("git %v: %v\n%s", args, err, stderr.String())
	}
	return strings.TrimSpace(string(out))
}

// initStaleMergeRepo builds a base that merged an old branch after head forked,
// n commits above the real fork.
func initStaleMergeRepo(t testing.TB, n int) (repo, realFork, base, head string) {
	t.Helper()
	repo = t.TempDir()
	commit := func(msg string) string {
		gitIn(t, repo, "commit", "--quiet", "--allow-empty", "-m", msg)
		return gitIn(t, repo, "rev-parse", "HEAD")
	}
	gitIn(t, repo, "init", "--quiet", "-b", "main")
	oldFork := commit("old")
	realFork = commit("real fork")
	gitIn(t, repo, "checkout", "--quiet", "-b", "stale", oldFork)
	commit("stale")
	gitIn(t, repo, "checkout", "--quiet", "-b", "feature", realFork)
	head = commit("head")
	gitIn(t, repo, "checkout", "--quiet", "main")
	for i := range n {
		commit(fmt.Sprintf("main %d", i))
	}
	gitIn(t, repo, "merge", "--quiet", "--no-ff", "-m", "merge", "stale")
	return repo, realFork, gitIn(t, repo, "rev-parse", "HEAD"), head
}

func TestSyncMirrorFindsRealMergeBase(t *testing.T) {
	repo, realFork, base, head := initStaleMergeRepo(t, 12)
	srv, _, cloneURL := startLocalGitHTTPServer(t, repo, "")
	defer srv.Close()
	m := newTestManager(t, 0)
	ctx := context.Background()
	params := SyncMirrorParams{InstallationID: 5, Owner: "acme", Repo: "widget", CloneURL: cloneURL, BaseSHA: base, HeadSHA: head, InitialFetchDepth: 8}
	for _, state := range []string{"cold", "warm"} {
		if err := m.SyncMirror(ctx, params); err != nil {
			t.Fatal(err)
		}
		lease, err := m.AcquireRepo(5, "acme", "widget")
		if err != nil {
			t.Fatal(err)
		}
		if got := gitIn(t, lease.MirrorDir(), "merge-base", base, head); got != realFork {
			t.Errorf("%s mirror merge base = %s, want %s", state, got, realFork)
		}
		lease.Release()
	}

	// A worker computes the diff from the exported archive.
	var archive bytes.Buffer
	if err := m.ExportCheckoutArchive(ctx, &archive, 5, "acme", "widget", base, head, nil, nil); err != nil {
		t.Fatal(err)
	}
	dest := t.TempDir()
	if _, err := ExtractCheckoutArchive(&archive, dest, ExtractLimits{}); err != nil {
		t.Fatal(err)
	}
	if got := gitIn(t, dest, "merge-base", base, head); got != realFork {
		t.Errorf("exported merge base = %s, want %s", got, realFork)
	}
}

func TestSyncMirrorDepthLimitFailsClosed(t *testing.T) {
	repo, _, base, head := initStaleMergeRepo(t, 12)
	srv, _, cloneURL := startLocalGitHTTPServer(t, repo, "")
	defer srv.Close()
	m := newTestManager(t, 0)
	err := m.SyncMirror(context.Background(), SyncMirrorParams{
		InstallationID: 5, Owner: "acme", Repo: "widget", CloneURL: cloneURL, BaseSHA: base, HeadSHA: head,
		InitialFetchDepth: 4, MaxFetchDepth: 8,
	})
	if err == nil || !strings.Contains(err.Error(), "newer merge base") {
		t.Fatalf("SyncMirror error = %v, want the unconfirmed merge base", err)
	}
	if err := m.ExportCheckoutArchive(context.Background(), &bytes.Buffer{}, 5, "acme", "widget", base, head, nil, nil); err == nil {
		t.Fatal("exported a checkout whose merge base is unconfirmed")
	}
}

// Merging the base is what the depth-limit error advises, so a head that did it
// must pass however old its fork is: the base is then the merge base.
func TestSyncMirrorAcceptsHeadThatMergedBase(t *testing.T) {
	repo := t.TempDir()
	commit := func(msg string) {
		gitIn(t, repo, "commit", "--quiet", "--allow-empty", "-m", msg)
	}
	gitIn(t, repo, "init", "--quiet", "-b", "main")
	for i := range 20 {
		commit(fmt.Sprintf("before fork %d", i))
	}
	gitIn(t, repo, "branch", "feature")
	for i := range 20 {
		commit(fmt.Sprintf("after fork %d", i))
	}
	base := gitIn(t, repo, "rev-parse", "HEAD")
	gitIn(t, repo, "checkout", "--quiet", "feature")
	commit("head")

	m := newTestManager(t, 0)
	ctx := context.Background()
	p := SyncMirrorParams{InstallationID: 5, Owner: "acme", Repo: "widget", BaseSHA: base, InitialFetchDepth: 4, MaxFetchDepth: 8}
	sync := func() error {
		srv, _, cloneURL := startLocalGitHTTPServer(t, repo, "")
		defer srv.Close()
		p.CloneURL, p.HeadSHA = cloneURL, gitIn(t, repo, "rev-parse", "HEAD")
		return m.SyncMirror(ctx, p)
	}
	if err := sync(); !errors.Is(err, ErrDepthLimit) {
		t.Fatalf("SyncMirror before the merge = %v, want the depth limit", err)
	}
	gitIn(t, repo, "merge", "--quiet", "--no-ff", "-m", "update branch", base)
	if err := sync(); err != nil {
		t.Fatalf("SyncMirror after the merge: %v", err)
	}
	lease, err := m.AcquireRepo(5, "acme", "widget")
	if err != nil {
		t.Fatal(err)
	}
	defer lease.Release()
	for _, pair := range [][2]string{{base, p.HeadSHA}, {p.HeadSHA, base}} {
		mb, err := VerifiedMergeBase(ctx, lease.MirrorDir(), StartupNoAuthGitEnv(), pair[0], pair[1])
		if err != nil || mb != base {
			t.Errorf("merge base of %v = %q, %v, want %s", pair, mb, err, base)
		}
	}
	if err := m.ExportCheckoutArchive(ctx, &bytes.Buffer{}, 5, "acme", "widget", base, p.HeadSHA, nil, nil); err != nil {
		t.Errorf("ExportCheckoutArchive: %v", err)
	}
}

// A shallow fetch into a mirror with deeper history adds commits without
// cutting what was already complete.
func TestSyncMirrorNeverCutsExistingHistory(t *testing.T) {
	repo, _, base, head := initStaleMergeRepo(t, 12)
	gitIn(t, repo, "commit", "--quiet", "--allow-empty", "-m", "newer")
	newer := gitIn(t, repo, "rev-parse", "HEAD")
	srv, _, cloneURL := startLocalGitHTTPServer(t, repo, "")
	defer srv.Close()
	m := newTestManager(t, 0)
	p := SyncMirrorParams{InstallationID: 5, Owner: "acme", Repo: "widget", CloneURL: cloneURL, BaseSHA: base, HeadSHA: head, InitialFetchDepth: 8}
	if err := m.SyncMirror(context.Background(), p); err != nil {
		t.Fatal(err)
	}
	lease, err := m.AcquireRepo(5, "acme", "widget")
	if err != nil {
		t.Fatal(err)
	}
	defer lease.Release()
	before := gitIn(t, lease.MirrorDir(), "rev-list", "--count", base)
	p.BaseSHA, p.HeadSHA, p.InitialFetchDepth = base, newer, 3
	if err := m.SyncMirror(context.Background(), p); err != nil {
		t.Fatal(err)
	}
	if after := gitIn(t, lease.MirrorDir(), "rev-list", "--count", base); after != before {
		t.Fatalf("base history went from %s to %s commits", before, after)
	}
}

// A job killed between storing objects and publishing their boundary must not
// break the mirror for the next job.
func TestEnsureMergeBasesRecoversUnpublishedFetch(t *testing.T) {
	repo, realFork, base, head := initStaleMergeRepo(t, 12)
	srv, _, cloneURL := startLocalGitHTTPServer(t, repo, "")
	defer srv.Close()
	for _, name := range []string{"shallow", "shallow.lock"} {
		t.Run(name, func(t *testing.T) {
			mirror, scratch := filepath.Join(t.TempDir(), "mirror.git"), filepath.Join(t.TempDir(), "fetch.git")
			gitIn(t, ".", "init", "--quiet", "--bare", mirror)
			gitIn(t, mirror, "fetch", "--quiet", "--depth=8", cloneURL, base, head)
			if err := os.MkdirAll(scratch, 0o700); err != nil {
				t.Fatal(err)
			}
			if err := os.Rename(filepath.Join(mirror, "shallow"), filepath.Join(scratch, name)); err != nil {
				t.Fatal(err)
			}
			env := StartupNoAuthGitEnv()
			h := &History{GitDir: mirror, ScratchDir: scratch, RemoteURL: cloneURL, FetchEnv: env, NoAuthEnv: env,
				InitialDepth: 8, MaxDepth: 200, MaxDeepenAttempts: 8}
			if err := h.EnsureMergeBases(context.Background(), RevPair{A: base, B: head}); err != nil {
				t.Fatal(err)
			}
			if got := gitIn(t, mirror, "merge-base", base, head); got != realFork {
				t.Fatalf("merge base = %s, want %s", got, realFork)
			}
			if _, err := os.Stat(scratch); !os.IsNotExist(err) {
				t.Fatalf("scratch directory left behind (stat err %v)", err)
			}
		})
	}
}

// A connection dropped near the end of a small fetch must not leave commits in
// the mirror that a later job takes for the whole history.
func TestEnsureMergeBasesRecoversFromACutDownload(t *testing.T) {
	repo, realFork, base, head := initStaleMergeRepo(t, 12)
	srv, _, cloneURL := startLocalGitHTTPServer(t, repo, "")
	defer srv.Close()
	backend := srv.Config.Handler
	var cuts atomic.Int32
	cutting := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		rec := httptest.NewRecorder()
		backend.ServeHTTP(rec, r)
		body := rec.Body.Bytes()
		for k, v := range rec.Header() {
			w.Header()[k] = v
		}
		w.WriteHeader(rec.Code)
		if bytes.Contains(body, []byte("PACK")) && cuts.CompareAndSwap(0, 1) {
			// The last packet holds the pack checksum: by then git has every object.
			_, _ = w.Write(body[:len(body)-8])
			w.(http.Flusher).Flush()
			panic(http.ErrAbortHandler)
		}
		_, _ = w.Write(body)
	}))
	defer cutting.Close()

	mirror, scratch := filepath.Join(t.TempDir(), "mirror.git"), filepath.Join(t.TempDir(), "fetch.git")
	gitIn(t, ".", "init", "--quiet", "--bare", mirror)
	env := StartupNoAuthGitEnv()
	h := &History{GitDir: mirror, ScratchDir: scratch, RemoteURL: strings.Replace(cloneURL, srv.URL, cutting.URL, 1),
		FetchEnv: env, NoAuthEnv: env, InitialDepth: 8, MaxDepth: 200, MaxDeepenAttempts: 8}
	if err := h.EnsureMergeBases(context.Background(), RevPair{A: base, B: head}); !errors.Is(err, ErrHistoryFetch) {
		t.Fatalf("cut fetch: err = %v, want ErrHistoryFetch", err)
	}
	if cuts.Load() != 1 {
		t.Fatal("no download was cut")
	}
	if err := h.EnsureMergeBases(context.Background(), RevPair{A: base, B: head}); err != nil {
		t.Fatalf("fetch after a cut one: %v", err)
	}
	if got := gitIn(t, mirror, "merge-base", base, head); got != realFork {
		t.Fatalf("merge base = %s, want %s", got, realFork)
	}
}

// git repacks a long-lived mirror on its own; the commits there are not
// referenced, and must stay readable.
func TestMirrorHistorySurvivesAutomaticRepack(t *testing.T) {
	repo := t.TempDir()
	gitIn(t, repo, "init", "--quiet", "--bare", "-b", "main")
	// Each fetch is kept as a pack, which is what gc counts.
	var stream strings.Builder
	for i := range 400 {
		fmt.Fprintf(&stream, "commit refs/heads/main\ncommitter T <t@example.com> %d +0000\ndata 1\nx\n", 1600000000+i)
	}
	cmd := exec.Command("git", "fast-import", "--quiet")
	cmd.Dir, cmd.Stdin = repo, strings.NewReader(stream.String())
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("fast-import: %v\n%s", err, out)
	}
	srv, _, cloneURL := startLocalGitHTTPServer(t, repo, "")
	defer srv.Close()

	m := newTestManager(t, 0)
	lease, err := m.AcquireRepo(5, "acme", "widget")
	if err != nil {
		t.Fatal(err)
	}
	defer lease.Release()
	mirror := lease.MirrorDir()
	gitIn(t, ".", "init", "--quiet", "--bare", mirror)
	gitIn(t, mirror, "config", "gc.autoPackLimit", "1")
	gitIn(t, mirror, "config", "gc.autoDetach", "false")
	// Stands in for a mirror older than git's two-week grace period.
	gitIn(t, mirror, "config", "gc.pruneExpire", "now")
	for _, back := range []int{250, 125, 0} {
		p := SyncMirrorParams{InstallationID: 5, Owner: "acme", Repo: "widget", CloneURL: cloneURL, InitialFetchDepth: 110}
		p.BaseSHA = gitIn(t, repo, "rev-parse", fmt.Sprintf("main~%d", back+1))
		p.HeadSHA = gitIn(t, repo, "rev-parse", fmt.Sprintf("main~%d", back))
		if err := m.SyncMirror(context.Background(), p); err != nil {
			t.Fatal(err)
		}
	}
	if packs, _ := filepath.Glob(filepath.Join(mirror, "objects", "pack", "*.pack")); len(packs) != 1 {
		t.Fatalf("mirror holds %d packs; the automatic repack did not run", len(packs))
	}
	for _, back := range []int{250, 125, 0} {
		gitIn(t, mirror, "rev-list", "--count", gitIn(t, repo, "rev-parse", fmt.Sprintf("main~%d", back)))
	}
}
