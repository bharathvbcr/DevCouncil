package prgateapp

import (
	"context"
	"net/http"
	"net/http/httptest"
	"testing"
)

// A 200 relay reply that does not decode must fail closed with its own reason
// code, while a reply that simply omits optional fields keeps working.
func TestRelayEntitlementFailsClosedOnUndecodable200(t *testing.T) {
	cases := []struct {
		name        string
		payload     string
		wantAllowed bool
		wantCode    string
		wantErr     bool
	}{
		{
			name:     "wrongly_typed_budget_with_allowed_true",
			payload:  `{"allowed":true,"metered_review_allowed":true,"review_budget_nano_usd":"1000"}`,
			wantCode: "relay_malformed_response",
			wantErr:  true,
		},
		{
			name:     "not_json",
			payload:  `allowed: true`,
			wantCode: "relay_malformed_response",
			wantErr:  true,
		},
		{
			name:        "omitted_optional_fields",
			payload:     `{"allowed":true}`,
			wantAllowed: true,
		},
		{
			name:     "explicit_denial",
			payload:  `{"allowed":false}`,
			wantCode: "entitlement_denied",
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			relay := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
				w.Header().Set("Content-Type", "application/json")
				w.WriteHeader(http.StatusOK)
				_, _ = w.Write([]byte(tc.payload))
			}))
			defer relay.Close()

			c := &RelayEntitlementClient{BaseURL: relay.URL, ServiceToken: testAppSecret}
			res, err := c.CheckPrivateRepo(context.Background(), EntitlementRequest{RepositoryID: "42", HeadSHA: testHeadSHA})
			if res.Allowed != tc.wantAllowed {
				t.Fatalf("allowed = %v, want %v (res=%+v err=%v)", res.Allowed, tc.wantAllowed, res, err)
			}
			if res.ReasonCode != tc.wantCode {
				t.Fatalf("reason code = %q, want %q", res.ReasonCode, tc.wantCode)
			}
			if (err != nil) != tc.wantErr {
				t.Fatalf("err = %v, want error %v", err, tc.wantErr)
			}
			if !res.Allowed && (res.MeteredReviewAllowed || res.ReviewBudgetNanoUSD != 0) {
				t.Fatalf("a denied result must carry no metered grant: %+v", res)
			}
		})
	}
}
