// Package redact provides a bounded JSON-on-stdio Go client for the Rust
// `dcredact` binary (rust/dc-redact-cli) and a fail-closed pure-Go fallback
// scrubber for defense-in-depth egress scrubbing of PR Gate outputs.
//
// Security invariants:
//   - Binary discovery uses proc.LookPathOutside / proc.ResolveComponent and
//     refuses any binary inside the repository under analysis.
//   - Subprocess execution is bounded via proc.ConfigureGroup, proc.CappedBuffer,
//     and proc.RunBounded.
//   - Fail closed: on any subprocess failure, crash, timeout, oversize reply,
//     schema mismatch, `ok: false`, or `redaction_ran: false`, Redact returns an
//     error and NEVER returns unscrubbed input text.
//   - Error messages never echo stdin or full stdout so secrets cannot leak into
//     logs or error strings.
package redact

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"slices"
	"strconv"
	"strings"
	"time"
	"unicode/utf8"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

const (
	// BinaryEnv is the optional environment variable overriding dcredact discovery.
	BinaryEnv = "DCREDACT_BIN"

	// ComponentID matches rust/dc-redact-cli/src/bin/dcredact.rs COMPONENT_ID.
	ComponentID = "dcredact"

	// Identity matches rust/dc-redact-cli/src/lib.rs IDENTITY.
	Identity = "dc-redact"

	// SchemaVersion matches rust/dc-redact-cli/src/lib.rs SCHEMA_VERSION.
	SchemaVersion = 1

	// MaxTextBytes matches rust/dc-redact-cli/src/lib.rs MAX_TEXT_BYTES (1 MiB).
	MaxTextBytes = 1024 * 1024

	defaultTimeout  = 15 * time.Second
	maxOutput       = 8 << 20 // 8 MiB
	maxStderr       = 64 << 10
	waitDelay       = 2 * time.Second
	stderrEchoLimit = 256

	// maxScrubPasses bounds how often Scrub starts dcredact for one text.
	maxScrubPasses = 5

	// maxBatchBytes leaves a batch room to grow: a marker can be longer than the
	// secret it replaces, and the result goes to dcredact again.
	maxBatchBytes = MaxTextBytes / 2

	// cutSearchBytes is how far back a cut looks for a line break or a gap, and
	// seamBytes how much on each side of a cut is redacted again as one text.
	cutSearchBytes = 64 << 10
	seamBytes      = 4 << 10
)

// ErrNoBinary is returned when a dcredact binary is required but not configured.
var ErrNoBinary = errors.New("no dcredact binary configured")

// Client invokes the `dcredact` binary over JSON-on-stdio.
type Client struct {
	// Binary is the absolute path to the `dcredact` executable.
	Binary string
	// Timeout bounds a single invocation. Zero uses defaultTimeout.
	Timeout time.Duration

	maxOutput int
	maxStderr int
}

// New builds a dcredact client with bounded defaults.
func New(binary string) *Client {
	return &Client{
		Binary:    binary,
		maxOutput: maxOutput,
		maxStderr: maxStderr,
	}
}

// LookPath resolves `dcredact` on PATH strictly outside the repository containing root.
func LookPath(root string) (string, error) {
	return proc.LookPathOutside(ComponentID, root)
}

// ResolveOutside resolves `dcredact` strictly outside root.
//
// When explicitPath is non-empty, it is resolved and refused if missing, a
// directory, or located inside root (following symlinks). When explicitPath is
// empty, DCREDACT_BIN is checked first (still refused if inside root), then
// PATH via proc.LookPathOutside and ~/.local/bin via proc.ResolveComponent.
func ResolveOutside(root, explicitPath string) (*Client, error) {
	override := proc.EnvOverride(BinaryEnv)
	if explicitPath != "" {
		override = proc.Override{Path: explicitPath, Source: "--dcredact"}
	}
	bin, err := proc.ResolveComponent(ComponentID, root, override)
	if err != nil {
		return nil, err
	}
	if err := ensureOutsideRepo(root, bin); err != nil {
		return nil, err
	}
	return New(bin), nil
}

