package repocache

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"context"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func buildTestTarGz(t *testing.T, write func(tw *tar.Writer)) []byte {
	t.Helper()
	var buf bytes.Buffer
	gz := gzip.NewWriter(&buf)
	tw := tar.NewWriter(gz)
	write(tw)
	if err := tw.Close(); err != nil {
		t.Fatalf("close tar writer: %v", err)
	}
	if err := gz.Close(); err != nil {
		t.Fatalf("close gzip writer: %v", err)
	}
	return buf.Bytes()
}

func TestWorkerClientRedeemCheckoutAuthAndErrors(t *testing.T) {
	srcRepo, baseSHA, headSHA := initTestGitRepo(t)
	const installToken = "ghs_worker_client_test_token"
	gitSrv, _, cloneURL := startLocalGitHTTPServer(t, srcRepo, installToken)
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
	snapSrc := t.TempDir()
	fakeSQLite := append([]byte("SQLite format 3\x00"), bytes.Repeat([]byte("s"), 128)...)
	if err := os.WriteFile(filepath.Join(snapSrc, SnapshotStoreFileName), fakeSQLite, 0o600); err != nil {
		t.Fatal(err)
	}
	if err := snapshots.Put(SnapshotKey{
		InstallationID: 88,
		Owner:          "acme",
		Repo:           "private-demo",
		BaseSHA:        baseSHA,
		DevMapVersion:  "devmap 1.0.0",
		SchemaVersion:  30,
	}, snapSrc); err != nil {
		t.Fatalf("SnapshotCache.Put: %v", err)
	}

	now := time.Date(2026, 12, 22, 12, 0, 0, 0, time.UTC)
	const (
		ingressSecret = "ingress-hmac-secret-test"
		workerSecret  = "worker-hmac-secret-test"
		leaseSecret   = "lease-hmac-secret-test"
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

	ingressClient := &HTTPClient{
		BaseURL:       ts.URL,
		IngressSecret: ingressSecret,
		Now:           func() time.Time { return now },
	}
	leaseResp, err := ingressClient.SyncAndLease(context.Background(), SyncAndLeaseRequest{
		JobID:          "job-88",
		InstallationID: 88,
		Owner:          "acme",
		Repo:           "private-demo",
		CloneURL:       cloneURL,
		InstallToken:   installToken,
		BaseSHA:        baseSHA,
		HeadSHA:        headSHA,
	})
	if err != nil {
		t.Fatalf("SyncAndLease: %v", err)
	}

	baseReq := RedeemCheckoutRequest{
		LeaseToken:      leaseResp.LeaseToken,
		InstallationID:  88,
		Owner:           "acme",
		Repo:            "private-demo",
		BaseSHA:         baseSHA,
		HeadSHA:         headSHA,
		IncludeSnapshot: true,
		DevMapVersion:   "devmap 1.0.0",
		SchemaVersion:   30,
	}

	// Transport safety: non-loopback HTTP and embedded credentials must be rejected.
	for _, badURL := range []string{
		"http://repocache.example.com",
		"https://user:pass@repocache.example.com",
		"ftp://repocache.example.com",
	} {
		wc := &WorkerClient{
			BaseURL:      badURL,
			WorkerSecret: workerSecret,
			Now:          func() time.Time { return now },
		}
		if _, err := wc.RedeemCheckout(context.Background(), baseReq, t.TempDir()); err == nil {
			t.Fatalf("expected URL %q to be rejected", badURL)
		}
	}

	// HTTP 401: wrong WorkerSecret.
	wrongSecretClient := &WorkerClient{
		BaseURL:      ts.URL,
		WorkerSecret: "wrong-worker-secret",
		Now:          func() time.Time { return now },
	}
	_, err = wrongSecretClient.RedeemCheckout(context.Background(), baseReq, t.TempDir())
	var statusErr *HTTPStatusError
	if !errors.As(err, &statusErr) || statusErr.StatusCode != http.StatusUnauthorized {
		t.Fatalf("expected HTTP 401 for wrong secret, got %v", err)
	}

	// HTTP 403: cross-tenant mismatch.
	validClient := &WorkerClient{
		BaseURL:      ts.URL,
		WorkerSecret: workerSecret,
		Now:          func() time.Time { return now },
	}
	crossTenantReq := baseReq
	crossTenantReq.InstallationID = 999
	_, err = validClient.RedeemCheckout(context.Background(), crossTenantReq, t.TempDir())
	statusErr = nil
	if !errors.As(err, &statusErr) || statusErr.StatusCode != http.StatusForbidden {
		t.Fatalf("expected HTTP 403 for cross-tenant mismatch, got %v", err)
	}

	// HTTP 404: valid lease minted for a repo whose mirror does not exist.
	missingToken, _, err := MintLeaseToken(leaseSecret, CheckoutLeaseClaims{
		JobID:          "job-missing",
		InstallationID: 88,
		Owner:          "acme",
		Repo:           "does-not-exist",
		BaseSHA:        baseSHA,
		HeadSHA:        headSHA,
		IssuedAt:       now.Unix(),
		ExpiresAt:      now.Add(5 * time.Minute).Unix(),
	}, now)
	if err != nil {
		t.Fatalf("MintLeaseToken: %v", err)
	}
	_, err = validClient.RedeemCheckout(context.Background(), RedeemCheckoutRequest{
		LeaseToken:     missingToken,
		InstallationID: 88,
		Owner:          "acme",
		Repo:           "does-not-exist",
		BaseSHA:        baseSHA,
		HeadSHA:        headSHA,
	}, t.TempDir())
	statusErr = nil
	if !errors.As(err, &statusErr) || statusErr.StatusCode != http.StatusNotFound {
		t.Fatalf("expected HTTP 404 for missing mirror, got %v", err)
	}

	// HTTP 200: happy path redeems archive and extracts repo + DevMap snapshot.
	destDir := t.TempDir()
	res, err := validClient.RedeemCheckout(context.Background(), baseReq, destDir)
	if err != nil {
		t.Fatalf("RedeemCheckout: %v", err)
	}
	if res.LeaseID == "" {
		t.Fatalf("expected non-empty LeaseID in ExtractResult")
	}
	if res.Files == 0 || res.TotalBytes == 0 {
		t.Fatalf("expected extracted files and bytes, got %+v", res)
	}
	gotHead, err := RunHardenedGit(context.Background(), destDir, StartupNoAuthGitEnv(), "rev-parse", "HEAD")
	if err != nil {
		t.Fatalf("git rev-parse HEAD: %v", err)
	}
	if gotHead != headSHA {
		t.Fatalf("extracted HEAD = %q, want %q", gotHead, headSHA)
	}
	if _, err := RunHardenedGit(context.Background(), destDir, StartupNoAuthGitEnv(), "cat-file", "-e", baseSHA+"^{commit}"); err != nil {
		t.Fatalf("baseSHA not present in extracted repo: %v", err)
	}
	gotSnap, err := os.ReadFile(filepath.Join(destDir, ".devcouncil", SnapshotStoreFileName))
	if err != nil {
		t.Fatalf("expected restored DevMap snapshot: %v", err)
	}
	if !bytes.Equal(gotSnap, fakeSQLite) {
		t.Fatalf("restored DevMap snapshot bytes mismatch")
	}
}

func TestExtractCheckoutArchiveRejectsHostilePayloads(t *testing.T) {
	cases := []struct {
		name   string
		limits ExtractLimits
		write  func(tw *tar.Writer)
	}{
		{
			name: "dotdot_traversal",
			write: func(tw *tar.Writer) {
				body := []byte("pwned")
				_ = tw.WriteHeader(&tar.Header{Name: "../escape.txt", Mode: 0o644, Size: int64(len(body)), Typeflag: tar.TypeReg})
				_, _ = tw.Write(body)
			},
		},
		{
			name: "nested_dotdot_traversal",
			write: func(tw *tar.Writer) {
				body := []byte("pwned")
				_ = tw.WriteHeader(&tar.Header{Name: "a/../../escape.txt", Mode: 0o644, Size: int64(len(body)), Typeflag: tar.TypeReg})
				_, _ = tw.Write(body)
			},
		},
		{
			name: "absolute_path",
			write: func(tw *tar.Writer) {
				body := []byte("pwned")
				_ = tw.WriteHeader(&tar.Header{Name: "/etc/passwd", Mode: 0o644, Size: int64(len(body)), Typeflag: tar.TypeReg})
				_, _ = tw.Write(body)
			},
		},
		{
			name: "nul_byte_in_name",
			write: func(tw *tar.Writer) {
				// Use FormatPAX with a raw PAXRecords["path"] containing NUL,
				// or verify sanitizeTarPath directly below. Go's tar.Writer
				// refuses NUL in Header.Name, so we also test sanitizeTarPath
				// directly and inject a backslash path here.
				body := []byte("pwned")
				if err := tw.WriteHeader(&tar.Header{Name: `a\b\..\evil.txt`, Mode: 0o644, Size: int64(len(body)), Typeflag: tar.TypeReg}); err != nil {
					t.Fatalf("WriteHeader: %v", err)
				}
				_, _ = tw.Write(body)
			},
		},
		{
			name: "symlink",
			write: func(tw *tar.Writer) {
				_ = tw.WriteHeader(&tar.Header{Name: "link", Linkname: "/etc/passwd", Mode: 0o777, Typeflag: tar.TypeSymlink})
			},
		},
		{
			name: "hard_link",
			write: func(tw *tar.Writer) {
				_ = tw.WriteHeader(&tar.Header{Name: "hard", Linkname: "main.go", Mode: 0o644, Typeflag: tar.TypeLink})
			},
		},
		{
			name: "fifo",
			write: func(tw *tar.Writer) {
				_ = tw.WriteHeader(&tar.Header{Name: "pipe", Mode: 0o644, Typeflag: tar.TypeFifo})
			},
		},
		{
			name: "char_device",
			write: func(tw *tar.Writer) {
				_ = tw.WriteHeader(&tar.Header{Name: "devnull", Mode: 0o644, Typeflag: tar.TypeChar})
			},
		},
		{
			name:   "oversized_stream",
			limits: ExtractLimits{MaxTotalBytes: 64, MaxFileBytes: 64, MaxFiles: 10},
			write: func(tw *tar.Writer) {
				body := bytes.Repeat([]byte("A"), 128)
				_ = tw.WriteHeader(&tar.Header{Name: "bomb.bin", Mode: 0o644, Size: int64(len(body)), Typeflag: tar.TypeReg})
				_, _ = tw.Write(body)
			},
		},
		{
			name:   "too_many_files",
			limits: ExtractLimits{MaxTotalBytes: 1024, MaxFileBytes: 1024, MaxFiles: 2},
			write: func(tw *tar.Writer) {
				for _, name := range []string{"a.txt", "b.txt", "c.txt"} {
					body := []byte("x")
					_ = tw.WriteHeader(&tar.Header{Name: name, Mode: 0o644, Size: int64(len(body)), Typeflag: tar.TypeReg})
					_, _ = tw.Write(body)
				}
			},
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			archive := buildTestTarGz(t, tc.write)
			dest := t.TempDir()
			if _, err := ExtractCheckoutArchive(bytes.NewReader(archive), dest, tc.limits); err == nil {
				t.Fatalf("expected hostile archive %q to be rejected", tc.name)
			}
		})
	}

	if _, err := sanitizeTarPath("good\x00evil.txt"); err == nil {
		t.Fatalf("expected NUL byte in tar path to be rejected")
	}

	// Non-empty destination directory must be rejected.
	nonEmpty := t.TempDir()
	if err := os.WriteFile(filepath.Join(nonEmpty, "existing.txt"), []byte("hi"), 0o600); err != nil {
		t.Fatal(err)
	}
	validArchive := buildTestTarGz(t, func(tw *tar.Writer) {
		body := []byte("ok")
		_ = tw.WriteHeader(&tar.Header{Name: "ok.txt", Mode: 0o644, Size: int64(len(body)), Typeflag: tar.TypeReg})
		_, _ = tw.Write(body)
	})
	if _, err := ExtractCheckoutArchive(bytes.NewReader(validArchive), nonEmpty, ExtractLimits{}); err == nil {
		t.Fatalf("expected non-empty destination directory to be rejected")
	}
}

