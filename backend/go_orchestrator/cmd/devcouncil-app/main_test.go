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

func TestBuildServerManviReviewRequiresFailClosedConfig(t *testing.T) {
	key, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatalf("generate rsa key: %v", err)
	}
	pemBytes := pem.EncodeToMemory(&pem.Block{
		Type:  "RSA PRIVATE KEY",
		Bytes: x509.MarshalPKCS1PrivateKey(key),
	})
	tmp := t.TempDir()
	keyPath := filepath.Join(tmp, "app.pem")
	if err := os.WriteFile(keyPath, pemBytes, 0o600); err != nil {
		t.Fatalf("write key: %v", err)
	}
	fakeRedact := filepath.Join(tmp, "dcredact")
	if err := os.WriteFile(fakeRedact, []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
		t.Fatalf("write fake dcredact: %v", err)
	}
	signersFile := filepath.Join(tmp, "signers.json")
	if err := os.WriteFile(signersFile, []byte(`{"signers":[{"key_id":"worker-1","public_key":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAE="}]}`), 0o600); err != nil {
		t.Fatalf("write signers: %v", err)
	}
	emptySignersFile := filepath.Join(tmp, "empty-signers.json")
	if err := os.WriteFile(emptySignersFile, []byte(`{"signers":[]}`), 0o600); err != nil {
		t.Fatalf("write empty signers: %v", err)
	}
	missingSignersFile := filepath.Join(tmp, "nonexistent-signers.json")

	baseCfg := appConfig{
		appID:             "999",
		privateKeyFile:    keyPath,
		relayURL:          "https://relay.example.com",
		dcredactBin:       fakeRedact,
		enableManviReview: true,
		reviewSignersFile: signersFile,
	}

	failCases := []struct {
		name           string
		relaySecret    string
		relayToken     string
		callbackSecret string
		mutate         func(*appConfig)
		wantErrSubstr  string
	}{
		{
			name:           "missing relayURL",
			relaySecret:    "relay_secret_cfg",
			callbackSecret: "cb_secret_cfg",
			mutate:         func(c *appConfig) { c.relayURL = "" },
			wantErrSubstr:  "--relay-url",
		},
		{
			name:           "missing relay secrets",
			relaySecret:    "",
			relayToken:     "",
			callbackSecret: "cb_secret_cfg",
			mutate:         func(c *appConfig) {},
			wantErrSubstr:  "GITPULSE_PR_GATE_APP_SECRET",
		},
		{
			name:           "missing dcredactBin",
			relaySecret:    "relay_secret_cfg",
			callbackSecret: "cb_secret_cfg",
			mutate:         func(c *appConfig) { c.dcredactBin = "" },
			wantErrSubstr:  "--dcredact-bin",
		},
		{
			name:           "missing DEVCOUNCIL_REVIEW_CALLBACK_SECRET",
			relaySecret:    "relay_secret_cfg",
			callbackSecret: "",
			mutate:         func(c *appConfig) {},
			wantErrSubstr:  "DEVCOUNCIL_REVIEW_CALLBACK_SECRET",
		},
		{
			name:           "missing reviewSignersFile",
			relaySecret:    "relay_secret_cfg",
			callbackSecret: "cb_secret_cfg",
			mutate:         func(c *appConfig) { c.reviewSignersFile = "" },
			wantErrSubstr:  "--review-signers-file",
		},
		{
			name:           "unreadable reviewSignersFile",
			relaySecret:    "relay_secret_cfg",
			callbackSecret: "cb_secret_cfg",
			mutate:         func(c *appConfig) { c.reviewSignersFile = missingSignersFile },
			wantErrSubstr:  "load --review-signers-file",
		},
		{
			name:           "empty reviewSignersFile",
			relaySecret:    "relay_secret_cfg",
			callbackSecret: "cb_secret_cfg",
			mutate:         func(c *appConfig) { c.reviewSignersFile = emptySignersFile },
			wantErrSubstr:  "defines no trusted review signing keys",
		},
	}

	for _, tc := range failCases {
		t.Run(tc.name, func(t *testing.T) {
			t.Setenv("DEVCOUNCIL_WEBHOOK_SECRET", "whsec_review_cfg")
			t.Setenv("GITPULSE_PR_GATE_APP_SECRET", tc.relaySecret)
			t.Setenv("DEVCOUNCIL_RELAY_TOKEN", tc.relayToken)
			t.Setenv("DEVCOUNCIL_REVIEW_CALLBACK_SECRET", tc.callbackSecret)

			cfg := baseCfg
			tc.mutate(&cfg)

			srv, repoCache, err := buildServerAndCacheFromEnv(cfg)
			if err == nil {
				if srv != nil {
					_ = srv.Shutdown(t.Context())
				}
				t.Fatalf("expected fail-closed error containing %q, got nil", tc.wantErrSubstr)
			}
			if srv != nil {
				_ = srv.Shutdown(t.Context())
				t.Fatalf("expected nil server on validation error, got non-nil")
			}
			if repoCache != nil {
				t.Fatalf("expected nil repoCache on validation error, got non-nil")
			}
			if !strings.Contains(err.Error(), tc.wantErrSubstr) {
				t.Fatalf("expected error containing %q, got: %v", tc.wantErrSubstr, err)
			}
		})
	}

	// Complete fail-closed config succeeds.
	t.Setenv("DEVCOUNCIL_WEBHOOK_SECRET", "whsec_review_cfg")
	t.Setenv("GITPULSE_PR_GATE_APP_SECRET", "relay_secret_cfg")
	t.Setenv("DEVCOUNCIL_RELAY_TOKEN", "")
	t.Setenv("DEVCOUNCIL_REVIEW_CALLBACK_SECRET", "cb_secret_cfg")

	srv, repoCache, err := buildServerAndCacheFromEnv(baseCfg)
	if err != nil {
		t.Fatalf("expected valid Manvi review config to succeed, got: %v", err)
	}
	defer srv.Shutdown(t.Context())
	if repoCache != nil {
		t.Fatalf("expected nil repoCache when cacheDir is unset, got non-nil")
	}
}