func ensureOutsideRepo(root, bin string) error {
	if root == "" {
		return nil
	}
	resolvedRoot, err := filepath.EvalSymlinks(root)
	if err != nil {
		resolvedRoot = filepath.Clean(root)
	}
	resolvedRoot, err = filepath.Abs(resolvedRoot)
	if err != nil {
		return err
	}
	resolvedBin, err := filepath.EvalSymlinks(bin)
	if err != nil {
		resolvedBin = filepath.Clean(bin)
	}
	resolvedBin, err = filepath.Abs(resolvedBin)
	if err != nil {
		return err
	}
	rel, err := filepath.Rel(resolvedRoot, resolvedBin)
	if err != nil {
		return nil
	}
	if rel == "." || (rel != ".." && !strings.HasPrefix(rel, ".."+string(os.PathSeparator))) {
		return fmt.Errorf("refusing %s binary %q inside repository under analysis: %w", ComponentID, bin, proc.ErrRepositoryLocal)
	}
	return nil
}

// HealthReply is the wire payload of `dcredact health`.
type HealthReply struct {
	OK            bool   `json:"ok"`
	Error         string `json:"error,omitempty"`
	ID            string `json:"id"`
	Component     string `json:"component"`
	Version       string `json:"version"`
	SchemaVersion *int   `json:"schema_version"`
	Limits        struct {
		MaxRequestBytes uint64 `json:"max_request_bytes"`
		MaxTextBytes    int    `json:"max_text_bytes"`
	} `json:"limits"`
}

// Result is the validated wire payload of `dcredact redact`.
type Result struct {
	OK            bool     `json:"ok"`
	Error         string   `json:"error,omitempty"`
	ID            string   `json:"id"`
	Component     string   `json:"component"`
	SchemaVersion *int     `json:"schema_version"`
	RedactionRan  bool     `json:"redaction_ran"`
	Text          string   `json:"text"`
	RedactedLines int      `json:"redacted_lines"`
	RedactedSpans int      `json:"redacted_spans"`
	Kinds         []string `json:"kinds"`
	InputBytes    int      `json:"input_bytes"`
	OutputBytes   int      `json:"output_bytes"`
}

type redactRequest struct {
	Text string `json:"text"`
}

// Health probes the configured `dcredact` binary and validates its identity and schema version.
func (c *Client) Health(ctx context.Context) (*HealthReply, error) {
	if c == nil || c.Binary == "" {
		return nil, ErrNoBinary
	}
	var reply HealthReply
	if err := c.run(ctx, []string{"health"}, nil, &reply); err != nil {
		return nil, err
	}
	if reply.ID != ComponentID || reply.Component != Identity {
		return nil, fmt.Errorf("dcredact health identity mismatch: id=%q component=%q (want %q / %q)",
			reply.ID, reply.Component, ComponentID, Identity)
	}
	if reply.SchemaVersion == nil || *reply.SchemaVersion != SchemaVersion {
		return nil, fmt.Errorf("dcredact health schema_version mismatch (want %d)", SchemaVersion)
	}
	return &reply, nil
}

// Redact invokes `dcredact redact` over JSON-on-stdio and validates that
// redaction actually ran (`ok: true`, `redaction_ran: true`, matching identity
// and schema version). Never returns the input text on error.
func (c *Client) Redact(ctx context.Context, text string) (*Result, error) {
	if c == nil || c.Binary == "" {
		return nil, ErrNoBinary
	}
	if len(text) > MaxTextBytes {
		return nil, fmt.Errorf("dcredact: input text (%d bytes) exceeds %d-byte limit", len(text), MaxTextBytes)
	}
	payload, err := json.Marshal(redactRequest{Text: text})
	if err != nil {
		return nil, fmt.Errorf("dcredact: marshal request: %w", err)
	}

	var reply Result
	if err := c.run(ctx, []string{"redact"}, payload, &reply); err != nil {
		return nil, err
	}
	if !reply.RedactionRan {
		return nil, errors.New("dcredact: reply did not confirm redaction_ran=true")
	}
	if reply.ID != ComponentID || reply.Component != Identity {
		return nil, fmt.Errorf("dcredact: reply identity mismatch: id=%q component=%q", reply.ID, reply.Component)
	}
	if reply.SchemaVersion == nil || *reply.SchemaVersion != SchemaVersion {
		return nil, fmt.Errorf("dcredact: reply schema_version mismatch (want %d)", SchemaVersion)
	}
	if reply.InputBytes != len(text) {
		return nil, fmt.Errorf("dcredact: input_bytes=%d disagrees with sent %d bytes", reply.InputBytes, len(text))
	}
	if reply.OutputBytes != len(reply.Text) {
		return nil, fmt.Errorf("dcredact: output_bytes=%d disagrees with returned %d bytes", reply.OutputBytes, len(reply.Text))
	}
	return &reply, nil
}

