package repocache

import (
	"crypto/hmac"
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
)

const (
	// LeaseTokenVersion identifies the v1 HMAC-SHA256 checkout lease token format.
	LeaseTokenVersion = 1

	// DefaultCheckoutLeaseTTL matches Manvi's 20-minute work.review.pr budget.
	DefaultCheckoutLeaseTTL = 20 * time.Minute

	// MaxCheckoutLeaseTTL hard-caps checkout lease lifetimes to the 20-minute
	// review budget so no caller can mint a long-lived repository credential.
	MaxCheckoutLeaseTTL = 20 * time.Minute

	maxLeaseClockSkew = 60 * time.Second
	leaseSigningScope = "devcouncil-repocache-lease-v1\n"
)

var (
	// ErrInvalidLeaseToken indicates a malformed, tampered, or structurally
	// invalid checkout lease token (maps to HTTP 401).
	ErrInvalidLeaseToken = errors.New("invalid checkout lease token")

	// ErrExpiredLeaseToken indicates a checkout lease token whose TTL has
	// elapsed (maps to HTTP 401).
	ErrExpiredLeaseToken = errors.New("checkout lease token expired")

	// ErrTenantMismatch indicates a valid lease token was presented for a
	// different (installation_id, owner, repo, base_sha, head_sha) tuple
	// (maps to HTTP 403).
	ErrTenantMismatch = errors.New("checkout lease token does not match requested repository tenant or commit pair")
)

// CheckoutLeaseClaims scopes a single-job read-only checkout lease to one
// exact (installation_id, owner, repo, base_sha, head_sha) tuple.
type CheckoutLeaseClaims struct {
	Version        int    `json:"v"`
	LeaseID        string `json:"lid"`
	JobID          string `json:"jid,omitempty"`
	InstallationID int64  `json:"iid"`
	Owner          string `json:"owner"`
	Repo           string `json:"repo"`
	BaseSHA        string `json:"base"`
	HeadSHA        string `json:"head"`
	IssuedAt       int64  `json:"iat"`
	ExpiresAt      int64  `json:"exp"`
}

func (c CheckoutLeaseClaims) normalized() CheckoutLeaseClaims {
	c.LeaseID = strings.TrimSpace(c.LeaseID)
	c.JobID = strings.TrimSpace(c.JobID)
	c.Owner = strings.ToLower(strings.TrimSpace(c.Owner))
	c.Repo = strings.ToLower(strings.TrimSpace(c.Repo))
	c.BaseSHA = strings.ToLower(strings.TrimSpace(c.BaseSHA))
	c.HeadSHA = strings.ToLower(strings.TrimSpace(c.HeadSHA))
	return c
}

func (c CheckoutLeaseClaims) validateStructure() error {
	if c.Version != LeaseTokenVersion {
		return fmt.Errorf("%w: unsupported version %d", ErrInvalidLeaseToken, c.Version)
	}
	if c.LeaseID == "" || len(c.LeaseID) > 64 {
		return fmt.Errorf("%w: missing lease id", ErrInvalidLeaseToken)
	}
	if c.InstallationID <= 0 || c.Owner == "" || c.Repo == "" {
		return fmt.Errorf("%w: missing tenant scope", ErrInvalidLeaseToken)
	}
	if !gitrev.IsSHA40(c.BaseSHA) || !gitrev.IsSHA40(c.HeadSHA) {
		return fmt.Errorf("%w: invalid commit SHAs", ErrInvalidLeaseToken)
	}
	if c.IssuedAt <= 0 || c.ExpiresAt <= c.IssuedAt {
		return fmt.Errorf("%w: invalid timestamps", ErrInvalidLeaseToken)
	}
	if time.Duration(c.ExpiresAt-c.IssuedAt)*time.Second > MaxCheckoutLeaseTTL {
		return fmt.Errorf("%w: lease TTL exceeds maximum %s", ErrInvalidLeaseToken, MaxCheckoutLeaseTTL)
	}
	return nil
}

// MatchesTarget checks whether c authorizes the exact requested tenant and
// commit pair. Returns ErrTenantMismatch on any mismatch.
func (c CheckoutLeaseClaims) MatchesTarget(installationID int64, owner, repo, baseSHA, headSHA string) error {
	n := c.normalized()
	if n.InstallationID != installationID ||
		n.Owner != strings.ToLower(strings.TrimSpace(owner)) ||
		n.Repo != strings.ToLower(strings.TrimSpace(repo)) ||
		n.BaseSHA != strings.ToLower(strings.TrimSpace(baseSHA)) ||
		n.HeadSHA != strings.ToLower(strings.TrimSpace(headSHA)) {
		return ErrTenantMismatch
	}
	return nil
}

