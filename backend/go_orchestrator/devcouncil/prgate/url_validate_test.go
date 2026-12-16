package prgate

import "testing"

// The cleartext-HTTP exception must apply to the parsed hostname, never to a
// raw authority prefix that userinfo can forge.
func TestValidateHTTPSOrLoopbackURLParsesHost(t *testing.T) {
	reject := []string{
		"http://localhost:x@evil.example",
		"http://localhost:x@evil.example/path",
		"http://127.0.0.1:1@evil.example",
		"http://[::1]:1@evil.example",
		"https://u:p@relay.example",
		"https://relay.example/#frag",
		"http://evil.example",
		"http://127.0.0.1.evil.example",
		"ftp://127.0.0.1",
	}
	for _, raw := range reject {
		if got, err := validateHTTPSOrLoopbackURL(raw, "relay-url"); err == nil {
			t.Errorf("validateHTTPSOrLoopbackURL(%q) accepted as %q", raw, got)
		}
		if IsLoopbackHTTPURL(raw) {
			t.Errorf("IsLoopbackHTTPURL(%q) = true", raw)
		}
	}
	accept := []string{
		"http://127.0.0.1:8080",
		"http://127.0.0.1",
		"http://localhost:3000/api",
		"http://[::1]:9000",
		"https://relay.example",
		"https://api.github.com/",
	}
	for _, raw := range accept {
		if _, err := validateHTTPSOrLoopbackURL(raw, "relay-url"); err != nil {
			t.Errorf("validateHTTPSOrLoopbackURL(%q) rejected: %v", raw, err)
		}
	}
}
