package prgateapp

import (
	"crypto/hmac"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"strings"
)

const (
	// BudgetEnvelopeEnv is the environment variable carrying the signed capability budget envelope.
	BudgetEnvelopeEnv = "WAYLODE_BUDGET_ENVELOPE"
	// LegacyBudgetEnvelopeEnv is the legacy GITPULSE_* alias for BudgetEnvelopeEnv.
	LegacyBudgetEnvelopeEnv = "GITPULSE_BUDGET_ENVELOPE"
	// BudgetEnvelopePrefix prefixes every signed budget envelope so it can be scrubbed unconditionally.
	BudgetEnvelopePrefix = "gpbe_"
	// BudgetKeyPathEnv overrides the path to the 256-bit HMAC key file.
	BudgetKeyPathEnv = "WAYLODE_BUDGET_KEY_PATH"

	budgetHMACDomainPrefix     = "waylode-budget-envelope-v1:"
	budgetEnvelopeVersion      = 1
	maxBudgetEnvelopeBytes     = 4096
	maxBudgetRootTaskIDBytes   = 128
	minScrubBudgetEnvelopeBody = 16
)

// BudgetEnvelopeClaims mirrors Manvi's serve.BudgetEnvelopeClaims wire contract
// (Manvi/manvi/serve/budget_envelope.go).
type BudgetEnvelopeClaims struct {
	V                      uint32 `json:"v"`
	RootTaskID             string `json:"root_task_id"`
	RemainingDepth         uint32 `json:"remaining_depth"`
	RemainingSpawns        uint32 `json:"remaining_spawns"`
	RemainingVerifications uint32 `json:"remaining_verifications"`
	USDCeilingNano         uint64 `json:"usd_ceiling_nano"`
	ExpiresAtMs            uint64 `json:"expires_at_ms"`
	Issuer                 string `json:"issuer"`
}

func validateBudgetClaims(claims BudgetEnvelopeClaims) error {
	if claims.V != budgetEnvelopeVersion {
		return fmt.Errorf("unsupported budget envelope version %d", claims.V)
	}
	tid := strings.TrimSpace(claims.RootTaskID)
	if tid == "" || len(tid) > maxBudgetRootTaskIDBytes || strings.ContainsAny(tid, "\x00\r\n") {
		return errors.New("budget envelope root_task_id is invalid")
	}
	if strings.TrimSpace(claims.Issuer) == "" || len(claims.Issuer) > 64 {
		return errors.New("budget envelope issuer is invalid")
	}
	return nil
}

func computeBudgetMAC(key [32]byte, payloadB64 string) []byte {
	mac := hmac.New(sha256.New, key[:])
	_, _ = mac.Write([]byte(budgetHMACDomainPrefix))
	_, _ = mac.Write([]byte(payloadB64))
	return mac.Sum(nil)
}

// SignBudgetEnvelope signs claims into a gpbe_<b64url>.<64-hex> token matching
// Manvi's HMAC-SHA256 wire format.
func SignBudgetEnvelope(claims BudgetEnvelopeClaims, key [32]byte) (string, error) {
	if err := validateBudgetClaims(claims); err != nil {
		return "", err
	}
	raw, err := json.Marshal(claims)
	if err != nil {
		return "", fmt.Errorf("marshal budget envelope: %w", err)
	}
	payloadB64 := base64.RawURLEncoding.EncodeToString(raw)
	sig := computeBudgetMAC(key, payloadB64)
	token := BudgetEnvelopePrefix + payloadB64 + "." + hex.EncodeToString(sig)
	if len(token) > maxBudgetEnvelopeBytes {
		return "", errors.New("budget envelope exceeds maximum size")
	}
	return token, nil
}

