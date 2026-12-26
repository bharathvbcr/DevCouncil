package prgate

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"os/exec"
	"sort"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

const (
	// ClaimsNotesRef is the shared plain-Git notes ref storing branch symbol claims.
	ClaimsNotesRef = "refs/notes/waylode-claims"

	// ClaimsSchemaVersion is the deterministic JSON schema version for branch symbol claims.
	ClaimsSchemaVersion = "waylode.symbol_claims/v1"

	// SymbolHashDomain domain-separates normalized symbol key hashes across Rust and Go.
	SymbolHashDomain = "waylode-symbol-claim-v1"

	// GapTypeSymbolCollision is the PR Gate finding gap_type for cross-branch symbol collisions.
	GapTypeSymbolCollision = "symbol_collision"

	// DegradedCollisionCheckIncomplete is emitted when refs/notes/waylode-claims exists
	// but cross-branch collision verification could not complete cleanly.
	DegradedCollisionCheckIncomplete = "collision_check_incomplete"

	maxClaimsRefListingBytes = 512 << 10
	maxClaimNoteBytes        = 256 << 10
	maxPeerClaimHeads        = 500
)

// BranchSymbolClaim is the privacy-preserving manifest stored in refs/notes/waylode-claims.
// It never stores raw symbol names — only normalized file paths and SHA-256 symbol hashes.
type BranchSymbolClaim struct {
	Schema       string   `json:"schema"`
	Branch       string   `json:"branch"`
	HeadSHA      string   `json:"head_sha"`
	Salt         string   `json:"salt,omitempty"`
	ChangedFiles []string `json:"changed_files"`
	SymbolHashes []string `json:"symbol_hashes"`
}

// SymbolCollisionMatch records one privacy-safe symbol hash overlap between the
// current PR's devmap blast Seeds and an active remote branch claim note.
type SymbolCollisionMatch struct {
	Path        string `json:"path"`
	PeerBranch  string `json:"peer_branch"`
	PeerHeadSHA string `json:"peer_head_sha"`
	SymbolHash  string `json:"symbol_hash"`
}

// CollisionCheckResult summarizes cross-branch symbol collision evaluation
// against refs/notes/waylode-claims.
type CollisionCheckResult struct {
	Checked             bool                   `json:"checked"`
	NotesRefFound       bool                   `json:"notes_ref_found"`
	PeerBranchesChecked int                    `json:"peer_branches_checked"`
	Collisions          []SymbolCollisionMatch `json:"collisions"`
	Incomplete          bool                   `json:"incomplete,omitempty"`
	IncompleteReason    string                 `json:"incomplete_reason,omitempty"`
}

// NormalizeRepoPath normalizes a repository-relative path for deterministic hashing
// identically to GitPulse's Rust implementation.
func NormalizeRepoPath(p string) string {
	s := strings.TrimSpace(p)
	s = strings.ReplaceAll(s, "\\", "/")
	for strings.HasPrefix(s, "./") {
		s = strings.TrimPrefix(s, "./")
	}
	return s
}

// HashSymbolKey computes the deterministic privacy-preserving symbol hash:
// "sha256:" + lowercase_hex(SHA-256("waylode-symbol-claim-v1\x00" + salt + "\x00" + normalized_path + "\x00" + trimmed_qualified_name)).
func HashSymbolKey(salt, filePath, qualifiedName string) string {
	normPath := NormalizeRepoPath(filePath)
	normSym := strings.TrimSpace(qualifiedName)
	h := sha256.New()
	h.Write([]byte(SymbolHashDomain))
	h.Write([]byte{0})
	h.Write([]byte(salt))
	h.Write([]byte{0})
	h.Write([]byte(normPath))
	h.Write([]byte{0})
	h.Write([]byte(normSym))
	return "sha256:" + hex.EncodeToString(h.Sum(nil))
}