func (c *Client) effectiveTimeout() time.Duration {
	if c != nil && c.Timeout > 0 {
		return c.Timeout
	}
	return defaultTimeout
}

func (c *Client) outputBound() int {
	if c == nil || c.maxOutput <= 0 {
		return maxOutput
	}
	return c.maxOutput
}

func (c *Client) stderrBound() int {
	if c == nil || c.maxStderr <= 0 {
		return maxStderr
	}
	return c.maxStderr
}

func (c *Client) run(ctx context.Context, args []string, stdin []byte, out any) error {
	timeout := c.effectiveTimeout()
	ctx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	// #nosec G204 -- c.Binary is a validated dcredact path outside the repo,
	// and args are fixed subcommand literals ("health" or "redact").
	cmd := exec.CommandContext(ctx, c.Binary, args...)
	proc.ConfigureGroup(cmd)
	if stdin != nil {
		cmd.Stdin = bytes.NewReader(stdin)
	} else if devNull, err := os.Open(os.DevNull); err == nil {
		defer devNull.Close()
		cmd.Stdin = devNull
	}
	stdout := &proc.CappedBuffer{Limit: c.outputBound()}
	stderr := &proc.CappedBuffer{Limit: c.stderrBound()}
	cmd.Stdout = stdout
	cmd.Stderr = stderr
	cmd.WaitDelay = waitDelay

	runErr, timedOut := proc.RunBounded(ctx, cmd.Run)
	if timedOut {
		return fmt.Errorf("dcredact timed out after %s", timeout)
	}
	if stdout.Overflowed() {
		return fmt.Errorf("dcredact produced more than %d bytes", c.outputBound())
	}

	raw := bytes.TrimSpace(stdout.Bytes())
	if len(raw) == 0 {
		if runErr != nil {
			return fmt.Errorf("dcredact failed: %w (stderr, %d bytes: %s)", runErr, stderr.Len(), boundedHead(stderr.Bytes(), stderrEchoLimit))
		}
		return errors.New("dcredact returned empty output")
	}
	if err := json.Unmarshal(raw, out); err != nil {
		if runErr != nil {
			return fmt.Errorf("dcredact failed: %w (stderr, %d bytes: %s)", runErr, stderr.Len(), boundedHead(stderr.Bytes(), stderrEchoLimit))
		}
		return fmt.Errorf("dcredact returned unparseable output: %w (%d bytes on stdout)", err, stdout.Len())
	}

	ok, reason := okOf(out)
	if !ok {
		if reason == "" {
			reason = "dcredact returned ok=false"
		}
		return errors.New(reason)
	}
	if runErr != nil {
		return fmt.Errorf("dcredact exited non-zero despite ok=true: %w", runErr)
	}
	return nil
}

func okOf(out any) (bool, string) {
	switch r := out.(type) {
	case *HealthReply:
		return r.OK, r.Error
	case *Result:
		return r.OK, r.Error
	default:
		return false, "unknown dcredact reply shape"
	}
}

func boundedHead(b []byte, limit int) string {
	b = bytes.TrimSpace(b)
	if len(b) <= limit {
		return string(b)
	}
	cut := limit
	for cut > 0 && !utf8.RuneStart(b[cut]) {
		cut--
	}
	return string(b[:cut]) + "…"
}

