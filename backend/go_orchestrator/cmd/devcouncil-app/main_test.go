package main

import (
	"crypto/rand"
	"crypto/rsa"
	"crypto/x509"
	"encoding/json"
	"encoding/pem"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"testing"
)

func TestBuildServerFailsClosedWithoutWebhookSecret(t *testing.T) {
	t.Setenv("DEVCOUNCIL_WEBHOOK_SECRET", "")
	_, err := buildServerFromEnv(appConfig{
		appID:          "123",
		privateKeyFile: "/nonexistent.pem",
	})
	if err == nil {
		t.Fatalf("expected fail-closed error when DEVCOUNCIL_WEBHOOK_SECRET is unset")
	}
}

func TestBuildServerLoadsKeyAndServesHealthz(t *testing.T) {
	key, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatalf("generate rsa key: %v", err)
	}
	pemBytes := pem.EncodeToMemory(&pem.Block{
		Type:  "RSA PRIVATE KEY",
		Bytes: x509.MarshalPKCS1PrivateKey(key),
	})
	keyPath := filepath.Join(t.TempDir(), "app.pem")
	if err := os.WriteFile(keyPath, pemBytes, 0o600); err != nil {
		t.Fatalf("write key: %v", err)
	}
	t.Setenv("DEVCOUNCIL_WEBHOOK_SECRET", "whsec_cmd_test")

	srv, err := buildServerFromEnv(appConfig{
		appID:          "999",
		privateKeyFile: keyPath,
		relayURL:       "https://relay.example.com",
	})
	if err != nil {
		t.Fatalf("buildServerFromEnv: %v", err)
	}
	defer srv.Shutdown(t.Context())

	req := httptest.NewRequest(http.MethodGet, "/healthz", nil)
	rec := httptest.NewRecorder()
	srv.Handler().ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("expected 200 on /healthz, got %d", rec.Code)
	}
	var payload map[string]any
	if err := json.Unmarshal(rec.Body.Bytes(), &payload); err != nil {
		t.Fatalf("decode healthz: %v", err)
	}
	if payload["ok"] != true || payload["webhook_configured"] != true {
		t.Fatalf("unexpected healthz payload: %+v", payload)
	}
}

func TestBuildServerConfiguresSnapshotAndVerdictCaches(t *testing.T) {
	key, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatalf("generate rsa key: %v", err)
	}
	pemBytes := pem.EncodeToMemory(&pem.Block{
		Type:  "RSA PRIVATE KEY",
		Bytes: x509.MarshalPKCS1PrivateKey(key),
	})
	keyPath := filepath.Join(t.TempDir(), "app.pem")
	if err := os.WriteFile(keyPath, pemBytes, 0o600); err != nil {
		t.Fatalf("write key: %v", err)
	}
	t.Setenv("DEVCOUNCIL_WEBHOOK_SECRET", "whsec_cmd_cache_test")

	cacheDir := filepath.Join(t.TempDir(), "snapshots-root")
	srv, err := buildServerFromEnv(appConfig{
		appID:                  "999",
		privateKeyFile:         keyPath,
		snapshotCacheDir:       cacheDir,
		snapshotCacheMaxBytes:  64 << 20,
		verdictCacheMaxEntries: 128,
	})
	if err != nil {
		t.Fatalf("buildServerFromEnv with snapshot cache: %v", err)
	}
	defer srv.Shutdown(t.Context())

	if info, err := os.Stat(filepath.Join(cacheDir, "snapshots")); err != nil || !info.IsDir() {
		t.Fatalf("expected snapshot cache directory to be initialized, err=%v", err)
	}
}

func TestBuildServerConfiguresRepoCacheMaxBytes(t *testing.T) {
	key, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatalf("generate rsa key: %v", err)
	}
	pemBytes := pem.EncodeToMemory(&pem.Block{
		Type:  "RSA PRIVATE KEY",
		Bytes: x509.MarshalPKCS1PrivateKey(key),
	})
	keyPath := filepath.Join(t.TempDir(), "app.pem")
	if err := os.WriteFile(keyPath, pemBytes, 0o600); err != nil {
		t.Fatalf("write key: %v", err)
	}
	t.Setenv("DEVCOUNCIL_WEBHOOK_SECRET", "whsec_cmd_repo_cache_test")
	t.Setenv("DEVCOUNCIL_APP_CACHE_MAX_BYTES", "1048576")

	if got := envInt64Or("DEVCOUNCIL_APP_CACHE_MAX_BYTES", 0); got != 1048576 {
		t.Fatalf("envInt64Or(DEVCOUNCIL_APP_CACHE_MAX_BYTES) = %d, want 1048576", got)
	}

	cacheDir := filepath.Join(t.TempDir(), "repo-cache-root")
	srv, err := buildServerFromEnv(appConfig{
		appID:          "999",
		privateKeyFile: keyPath,
		cacheDir:       cacheDir,
		cacheMaxBytes:  1048576,
	})
	if err != nil {
		t.Fatalf("buildServerFromEnv with repo cache: %v", err)
	}
	defer srv.Shutdown(t.Context())

	if info, err := os.Stat(filepath.Join(cacheDir, "repos")); err != nil || !info.IsDir() {
		t.Fatalf("expected repo cache directory to be initialized, err=%v", err)
	}
}