// ParseClaimNote parses one or more BranchSymbolClaim manifests from a Git note body.
// Supports both compact NDJSON lines (produced by `git notes merge -s cat_sort_uniq`)
// and a single pretty-printed JSON object.
func ParseClaimNote(raw []byte) ([]BranchSymbolClaim, error) {
	trimmed := strings.TrimSpace(string(raw))
	if trimmed == "" {
		return nil, nil
	}

	// Fast path: try parsing as a single JSON object first.
	var single BranchSymbolClaim
	if err := json.Unmarshal([]byte(trimmed), &single); err == nil && single.Schema != "" {
		if err := validateClaim(&single); err != nil {
			return nil, err
		}
		return []BranchSymbolClaim{single}, nil
	}

	// NDJSON path: `git notes merge -s cat_sort_uniq` concatenates compact JSON lines.
	lines := strings.Split(trimmed, "\n")
	claims := make([]BranchSymbolClaim, 0, len(lines))
	for _, line := range lines {
		line = strings.TrimSpace(line)
		if line == "" {
			continue
		}
		var c BranchSymbolClaim
		if err := json.Unmarshal([]byte(line), &c); err != nil {
			return nil, fmt.Errorf("invalid claim note JSON line: %w", err)
		}
		if err := validateClaim(&c); err != nil {
			return nil, err
		}
		claims = append(claims, c)
	}
	return claims, nil
}

func validateClaim(c *BranchSymbolClaim) error {
	if c.Schema != ClaimsSchemaVersion {
		return fmt.Errorf("unsupported claim schema %q", c.Schema)
	}
	if c.HeadSHA != "" && !gitrev.IsFullSHA(c.HeadSHA) {
		return fmt.Errorf("invalid head_sha %q", c.HeadSHA)
	}
	return nil
}

// MatchBlastSeedsAgainstClaims compares the current PR's devmap blast Seeds
// against peer BranchSymbolClaims without leaking raw symbol names.
func MatchBlastSeedsAgainstClaims(seeds []devmap.BlastSeed, claims []BranchSymbolClaim, currentHeadSHA string) []SymbolCollisionMatch {
	if len(seeds) == 0 || len(claims) == 0 {
		return nil
	}

	// Cache seed hashes per unique salt so comparison is linear in claims.
	type seedHashEntry struct {
		path string
		hash string
	}
	seedsBySalt := make(map[string]map[string]string)
	hashesForSalt := func(salt string) map[string]string {
		if m, ok := seedsBySalt[salt]; ok {
			return m
		}
		m := make(map[string]string, len(seeds))
		for _, s := range seeds {
			normPath := NormalizeRepoPath(s.FilePath)
			if normPath == "" || strings.TrimSpace(s.QualifiedName) == "" {
				continue
			}
			h := HashSymbolKey(salt, normPath, s.QualifiedName)
			m[h] = normPath
		}
		seedsBySalt[salt] = m
		return m
	}

	seen := make(map[seedHashEntry]struct{})
	var matches []SymbolCollisionMatch
	for _, peer := range claims {
		if currentHeadSHA != "" && peer.HeadSHA == currentHeadSHA {
			continue
		}
		if len(peer.SymbolHashes) == 0 {
			continue
		}
		seedMap := hashesForSalt(peer.Salt)
		for _, peerHash := range peer.SymbolHashes {
			normHash := strings.ToLower(strings.TrimSpace(peerHash))
			if path, hit := seedMap[normHash]; hit {
				dedupKey := seedHashEntry{path: path, hash: normHash + "|" + peer.HeadSHA + "|" + peer.Branch}
				if _, dup := seen[dedupKey]; dup {
					continue
				}
				seen[dedupKey] = struct{}{}
				matches = append(matches, SymbolCollisionMatch{
					Path:        path,
					PeerBranch:  peer.Branch,
					PeerHeadSHA: peer.HeadSHA,
					SymbolHash:  normHash,
				})
			}
		}
	}

	sort.Slice(matches, func(i, j int) bool {
		if matches[i].Path != matches[j].Path {
			return matches[i].Path < matches[j].Path
		}
		if matches[i].SymbolHash != matches[j].SymbolHash {
			return matches[i].SymbolHash < matches[j].SymbolHash
		}
		if matches[i].PeerHeadSHA != matches[j].PeerHeadSHA {
			return matches[i].PeerHeadSHA < matches[j].PeerHeadSHA
		}
		return matches[i].PeerBranch < matches[j].PeerBranch
	})
	return matches
}

