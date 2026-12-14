package prgate

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
)

func TestAuthorizeOIDCPublicRepoBypass(t *testing.T) {
	called := false
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		called = true
		w.WriteHeader(http.StatusForbidden)
	}))
	defer srv.Close()

	cases := []struct {
		name       string
		visibility string
		private    string
	}{
		{"visibility public", "public", "false"},
		{"visibility public overrides private", "public", "true"},
		{"empty visibility private false", "", "false"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			called = false
			res, err := AuthorizeOIDC(context.Background(), OIDCAuthConfig{
				RelayURL:       srv.URL,
				RepoVisibility: tc.visibility,
				RepoPrivate:    tc.private,
			})
			if err != nil {
				t.Fatalf("unexpected error: %v", err)
			}
			if !res.Bypassed || !res.Allowed {
				t.Fatalf("expected bypassed+allowed, got %+v", res)
			}
			if called {
				t.Fatalf("relay server must not be contacted for public repositories")
			}
		})
	}
}

func TestAuthorizeOIDCValidationErrors(t *testing.T) {
	cases := []struct {
		name    string
		cfg     OIDCAuthConfig
		wantSub string
	}{
		{
			name:    "non-https relay url",
			cfg:     OIDCAuthConfig{RelayURL: "http://relay.example.com", RepoVisibility: "private", RequestURL: "https://oidc.example.com", RequestToken: "tok"},
			wantSub: "relay-url must be a valid https:// URL",
		},
		{
			name:    "missing oidc env",
			cfg:     OIDCAuthConfig{RelayURL: "https://relay.example.com", RepoVisibility: "private"},
			wantSub: "OIDC token environment unavailable",
		},
		{
			name:    "malformed oidc token newline",
			cfg:     OIDCAuthConfig{RelayURL: "https://relay.example.com", RepoVisibility: "private", RequestURL: "https://oidc.example.com", RequestToken: "tok\nInjected: 1"},
			wantSub: "malformed ACTIONS_ID_TOKEN_REQUEST_TOKEN",
		},
		{
			name:    "malformed oidc token quote",
			cfg:     OIDCAuthConfig{RelayURL: "https://relay.example.com", RepoVisibility: "private", RequestURL: "https://oidc.example.com", RequestToken: `tok"bad`},
			wantSub: "malformed ACTIONS_ID_TOKEN_REQUEST_TOKEN",
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			_, err := AuthorizeOIDC(context.Background(), tc.cfg)
			if err == nil || !strings.Contains(err.Error(), tc.wantSub) {
				t.Fatalf("err = %v, want substring %q", err, tc.wantSub)
			}
		})
	}
}

func TestAuthorizeOIDCSuccessAndCustomAudience(t *testing.T) {
	var gotAuthHeader, gotAudience, gotOIDCToken string

	oidcSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		gotAuthHeader = r.Header.Get("Authorization")
		gotAudience = r.URL.Query().Get("audience")
		_ = json.NewEncoder(w).Encode(map[string]string{"value": "signed-jwt-token"})
	}))
	defer oidcSrv.Close()

	relaySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodPost || r.URL.Path != DefaultOIDCAuthorizePath {
			t.Fatalf("unexpected relay request: %s %s", r.Method, r.URL.Path)
		}
		var body struct {
			OIDCToken string `json:"oidc_token"`
		}
		if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
			t.Fatalf("decode relay body: %v", err)
		}
		gotOIDCToken = body.OIDCToken
		_ = json.NewEncoder(w).Encode(map[string]any{"allowed": true})
	}))
	defer relaySrv.Close()

	res, err := AuthorizeOIDC(context.Background(), OIDCAuthConfig{
		RelayURL:       relaySrv.URL + "/",
		Audience:       "https://custom.aud",
		RepoVisibility: "private",
		RequestURL:     oidcSrv.URL + "/token?existing=1",
		RequestToken:   "req-secret",
	})
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if res.Bypassed || !res.Allowed {
		t.Fatalf("got %+v, want Allowed=true Bypassed=false", res)
	}
	if gotAuthHeader != "bearer req-secret" {
		t.Fatalf("Authorization = %q, want bearer req-secret", gotAuthHeader)
	}
	if gotAudience != "https://custom.aud" {
		t.Fatalf("audience = %q, want https://custom.aud", gotAudience)
	}
	if gotOIDCToken != "signed-jwt-token" {
		t.Fatalf("oidc_token = %q, want signed-jwt-token", gotOIDCToken)
	}
}

func TestAuthorizeOIDCDenialAndSanitization(t *testing.T) {
	oidcSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_ = json.NewEncoder(w).Encode(map[string]string{"value": "jwt-123"})
	}))
	defer oidcSrv.Close()

	t.Run("HTTP 403 sanitizes untrusted error code", func(t *testing.T) {
		relaySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			w.WriteHeader(http.StatusForbidden)
			_ = json.NewEncoder(w).Encode(map[string]string{
				"error": "quota_exceeded\n::add-mask::evil%0A",
			})
		}))
		defer relaySrv.Close()

		_, err := AuthorizeOIDC(context.Background(), OIDCAuthConfig{
			RelayURL:       relaySrv.URL,
			RepoVisibility: "private",
			RequestURL:     oidcSrv.URL,
			RequestToken:   "req-tok",
		})
		if err == nil {
			t.Fatal("expected error on 403")
		}
		if strings.Contains(err.Error(), "::") || strings.Contains(err.Error(), "\n") || strings.Contains(err.Error(), "%") {
			t.Fatalf("error was not sanitized: %q", err.Error())
		}
		if !strings.Contains(err.Error(), "HTTP 403") || !strings.Contains(err.Error(), "quota_exceeded") {
			t.Fatalf("unexpected error: %q", err.Error())
		}
	})

	t.Run("HTTP 200 with non-boolean allowed fails closed", func(t *testing.T) {
		relaySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			_, _ = w.Write([]byte(`{"allowed":"true"}`))
		}))
		defer relaySrv.Close()

		_, err := AuthorizeOIDC(context.Background(), OIDCAuthConfig{
			RelayURL:       relaySrv.URL,
			RepoVisibility: "private",
			RequestURL:     oidcSrv.URL,
			RequestToken:   "req-tok",
		})
		if err == nil || !strings.Contains(err.Error(), "allowed=true") {
			t.Fatalf("expected allowed=true error, got %v", err)
		}
	})

	t.Run("HTTP 200 with allowed false fails closed", func(t *testing.T) {
		relaySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			_, _ = w.Write([]byte(`{"allowed":false}`))
		}))
		defer relaySrv.Close()

		_, err := AuthorizeOIDC(context.Background(), OIDCAuthConfig{
			RelayURL:       relaySrv.URL,
			RepoVisibility: "private",
			RequestURL:     oidcSrv.URL,
			RequestToken:   "req-tok",
		})
		if err == nil || !strings.Contains(err.Error(), "allowed=true") {
			t.Fatalf("expected allowed=true error, got %v", err)
		}
	})
}
