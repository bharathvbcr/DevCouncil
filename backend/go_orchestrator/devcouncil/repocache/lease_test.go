package repocache

import (
	"errors"
	"strings"
	"testing"
	"time"
)

func TestLeaseTokenMintVerifyExpiryTamperAndTenantScope(t *testing.T) {
	const secret = "repocache-lease-secret-test"
	baseSHA := strings.Repeat("a", 40)
	headSHA := strings.Repeat("b", 40)
	otherSHA := strings.Repeat("c", 40)
	now := time.Date(2026, 12, 21, 12, 0, 0, 0, time.UTC)

	token, minted, err := MintLeaseToken(secret, CheckoutLeaseClaims{
		JobID:          "job-123",
		InstallationID: 42,
		Owner:          "Acme",
		Repo:           "Payments",
		BaseSHA:        baseSHA,
		HeadSHA:        headSHA,
	}, now)
	if err != nil {
		t.Fatalf("MintLeaseToken: %v", err)
	}
	if minted.ExpiresAt-minted.IssuedAt != int64(DefaultCheckoutLeaseTTL.Seconds()) {
		t.Fatalf("expected 20m TTL, got %ds", minted.ExpiresAt-minted.IssuedAt)
	}

	// Valid verification within TTL.
	got, err := VerifyLeaseToken(secret, token, now.Add(10*time.Minute))
	if err != nil {
		t.Fatalf("VerifyLeaseToken: %v", err)
	}
	if err := got.MatchesTarget(42, "acme", "payments", baseSHA, headSHA); err != nil {
		t.Fatalf("MatchesTarget failed for exact tuple: %v", err)
	}

	// Cross-tenant and cross-commit mismatches must fail with ErrTenantMismatch.
	mismatches := []struct {
		name string
		iid  int64
		own  string
		repo string
		base string
		head string
	}{
		{"wrong_installation", 99, "acme", "payments", baseSHA, headSHA},
		{"wrong_owner", 42, "other-org", "payments", baseSHA, headSHA},
		{"wrong_repo", 42, "acme", "other-repo", baseSHA, headSHA},
		{"wrong_base_sha", 42, "acme", "payments", otherSHA, headSHA},
		{"wrong_head_sha", 42, "acme", "payments", baseSHA, otherSHA},
	}
	for _, tc := range mismatches {
		if err := got.MatchesTarget(tc.iid, tc.own, tc.repo, tc.base, tc.head); !errors.Is(err, ErrTenantMismatch) {
			t.Fatalf("%s: expected ErrTenantMismatch, got %v", tc.name, err)
		}
	}

	// Expired after 20 minutes + 1 second.
	if _, err := VerifyLeaseToken(secret, token, now.Add(DefaultCheckoutLeaseTTL+time.Second)); !errors.Is(err, ErrExpiredLeaseToken) {
		t.Fatalf("expected ErrExpiredLeaseToken after TTL, got %v", err)
	}

	// Wrong secret must fail with ErrInvalidLeaseToken.
	if _, err := VerifyLeaseToken("wrong-secret", token, now); !errors.Is(err, ErrInvalidLeaseToken) {
		t.Fatalf("expected ErrInvalidLeaseToken for wrong secret, got %v", err)
	}

	// Tampered payload or signature must fail with ErrInvalidLeaseToken.
	tampered := "x" + token[1:]
	if _, err := VerifyLeaseToken(secret, tampered, now); !errors.Is(err, ErrInvalidLeaseToken) {
		t.Fatalf("expected ErrInvalidLeaseToken for tampered token, got %v", err)
	}

	// Reject TTL > MaxCheckoutLeaseTTL.
	if _, _, err := MintLeaseToken(secret, CheckoutLeaseClaims{
		InstallationID: 42,
		Owner:          "acme",
		Repo:           "payments",
		BaseSHA:        baseSHA,
		HeadSHA:        headSHA,
		IssuedAt:       now.Unix(),
		ExpiresAt:      now.Add(25 * time.Minute).Unix(),
	}, now); !errors.Is(err, ErrInvalidLeaseToken) {
		t.Fatalf("expected ErrInvalidLeaseToken when TTL exceeds 20m, got %v", err)
	}
}
