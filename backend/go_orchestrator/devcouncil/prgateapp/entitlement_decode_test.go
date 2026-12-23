package prgateapp

import (
	"context"
	"net/http"
	"net/http/httptest"
	"testing"
)

// A 200 reply that does not decode is denied with its own reason code. Omitted
// optional fields are not malformed, and an error reply denies by status
// whatever its body holds.
func TestRelayEntitlementRefusesAMalformed200(t *testing.T) {
	for _, tc := range []struct {
		name        string
		status      int
		payload     string
		wantAllowed bool
		wantCode    string
		wantErr     bool
	}{
		{"mistyped budget", http.StatusOK, `{"allowed":true,"review":{"allowed":true,"budget_envelope":{"max_spend_nano_usd":"1000"}}}`, false, "relay_malformed_response", true},
		{"mistyped quota field", http.StatusOK, `{"allowed":true,"repos_used":"3"}`, false, "relay_malformed_response", true},
		{"truncated JSON", http.StatusOK, `{"allowed":true`, false, "relay_malformed_response", true},
		{"not JSON", http.StatusOK, `allowed: true`, false, "relay_malformed_response", true},
		{"empty body", http.StatusOK, ``, false, "relay_malformed_response", true},
		{"optional fields omitted", http.StatusOK, `{"allowed":true}`, true, "", false},
		{"unknown field", http.StatusOK, `{"allowed":true,"added_later":[1]}`, true, "", false},
		{"explicit denial", http.StatusOK, `{"allowed":false}`, false, "entitlement_denied", false},
		{"unreadable 403", http.StatusForbidden, `<html>`, false, "feature_required", false},
		{"unreadable 429", http.StatusTooManyRequests, ``, false, "pr_gate_quota_exceeded", false},
		{"unreadable 502", http.StatusBadGateway, `<html>`, false, "relay_http_502", true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			relay := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
				w.WriteHeader(tc.status)
				_, _ = w.Write([]byte(tc.payload))
			}))
			defer relay.Close()

			client := &RelayEntitlementClient{BaseURL: relay.URL, ServiceToken: testAppSecret}
			res, err := client.CheckPrivateRepo(context.Background(), EntitlementRequest{RepositoryID: "42", HeadSHA: testHeadSHA})
			if res.Allowed != tc.wantAllowed || res.ReasonCode != tc.wantCode || (err != nil) != tc.wantErr {
				t.Fatalf("got %+v, %v; want allowed=%v code=%q error=%v", res, err, tc.wantAllowed, tc.wantCode, tc.wantErr)
			}
			if !res.Allowed && res.Review != nil {
				t.Fatalf("a denied result carries a review grant: %+v", res.Review)
			}
		})
	}
}
