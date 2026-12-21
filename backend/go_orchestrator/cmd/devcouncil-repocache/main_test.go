package main

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"testing"
)

func TestBuildServiceFromEnvFailClosed(t *testing.T) {
	cacheDir := t.TempDir()
	envMap := func(m map[string]string) func(string) string {
		return func(k string) string { return m[k] }
	}

	validEnv := map[string]string{
		"DEVCOUNCIL_REPOCACHE_INGRESS_SECRET": "ingress-secret",
		"DEVCOUNCIL_REPOCACHE_WORKER_SECRET":  "worker-secret",
		"DEVCOUNCIL_REPOCACHE_LEASE_SECRET":   "lease-secret",
	}

	for _, missing := range []string{
		"DEVCOUNCIL_REPOCACHE_INGRESS_SECRET",
		"DEVCOUNCIL_REPOCACHE_WORKER_SECRET",
		"DEVCOUNCIL_REPOCACHE_LEASE_SECRET",
	} {
		env := make(map[string]string, len(validEnv))
		for k, v := range validEnv {
			if k != missing {
				env[k] = v
			}
		}
		if _, _, err := buildServiceFromEnv(repoCacheCLIConfig{cacheDir: cacheDir}, envMap(env)); err == nil {
			t.Fatalf("expected fail-closed error when %s is missing", missing)
		}
	}

	if _, _, err := buildServiceFromEnv(repoCacheCLIConfig{}, envMap(validEnv)); err == nil {
		t.Fatalf("expected fail-closed error when --cache-dir is missing")
	}

	svc, mirrors, err := buildServiceFromEnv(repoCacheCLIConfig{
		cacheDir:         cacheDir,
		snapshotCacheDir: t.TempDir(),
	}, envMap(validEnv))
	if err != nil {
		t.Fatalf("expected valid config to succeed, got %v", err)
	}
	if mirrors == nil {
		t.Fatalf("expected non-nil RepoCacheManager")
	}

	req := httptest.NewRequest(http.MethodGet, "/healthz", nil)
	rec := httptest.NewRecorder()
	svc.Handler().ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("expected 200 on /healthz, got %d", rec.Code)
	}
	var payload map[string]any
	if err := json.Unmarshal(rec.Body.Bytes(), &payload); err != nil {
		t.Fatalf("decode healthz: %v", err)
	}
	if payload["ok"] != true {
		t.Fatalf("expected ok=true, got %+v", payload)
	}
}
