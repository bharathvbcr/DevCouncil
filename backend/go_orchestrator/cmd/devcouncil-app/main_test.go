package main

import (
	"bytes"
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/rsa"
	"crypto/x509"
	"encoding/base64"
	"encoding/json"
	"encoding/pem"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"sync/atomic"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgateapp"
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

func TestBuildServerWiresHTTPRelayNotifierOnFailingPRGate(t *testing.T) {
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

	const relaySecret = "relay_hmac_secret_test_12345"
	const webhookSecret = "whsec_cmd_autofix_test"

	var autofixCalls atomic.Int32
	relaySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == prgateapp.DefaultAutoFixNotifyPath {
			var buf bytes.Buffer
			_, _ = buf.ReadFrom(r.Body)
			if !prgateapp.VerifyAppServiceSignature(
				relaySecret,
				r.Method,
				r.URL.Path,
				r.Header.Get(prgateapp.HeaderAppTimestamp),
				buf.Bytes(),
				r.Header.Get(prgateapp.HeaderAppSignature),
			) {
				http.Error(w, "bad sig", http.StatusUnauthorized)
				return
			}
			autofixCalls.Add(1)
			w.WriteHeader(http.StatusAccepted)
			return
		}
		http.NotFound(w, r)
	}))
	defer relaySrv.Close()

	ghSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodPost && r.URL.Path == "/app/installations/77/access_tokens":
			w.WriteHeader(http.StatusCreated)
			_ = json.NewEncoder(w).Encode(map[string]string{"token": "ghs_test_tok"})
		case r.Method == http.MethodPost && r.URL.Path == "/repos/acme/widget/check-runs":
			w.WriteHeader(http.StatusCreated)
			_ = json.NewEncoder(w).Encode(prgateapp.CheckRunResponse{ID: 101})
		case r.Method == http.MethodPatch && r.URL.Path == "/repos/acme/widget/check-runs/101":
			w.WriteHeader(http.StatusOK)
			_ = json.NewEncoder(w).Encode(prgateapp.CheckRunResponse{ID: 101})
		case r.Method == http.MethodGet && r.URL.Path == "/repos/acme/widget/pulls":
			_ = json.NewEncoder(w).Encode([]prgateapp.OpenPullRequest{})
		default:
			http.NotFound(w, r)
		}
	}))
	defer ghSrv.Close()

	t.Setenv("DEVCOUNCIL_WEBHOOK_SECRET", webhookSecret)
	t.Setenv("GITPULSE_PR_GATE_APP_SECRET", relaySecret)

	srv, err := buildServerFromEnv(appConfig{
		appID:          "999",
		privateKeyFile: keyPath,
		githubAPIBase:  ghSrv.URL,
		relayURL:       relaySrv.URL,
		devcouncilBin:  "/nonexistent/devcouncil", // forces degraded failure -> triggers AutoFixIntent
	})
	if err != nil {
		t.Fatalf("buildServerFromEnv: %v", err)
	}
	defer srv.Shutdown(context.Background())

	ev := prgateapp.PullRequestEvent{
		Action: "opened",
		Number: 12,
		PullRequest: prgateapp.PullRequestBody{
			Number: 12,
			State:  "open",
			Base:   prgateapp.GitCommitRef{SHA: "1111111111111111111111111111111111111111", Ref: "main"},
			Head:   prgateapp.GitCommitRef{SHA: "2222222222222222222222222222222222222222", Ref: "fix"},
		},
		Repository: prgateapp.RepositoryBody{
			ID:         1,
			Name:       "widget",
			FullName:   "acme/widget",
			Private:    false,
			Visibility: "public",
			CloneURL:   "https://github.com/acme/widget.git",
			Owner:      prgateapp.AccountOwner{ID: 2, Login: "acme"},
		},
		Installation: prgateapp.InstallationRef{ID: 77},
	}
	body, _ := json.Marshal(ev)
	req := httptest.NewRequest(http.MethodPost, "/webhooks/github", bytes.NewReader(body))
	req.Header.Set("X-GitHub-Delivery", "deliv-main-autofix-1")
	req.Header.Set("X-GitHub-Event", "pull_request")
	req.Header.Set("X-Hub-Signature-256", prgateapp.ComputeWebhookSignature(webhookSecret, body))
	rec := httptest.NewRecorder()
	srv.Handler().ServeHTTP(rec, req)
	if rec.Code != http.StatusAccepted {
		t.Fatalf("webhook status = %d, want 202", rec.Code)
	}
	if err := srv.WaitIdle(context.Background()); err != nil {
		t.Fatalf("WaitIdle: %v", err)
	}
	if autofixCalls.Load() != 1 {
		t.Fatalf("expected 1 HMAC-authenticated AutoFixIntent call to relay, got %d", autofixCalls.Load())
	}
}

func TestBuildServerRequiresPinnedPubKeyForManviSidecar(t *testing.T) {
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

	// Missing pinned public key fails closed when manvi-socket is configured.
	if _, err := buildServerFromEnv(appConfig{
		appID:          "999",
		privateKeyFile: keyPath,
		manviSocket:    "/tmp/manvi.sock",
	}); err == nil {
		t.Fatalf("expected fail-closed error when manvi-socket is set without pinned Ed25519 public key")
	}

	// Valid pinned Ed25519 public key succeeds.
	pub, _, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatalf("generate ed25519 key: %v", err)
	}
	srv, err := buildServerFromEnv(appConfig{
		appID:               "999",
		privateKeyFile:      keyPath,
		manviSocket:         "/tmp/manvi.sock",
		reviewSigningPubKey: base64.StdEncoding.EncodeToString(pub),
	})
	if err != nil {
		t.Fatalf("buildServerFromEnv with pinned pubkey: %v", err)
	}
	defer srv.Shutdown(context.Background())
}