// MintLeaseToken creates an HMAC-SHA256-signed checkout lease token bound to
// claims. If LeaseID is empty, a random 128-bit hex identifier is generated.
// If IssuedAt/ExpiresAt are unset, now and DefaultCheckoutLeaseTTL are used.
func MintLeaseToken(secret string, claims CheckoutLeaseClaims, now time.Time) (string, CheckoutLeaseClaims, error) {
	secret = strings.TrimSpace(secret)
	if secret == "" {
		return "", CheckoutLeaseClaims{}, errors.New("lease signing secret is not configured")
	}
	if now.IsZero() {
		now = time.Now()
	}
	c := claims.normalized()
	if c.Version == 0 {
		c.Version = LeaseTokenVersion
	}
	if c.LeaseID == "" {
		var rnd [16]byte
		if _, err := rand.Read(rnd[:]); err != nil {
			return "", CheckoutLeaseClaims{}, fmt.Errorf("generate lease id: %w", err)
		}
		c.LeaseID = hex.EncodeToString(rnd[:])
	}
	if c.IssuedAt == 0 {
		c.IssuedAt = now.UTC().Unix()
	}
	if c.ExpiresAt == 0 {
		c.ExpiresAt = now.UTC().Add(DefaultCheckoutLeaseTTL).Unix()
	}
	if err := c.validateStructure(); err != nil {
		return "", CheckoutLeaseClaims{}, err
	}

	rawJSON, err := json.Marshal(c)
	if err != nil {
		return "", CheckoutLeaseClaims{}, err
	}
	payloadB64 := base64.RawURLEncoding.EncodeToString(rawJSON)
	sig := computeLeaseMAC(secret, payloadB64)
	return payloadB64 + "." + sig, c, nil
}

// VerifyLeaseToken validates token's HMAC-SHA256 signature, structural claims,
// and expiry against now.
func VerifyLeaseToken(secret, token string, now time.Time) (CheckoutLeaseClaims, error) {
	secret = strings.TrimSpace(secret)
	if secret == "" {
		return CheckoutLeaseClaims{}, fmt.Errorf("%w: lease secret unconfigured", ErrInvalidLeaseToken)
	}
	token = strings.TrimSpace(token)
	dot := strings.IndexByte(token, '.')
	if dot <= 0 || dot >= len(token)-1 || strings.IndexByte(token[dot+1:], '.') >= 0 {
		return CheckoutLeaseClaims{}, ErrInvalidLeaseToken
	}
	payloadB64 := token[:dot]
	sigB64 := token[dot+1:]

	expected := computeLeaseMAC(secret, payloadB64)
	if !hmac.Equal([]byte(expected), []byte(sigB64)) {
		return CheckoutLeaseClaims{}, ErrInvalidLeaseToken
	}

	rawJSON, err := base64.RawURLEncoding.DecodeString(payloadB64)
	if err != nil {
		return CheckoutLeaseClaims{}, ErrInvalidLeaseToken
	}
	var claims CheckoutLeaseClaims
	if err := json.Unmarshal(rawJSON, &claims); err != nil {
		return CheckoutLeaseClaims{}, ErrInvalidLeaseToken
	}
	claims = claims.normalized()
	if err := claims.validateStructure(); err != nil {
		return CheckoutLeaseClaims{}, err
	}

	if now.IsZero() {
		now = time.Now()
	}
	nowUnix := now.UTC().Unix()
	if claims.IssuedAt > nowUnix+int64(maxLeaseClockSkew.Seconds()) {
		return CheckoutLeaseClaims{}, fmt.Errorf("%w: issued in the future", ErrInvalidLeaseToken)
	}
	if nowUnix > claims.ExpiresAt {
		return CheckoutLeaseClaims{}, ErrExpiredLeaseToken
	}
	return claims, nil
}

func computeLeaseMAC(secret, payloadB64 string) string {
	mac := hmac.New(sha256.New, []byte(secret))
	_, _ = mac.Write([]byte(leaseSigningScope))
	_, _ = mac.Write([]byte(payloadB64))
	return base64.RawURLEncoding.EncodeToString(mac.Sum(nil))
}
