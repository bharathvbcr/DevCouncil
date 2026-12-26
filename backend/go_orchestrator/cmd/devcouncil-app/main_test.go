package main

import (
	"bytes"
	"context"
	"crypto/rand"
	"crypto/rsa"
	"crypto/x509"
	"encoding/json"
	"encoding/pem"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"runtime"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgateapp"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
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
	fakeRedact := filepath.Join(tmp, testsupport.ExecutableName("dcredact"))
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

// TestBuildServerRefusesUnusableToolPaths covers tool paths that every checkout
// would refuse: the operator must hear about them at startup, by flag name.
func TestBuildServerRefusesUnusableToolPaths(t *testing.T) {
	key, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatalf("generate rsa key: %v", err)
	}
	pemBytes := pem.EncodeToMemory(&pem.Block{
		Type:  "RSA PRIVATE KEY",
		Bytes: x509.MarshalPKCS1PrivateKey(key),
	})
	root := t.TempDir()
	keyPath := filepath.Join(root, "app.pem")
	if err := os.WriteFile(keyPath, pemBytes, 0o600); err != nil {
		t.Fatalf("write key: %v", err)
	}
	if err := os.Mkdir(filepath.Join(root, "bin"), 0o755); err != nil {
		t.Fatal(err)
	}
	tool := filepath.Join(root, "bin", testsupport.ExecutableName("tool"))
	if err := os.WriteFile(tool, []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	notExecutable := filepath.Join(root, "bin", "data")
	if err := os.WriteFile(notExecutable, nil, 0o644); err != nil {
		t.Fatal(err)
	}
	t.Chdir(root)
	t.Setenv("PATH", filepath.Dir(tool))
	t.Setenv("DEVCOUNCIL_WEBHOOK_SECRET", "whsec_tool_paths")
	missing, denied := "no such file", "permission denied"
	if runtime.GOOS == "windows" {
		// It has one answer for a file that is not there and for one whose name
		// is not a program's.
		missing, denied = "executable file not found", "executable file not found"
	}

	for flagName, set := range map[string]func(*appConfig, string){
		"--devmap-bin":   func(c *appConfig, p string) { c.devmapBin = p },
		"--dcverify-bin": func(c *appConfig, p string) { c.dcverifyBin = p },
		"--dcredact-bin": func(c *appConfig, p string) { c.dcredactBin = p },
	} {
		for _, tc := range []struct {
			name, path, wantErr string
		}{
			{"relative", "./bin/tool", "refusing relative binary path"},
			{"missing", filepath.Join(root, "missing"), missing},
			{"directory", filepath.Join(root, "bin"), "bin"},
			{"not executable", notExecutable, denied},
			{"bare name not on PATH", "no-such-tool", "not found"},
			{"absolute", tool, ""},
			{"bare name on PATH", "tool", ""},
			{"unset", " ", ""},
		} {
			t.Run(flagName+" "+tc.name, func(t *testing.T) {
				cfg := appConfig{appID: "999", privateKeyFile: keyPath}
				set(&cfg, tc.path)
				srv, err := buildServerFromEnv(cfg)
				if srv != nil {
					defer srv.Shutdown(t.Context())
				}
				if tc.wantErr == "" {
					if err != nil {
						t.Fatalf("usable path refused: %v", err)
					}
					return
				}
				if err == nil || !strings.Contains(err.Error(), flagName) || !strings.Contains(err.Error(), tc.wantErr) {
					t.Fatalf("err = %v, want one naming %s and %q", err, flagName, tc.wantErr)
				}
			})
		}
	}
}

// TestBuildServerWiresRelayNotifierOnFailingPRGate drives a pull_request
// webhook through the server main builds. The clone URL is one the runner
// refuses before it starts a process, so the gate fails without git, devmap or
// a network beyond the two loopback servers.
func TestBuildServerWiresRelayNotifierOnFailingPRGate(t *testing.T) {
	key, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatalf("generate rsa key: %v", err)
	}
	keyPath := filepath.Join(t.TempDir(), "app.pem")
	if err := os.WriteFile(keyPath, pem.EncodeToMemory(&pem.Block{
		Type:  "RSA PRIVATE KEY",
		Bytes: x509.MarshalPKCS1PrivateKey(key),
	}), 0o600); err != nil {
		t.Fatalf("write key: %v", err)
	}

	const (
		relaySecret   = "relay-hmac-test"
		webhookSecret = "whsec-autofix-test"
		headSHA       = "2222222222222222222222222222222222222222"
	)

	for _, tc := range []struct {
		name       string
		noRelayURL bool
		appSecret  string
		relayToken string
		optIn      bool
		wantPosts  int
		wantRefuse bool
	}{
		{name: "relay URL and secret", appSecret: relaySecret, optIn: true, wantPosts: 1},
		{name: "relay URL and fallback token", relayToken: relaySecret, optIn: true, wantPosts: 1},
		{name: "configured relay without the opt-in", appSecret: relaySecret},
		{name: "relay URL without a secret", optIn: true, wantRefuse: true},
		{name: "secret without a relay URL", noRelayURL: true, appSecret: relaySecret, optIn: true, wantRefuse: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var (
				mu          sync.Mutex
				intents     []prgateapp.AutoFixIntent
				relayErrs   []string
				conclusions = map[string]string{}
			)
			relaySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				body, _ := io.ReadAll(r.Body)
				mu.Lock()
				defer mu.Unlock()
				var intent prgateapp.AutoFixIntent
				switch {
				case r.Method != http.MethodPost || r.URL.Path != prgateapp.DefaultAutoFixNotifyPath:
					relayErrs = append(relayErrs, "unexpected request "+r.Method+" "+r.URL.Path)
				case !prgateapp.VerifyAppServiceSignature(relaySecret, r.Method, r.URL.Path,
					r.Header.Get(prgateapp.HeaderAppTimestamp), body, r.Header.Get(prgateapp.HeaderAppSignature)):
					relayErrs = append(relayErrs, "bad signature")
				case json.Unmarshal(body, &intent) != nil:
					relayErrs = append(relayErrs, "undecodable intent")
				default:
					intents = append(intents, intent)
				}
				w.WriteHeader(http.StatusAccepted)
			}))
			defer relaySrv.Close()

			ghSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				w.Header().Set("Content-Type", "application/json")
				switch {
				case strings.HasSuffix(r.URL.Path, "/access_tokens"):
					w.WriteHeader(http.StatusCreated)
					_, _ = w.Write([]byte(`{"token":"test-installation-token"}`))
				case strings.Contains(r.URL.Path, "/check-runs"):
					var check prgateapp.CheckRunRequest
					_ = json.NewDecoder(r.Body).Decode(&check)
					if check.Conclusion != "" {
						mu.Lock()
						conclusions[check.Name] = check.Conclusion
						mu.Unlock()
					}
					if r.Method == http.MethodPost {
						w.WriteHeader(http.StatusCreated)
					}
					_, _ = w.Write([]byte(`{"id":101}`))
				default:
					http.NotFound(w, r)
				}
			}))
			defer ghSrv.Close()

			t.Setenv("DEVCOUNCIL_WEBHOOK_SECRET", webhookSecret)
			t.Setenv("GITPULSE_PR_GATE_APP_SECRET", tc.appSecret)
			t.Setenv("DEVCOUNCIL_RELAY_TOKEN", tc.relayToken)
			t.Setenv("DEVCOUNCIL_REPOCACHE_INGRESS_SECRET", "")

			cfg := appConfig{appID: "999", privateKeyFile: keyPath, githubAPIBase: ghSrv.URL, relayURL: relaySrv.URL, enableAutoFixIntents: tc.optIn}
			if tc.noRelayURL {
				cfg.relayURL = ""
			}
			srv, err := buildServerFromEnv(cfg)
			if tc.wantRefuse {
				if err == nil || !strings.Contains(err.Error(), "--enable-autofix-intents requires") {
					t.Fatalf("buildServerFromEnv error = %v, want a refusal of the unusable opt-in", err)
				}
				return
			}
			if err != nil {
				t.Fatalf("buildServerFromEnv: %v", err)
			}
			defer srv.Shutdown(context.Background())

			body, err := json.Marshal(prgateapp.PullRequestEvent{
				Action: "opened",
				Number: 12,
				PullRequest: prgateapp.PullRequestBody{
					Number: 12,
					State:  "open",
					Base:   prgateapp.GitCommitRef{SHA: "1111111111111111111111111111111111111111", Ref: "main"},
					Head:   prgateapp.GitCommitRef{SHA: headSHA, Ref: "fix"},
				},
				Repository: prgateapp.RepositoryBody{
					ID: 1, Name: "widget", FullName: "acme/widget", Visibility: "public",
					CloneURL: "http://refused.invalid/acme/widget.git",
					Owner:    prgateapp.AccountOwner{ID: 2, Login: "acme"},
				},
				Installation: prgateapp.InstallationRef{ID: 77},
			})
			if err != nil {
				t.Fatalf("marshal event: %v", err)
			}
			req := httptest.NewRequest(http.MethodPost, "/webhooks/github", bytes.NewReader(body))
			req.Header.Set("X-GitHub-Delivery", "delivery-autofix")
			req.Header.Set("X-GitHub-Event", "pull_request")
			req.Header.Set("X-Hub-Signature-256", prgateapp.ComputeWebhookSignature(webhookSecret, body))
			rec := httptest.NewRecorder()
			srv.Handler().ServeHTTP(rec, req)
			if rec.Code != http.StatusAccepted {
				t.Fatalf("webhook status = %d (%s), want 202", rec.Code, rec.Body.String())
			}
			waitCtx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
			defer cancel()
			if err := srv.WaitIdle(waitCtx); err != nil {
				t.Fatalf("WaitIdle: %v", err)
			}

			mu.Lock()
			defer mu.Unlock()
			if got := conclusions[prgateapp.CheckRunName]; got != "failure" {
				t.Fatalf("PR Gate conclusion = %q, want failure so the intent path runs (all: %v)", got, conclusions)
			}
			if len(relayErrs) != 0 {
				t.Fatalf("relay rejected the notification: %v", relayErrs)
			}
			if len(intents) != tc.wantPosts {
				t.Fatalf("relay received %d auto-fix intent(s), want %d", len(intents), tc.wantPosts)
			}
			for _, in := range intents {
				if in.Owner != "acme" || in.Repo != "widget" || in.PullNumber != 12 || in.HeadSHA != headSHA || in.Conclusion != "failure" {
					t.Errorf("intent = %+v", in)
				}
			}
		})
	}
}