func TestExportCheckoutArchiveMaterializesSymlinksAsPlainFiles(t *testing.T) {
	outside := filepath.Join(t.TempDir(), "host-secret.txt")
	if err := os.WriteFile(outside, []byte("canary-secret-outside-repo\n"), 0o600); err != nil {
		t.Fatal(err)
	}

	repoDir := t.TempDir()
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
	if err := os.WriteFile(filepath.Join(repoDir, "README.md"), []byte("base\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGit("add", ".")
	runGit("commit", "-m", "base")
	baseSHA := runGit("rev-parse", "HEAD")

	if err := os.Symlink(outside, filepath.Join(repoDir, "leak")); err != nil {
		t.Fatal(err)
	}
	runGit("add", ".")
	runGit("commit", "-m", "add symlink")
	headSHA := runGit("rev-parse", "HEAD")

	gitSrv, _, cloneURL := startLocalGitHTTPServer(t, repoDir, "")
	defer gitSrv.Close()

	mirrors, err := NewRepoCacheManager(RepoCacheConfig{
		CacheRoot:  t.TempDir(),
		MaxMirrors: 4,
	})
	if err != nil {
		t.Fatalf("NewRepoCacheManager: %v", err)
	}
	if err := mirrors.SyncMirror(context.Background(), SyncMirrorParams{
		InstallationID: 55,
		Owner:          "acme",
		Repo:           "links",
		CloneURL:       cloneURL,
		BaseSHA:        baseSHA,
		HeadSHA:        headSHA,
	}); err != nil {
		t.Fatalf("SyncMirror: %v", err)
	}

	var archive bytes.Buffer
	if err := mirrors.ExportCheckoutArchive(context.Background(), &archive, 55, "acme", "links", baseSHA, headSHA, nil, nil); err != nil {
		t.Fatalf("ExportCheckoutArchive: %v", err)
	}

	// Verify the tar stream contains NO symlink entries.
	gz, err := gzip.NewReader(bytes.NewReader(archive.Bytes()))
	if err != nil {
		t.Fatalf("gzip.NewReader: %v", err)
	}
	tr := tar.NewReader(gz)
	for {
		hdr, err := tr.Next()
		if errors.Is(err, io.EOF) {
			break
		}
		if err != nil {
			t.Fatalf("tar.Next: %v", err)
		}
		if hdr.Typeflag == tar.TypeSymlink || hdr.Typeflag == tar.TypeLink {
			t.Fatalf("exported archive contains link entry %q (type=%c)", hdr.Name, hdr.Typeflag)
		}
	}
	_ = gz.Close()

	// And ExtractCheckoutArchive succeeds and materializes `leak` as a plain file.
	dest := t.TempDir()
	if _, err := ExtractCheckoutArchive(bytes.NewReader(archive.Bytes()), dest, ExtractLimits{}); err != nil {
		t.Fatalf("ExtractCheckoutArchive: %v", err)
	}
	info, err := os.Lstat(filepath.Join(dest, "leak"))
	if err != nil {
		t.Fatalf("Lstat leak: %v", err)
	}
	if info.Mode()&os.ModeSymlink != 0 {
		t.Fatalf("expected leak to be a plain file, not a symlink")
	}
	body, err := os.ReadFile(filepath.Join(dest, "leak"))
	if err != nil {
		t.Fatal(err)
	}
	if strings.Contains(string(body), "canary-secret-outside-repo") {
		t.Fatalf("reading extracted leak followed symlink outside repo")
	}

	// A worker's plain git, with no -c overrides, sees a clean checkout.
	status := exec.Command("git", "status", "--porcelain")
	status.Dir = dest
	status.Env = append(os.Environ(), "GIT_CONFIG_NOSYSTEM=1", "GIT_CONFIG_GLOBAL=/dev/null")
	out, err := status.CombinedOutput()
	if err != nil || len(out) != 0 {
		t.Fatalf("git status on the redeemed checkout = %v, %q; want clean", err, out)
	}
}

func TestExtractCheckoutArchiveBoundsTheSnapshotSeparately(t *testing.T) {
	archive := func(name string, size int) *bytes.Reader {
		var buf bytes.Buffer
		gz := gzip.NewWriter(&buf)
		tw := tar.NewWriter(gz)
		for _, entry := range []struct {
			name string
			size int
		}{{"README.md", 10}, {name, size}} {
			if err := tw.WriteHeader(&tar.Header{Name: entry.name, Mode: 0o600, Size: int64(entry.size), Typeflag: tar.TypeReg}); err != nil {
				t.Fatal(err)
			}
			if _, err := tw.Write(make([]byte, entry.size)); err != nil {
				t.Fatal(err)
			}
		}
		if err := tw.Close(); err != nil {
			t.Fatal(err)
		}
		if err := gz.Close(); err != nil {
			t.Fatal(err)
		}
		return bytes.NewReader(buf.Bytes())
	}
	limits := ExtractLimits{MaxTotalBytes: 64, MaxFileBytes: 32, MaxSnapshotBytes: 100}

	res, err := ExtractCheckoutArchive(archive(".devcouncil/devmap.sqlite", 100), t.TempDir(), limits)
	if err != nil || res.TotalBytes != 110 {
		t.Fatalf("snapshot within its own limit = %+v, %v", res, err)
	}
	if _, err := ExtractCheckoutArchive(archive(".devcouncil/devmap.sqlite", 101), t.TempDir(), limits); err == nil {
		t.Fatal("snapshot over its limit was extracted")
	}
	if _, err := ExtractCheckoutArchive(archive("src/big.bin", 33), t.TempDir(), limits); err == nil {
		t.Fatal("a checkout file got the snapshot allowance")
	}
}