// CheckRemoteClaimCollisions reads refs/notes/waylode-claims across active remote
// branch heads (without checking out or indexing peer PRs) and compares them against
// the current PR's devmap blast Seeds.
func CheckRemoteClaimCollisions(ctx context.Context, git *proc.GitSession, blast *devmap.Blast, headSHA, baseSHA string) CollisionCheckResult {
	res := CollisionCheckResult{
		Checked:    true,
		Collisions: []SymbolCollisionMatch{},
	}
	if git == nil {
		res.Incomplete = true
		res.IncompleteReason = "git_session_unavailable"
		return res
	}

	runner := gitrev.SessionRunner{Session: git, Limit: maxClaimsRefListingBytes}

	// Check whether refs/notes/waylode-claims exists in this repository.
	if ref, err := git.RunEnv(ctx, maxClaimNoteBytes, []string{"LC_ALL=C"}, "rev-parse", "--verify", "--quiet", ClaimsNotesRef); err != nil {
		// Absent notes ref (exit 1) is normal when a repository has not published
		// branch claims yet. Git also exits 1 for a ref it cannot parse, with only
		// a warning to tell them apart; that and any other failure is unknown.
		if ref.ExitCode != 1 || strings.Contains(string(ref.Stderr), "broken ref") {
			res.Incomplete = true
			res.IncompleteReason = "notes_ref_unreadable"
		}
		return res
	}
	res.NotesRefFound = true

	// List active remote heads without checking out any peer tree.
	refsOut, err := runner.Output(ctx, git.Root(), "git", "for-each-ref", "--format=%(refname) %(objectname)", "refs/remotes/")
	if err != nil {
		res.Incomplete = true
		res.IncompleteReason = "remote_refs_unavailable"
		return res
	}

	merged := mergedRemoteHeads(ctx, runner, headSHA, baseSHA)

	type peerHead struct {
		ref string
		sha string
	}
	var peers []peerHead
	for _, line := range strings.Split(strings.TrimSpace(string(refsOut)), "\n") {
		line = strings.TrimSpace(line)
		if line == "" {
			continue
		}
		fields := strings.Fields(line)
		if len(fields) != 2 {
			continue
		}
		refName, sha := fields[0], fields[1]
		if strings.HasSuffix(refName, "/HEAD") {
			continue
		}
		if !gitrev.IsFullSHA(sha) {
			continue
		}
		if sha == headSHA || sha == baseSHA {
			continue
		}
		if _, ok := merged[sha]; ok {
			continue
		}
		peers = append(peers, peerHead{ref: refName, sha: sha})
	}

	if len(peers) > maxPeerClaimHeads {
		peers = peers[:maxPeerClaimHeads]
		res.Incomplete = true
		res.IncompleteReason = "peer_branch_cap_exceeded"
	}

	noteRunner := gitrev.SessionRunner{Session: git, Limit: maxClaimNoteBytes}
	seenSHA := make(map[string]struct{}, len(peers))
	var peerClaims []BranchSymbolClaim

	for _, p := range peers {
		if _, dup := seenSHA[p.sha]; dup {
			continue
		}
		seenSHA[p.sha] = struct{}{}
		res.PeerBranchesChecked++

		noteBytes, noteErr := noteRunner.Output(ctx, git.Root(), "git", "notes", "--ref="+ClaimsNotesRef, "show", p.sha)
		if noteErr != nil {
			// Exit code 1 from `git notes show` means no note exists for this commit, which is normal.
			if isNoNoteError(noteErr) {
				continue
			}
			res.Incomplete = true
			res.IncompleteReason = "claim_note_read_error"
			continue
		}

		parsed, parseErr := ParseClaimNote(noteBytes)
		if parseErr != nil {
			res.Incomplete = true
			res.IncompleteReason = "claim_note_malformed"
			continue
		}
		for i := range parsed {
			if parsed[i].HeadSHA == "" {
				parsed[i].HeadSHA = p.sha
			}
			if parsed[i].Branch == "" {
				parsed[i].Branch = p.ref
			}
			peerClaims = append(peerClaims, parsed[i])
		}
	}

	if len(peerClaims) > 0 && blast == nil {
		res.Incomplete = true
		res.IncompleteReason = "blast_seeds_unavailable"
		return res
	}

	if blast != nil {
		matches := MatchBlastSeedsAgainstClaims(blast.Seeds, peerClaims, headSHA)
		landed := make(map[string]bool)
		for _, m := range matches {
			if _, isTip := seenSHA[m.PeerHeadSHA]; isTip {
				if sameBlob(ctx, runner, baseSHA, m.PeerHeadSHA, m.Path) {
					continue
				}
				// One merge answers for every path the peer claims.
				if _, asked := landed[m.PeerHeadSHA]; !asked {
					landed[m.PeerHeadSHA] = mergeAddsNothing(ctx, runner, baseSHA, m.PeerHeadSHA)
				}
				if landed[m.PeerHeadSHA] {
					continue
				}
			}
			res.Collisions = append(res.Collisions, m)
		}
		if len(peerClaims) > 0 && blast.Truncation.Cut("/seeds") {
			// What matched is real; the seeds that were cut were not compared.
			res.Incomplete = true
			res.IncompleteReason = "blast_seeds_truncated"
		}
	}
	return res
}

