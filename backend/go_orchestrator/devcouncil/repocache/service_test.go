package repocache

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/cgi"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

func initTestGitRepo(t *testing.T) (repoDir, baseSHA, headSHA string) {
	t.Helper()
	repoDir = t.TempDir()
	runGit := func(args ...string) string {
		t.Helper()
		cmd := exec.Command("git", args...)
		cmd.Dir = repoDir
		cmd.Env = append(os.Environ(),
			"GIT_AUTHOR_NAME=Test",
			"GIT_AUTHOR_EMAIL=test@example.com",
			"GIT_COMMITTER_NAME=Test",
			"GIT_COMMITTER_EMAIL=test@example.com",
			"GIT_CONFIG_NOSYSTEM=1",
			"GIT_CONFIG_GLOBAL=/dev/null",
		)
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("git %v failed: %v\n%s", args, err, string(out))
		}
		return strings.TrimSpace(string(out))
	}

	runGit("init", "--quiet")
	if err := os.WriteFile(filepath.Join(repoDir, "main.go"), []byte("package main\nfunc main() {}\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGit("add", "main.go")
	runGit("commit", "-m", "base")
	baseSHA = runGit("rev-parse", "HEAD")

	if err := os.WriteFile(filepath.Join(repoDir, "main.go"), []byte("package main\nfunc main() { println(\"hi\") }\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGit("add", "main.go")
	runGit("commit", "-m", "head")
	headSHA = runGit("rev-parse", "HEAD")
	return repoDir, baseSHA, headSHA
}

func startLocalGitHTTPServer(t *testing.T, repoDir, expectedToken string) (*httptest.Server, *atomic.Bool, string) {
	t.Helper()
	execPathOut, err := exec.Command("git", "--exec-path").Output()
	if err != nil {
		t.Fatalf("git --exec-path: %v", err)
	}
	httpBackend := filepath.Join(strings.TrimSpace(string(execPathOut)), "git-http-backend")
	if _, err := os.Stat(httpBackend); err != nil {
		t.Skipf("git-http-backend not available at %s: %v", httpBackend, err)
	}

	rootDir := t.TempDir()
	bareDir := filepath.Join(rootDir, "repo.git")
	cmd := exec.Command("git", "clone", "--bare", "--quiet", repoDir, bareDir)
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("bare clone failed: %v\n%s", err, string(out))
	}
	for _, cfg := range [][]string{
		{"config", "http.uploadpack", "true"},
		{"config", "uploadpack.allowAnySHA1InWant", "true"},
		{"config", "uploadpack.allowReachableSHA1InWant", "true"},
	} {
		c := exec.Command("git", append([]string{"--git-dir", bareDir}, cfg...)...)
		if out, err := c.CombinedOutput(); err != nil {
			t.Fatalf("git %v failed: %v\n%s", cfg, err, string(out))
		}
	}

	var authVerified atomic.Bool
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if expectedToken != "" {
			user, pass, ok := r.BasicAuth()
			if !ok || user != "x-access-token" || pass != expectedToken {
				w.Header().Set("WWW-Authenticate", `Basic realm="git"`)
				http.Error(w, "unauthorized", http.StatusUnauthorized)
				return
			}
			authVerified.Store(true)
		}
		h := &cgi.Handler{
			Path: httpBackend,
			Dir:  rootDir,
			Env: []string{
				"GIT_PROJECT_ROOT=" + rootDir,
				"GIT_HTTP_EXPORT_ALL=1",
			},
		}
		h.ServeHTTP(w, r)
	}))
	return srv, &authVerified, srv.URL + "/repo.git"
}