func TestReviewDeadlineFlag(t *testing.T) {
	t.Setenv("DEVCOUNCIL_WEBHOOK_SECRET", "")
	if code := run([]string{"--review-deadline", "soon"}); code != 64 {
		t.Errorf("an unreadable deadline: exit %d, want 64", code)
	}
	if code := run([]string{"--review-deadline", "45m"}); code != 2 {
		t.Errorf("a valid deadline: exit %d, want 2 for the missing secret", code)
	}

	key, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatal(err)
	}
	keyPath := filepath.Join(t.TempDir(), "app.pem")
	if err := os.WriteFile(keyPath, pem.EncodeToMemory(&pem.Block{Type: "RSA PRIVATE KEY", Bytes: x509.MarshalPKCS1PrivateKey(key)}), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("DEVCOUNCIL_WEBHOOK_SECRET", "whsec_deadline")
	for set, want := range map[time.Duration]time.Duration{45 * time.Minute: 45 * time.Minute, 0: prgateapp.DefaultReviewDeadline} {
		srv, _, err := buildServerAndCacheFromEnv(appConfig{appID: "999", privateKeyFile: keyPath, reviewDeadline: set})
		if err != nil {
			t.Fatal(err)
		}
		if got := time.Duration(reflect.ValueOf(srv).Elem().FieldByName("reviewDeadline").Int()); got != want {
			t.Errorf("deadline %s became %s, want %s", set, got, want)
		}
		_ = srv.Shutdown(t.Context())
	}
}