// Scrubber performs defense-in-depth egress scrubbing using `dcredact` when
// configured, plus the pure-Go fail-closed fallback scrubber.
type Scrubber struct {
	// Client is the optional `dcredact` subprocess client.
	Client *Client
	// RequireBinary forces Scrub to fail closed if Client is nil.
	RequireBinary bool
}

// Scrub redacts secret tokens from text fail-closed.
//
//   - If Client is configured, `dcredact` MUST succeed (`ok: true`,
//     `redaction_ran: true`); any crash, timeout, or error fails closed instead
//     of silently downgrading.
//   - Even after `dcredact` succeeds (or when no binary is configured and
//     RequireBinary is false), the pure-Go fallback scrubber runs and verifies
//     convergence so high-confidence secret patterns can never slip through.
//   - What the fallback takes out can uncover a secret that only `dcredact`
//     knows, so both run again until that changes nothing. A pass in which the
//     fallback changed nothing is the last one, because `dcredact` refuses to
//     return text in which it still finds a secret. Each can also rewrite the
//     other's marker, so a pass that gives back its input is the last one too.
//     Text that is still changing after maxScrubPasses fails closed. All the runs
//     of `dcredact` together get the time that one may take.
//   - text may be at most MaxTextBytes. If a pass makes it longer than that, the
//     next one gives it to `dcredact` in pieces.
func (s *Scrubber) Scrub(ctx context.Context, text string) (string, error) {
	if s == nil || s.Client == nil {
		if s != nil && s.RequireBinary {
			return "", fmt.Errorf("egress redaction failed: %w", ErrNoBinary)
		}
		return scrubFallbackPass(text)
	}
	current, left := text, s.Client.effectiveTimeout()
	for pass := range maxScrubPasses {
		redact := s.Client.redactText
		if pass > 0 {
			redact = s.Client.redactPieces
		}
		started := time.Now()
		runCtx, cancel := context.WithTimeout(ctx, left)
		redacted, err := redact(runCtx, current)
		cancel()
		if err != nil {
			return "", fmt.Errorf("egress redaction via dcredact failed: %w", err)
		}
		left -= time.Since(started)
		if pass > 0 && redacted == current {
			return current, nil // the fallback has already seen it
		}
		next, err := scrubFallbackPass(redacted)
		if err != nil {
			return "", err
		}
		if next == redacted || next == current {
			return next, nil
		}
		current = next
	}
	return "", fmt.Errorf("egress redaction failed: the text was still changing after %d passes", maxScrubPasses)
}

func (c *Client) redactText(ctx context.Context, text string) (string, error) {
	res, err := c.Redact(ctx, text)
	if err != nil {
		return "", err
	}
	return res.Text, nil
}

// redactPieces is redactText for a text of any length. Every piece but the last
// is at least half as long as the limit, so their number stays small. The text
// around each cut is redacted once more, for a secret that the cut went through.
func (c *Client) redactPieces(ctx context.Context, text string) (string, error) {
	var joined string
	var seams []int
	for {
		n := cutBefore(text, MaxTextBytes)
		redacted, err := c.redactText(ctx, text[:n])
		if err != nil {
			return "", err
		}
		joined += redacted
		if text = text[n:]; text == "" {
			break
		}
		seams = append(seams, len(joined))
	}
	// From the last one, so that the positions before it stay right.
	for _, seam := range slices.Backward(seams) {
		from := cutBefore(joined[:seam], max(seam-seamBytes, 0))
		to := seam + cutBefore(joined[seam:], seamBytes)
		redacted, err := c.redactText(ctx, joined[from:to])
		if err != nil {
			return "", err
		}
		joined = joined[:from] + redacted + joined[to:]
	}
	return joined, nil
}

// cutBefore returns where to cut text so that at most limit bytes come before:
// after a line break if there is one near, or else after a gap, and never inside
// a character.
func cutBefore(text string, limit int) int {
	if len(text) <= limit {
		return len(text)
	}
	start := max(limit/2, limit-cutSearchBytes)
	for _, gap := range []string{"\n", " ", ","} {
		if i := strings.LastIndex(text[start:limit], gap); i >= 0 {
			return start + i + 1
		}
	}
	for cut := limit; cut > max(limit-utf8.UTFMax, 0); cut-- {
		if utf8.RuneStart(text[cut]) {
			return cut
		}
	}
	return limit
}