func TestServiceSyncLeaseRedeemTenantIsolationAndSnapshot(t *testing.T) {
	srcRepo, baseSHA, headSHA := initTestGitRepo(t)
	const installToken = "ghs_private_repo_install_token_test"
	gitSrv, authVerified, cloneURL := startLocalGitHTTPServer(t, srcRepo, installToken)
	defer gitSrv.Close()

	mirrors, err := NewRepoCacheManager(RepoCacheConfig{
		CacheRoot:  t.TempDir(),
		MaxMirrors: 4,
	})
	if err != nil {
		t.Fatalf("NewRepoCacheManager: %v", err)
	}
	snapshots, err := NewSnapshotCache(t.TempDir(), 64<<20)
	if err != nil {
		t.Fatalf("NewSnapshotCache: %v", err)
	}

	// Publish a valid SQLite header BaseSHA snapshot for installation 77, acme/demo.
	snapSrc := t.TempDir()
	fakeSQLite := append([]byte("SQLite format 3\x00"), bytes.Repeat([]byte("z"), 128)...)
	if err := os.WriteFile(filepath.Join(snapSrc, SnapshotStoreFileName), fakeSQLite, 0o600); err != nil {
		t.Fatal(err)
	}
	if err := snapshots.Put(SnapshotKey{
		InstallationID: 77,
		Owner:          "acme",
		Repo:           "demo",
		BaseSHA:        baseSHA,
		DevMapVersion:  "devmap 1.0.0",
		SchemaVersion:  30,
	}, snapSrc); err != nil {
		t.Fatalf("SnapshotCache.Put: %v", err)
	}

	now := time.Date(2026, 12, 21, 15, 0, 0, 0, time.UTC)
	const (
		ingressSecret = "ingress-hmac-secret"
		workerSecret  = "worker-hmac-secret"
		leaseSecret   = "lease-hmac-secret"
	)
	svc, err := NewService(ServiceConfig{
		Mirrors:       mirrors,
		Snapshots:     snapshots,
		IngressSecret: ingressSecret,
		WorkerSecret:  workerSecret,
		LeaseSecret:   leaseSecret,
		Now:           func() time.Time { return now },
	})
	if err != nil {
		t.Fatalf("NewService: %v", err)
	}
	ts := httptest.NewServer(svc.Handler())
	defer ts.Close()

	// 1. Ingress client syncs mirror and mints checkout lease.
	client := &HTTPClient{
		BaseURL:       ts.URL,
		IngressSecret: ingressSecret,
		Now:           func() time.Time { return now },
	}
	leaseResp, err := client.SyncAndLease(context.Background(), SyncAndLeaseRequest{
		JobID:          "job-77",
		InstallationID: 77,
		Owner:          "acme",
		Repo:           "demo",
		CloneURL:       cloneURL,
		InstallToken:   installToken,
		BaseSHA:        baseSHA,
		HeadSHA:        headSHA,
	})
	if err != nil {
		t.Fatalf("SyncAndLease: %v", err)
	}
	if !authVerified.Load() {
		t.Fatalf("expected private repo sync to authenticate with GitHub installation token")
	}
	if leaseResp.LeaseToken == "" {
		t.Fatalf("expected non-empty lease_token")
	}

	postRedeem := func(req RedeemCheckoutRequest, secret string, reqNow time.Time) *http.Response {
		t.Helper()
		raw, _ := json.Marshal(req)
		httpReq, _ := http.NewRequest(http.MethodPost, ts.URL+DefaultRedeemPath, bytes.NewReader(raw))
		tsStr := strconv.FormatInt(reqNow.Unix(), 10)
		httpReq.Header.Set("Content-Type", "application/json")
		httpReq.Header.Set(HeaderTimestamp, tsStr)
		httpReq.Header.Set(HeaderSignature, ComputeHMACSignature(secret, http.MethodPost, DefaultRedeemPath, tsStr, raw))
		resp, err := http.DefaultClient.Do(httpReq)
		if err != nil {
			t.Fatalf("redeem request failed: %v", err)
		}
		return resp
	}

	// 2. Wrong worker HMAC secret must return HTTP 401.
	resp := postRedeem(RedeemCheckoutRequest{
		LeaseToken:     leaseResp.LeaseToken,
		InstallationID: 77,
		Owner:          "acme",
		Repo:           "demo",
		BaseSHA:        baseSHA,
		HeadSHA:        headSHA,
	}, "wrong-worker-secret", now)
	resp.Body.Close()
	if resp.StatusCode != http.StatusUnauthorized {
		t.Fatalf("expected 401 for wrong worker HMAC, got %d", resp.StatusCode)
	}

	// 3. Tampered lease token must return HTTP 401.
	resp = postRedeem(RedeemCheckoutRequest{
		LeaseToken:     "tampered." + leaseResp.LeaseToken,
		InstallationID: 77,
		Owner:          "acme",
		Repo:           "demo",
		BaseSHA:        baseSHA,
		HeadSHA:        headSHA,
	}, workerSecret, now)
	resp.Body.Close()
	if resp.StatusCode != http.StatusUnauthorized {
		t.Fatalf("expected 401 for tampered lease token, got %d", resp.StatusCode)
	}

	// 4. Cross-tenant redemption (different installation_id) must return HTTP 403.
	resp = postRedeem(RedeemCheckoutRequest{
		LeaseToken:     leaseResp.LeaseToken,
		InstallationID: 999,
		Owner:          "acme",
		Repo:           "demo",
		BaseSHA:        baseSHA,
		HeadSHA:        headSHA,
	}, workerSecret, now)
	resp.Body.Close()
	if resp.StatusCode != http.StatusForbidden {
		t.Fatalf("expected 403 for cross-tenant redemption, got %d", resp.StatusCode)
	}

	// 5. Valid redemption returns tar.gz containing main.go, .git/HEAD, and .devcouncil/devmap.sqlite.
	resp = postRedeem(RedeemCheckoutRequest{
		LeaseToken:      leaseResp.LeaseToken,
		InstallationID:  77,
		Owner:           "acme",
		Repo:            "demo",
		BaseSHA:         baseSHA,
		HeadSHA:         headSHA,
		IncludeSnapshot: true,
		DevMapVersion:   "devmap 1.0.0",
		SchemaVersion:   30,
	}, workerSecret, now)
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		body, _ := io.ReadAll(resp.Body)
		t.Fatalf("expected 200 for valid redeem, got %d: %s", resp.StatusCode, string(body))
	}

	gzr, err := gzip.NewReader(resp.Body)
	if err != nil {
		t.Fatalf("gzip reader: %v", err)
	}
	defer gzr.Close()
	tr := tar.NewReader(gzr)
	found := map[string]bool{}
	for {
		hdr, err := tr.Next()
		if err == io.EOF {
			break
		}
		if err != nil {
			t.Fatalf("tar read: %v", err)
		}
		found[hdr.Name] = true
	}
	for _, want := range []string{"main.go", ".git/HEAD", ".devcouncil/devmap.sqlite"} {
		if !found[want] {
			t.Fatalf("expected %q in checkout archive, found keys=%v", want, found)
		}
	}

	// 6. Expired lease token (after 20m TTL) must return HTTP 401.
	now = now.Add(DefaultCheckoutLeaseTTL + 2*time.Second)
	resp = postRedeem(RedeemCheckoutRequest{
		LeaseToken:     leaseResp.LeaseToken,
		InstallationID: 77,
		Owner:          "acme",
		Repo:           "demo",
		BaseSHA:        baseSHA,
		HeadSHA:        headSHA,
	}, workerSecret, now)
	resp.Body.Close()
	if resp.StatusCode != http.StatusUnauthorized {
		t.Fatalf("expected 401 for expired lease token, got %d", resp.StatusCode)
	}
}
