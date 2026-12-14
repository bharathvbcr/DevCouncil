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
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prdedup"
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

func TestBuildServerReloadsPRIndexSnapshotAndFallsBackOnCorrupt(t *testing.T) {
	key, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatalf("generate rsa key: %v", err)
	}
	pemBytes := pem.EncodeToMemory(&pem.Block{
		Type:  "RSA PRIVATE KEY",
		Bytes: x509.MarshalPKCS1PrivateKey(key),
	})
	dir := t.TempDir()
	keyPath := filepath.Join(dir, "app.pem")
	if err := os.WriteFile(keyPath, pemBytes, 0o600); err != nil {
		t.Fatalf("write key: %v", err)
	}
	t.Setenv("DEVCOUNCIL_WEBHOOK_SECRET", "whsec_restart_test")

	// 1. Persist a snapshot with PR #10 and verify buildServerFromEnv reloads cleanly on restart.
	snapPath := filepath.Join(dir, "prindex.json")
	idx, err := prdedup.OpenPRIndex(prdedup.PRIndexConfig{SnapshotPath: snapPath})
	if err != nil {
		t.Fatalf("open snapshot: %v", err)
	}
	if err := idx.Upsert(prdedup.PREntry{
		Repo:             "acme/widget",
		Number:           10,
		BaseBranch:       "main",
		HeadSHA:          strings.Repeat("a", 40),
		PatchID:          strings.Repeat("1", 40),
		ChangedFiles:     []string{"pkg/a.go"},
		SeedSymbolHashes: []string{prdedup.HashSymbol("acme/widget", "pkg::Foo")},
	}); err != nil {
		t.Fatalf("seed snapshot: %v", err)
	}

	srv, err := buildServerFromEnv(appConfig{
		appID:           "999",
		privateKeyFile:  keyPath,
		prIndexSnapshot: snapPath,
		backfillLimit:   10,
	})
	if err != nil {
		t.Fatalf("buildServerFromEnv with valid snapshot: %v", err)
	}
	if err := srv.Shutdown(t.Context()); err != nil {
		t.Fatalf("shutdown: %v", err)
	}

	// Verify snapshot remains valid and readable after graceful restart cycle.
	reloaded, err := prdedup.OpenPRIndex(prdedup.PRIndexConfig{SnapshotPath: snapPath})
	if err != nil {
		t.Fatalf("reload snapshot after shutdown: %v", err)
	}
	if _, ok := reloaded.Get("acme/widget", 10); !ok {
		t.Fatalf("expected PR #10 to survive devcouncil-app restart")
	}

	// 2. Corrupt snapshot must NOT crash startup; server starts cleanly and falls back to backfill.
	corruptPath := filepath.Join(dir, "corrupt.json")
	if err := os.WriteFile(corruptPath, []byte("{not-valid-json"), 0o600); err != nil {
		t.Fatalf("write corrupt snapshot: %v", err)
	}
	srvCorrupt, err := buildServerFromEnv(appConfig{
		appID:           "999",
		privateKeyFile:  keyPath,
		prIndexSnapshot: corruptPath,
		backfillLimit:   10,
	})
	if err != nil {
		t.Fatalf("corrupt snapshot must fall back gracefully instead of failing startup: %v", err)
	}
	defer srvCorrupt.Shutdown(t.Context())

	req := httptest.NewRequest(http.MethodGet, "/healthz", nil)
	rec := httptest.NewRecorder()
	srvCorrupt.Handler().ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("expected 200 on /healthz after corrupt snapshot fallback, got %d", rec.Code)
	}
}