func scrubFallbackPass(text string) (string, error) {
	scrubbed, err := ScrubFallback(text)
	if err != nil {
		return "", fmt.Errorf("egress fallback redaction failed: %w", err)
	}
	return scrubbed, nil
}

// StrictOptions configures ResolveStrict policy for discovering `dcredact`.
type StrictOptions struct {
	// Root is the repository directory under analysis. Any resolved binary
	// inside Root (following symlinks) is refused with proc.ErrRepositoryLocal.
	Root string
	// ExplicitPath is an optional explicit binary path (e.g. from --dcredact).
	// When non-empty, AllowLocalFallback is ignored and missing or invalid
	// paths always fail closed.
	ExplicitPath string
	// ExtraUntrustedRoots lists additional directories (such as
	// GITHUB_WORKSPACE) that must not contain the resolved binary.
	ExtraUntrustedRoots []string
	// AllowLocalFallback permits falling back to the pure-Go Scrubber when
	// `dcredact` is absent (exec.ErrNotFound) and neither ExplicitPath nor
	// DCREDACT_BIN is configured. Must only be enabled for explicit local-only
	// overrides; default is false (fail closed).
	AllowLocalFallback bool
}

// ResolveStrict resolves a fail-closed Scrubber according to opts.
//
// By default (AllowLocalFallback == false), a missing `dcredact` binary fails
// closed with an error wrapping exec.ErrNotFound. Repository-local binaries
// and broken explicit paths always fail closed regardless of AllowLocalFallback.
// When a binary is resolved, the returned Scrubber always sets RequireBinary: true.
func ResolveStrict(opts StrictOptions) (*Scrubber, error) {
	explicit := strings.TrimSpace(opts.ExplicitPath)
	client, err := ResolveOutside(opts.Root, explicit)
	if err != nil {
		if opts.AllowLocalFallback &&
			explicit == "" &&
			proc.EnvOverride(BinaryEnv).Path == "" &&
			errors.Is(err, exec.ErrNotFound) {
			return &Scrubber{}, nil
		}
		return nil, err
	}
	for _, extraRoot := range opts.ExtraUntrustedRoots {
		if strings.TrimSpace(extraRoot) == "" {
			continue
		}
		if err := ensureOutsideRepo(extraRoot, client.Binary); err != nil {
			return nil, err
		}
	}
	return &Scrubber{
		Client:        client,
		RequireBinary: true,
	}, nil
}

// StructuredOptions configures ScrubStructured.
type StructuredOptions struct {
	// AllowFields specifies exact JSON object field names whose string values
	// are preserved untouched (for example cryptographic signatures, commit
	// SHAs, and schema version identifiers). A name in digestFields is
	// preserved only while it holds a digest. When nil, DefaultAllowFields() is
	// used.
	AllowFields map[string]struct{}
	// ExtraAllowFields adds additional JSON field names on top of AllowFields
	// (or DefaultAllowFields() when AllowFields is nil).
	ExtraAllowFields []string
}

// DefaultAllowFields returns a fresh copy of the structural and cryptographic
// JSON field names preserved by ScrubStructured so signatures, hashes, commit
// SHAs, and schema identifiers are not corrupted during egress scrubbing. The
// names in digestFields are preserved only while they hold a digest.
func DefaultAllowFields() map[string]struct{} {
	return map[string]struct{}{
		"schema":                  {},
		"schema_version":          {},
		"version":                 {},
		"base_sha":                {},
		"head_sha":                {},
		"merge_base_sha":          {},
		"reviewed_head_sha":       {},
		"incremental_from_sha":    {},
		"commit_sha":              {},
		"commit":                  {},
		"subject_hash":            {},
		"criterion_sha256":        {},
		"pr_gate_sha256":          {},
		"lappi_first_pass_sha256": {},
		"learnings_sha256":        {},
		"rubric_sha256":           {},
		"sha256":                  {},
		"signature":               {},
		"record_signature":        {},
		"signing_public_key":      {},
		"public_key":              {},
		"key_id":                  {},
	}
}

