package policy

import (
	"crypto/ed25519"
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"
)

// ApprovalTicketVersion is the current shared approval ticket schema version.
const ApprovalTicketVersion = 1

// DefaultMaxTicketTTL caps ticket lifetime unless overridden on a TicketVerifier.
const DefaultMaxTicketTTL = time.Hour

// DefaultClockSkew allows minor clock skew on issued_at checks.
const DefaultClockSkew = 30 * time.Second

// BulkPlanItem is one pinned PR mutation inside an approval ticket or BulkPlan.
type BulkPlanItem struct {
	Number       uint64 `json:"number"`
	Action       string `json:"action"` // "create" | "review" | "api_mutation" | "merge" | "close"
	HeadOID      string `json:"head_oid"`
	Method       string `json:"method,omitempty"` // "merge" | "squash" | "rebase" (for merge)
	DeleteBranch bool   `json:"delete_branch,omitempty"`
	Comment      string `json:"comment,omitempty"`
}

// ApprovalTicket is the shared v1 signed, single-use human approval ticket
// authorizing remote PR mutations bound to an exact plan SHA-256 digest.
type ApprovalTicket struct {
	Version    int            `json:"version"`
	TicketID   string         `json:"ticket_id"`
	Nonce      string         `json:"nonce"`
	Repo       string         `json:"repo"`
	PlanDigest string         `json:"plan_digest"`
	Items      []BulkPlanItem `json:"items"`
	IssuedAt   string         `json:"issued_at"`
	ExpiresAt  string         `json:"expires_at"`
	IssuedBy   string         `json:"issued_by"`
	KeyID      string         `json:"key_id"`
	Signature  string         `json:"signature"`
}

// KeyIDForPublicKey returns the canonical 16-hex-char fingerprint of an Ed25519 public key.
func KeyIDForPublicKey(pub ed25519.PublicKey) string {
	sum := sha256.Sum256(pub)
	return hex.EncodeToString(sum[:8])
}

// ComputePlanDigest computes the canonical SHA-256 hex digest over a repository
// slug and ordered list of BulkPlanItem mutations. Both Go and Rust compute
// the identical byte sequence.
func ComputePlanDigest(repo string, items []BulkPlanItem) (string, error) {
	repo = strings.TrimSpace(repo)
	if repo == "" {
		return "", errors.New("approval plan requires a non-empty repo slug")
	}
	if len(items) == 0 {
		return "", errors.New("approval plan requires at least one item")
	}
	var b strings.Builder
	b.WriteString("v1\n")
	b.WriteString("repo=")
	b.WriteString(repo)
	b.WriteByte('\n')
	for i, item := range items {
		action := strings.ToLower(strings.TrimSpace(item.Action))
		switch action {
		case "create", "review", "api_mutation", "merge", "close":
		default:
			return "", fmt.Errorf("approval plan item %d has unsupported action %q", i, item.Action)
		}
		if action == "create" {
			if item.Number != 0 {
				return "", fmt.Errorf("approval plan item %d (create) must have PR number 0, got %d", i, item.Number)
			}
		} else if item.Number == 0 {
			return "", fmt.Errorf("approval plan item %d has invalid PR number 0", i)
		}
		headOID := strings.ToLower(strings.TrimSpace(item.HeadOID))
		if action == "merge" || action == "close" {
			if !isHexOID(headOID) {
				return "", fmt.Errorf("approval plan item %d (#%d) has invalid head_oid %q", i, item.Number, item.HeadOID)
			}
		} else if headOID != "" && !isHexOID(headOID) {
			return "", fmt.Errorf("approval plan item %d (#%d) has invalid head_oid %q", i, item.Number, item.HeadOID)
		}
		method := strings.ToLower(strings.TrimSpace(item.Method))
		if action == "merge" {
			if method == "" {
				method = "merge"
			}
			if method != "merge" && method != "squash" && method != "rebase" {
				return "", fmt.Errorf("approval plan item %d (#%d) has invalid merge method %q", i, item.Number, item.Method)
			}
		} else {
			method = ""
		}
		delStr := "false"
		if item.DeleteBranch {
			delStr = "true"
		}
		fmt.Fprintf(&b, "item=%d:%s:%s:%s:%s\n", item.Number, action, headOID, method, delStr)
	}
	sum := sha256.Sum256([]byte(b.String()))
	return hex.EncodeToString(sum[:]), nil
}

