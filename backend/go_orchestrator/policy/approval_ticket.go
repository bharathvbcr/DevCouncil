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
	Action       string `json:"action"` // "merge" | "close"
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
		if item.Number == 0 {
			return "", fmt.Errorf("approval plan item %d has invalid PR number 0", i)
		}
		action := strings.ToLower(strings.TrimSpace(item.Action))
		if action != "merge" && action != "close" {
			return "", fmt.Errorf("approval plan item %d has unsupported action %q", i, item.Action)
		}
		headOID := strings.ToLower(strings.TrimSpace(item.HeadOID))
		if !isHexOID(headOID) {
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

// VerifyAndConsumeForCommand verifies the ticket, confirms the remote PR
// mutation command matches an item pinned in the signed plan (including
// repository, PR number, action, merge method, branch deletion and head_oid),
// and atomically consumes the single-use nonce. The command must be exactly
// one simple gh invocation (see requireSimpleGhInvocation); anything else is
// rejected before the nonce is touched.
//
// checkoutRepo is the repository ([HOST/]OWNER/REPO) gh resolves for a
// command that names none itself: the checkout's resolved repository. The
// command's repository (-R/--repo, a PR URL, or a gh api repos/{o}/{r} path)
// takes precedence; when neither is known the command is rejected.
func (v *TicketVerifier) VerifyAndConsumeForCommand(ticket *ApprovalTicket, command string, headOIDHint string, checkoutRepo string) error {
	if err := v.VerifyTicket(ticket); err != nil {
		return err
	}
	if err := requireSimpleGhInvocation(command); err != nil {
		return err
	}
	mut, ok := ParseRemotePrMutation(command)
	if !ok {
		return errors.New("command is not a recognized remote PR mutation")
	}
	if mut.Action != "merge" && mut.Action != "close" {
		return fmt.Errorf("remote PR mutation (%s) does not resolve to an exact signed plan action", mut.Action)
	}
	if mut.unresolved != "" {
		return fmt.Errorf("remote PR mutation options cannot be resolved exactly: %s", mut.unresolved)
	}
	if mut.Number == 0 {
		return errors.New("remote PR mutation command does not name a concrete PR number")
	}
	wantRepo, ok := normalizeRepoRef(ticket.Repo)
	if !ok {
		return fmt.Errorf("approval ticket repo %q is not a repository reference", ticket.Repo)
	}
	effectiveRepo := mut.Repo
	if effectiveRepo == "" {
		if effectiveRepo, ok = normalizeRepoRef(checkoutRepo); !ok {
			return errors.New("remote PR mutation command names no repository and the checkout repository is unknown")
		}
	}
	if effectiveRepo != wantRepo {
		return fmt.Errorf("remote PR mutation targets repository %s, signed approval ticket is for %s", effectiveRepo, wantRepo)
	}
	if mut.Action == "merge" && mut.Method == "" {
		return errors.New("gh pr merge requires an explicit --merge, --squash or --rebase matching the signed approval plan")
	}
	effectiveHead := strings.ToLower(strings.TrimSpace(mut.HeadOID))
	if effectiveHead == "" {
		effectiveHead = strings.ToLower(strings.TrimSpace(headOIDHint))
	}
	if mut.Action == "merge" && effectiveHead == "" {
		return errors.New("gh pr merge requires --match-head-commit matching the signed approval plan")
	}

	matched := false
	for _, item := range ticket.Items {
		if item.Number != mut.Number {
			continue
		}
		itemAction := strings.ToLower(strings.TrimSpace(item.Action))
		if itemAction != mut.Action {
			continue
		}
		if mut.Action == "merge" {
			itemMethod := strings.ToLower(strings.TrimSpace(item.Method))
			if itemMethod == "" {
				itemMethod = "merge"
			}
			if itemMethod != mut.Method {
				continue
			}
		}
		if item.DeleteBranch != mut.DeleteBranch {
			continue
		}
		if effectiveHead != "" && !strings.EqualFold(item.HeadOID, effectiveHead) {
			return fmt.Errorf(
				"PR #%d head_oid mismatch: command targets %s, signed approval ticket pins %s",
				mut.Number, effectiveHead, item.HeadOID,
			)
		}
		matched = true
		break
	}
	if !matched {
		return fmt.Errorf(
			"PR #%d (%s) is not authorized by signed approval ticket %s",
			mut.Number, mut.Action, ticket.TicketID,
		)
	}

	return v.ledger.Consume(ticket.Nonce, ticket.TicketID, ticket.PlanDigest, v.nowFn())
}

// requireSimpleGhInvocation rejects a command that is not exactly one simple
// gh invocation: one command with gh as its first word, no assignment words,
// env or wrapper prefix, cd/pushd, grouping, redirection, comment or shell
// expansion. Anything else around the gh call can change which repository,
// host or pull request it acts on (`GH_REPO=…`, `cd elsewhere &&`, `gh repo
// set-default …;`) or run a second mutation the ticket never covered, and the
// verifier reads only the gh words.
func requireSimpleGhInvocation(command string) error {
	segments := commandSegments(command)
	if len(segments) != 1 {
		return errors.New("remote PR mutation command must be a single gh invocation, not a command list or pipeline")
	}
	runes := []rune(segments[0])
	quote := rune(0)
	for i := 0; i < len(runes); {
		if next, nq, handled := shellQuoteStep(runes, i, quote); handled {
			quote, i = nq, next
			continue
		}
		switch r := runes[i]; {
		case r == '$' || r == '`':
			return errors.New("remote PR mutation command must not contain a shell expansion or command substitution")
		case quote == 0 && strings.ContainsRune("*?[", r):
			return errors.New("remote PR mutation command must not contain a shell glob")
		case quote == 0 && strings.ContainsRune("()<>", r):
			return errors.New("remote PR mutation command must be a single simple gh invocation without grouping or redirection")
		}
		i++
	}
	words := shellWords(segments[0])
	if len(words) == 0 || words[0].text == "" || strings.ContainsAny(words[0].text[:1], "({") || !isGhBinary(words[0].text) {
		return errors.New("remote PR mutation command must start with gh itself, with no environment assignment, wrapper or directory change before it")
	}
	for _, w := range words {
		// The scan above refused every other expansion, so a word still
		// marked as expanding holds unquoted braces: literal for gh's
		// {owner}/{repo} placeholders, brace expansion with ',' or '..'.
		if w.ansiC || (w.expands && (strings.Contains(w.text, ",") || strings.Contains(w.text, ".."))) {
			return fmt.Errorf("remote PR mutation command word %q is expanded by the shell", w.text)
		}
		if !w.quotedHead && strings.HasPrefix(w.text, "#") {
			return errors.New("remote PR mutation command must not contain a shell comment")
		}
	}
	return nil
}
