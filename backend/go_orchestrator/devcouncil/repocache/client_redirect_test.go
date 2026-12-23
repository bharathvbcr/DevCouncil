package repocache

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"context"
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

// redirectPair starts a server that answers every request with a redirect to a
// second server, and counts what the second server receives.
func redirectPair(t *testing.T, status int) (string, *atomic.Int32) {
	t.Helper()
	var reached atomic.Int32
	target := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		reached.Add(1)
		w.WriteHeader(http.StatusOK)
	}))
	t.Cleanup(target.Close)
	origin := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		http.Redirect(w, r, target.URL+r.URL.Path, status)
	}))
	t.Cleanup(origin.Close)
	return origin.URL, &reached
}

// A 307 or 308 replays the signed request, body included, at the new address.
// Neither client may follow one, whoever built the http.Client.
func TestClientsNeverFollowRedirects(t *testing.T) {
	for _, status := range []int{http.StatusFound, http.StatusTemporaryRedirect, http.StatusPermanentRedirect} {
		for _, custom := range []bool{false, true} {
			var supplied *http.Client
			if custom {
				supplied = &http.Client{Timeout: 10 * time.Second}
			}

			origin, reached := redirectPair(t, status)
			worker := &WorkerClient{BaseURL: origin, WorkerSecret: "worker-secret", HTTPClient: supplied}
			_, err := worker.RedeemCheckout(context.Background(), RedeemCheckoutRequest{LeaseToken: "lease"}, t.TempDir())
			var statusErr *HTTPStatusError
			if !errors.As(err, &statusErr) || statusErr.StatusCode != status {
				t.Errorf("redeem status=%d custom=%v: want that HTTP status as the error, got %v", status, custom, err)
			}
			if n := reached.Load(); n != 0 {
				t.Errorf("redeem status=%d custom=%v: redirect target received %d request(s)", status, custom, n)
			}

			origin, reached = redirectPair(t, status)
			ingress := &HTTPClient{BaseURL: origin, IngressSecret: "ingress-secret", HTTPClient: supplied}
			if _, err := ingress.SyncAndLease(context.Background(), SyncAndLeaseRequest{InstallToken: "ghs_test"}); err == nil {
				t.Errorf("sync status=%d custom=%v: a redirect must be an error", status, custom)
			}
			if n := reached.Load(); n != 0 {
				t.Errorf("sync status=%d custom=%v: redirect target received %d request(s)", status, custom, n)
			}
			if supplied != nil && supplied.CheckRedirect != nil {
				t.Error("the caller's http.Client was modified")
			}
		}
	}
}

func TestExtractCheckoutArchiveVerifiesTheGzipTrailer(t *testing.T) {
	archive := buildTestTarGz(t, func(tw *tar.Writer) {
		if err := tw.WriteHeader(&tar.Header{Name: "a.txt", Typeflag: tar.TypeReg, Mode: 0o644, Size: 2}); err != nil {
			t.Fatal(err)
		}
		if _, err := tw.Write([]byte("hi")); err != nil {
			t.Fatal(err)
		}
	})
	if _, err := ExtractCheckoutArchive(bytes.NewReader(archive), t.TempDir(), ExtractLimits{}); err != nil {
		t.Fatalf("intact archive: %v", err)
	}
	// The last eight bytes are the CRC-32 and the length.
	corrupt := bytes.Clone(archive)
	corrupt[len(corrupt)-8] ^= 0xff
	if _, err := ExtractCheckoutArchive(bytes.NewReader(corrupt), t.TempDir(), ExtractLimits{}); err == nil {
		t.Error("an archive with a wrong checksum was accepted")
	}
	if _, err := ExtractCheckoutArchive(bytes.NewReader(archive[:len(archive)-8]), t.TempDir(), ExtractLimits{}); err == nil {
		t.Error("an archive with no trailer was accepted")
	}
}

func gzipOf(t *testing.T, data []byte) []byte {
	t.Helper()
	var buf bytes.Buffer
	gz := gzip.NewWriter(&buf)
	if _, err := gz.Write(data); err != nil {
		t.Fatal(err)
	}
	if err := gz.Close(); err != nil {
		t.Fatal(err)
	}
	return buf.Bytes()
}

func TestExtractCheckoutArchiveBoundsDataAfterTheArchive(t *testing.T) {
	archive := buildTestTarGz(t, func(tw *tar.Writer) {})
	bomb := append(bytes.Clone(archive), gzipOf(t, make([]byte, maxTrailingBytes+1))...)
	_, err := ExtractCheckoutArchive(bytes.NewReader(bomb), t.TempDir(), ExtractLimits{})
	if err == nil || !strings.Contains(err.Error(), "after the archive") {
		t.Fatalf("want a refusal of trailing data, got %v", err)
	}
}