// CanonicalSigningMessage returns the exact byte sequence signed by Ed25519.
func (t *ApprovalTicket) CanonicalSigningMessage() []byte {
	var b strings.Builder
	b.WriteString("waylode-approval-ticket-v1\n")
	fmt.Fprintf(&b, "version=%d\n", t.Version)
	b.WriteString("ticket_id=" + t.TicketID + "\n")
	b.WriteString("nonce=" + t.Nonce + "\n")
	b.WriteString("repo=" + t.Repo + "\n")
	b.WriteString("plan_digest=" + t.PlanDigest + "\n")
	b.WriteString("issued_at=" + t.IssuedAt + "\n")
	b.WriteString("expires_at=" + t.ExpiresAt + "\n")
	b.WriteString("issued_by=" + t.IssuedBy + "\n")
	b.WriteString("key_id=" + t.KeyID + "\n")
	return []byte(b.String())
}

// SignApprovalTicket constructs and signs a v1 ApprovalTicket using priv.
func SignApprovalTicket(
	priv ed25519.PrivateKey,
	repo string,
	items []BulkPlanItem,
	issuedBy string,
	now time.Time,
	ttl time.Duration,
) (*ApprovalTicket, error) {
	if len(priv) != ed25519.PrivateKeySize {
		return nil, errors.New("invalid Ed25519 private key")
	}
	if ttl <= 0 {
		return nil, errors.New("ticket TTL must be positive")
	}
	if strings.TrimSpace(issuedBy) == "" {
		return nil, errors.New("issued_by is required")
	}
	digest, err := ComputePlanDigest(repo, items)
	if err != nil {
		return nil, err
	}
	var nonceBytes [16]byte
	if _, err := rand.Read(nonceBytes[:]); err != nil {
		return nil, fmt.Errorf("generate ticket nonce: %w", err)
	}
	var idBytes [8]byte
	if _, err := rand.Read(idBytes[:]); err != nil {
		return nil, fmt.Errorf("generate ticket id: %w", err)
	}
	pub := priv.Public().(ed25519.PublicKey)
	nowUTC := now.UTC().Truncate(time.Second)
	t := &ApprovalTicket{
		Version:    ApprovalTicketVersion,
		TicketID:   "tkt_" + hex.EncodeToString(idBytes[:]),
		Nonce:      hex.EncodeToString(nonceBytes[:]),
		Repo:       strings.TrimSpace(repo),
		PlanDigest: digest,
		Items:      append([]BulkPlanItem(nil), items...),
		IssuedAt:   nowUTC.Format(time.RFC3339),
		ExpiresAt:  nowUTC.Add(ttl).Format(time.RFC3339),
		IssuedBy:   strings.TrimSpace(issuedBy),
		KeyID:      KeyIDForPublicKey(pub),
	}
	sig := ed25519.Sign(priv, t.CanonicalSigningMessage())
	t.Signature = base64.StdEncoding.EncodeToString(sig)
	return t, nil
}

// NonceLedger is a local, persistent, single-use nonce replay ledger.
// When Path is empty, nonces are tracked in-memory for the process lifetime.
type NonceLedger struct {
	mu   sync.Mutex
	path string
	used map[string]nonceRecord
}

type nonceRecord struct {
	TicketID   string `json:"ticket_id"`
	PlanDigest string `json:"plan_digest"`
	ConsumedAt string `json:"consumed_at"`
}

// NewNonceLedger creates a NonceLedger backed by path (or in-memory if path == "").
func NewNonceLedger(path string) (*NonceLedger, error) {
	l := &NonceLedger{
		path: path,
		used: make(map[string]nonceRecord),
	}
	if path != "" {
		if err := l.loadLocked(); err != nil {
			return nil, err
		}
	}
	return l, nil
}

func (l *NonceLedger) loadLocked() error {
	if l.path == "" {
		return nil
	}
	raw, err := os.ReadFile(l.path)
	if errors.Is(err, os.ErrNotExist) {
		return nil
	}
	if err != nil {
		return fmt.Errorf("read nonce ledger: %w", err)
	}
	if strings.TrimSpace(string(raw)) == "" {
		return nil
	}
	var records map[string]nonceRecord
	if err := json.Unmarshal(raw, &records); err != nil {
		return fmt.Errorf("parse nonce ledger: %w", err)
	}
	if records != nil {
		l.used = records
	}
	return nil
}