// digestFields are the allowlisted names that only ever hold a digest: a commit id
// (40 or 64 hex digits), or a SHA-256 (64, after an optional "sha256:"). Whoever
// writes the document chooses its values, so any other text there is scrubbed.
var digestFields = map[string]func(string) bool{
	"base_sha":                isCommitID,
	"head_sha":                isCommitID,
	"merge_base_sha":          isCommitID,
	"reviewed_head_sha":       isCommitID,
	"incremental_from_sha":    isCommitID,
	"commit_sha":              isCommitID,
	"criterion_sha256":        isSHA256,
	"pr_gate_sha256":          isSHA256,
	"lappi_first_pass_sha256": isSHA256,
	"learnings_sha256":        isSHA256,
	"rubric_sha256":           isSHA256,
	"sha256":                  isSHA256,
}

func isCommitID(s string) bool { return isHex(s, 40) || isHex(s, 64) }

func isSHA256(s string) bool { return isHex(strings.TrimPrefix(s, "sha256:"), 64) }

func isHex(s string, digits int) bool {
	return len(s) == digits && strings.Trim(s, "0123456789abcdefABCDEF") == ""
}

// preserved reports whether value is left as it is under the field name.
func preserved(name, value string, allow map[string]struct{}) bool {
	if _, ok := allow[name]; !ok || name == "" {
		return false
	}
	isDigest, ok := digestFields[name]
	return !ok || isDigest(value)
}

type structuredLeaf struct {
	value string
	set   func(string)
}

// ScrubStructured recursively scrubs all non-allowlisted string fields inside
// target (a non-nil pointer to a JSON-serializable value) using s.Scrub.
//
// Strings are batched into bounded chunks (<= maxBatchBytes, or one longer
// string of up to MaxTextBytes) separated by a
// collision-free multi-line boundary sentinel so dcredact subprocess overhead
// stays bounded (typically one invocation per payload). Any scrubbing error,
// missing required binary, or boundary mismatch fails closed without mutating
// target.
func (s *Scrubber) ScrubStructured(ctx context.Context, target any, opts StructuredOptions) error {
	if target == nil {
		return errors.New("structured egress redaction: target is nil")
	}
	rv := reflect.ValueOf(target)
	if rv.Kind() != reflect.Pointer || rv.IsNil() {
		return errors.New("structured egress redaction: target must be a non-nil pointer")
	}
	if s != nil && s.RequireBinary && s.Client == nil {
		return fmt.Errorf("structured egress redaction failed: %w", ErrNoBinary)
	}

	raw, err := json.Marshal(target)
	if err != nil {
		return fmt.Errorf("structured egress redaction: marshal target: %w", err)
	}
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.UseNumber()
	var tree any
	if err := dec.Decode(&tree); err != nil {
		return fmt.Errorf("structured egress redaction: decode json tree: %w", err)
	}

	allow := opts.AllowFields
	if allow == nil {
		allow = DefaultAllowFields()
	}
	if len(opts.ExtraAllowFields) > 0 {
		merged := make(map[string]struct{}, len(allow)+len(opts.ExtraAllowFields))
		for k := range allow {
			merged[k] = struct{}{}
		}
		for _, k := range opts.ExtraAllowFields {
			if k != "" {
				merged[k] = struct{}{}
			}
		}
		allow = merged
	}

	var leaves []structuredLeaf
	collectStructuredLeaves(&tree, "", allow, &leaves)
	if len(leaves) == 0 {
		return nil
	}

	sentinel := pickStructuredSentinel(leaves)
	for start := 0; start < len(leaves); {
		end := start + 1
		batchBytes := len(leaves[start].value)
		for end < len(leaves) {
			nextBytes := batchBytes + len(sentinel) + len(leaves[end].value)
			if nextBytes > maxBatchBytes {
				break
			}
			batchBytes = nextBytes
			end++
		}

		batch := leaves[start:end]
		if len(batch) == 1 {
			scrubbed, err := s.Scrub(ctx, batch[0].value)
			if err != nil {
				return fmt.Errorf("structured egress redaction: %w", err)
			}
			batch[0].set(scrubbed)
		} else {
			var b strings.Builder
			b.Grow(batchBytes)
			for i, leaf := range batch {
				if i > 0 {
					b.WriteString(sentinel)
				}
				b.WriteString(leaf.value)
			}
			scrubbedBatch, err := s.Scrub(ctx, b.String())
			if err != nil {
				return fmt.Errorf("structured egress redaction: %w", err)
			}
			parts := strings.Split(scrubbedBatch, sentinel)
			if len(parts) != len(batch) {
				return fmt.Errorf("structured egress redaction: boundary mismatch (got %d segments, want %d)", len(parts), len(batch))
			}
			for i, part := range parts {
				batch[i].set(part)
			}
		}
		start = end
	}

	scrubbedJSON, err := json.Marshal(tree)
	if err != nil {
		return fmt.Errorf("structured egress redaction: marshal scrubbed tree: %w", err)
	}
	fresh := reflect.New(rv.Elem().Type())
	if err := json.Unmarshal(scrubbedJSON, fresh.Interface()); err != nil {
		return fmt.Errorf("structured egress redaction: unmarshal scrubbed target: %w", err)
	}
	rv.Elem().Set(fresh.Elem())
	return nil
}

