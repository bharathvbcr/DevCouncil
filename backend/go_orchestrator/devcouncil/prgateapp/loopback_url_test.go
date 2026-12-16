package prgateapp

import "testing"

// isLoopbackHTTP guards cleartext relay, notifier and clone URLs; userinfo
// must not let a raw-prefix match point at a non-loopback host.
func TestIsLoopbackHTTPParsesHost(t *testing.T) {
	for _, raw := range []string{
		"http://localhost:x@evil.example",
		"http://127.0.0.1:1@evil.example/owner/repo.git",
		"http://[::1]:1@evil.example",
		"http://evil.example",
		"https://127.0.0.1",
	} {
		if isLoopbackHTTP(raw) {
			t.Errorf("isLoopbackHTTP(%q) = true", raw)
		}
	}
	for _, raw := range []string{"http://127.0.0.1:8080", "http://localhost", "http://[::1]:9000/x"} {
		if !isLoopbackHTTP(raw) {
			t.Errorf("isLoopbackHTTP(%q) = false", raw)
		}
	}
	c := &RelayEntitlementClient{BaseURL: "http://localhost:x@evil.example", ServiceToken: "FAKE_SERVICE_TOKEN"}
	if _, _, err := c.endpoint(); err == nil {
		t.Fatal("entitlement endpoint accepted a userinfo-forged loopback URL")
	}
}