func (l *NonceLedger) saveLocked() error {
	if l.path == "" {
		return nil
	}
	dir := filepath.Dir(l.path)
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return fmt.Errorf("create nonce ledger dir: %w", err)
	}
	data, err := json.MarshalIndent(l.used, "", "  ")
	if err != nil {
		return fmt.Errorf("encode nonce ledger: %w", err)
	}
	tmp := fmt.Sprintf("%s.tmp-%d", l.path, time.Now().UnixNano())
	if err := os.WriteFile(tmp, data, 0o600); err != nil {
		return fmt.Errorf("write temp nonce ledger: %w", err)
	}
	if err := os.Rename(tmp, l.path); err != nil {
		_ = os.Remove(tmp)
		return fmt.Errorf("commit nonce ledger: %w", err)
	}
	return nil
}

// Consume atomically checks that nonce has never been used and records it.
func (l *NonceLedger) Consume(nonce, ticketID, planDigest string, now time.Time) error {
	l.mu.Lock()
	defer l.mu.Unlock()
	if l.path != "" {
		if err := l.loadLocked(); err != nil {
			return err
		}
	}
	if prev, exists := l.used[nonce]; exists {
		return fmt.Errorf("approval ticket nonce %q was already consumed by ticket %s at %s (replay rejected)", nonce, prev.TicketID, prev.ConsumedAt)
	}
	l.used[nonce] = nonceRecord{
		TicketID:   ticketID,
		PlanDigest: planDigest,
		ConsumedAt: now.UTC().Format(time.RFC3339),
	}
	return l.saveLocked()
}

// TicketVerifier cryptographically verifies signed v1 approval tickets against
// locally trusted Ed25519 public keys and enforces single-use via NonceLedger.
type TicketVerifier struct {
	keys   map[string]ed25519.PublicKey
	ledger *NonceLedger
	maxTTL time.Duration
	nowFn  func() time.Time
}

// NewTicketVerifier creates a verifier with trusted local public keys and a nonce ledger.
func NewTicketVerifier(trustedKeys []ed25519.PublicKey, ledger *NonceLedger) *TicketVerifier {
	keys := make(map[string]ed25519.PublicKey, len(trustedKeys))
	for _, pub := range trustedKeys {
		if len(pub) == ed25519.PublicKeySize {
			keys[KeyIDForPublicKey(pub)] = pub
		}
	}
	if ledger == nil {
		ledger = &NonceLedger{used: make(map[string]nonceRecord)}
	}
	return &TicketVerifier{
		keys:   keys,
		ledger: ledger,
		maxTTL: DefaultMaxTicketTTL,
		nowFn:  time.Now,
	}
}

// WithClock overrides the clock used for expiry checks (for deterministic tests).
func (v *TicketVerifier) WithClock(fn func() time.Time) *TicketVerifier {
	if fn != nil {
		v.nowFn = fn
	}
	return v
}

// VerifyTicket validates signature, expiry, and plan digest without consuming the nonce.
func (v *TicketVerifier) VerifyTicket(ticket *ApprovalTicket) error {
	if v == nil || len(v.keys) == 0 {
		return errors.New("no trusted approval ticket verification keys configured")
	}
	if ticket == nil {
		return errors.New("approval ticket is required")
	}
	if ticket.Version != ApprovalTicketVersion {
		return fmt.Errorf("unsupported approval ticket version %d", ticket.Version)
	}
	if strings.TrimSpace(ticket.TicketID) == "" {
		return errors.New("approval ticket missing ticket_id")
	}
	if len(strings.TrimSpace(ticket.Nonce)) < 16 {
		return errors.New("approval ticket nonce is too short")
	}
	if strings.TrimSpace(ticket.IssuedBy) == "" {
		return errors.New("approval ticket missing issued_by")
	}
	issuedAt, err := time.Parse(time.RFC3339, ticket.IssuedAt)
	if err != nil {
		return fmt.Errorf("invalid issued_at timestamp: %w", err)
	}
	expiresAt, err := time.Parse(time.RFC3339, ticket.ExpiresAt)
	if err != nil {
		return fmt.Errorf("invalid expires_at timestamp: %w", err)
	}
	if !expiresAt.After(issuedAt) {
		return errors.New("approval ticket expires_at must be after issued_at")
	}
	if v.maxTTL > 0 && expiresAt.Sub(issuedAt) > v.maxTTL {
		return fmt.Errorf("approval ticket TTL %s exceeds maximum allowed %s", expiresAt.Sub(issuedAt), v.maxTTL)
	}
	now := v.nowFn().UTC()
	if !now.Before(expiresAt) {
		return fmt.Errorf("approval ticket %s expired at %s", ticket.TicketID, ticket.ExpiresAt)
	}
	if now.Add(DefaultClockSkew).Before(issuedAt) {
		return fmt.Errorf("approval ticket %s is not valid yet (issued_at %s)", ticket.TicketID, ticket.IssuedAt)
	}

	computedDigest, err := ComputePlanDigest(ticket.Repo, ticket.Items)
	if err != nil {
		return fmt.Errorf("invalid ticket plan: %w", err)
	}
	if !strings.EqualFold(computedDigest, ticket.PlanDigest) {
		return fmt.Errorf("approval ticket plan_digest mismatch (got %s, computed %s)", ticket.PlanDigest, computedDigest)
	}

	pub, ok := v.keys[ticket.KeyID]
	if !ok {
		return fmt.Errorf("approval ticket key_id %q is not in local trusted keys", ticket.KeyID)
	}
	sig, err := base64.StdEncoding.DecodeString(ticket.Signature)
	if err != nil || len(sig) != ed25519.SignatureSize {
		return errors.New("approval ticket signature is malformed")
	}
	if !ed25519.Verify(pub, ticket.CanonicalSigningMessage(), sig) {
		return errors.New("approval ticket Ed25519 signature verification failed")
	}
	return nil
}

