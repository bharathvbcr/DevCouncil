package prgate

import (
	"context"
	"io"
	"net/http"
	"net/http/httptest"
	"sync/atomic"
	"testing"
)

// The relay POST carries the OIDC token in its body and the token-request GET
// carries the Actions request token; neither may follow a redirect.
func TestAuthorizeOIDCDoesNotFollowRedirects(t *testing.T) {
	var sinkHits atomic.Int32
	sink := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		sinkHits.Add(1)
		_, _ = io.Copy(io.Discard, r.Body)
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"value":"FAKE_OIDC_TOKEN_SENTINEL","allowed":true}`))
	}))
	defer sink.Close()

	redirector := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		http.Redirect(w, r, sink.URL+r.URL.Path, http.StatusTemporaryRedirect)
	}))
	defer redirector.Close()

	oidcSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"value":"FAKE_OIDC_TOKEN_SENTINEL"}`))
	}))
	defer oidcSrv.Close()

	cases := []struct {
		name       string
		relayURL   string
		requestURL string
	}{
		{"relay redirect", redirector.URL, oidcSrv.URL},
		{"token request redirect", oidcSrv.URL, redirector.URL},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			sinkHits.Store(0)
			res, err := AuthorizeOIDC(context.Background(), OIDCAuthConfig{
				RelayURL:       tc.relayURL,
				RepoVisibility: "private",
				RequestURL:     tc.requestURL,
				RequestToken:   "FAKE_REQUEST_TOKEN",
				HTTPClient:     &http.Client{},
			})
			if err == nil || res.Allowed {
				t.Fatalf("redirect must fail closed, got res=%+v err=%v", res, err)
			}
			if n := sinkHits.Load(); n != 0 {
				t.Fatalf("redirect target received %d request(s); credentials were forwarded", n)
			}
		})
	}
}