// VerifyBudgetEnvelopeAt verifies the HMAC-SHA256 signature, format, and expiry
// of a gpbe_ token at nowMs.
func VerifyBudgetEnvelopeAt(token string, key [32]byte, nowMs uint64) (BudgetEnvelopeClaims, error) {
	trimmed := strings.TrimSpace(token)
	if trimmed == "" || len(trimmed) > maxBudgetEnvelopeBytes {
		return BudgetEnvelopeClaims{}, errors.New("invalid or missing budget envelope")
	}
	if !strings.HasPrefix(trimmed, BudgetEnvelopePrefix) {
		return BudgetEnvelopeClaims{}, errors.New("invalid budget envelope prefix")
	}
	body := trimmed[len(BudgetEnvelopePrefix):]
	payloadB64, sigHex, ok := strings.Cut(body, ".")
	if !ok || payloadB64 == "" || strings.Contains(sigHex, ".") {
		return BudgetEnvelopeClaims{}, errors.New("malformed budget envelope structure")
	}
	if len(sigHex) != 64 || strings.ToLower(sigHex) != sigHex {
		return BudgetEnvelopeClaims{}, errors.New("malformed budget envelope signature")
	}
	providedMAC, err := hex.DecodeString(sigHex)
	if err != nil || len(providedMAC) != 32 {
		return BudgetEnvelopeClaims{}, errors.New("malformed budget envelope signature")
	}
	expectedMAC := computeBudgetMAC(key, payloadB64)
	if !hmac.Equal(providedMAC, expectedMAC) {
		return BudgetEnvelopeClaims{}, errors.New("budget envelope signature verification failed")
	}
	payloadBytes, err := base64.RawURLEncoding.DecodeString(payloadB64)
	if err != nil {
		return BudgetEnvelopeClaims{}, errors.New("malformed budget envelope payload encoding")
	}
	var claims BudgetEnvelopeClaims
	if err := json.Unmarshal(payloadBytes, &claims); err != nil {
		return BudgetEnvelopeClaims{}, errors.New("malformed budget envelope payload JSON")
	}
	if err := validateBudgetClaims(claims); err != nil {
		return BudgetEnvelopeClaims{}, err
	}
	if claims.ExpiresAtMs <= nowMs {
		return BudgetEnvelopeClaims{}, errors.New("budget envelope has expired")
	}
	return claims, nil
}

// LoadBudgetKeyAt reads a 64-hex-char 32-byte HMAC key from path.
func LoadBudgetKeyAt(path string) ([32]byte, error) {
	var key [32]byte
	raw, err := os.ReadFile(path)
	if err != nil {
		return key, fmt.Errorf("read budget envelope key: %w", err)
	}
	decoded, err := hex.DecodeString(strings.TrimSpace(string(raw)))
	if err != nil || len(decoded) != 32 {
		return key, errors.New("budget envelope signing key is malformed")
	}
	copy(key[:], decoded)
	return key, nil
}

// ScrubBudgetEnvelopes unconditionally replaces any gpbe_<payload>.<sig> token
// with <redacted>, matching Manvi/manvi/serve/budget_envelope.go.
func ScrubBudgetEnvelopes(input string) string {
	if !strings.Contains(input, BudgetEnvelopePrefix) {
		return input
	}
	var out strings.Builder
	out.Grow(len(input))
	rest := input
	for {
		pos := strings.Index(rest, BudgetEnvelopePrefix)
		if pos < 0 {
			out.WriteString(rest)
			break
		}
		out.WriteString(rest[:pos])
		after := rest[pos+len(BudgetEnvelopePrefix):]
		bodyLen := 0
		for bodyLen < len(after) && bodyLen < maxBudgetEnvelopeBytes {
			c := after[bodyLen]
			if (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9') || c == '-' || c == '_' || c == '.' {
				bodyLen++
			} else {
				break
			}
		}
		if bodyLen >= minScrubBudgetEnvelopeBody {
			out.WriteString("<redacted>")
			rest = after[bodyLen:]
		} else {
			out.WriteString(BudgetEnvelopePrefix)
			rest = after
		}
	}
	return out.String()
}