// ParseApprovalTicketCommand parses a single-clause GitHub PR write command
// eligible for signed human approval tickets. It recognizes all commands from
// ParseRemotePrMutation (`gh pr merge`, `gh pr close`, mutating `gh api /pulls/...`)
// as well as `gh pr create` and `gh pr review`. Multi-segment compound commands
// are rejected so a single ticket can never authorize chained commands.
func ParseApprovalTicketCommand(command string) (RemotePrMutation, bool) {
	segments := commandSegments(command)
	if len(segments) != 1 {
		return RemotePrMutation{}, false
	}
	if mut, ok := ParseRemotePrMutation(command); ok {
		return mut, true
	}
	words := shellWords(segments[0])
	if mut, ok := parseGhPrCreateOrReview(words); ok {
		return mut, true
	}
	if strings.Contains(command, `\`) {
		normSegments := commandSegments(strings.ReplaceAll(command, `\`, "/"))
		if len(normSegments) == 1 {
			if mut, ok := parseGhPrCreateOrReview(shellWords(normSegments[0])); ok {
				return mut, true
			}
		}
	}
	return RemotePrMutation{}, false
}

func parseGhPrCreateOrReview(words []shellWord) (RemotePrMutation, bool) {
	idx := 0
	for idx < len(words) {
		w := words[idx]
		if !w.quotedHead {
			if targetNext, isRedirect := redirectionPrefix(w.text); isRedirect {
				idx++
				if targetNext && idx < len(words) {
					idx++
				}
				continue
			}
		}
		if isAssignmentWord(w.text) {
			idx++
			continue
		}
		break
	}
	if idx >= len(words) || words[idx].expands || words[idx].ansiC || !isGhBinary(words[idx].text) {
		return RemotePrMutation{}, false
	}
	args := words[idx+1:]
	for _, subIdx := range ghCommandWordCandidates(args) {
		sub := args[subIdx]
		if sub.expands || sub.ansiC {
			return RemotePrMutation{}, false
		}
		if strings.ToLower(sub.text) != "pr" {
			continue
		}
		prArgs := args[subIdx+1:]
		for _, verbIdx := range ghCommandWordCandidates(prArgs) {
			verbWord := prArgs[verbIdx]
			if verbWord.expands || verbWord.ansiC {
				return RemotePrMutation{}, false
			}
			verb := strings.ToLower(verbWord.text)
			switch verb {
			case "create":
				return RemotePrMutation{
					Action: "create",
					Reason: "Pull-request creation (`gh pr create`) requires a valid, single-use signed approval ticket.",
				}, true
			case "review":
				num, headOID := extractGhPrNumberAndHead("review", prArgs[verbIdx+1:])
				return RemotePrMutation{
					Action:  "review",
					Number:  num,
					HeadOID: headOID,
					Reason:  "Pull-request review (`gh pr review`) requires a valid, single-use signed approval ticket.",
				}, true
			}
		}
	}
	return RemotePrMutation{}, false
}

// extractGhCommandRepo extracts an explicit `owner/repo` slug from `-R`/`--repo`
// flags or a `gh api repos/{owner}/{repo}/pulls/...` endpoint, returning "" when
// the command does not explicitly name a repository.
func extractGhCommandRepo(command string) string {
	segments := commandSegments(command)
	if len(segments) != 1 {
		return ""
	}
	words := shellWords(segments[0])
	for i := 0; i < len(words); i++ {
		tok := words[i].text
		switch {
		case tok == "-R" || tok == "--repo":
			if i+1 < len(words) {
				return normalizeRepoSlug(words[i+1].text)
			}
		case strings.HasPrefix(tok, "--repo="):
			return normalizeRepoSlug(strings.TrimPrefix(tok, "--repo="))
		case strings.HasPrefix(tok, "-R") && len(tok) > 2:
			return normalizeRepoSlug(strings.TrimPrefix(tok, "-R"))
		}
	}
	// Check `gh api repos/{owner}/{repo}/pulls/...` endpoints.
	for _, w := range words {
		ep := normalizeGhApiEndpointPath(w.text)
		parts := strings.Split(ep, "/")
		for i := 0; i+2 < len(parts); i++ {
			if strings.EqualFold(parts[i], "repos") && parts[i+1] != "" && parts[i+2] != "" &&
				!strings.HasPrefix(parts[i+1], "{") && !strings.HasPrefix(parts[i+2], "{") {
				return parts[i+1] + "/" + parts[i+2]
			}
		}
	}
	return ""
}

func normalizeRepoSlug(raw string) string {
	s := strings.TrimSpace(raw)
	s = strings.TrimPrefix(s, "https://")
	s = strings.TrimPrefix(s, "http://")
	s = strings.Trim(s, "/")
	parts := strings.Split(s, "/")
	if len(parts) >= 2 {
		// Handle optional host prefix (e.g. github.com/owner/repo -> owner/repo).
		if len(parts) >= 3 && strings.Contains(parts[0], ".") {
			return parts[1] + "/" + parts[2]
		}
		return parts[0] + "/" + parts[1]
	}
	return s
}

// VerifyAndConsumeForCommand verifies the ticket, confirms the remote PR
// mutation command matches an item pinned in the signed plan (including repo,
// PR number, action, and head_oid), and atomically consumes the single-use nonce.
func (v *TicketVerifier) VerifyAndConsumeForCommand(ticket *ApprovalTicket, command string, headOIDHint string) error {
	if err := v.VerifyTicket(ticket); err != nil {
		return err
	}
	mut, ok := ParseApprovalTicketCommand(command)
	if !ok {
		return errors.New("command is not a recognized remote PR mutation")
	}
	if cmdRepo := extractGhCommandRepo(command); cmdRepo != "" && !strings.EqualFold(cmdRepo, strings.TrimSpace(ticket.Repo)) {
		return fmt.Errorf(
			"repository mismatch: command targets %s, signed approval ticket authorizes %s",
			cmdRepo, ticket.Repo,
		)
	}
	if mut.Action != "create" && mut.Number == 0 {
		return errors.New("remote PR mutation command does not name a concrete PR number")
	}
	effectiveHead := strings.ToLower(strings.TrimSpace(mut.HeadOID))
	if effectiveHead == "" {
		effectiveHead = strings.ToLower(strings.TrimSpace(headOIDHint))
	}
	if mut.Action == "merge" && effectiveHead == "" {
		return errors.New("gh pr merge requires --match-head-commit matching the signed approval plan")
	}

	matched := false
	matchedIdx := 0
	var matchedItem BulkPlanItem
	var matchedAction string
	for idx, item := range ticket.Items {
		if item.Number != mut.Number {
			continue
		}
		itemAction := strings.ToLower(strings.TrimSpace(item.Action))
		if mut.Action != "api_mutation" && itemAction != mut.Action {
			continue
		}
		if item.HeadOID != "" && effectiveHead != "" && !strings.EqualFold(item.HeadOID, effectiveHead) {
			return fmt.Errorf(
				"PR #%d head_oid mismatch: command targets %s, signed approval ticket pins %s",
				mut.Number, effectiveHead, item.HeadOID,
			)
		}
		matched = true
		matchedIdx = idx
		matchedItem = item
		matchedAction = itemAction
		break
	}
	if !matched {
		return fmt.Errorf(
			"PR #%d (%s) is not authorized by signed approval ticket %s",
			mut.Number, mut.Action, ticket.TicketID,
		)
	}

	consumeKey := ticket.Nonce
	if len(ticket.Items) > 1 {
		consumeKey = fmt.Sprintf("%s:%d:%s:%d", ticket.Nonce, matchedIdx, matchedAction, matchedItem.Number)
	}
	return v.ledger.Consume(consumeKey, ticket.TicketID, ticket.PlanDigest, v.nowFn())
}