// ScrubStructured is a convenience wrapper around s.ScrubStructured.
func ScrubStructured(ctx context.Context, s *Scrubber, target any, opts StructuredOptions) error {
	return s.ScrubStructured(ctx, target, opts)
}

func collectStructuredLeaves(node *any, fieldName string, allow map[string]struct{}, leaves *[]structuredLeaf) {
	if node == nil {
		return
	}
	switch v := (*node).(type) {
	case string:
		if v == "" {
			return
		}
		if preserved(fieldName, v, allow) {
			return
		}
		ptr := node
		*leaves = append(*leaves, structuredLeaf{
			value: v,
			set: func(s string) {
				*ptr = s
			},
		})
	case map[string]any:
		// Iterate in deterministic sorted key order so batching is deterministic.
		keys := make([]string, 0, len(v))
		for k := range v {
			keys = append(keys, k)
		}
		sortStrings(keys)
		for _, k := range keys {
			child := v[k]
			key := k
			parent := v
			collectStructuredChild(&child, key, allow, leaves, func(updated any) {
				parent[key] = updated
			})
		}
	case []any:
		if fieldName != "" {
			// A list of digests is checked one by one.
			if _, ok := allow[fieldName]; ok && digestFields[fieldName] == nil {
				return
			}
		}
		for i := range v {
			child := v[i]
			idx := i
			slice := v
			collectStructuredChild(&child, fieldName, allow, leaves, func(updated any) {
				slice[idx] = updated
			})
		}
	}
}

func collectStructuredChild(child *any, fieldName string, allow map[string]struct{}, leaves *[]structuredLeaf, commit func(any)) {
	switch val := (*child).(type) {
	case string:
		if val == "" {
			return
		}
		if preserved(fieldName, val, allow) {
			return
		}
		*leaves = append(*leaves, structuredLeaf{
			value: val,
			set: func(s string) {
				commit(s)
			},
		})
	case map[string]any, []any:
		collectStructuredLeaves(child, fieldName, allow, leaves)
	}
}

func pickStructuredSentinel(leaves []structuredLeaf) string {
	for i := 0; ; i++ {
		candidate := "\n\x1e__DCREDACT_SEP_" + strconv.Itoa(i) + "__\x1e\n"
		collision := false
		for _, leaf := range leaves {
			if strings.Contains(leaf.value, candidate) {
				collision = true
				break
			}
		}
		if !collision {
			return candidate
		}
	}
}

func sortStrings(ss []string) {
	for i := 1; i < len(ss); i++ {
		for j := i; j > 0 && ss[j] < ss[j-1]; j-- {
			ss[j], ss[j-1] = ss[j-1], ss[j]
		}
	}
}
