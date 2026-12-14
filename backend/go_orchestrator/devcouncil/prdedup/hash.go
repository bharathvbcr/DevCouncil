package prdedup

import (
	"crypto/sha256"
	"encoding/hex"
	"sort"
	"strings"
)

const (
	symbolHashDomain = "devcouncil.prdedup.symbol.v1"
	repoScopeDomain  = "devcouncil.prdedup.repo-scope.v1"
)

// NormalizeRepoKey canonicalizes an "owner/repo" key for index partitioning.
func NormalizeRepoKey(repo string) string {
	return strings.ToLower(strings.TrimSpace(repo))
}

// HashSymbol computes a deterministic, one-way, repo-scoped SHA-256 hex digest
// of a DevMap symbol qualified name so raw symbol names are never persisted or
// emitted in PRIndex snapshots or Check Runs.
func HashSymbol(repoKey, qualifiedName string) string {
	name := strings.TrimSpace(qualifiedName)
	if name == "" {
		return ""
	}
	h := sha256.New()
	h.Write([]byte(symbolHashDomain))
	h.Write([]byte{0})
	h.Write([]byte(NormalizeRepoKey(repoKey)))
	h.Write([]byte{0})
	h.Write([]byte(name))
	return hex.EncodeToString(h.Sum(nil))
}

// ScopeDigest derives a repo-scoped SHA-256 hex digest from an already-hashed
// symbol digest (such as `prgate.BlastQualification.SeedSymbolHashes`).
// If input is empty, returns "".
func ScopeDigest(repoKey, digest string) string {
	d := strings.TrimSpace(digest)
	if d == "" {
		return ""
	}
	h := sha256.New()
	h.Write([]byte(repoScopeDomain))
	h.Write([]byte{0})
	h.Write([]byte(NormalizeRepoKey(repoKey)))
	h.Write([]byte{0})
	h.Write([]byte(d))
	return hex.EncodeToString(h.Sum(nil))
}

// HashSymbols hashes, deduplicates, and sorts a slice of DevMap symbol names.
func HashSymbols(repoKey string, qualifiedNames []string) []string {
	if len(qualifiedNames) == 0 {
		return nil
	}
	seen := make(map[string]struct{}, len(qualifiedNames))
	out := make([]string, 0, len(qualifiedNames))
	for _, name := range qualifiedNames {
		digest := HashSymbol(repoKey, name)
		if digest == "" {
			continue
		}
		if _, dup := seen[digest]; dup {
			continue
		}
		seen[digest] = struct{}{}
		out = append(out, digest)
	}
	sort.Strings(out)
	return out
}

// ScopeDigests derives deduplicated, sorted repo-scoped SHA-256 digests from
// pre-hashed symbol digests.
func ScopeDigests(repoKey string, digests []string) []string {
	if len(digests) == 0 {
		return nil
	}
	seen := make(map[string]struct{}, len(digests))
	out := make([]string, 0, len(digests))
	for _, d := range digests {
		scoped := ScopeDigest(repoKey, d)
		if scoped == "" {
			continue
		}
		if _, dup := seen[scoped]; dup {
			continue
		}
		seen[scoped] = struct{}{}
		out = append(out, scoped)
	}
	sort.Strings(out)
	return out
}

// IsHexSHA256 reports whether s is a 64-character lowercase hexadecimal digest.
func IsHexSHA256(s string) bool {
	if len(s) != 64 {
		return false
	}
	for i := 0; i < len(s); i++ {
		c := s[i]
		if !((c >= '0' && c <= '9') || (c >= 'a' && c <= 'f')) {
			return false
		}
	}
	return true
}