// mergedRemoteHeads returns the remote heads already contained in head or base:
// their work has landed, so their claims are no longer active. A listing that
// fails, or a shallow history that hides the ancestry, leaves a head out of the
// set, and its claims are then still compared.
func mergedRemoteHeads(ctx context.Context, runner gitrev.SessionRunner, headSHA, baseSHA string) map[string]struct{} {
	merged := make(map[string]struct{})
	for _, into := range []string{headSHA, baseSHA} {
		if !gitrev.IsRefToken(into) {
			continue
		}
		out, err := runner.Output(ctx, runner.Session.Root(), "git", "for-each-ref", "--format=%(objectname)", "--merged="+into, "refs/remotes/")
		if err != nil {
			continue
		}
		for _, sha := range strings.Fields(string(out)) {
			merged[sha] = struct{}{}
		}
	}
	return merged
}

// sameBlob reports whether path is the same file content in both commits. A
// squash- or rebase-merged branch is not an ancestor of base, but its version
// of the claimed file is base's version, so it holds nothing to collide with.
// Any read that fails, including a path missing on either side, answers false.
func sameBlob(ctx context.Context, runner gitrev.SessionRunner, baseSHA, peerSHA, path string) bool {
	if !gitrev.IsRefToken(baseSHA) {
		return false
	}
	blob := func(rev string) string {
		out, err := runner.Output(ctx, runner.Session.Root(), "git", "rev-parse", "--verify", "--quiet", rev+":"+path)
		if err != nil {
			return ""
		}
		return strings.TrimSpace(string(out))
	}
	base := blob(baseSHA)
	return base != "" && base == blob(peerSHA)
}

// mergeAddsNothing reports whether merging peer into base would give base's own
// tree. That finds a squash- or rebase-merged branch whose claimed file also
// changed elsewhere on base, which sameBlob cannot. A conflict, an unrelated
// history or a git without `merge-tree --write-tree` answers false.
func mergeAddsNothing(ctx context.Context, runner gitrev.SessionRunner, baseSHA, peerSHA string) bool {
	if !gitrev.IsRefToken(baseSHA) || !gitrev.IsRefToken(peerSHA) {
		return false
	}
	baseTree, err := runner.Output(ctx, runner.Session.Root(), "git", "rev-parse", "--verify", "--quiet", baseSHA+"^{tree}")
	if err != nil {
		return false
	}
	merged, err := runner.Output(ctx, runner.Session.Root(), "git", "merge-tree", "--write-tree", "--no-messages", baseSHA, peerSHA)
	if err != nil {
		return false
	}
	tree := strings.TrimSpace(string(baseTree))
	return tree != "" && tree == strings.TrimSpace(string(merged))
}

func isNoNoteError(err error) bool {
	if err == nil {
		return false
	}
	var exitErr *exec.ExitError
	if errors.As(err, &exitErr) && exitErr.ExitCode() == 1 {
		lower := strings.ToLower(err.Error())
		if strings.Contains(lower, "no note found") {
			return true
		}
	}
	return false
}
