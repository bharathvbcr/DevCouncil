package redact

import "github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/secretredact"

// ContainsFallbackSecret reports whether text matches any high-confidence
// fallback secret pattern.
func ContainsFallbackSecret(text string) bool {
	return secretredact.Contains(text)
}

// ScrubFallback redacts high-confidence secret token and contextual secret
// patterns in pure Go and verifies convergence before returning. Fails closed
// if the output still matches any secret pattern.
func ScrubFallback(text string) (string, error) {
	return secretredact.Scrub(text)
}