func TestBuildServerAndCacheWiresCacheMaxBytes(t *testing.T) {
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

	repoCacheDir := filepath.Join(t.TempDir(), "repo-cache")
	const wantMaxBytes int64 = 128 << 20
	srv, repoCache, err := buildServerAndCacheFromEnv(appConfig{
		appID:          "999",
		privateKeyFile: keyPath,
		cacheDir:       repoCacheDir,
		cacheMaxBytes:  wantMaxBytes,
	})
	if err != nil {
		t.Fatalf("buildServerAndCacheFromEnv: %v", err)
	}
	defer srv.Shutdown(t.Context())

	if repoCache == nil {
		t.Fatalf("expected non-nil RepoCacheManager when cacheDir is configured")
	}
	if repoCache.MaxBytes() != wantMaxBytes {
		t.Fatalf("expected RepoCacheManager.MaxBytes()=%d, got %d", wantMaxBytes, repoCache.MaxBytes())
	}
}

func TestBuildServerRepoCacheConfigFailClosed(t *testing.T) {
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
	t.Setenv("DEVCOUNCIL_WEBHOOK_SECRET", "whsec_repocache_cfg")
	t.Setenv("DEVCOUNCIL_REPOCACHE_INGRESS_SECRET", "")

	// --repo-cache-url without DEVCOUNCIL_REPOCACHE_INGRESS_SECRET must fail closed.
	if _, err := buildServerFromEnv(appConfig{
		appID:          "999",
		privateKeyFile: keyPath,
		repoCacheURL:   "https://repocache.internal",
	}); err == nil {
		t.Fatalf("expected fail-closed error when --repo-cache-url is set without DEVCOUNCIL_REPOCACHE_INGRESS_SECRET")
	}

	// With secret set, build succeeds.
	t.Setenv("DEVCOUNCIL_REPOCACHE_INGRESS_SECRET", "ingress-secret")
	srv, err := buildServerFromEnv(appConfig{
		appID:          "999",
		privateKeyFile: keyPath,
		repoCacheURL:   "https://repocache.internal",
	})
	if err != nil {
		t.Fatalf("expected valid repo-cache config to succeed, got %v", err)
	}
	defer srv.Shutdown(t.Context())
}
