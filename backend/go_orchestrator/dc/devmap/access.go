package devmap

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"math"
	"os/exec"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// AccessKind classifies how a symbol interacts with state.
// AccessUnrecorded is strictly distinct from AccessReadOnly: an unrecorded
// site or unknown access kind must never be collapsed into read-only.
type AccessKind string

const (
	AccessReadOnly   AccessKind = "read_only"
	AccessWrite      AccessKind = "write"
	AccessReadWrite  AccessKind = "read_write"
	AccessUnrecorded AccessKind = "unrecorded"
)

// IsMutating reports whether k represents a verified state mutation.
func (k AccessKind) IsMutating() bool {
	return k == AccessWrite || k == AccessReadWrite
}

// IsVerifiedReadOnly reports whether k is explicitly verified as read-only.
// Empty, unknown, and AccessUnrecorded values return false.
func (k AccessKind) IsVerifiedReadOnly() bool {
	return k == AccessReadOnly
}

// AccessItem is one access-provenance entry returned by `access` or `writers`.
type AccessItem struct {
	SourceFile   string     `json:"source_file,omitempty"`
	SourceSymbol string     `json:"source_symbol,omitempty"`
	TargetFile   string     `json:"target_file,omitempty"`
	TargetSymbol string     `json:"target_symbol,omitempty"`
	FilePath     string     `json:"file_path,omitempty"`
	SymbolName   string     `json:"symbol_name,omitempty"`
	AccessKind   AccessKind `json:"access_kind"`
	Confidence   float64    `json:"confidence,omitempty"`
}

// AccessEnvelope is the decoded completeness-checked result of QueryAccess or
// QueryWriters.
type AccessEnvelope struct {
	Items           []AccessItem    `json:"items"`
	Resolution      json.RawMessage `json:"resolution"`
	Shown           int             `json:"shown"`
	Total           int             `json:"total"`
	Hidden          int             `json:"hidden"`
	Truncated       bool            `json:"truncated"`
	TokensUsed      int             `json:"tokens_used"`
	WalkIncomplete  string          `json:"walk_incomplete"`
	UnrecordedSites int             `json:"unrecorded_sites"`
}

// Complete reports whether the access-provenance walk completed without
// truncation, walk incompleteness, or unrecorded sites.
func (e AccessEnvelope) Complete() bool {
	if e.Truncated || e.WalkIncomplete != "" || e.UnrecordedSites > 0 {
		return false
	}
	for _, item := range e.Items {
		if item.AccessKind == AccessUnrecorded || item.AccessKind == "" {
			return false
		}
	}
	return true
}

// BlastAccessProvenance holds optional, additive access-provenance counts
// attached to a Blast result. It is intentionally privacy-safe (counts and
// status flags only, no raw symbol names) and is not required by DecodeBlast
// so older devmap binaries remain fully compatible.
type BlastAccessProvenance struct {
	// Supported is true when the devmap binary advertised access-provenance
	// queries. When false, counts are unmeasured and no seed may be treated as
	// read-only.
	Supported bool
	// MutatingSeedsCount is the number of blast seeds with verified write or
	// read_write access.
	MutatingSeedsCount int
	// ReadOnlySeedsCount is the number of blast seeds proved read-only (zero
	// writes, zero unrecorded sites, complete walk).
	ReadOnlySeedsCount int
	// UnrecordedSitesCount is the total number of unrecorded access/write sites
	// reported across queried seeds.
	UnrecordedSitesCount int
	// WalkTruncated is true if any access-provenance walk was truncated,
	// walk_incomplete, or capped before all seeds were checked.
	WalkTruncated bool
	// QueryErr is true if an access-provenance query failed on a supported
	// binary.
	QueryErr bool
}

// DecodeAccessEnvelope validates and decodes an access or writers JSON
// envelope, enforcing truncated, walk_incomplete, and unrecorded_sites
// accounting.
func DecodeAccessEnvelope(raw json.RawMessage) (AccessEnvelope, error) {
	if err := validateAccessEnvelope(QueryAccess, raw); err != nil {
		return AccessEnvelope{}, err
	}
	var wire struct {
		Items           []AccessItem    `json:"items"`
		Resolution      json.RawMessage `json:"resolution"`
		Shown           int             `json:"shown"`
		Total           int             `json:"total"`
		Hidden          int             `json:"hidden"`
		Truncated       bool            `json:"truncated"`
		TokensUsed      int             `json:"tokens_used"`
		WalkIncomplete  json.RawMessage `json:"walk_incomplete"`
		UnrecordedSites int             `json:"unrecorded_sites"`
	}
	if err := json.Unmarshal(bytes.TrimSpace(raw), &wire); err != nil {
		return AccessEnvelope{}, fmt.Errorf("devmap access envelope is malformed: %w", err)
	}
	walkNote, err := decodeWalkIncomplete(wire.WalkIncomplete)
	if err != nil {
		return AccessEnvelope{}, err
	}
	items := wire.Items
	if items == nil {
		items = []AccessItem{}
	}
	return AccessEnvelope{
		Items:           items,
		Resolution:      wire.Resolution,
		Shown:           wire.Shown,
		Total:           wire.Total,
		Hidden:          wire.Hidden,
		Truncated:       wire.Truncated,
		TokensUsed:      wire.TokensUsed,
		WalkIncomplete:  walkNote,
		UnrecordedSites: wire.UnrecordedSites,
	}, nil
}

// validateAccessEnvelope checks that an access or writers response carries the
// standard counted completeness envelope (including truncated) plus explicit
// walk_incomplete and unrecorded_sites accounting.
func validateAccessEnvelope(kind QueryKind, envelope json.RawMessage) error {
	if err := validateCountedEnvelope(kind, "result", envelope); err != nil {
		return err
	}
	var fields map[string]json.RawMessage
	if err := json.Unmarshal(bytes.TrimSpace(envelope), &fields); err != nil {
		return fmt.Errorf("devmap %s did not return a JSON object", kind)
	}
	rawWalk, hasWalk := fields["walk_incomplete"]
	if !hasWalk {
		return fmt.Errorf("devmap %s result lacks required completeness field walk_incomplete", kind)
	}
	if _, err := decodeWalkIncomplete(rawWalk); err != nil {
		return fmt.Errorf("devmap %s result has invalid walk_incomplete: %w", kind, err)
	}
	rawUnrecorded, hasUnrecorded := fields["unrecorded_sites"]
	if !hasUnrecorded {
		return fmt.Errorf("devmap %s result lacks required completeness field unrecorded_sites", kind)
	}
	if err := validateUnrecordedSites(rawUnrecorded); err != nil {
		return fmt.Errorf("devmap %s result has invalid unrecorded_sites: %w", kind, err)
	}
	return nil
}

func decodeWalkIncomplete(raw json.RawMessage) (string, error) {
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 || bytes.Equal(trimmed, []byte("null")) {
		return "", errors.New("must be a string or boolean, got null/empty")
	}
	switch trimmed[0] {
	case '"':
		var s string
		if err := json.Unmarshal(trimmed, &s); err != nil {
			return "", err
		}
		return strings.TrimSpace(s), nil
	case 't', 'f':
		var b bool
		if err := json.Unmarshal(trimmed, &b); err != nil {
			return "", err
		}
		if b {
			return "walk incomplete", nil
		}
		return "", nil
	default:
		return "", errors.New("must be a string or boolean")
	}
}

func validateUnrecordedSites(raw json.RawMessage) error {
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 || bytes.Equal(trimmed, []byte("null")) {
		return errors.New("must be a non-negative integer, got null/empty")
	}
	var num float64
	if err := json.Unmarshal(trimmed, &num); err != nil {
		return errors.New("must be a non-negative integer")
	}
	if math.IsNaN(num) || math.IsInf(num, 0) || num < 0 || math.Trunc(num) != num {
		return fmt.Errorf("must be a non-negative integer, got %s", trimmed)
	}
	return nil
}

// accessProbeRun is one in-flight access-provenance capability probe shared by
// concurrent callers.
type accessProbeRun struct {
	done      chan struct{}
	cancel    context.CancelFunc
	waiters   int
	supported bool
	err       error
}

// ProbeAccessProvenance checks whether the configured devmap binary supports
// additive access-provenance queries (`access` / `writers`) and caches the
// verdict.
//
// Like Probe, it runs under its own bounded deadline detached from any single
// caller's cancellation so a cancelled caller never poisons the cache. An
// older binary that does not recognize the `access` subcommand returns
// (false, nil) rather than an error, letting callers degrade gracefully
// without crashing or misclassifying unrecorded sites as read-only.
func (c *Client) ProbeAccessProvenance(ctx context.Context) (bool, error) {
	if c.probeParent != nil {
		return c.probeParent.ProbeAccessProvenance(ctx)
	}
	c.accessProbeMu.Lock()
	if !c.accessProbedAt.IsZero() && c.accessProbing == nil {
		if (c.accessProbeSupported && c.accessProbeErr == nil) || time.Since(c.accessProbedAt) < probeCooldown {
			supported, err := c.accessProbeSupported, c.accessProbeErr
			c.accessProbeMu.Unlock()
			return supported, err
		}
	}
	if c.accessProbing == nil {
		pctx, cancel := context.WithCancel(context.WithoutCancel(ctx))
		run := &accessProbeRun{done: make(chan struct{}), cancel: cancel}
		c.accessProbing = run
		go func() {
			defer cancel()
			supported, err := c.runAccessProbe(pctx)
			c.accessProbeMu.Lock()
			run.supported, run.err = supported, err
			if pctx.Err() == nil {
				c.accessProbeSupported, c.accessProbeErr, c.accessProbedAt = supported, err, time.Now()
			}
			c.accessProbing = nil
			c.accessProbeMu.Unlock()
			close(run.done)
		}()
	}
	run := c.accessProbing
	run.waiters++
	c.accessProbeMu.Unlock()

	select {
	case <-run.done:
		c.accessProbeMu.Lock()
		defer c.accessProbeMu.Unlock()
		return run.supported, run.err
	case <-ctx.Done():
		c.accessProbeMu.Lock()
		run.waiters--
		c.accessProbeMu.Unlock()
		return false, ctx.Err()
	}
}

func (c *Client) closeAccessProbe() {
	c.accessProbeMu.Lock()
	run := c.accessProbing
	c.accessProbeMu.Unlock()
	if run == nil {
		return
	}
	run.cancel()
	<-run.done
}

func (c *Client) runAccessProbe(ctx context.Context) (bool, error) {
	if c.Binary == "" {
		return false, errors.New("no devmap binary configured")
	}
	timeout := c.probeTimeout
	if timeout <= 0 {
		timeout = defaultProbeTimeout
	}
	probeCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	out := &stopAtCap{proc.CappedBuffer{Limit: maxProbeOutput}}
	cmd := exec.CommandContext(probeCtx, c.Binary, "--json", "access", "--help")
	proc.ConfigureGroup(cmd)
	cmd.Stdout = out
	cmd.Stderr = out
	cmd.WaitDelay = time.Second

	runErr, timedOut := proc.RunBoundedWithCleanup(probeCtx, cmd.Run)
	if timedOut {
		if err := ctx.Err(); err != nil {
			return false, err
		}
		return false, fmt.Errorf("devmap at %s did not answer `access --help` within %s", c.Binary, timeout)
	}
	if runErr != nil {
		if err := ctx.Err(); err != nil {
			return false, err
		}
		if errors.Is(runErr, context.DeadlineExceeded) || errors.Is(probeCtx.Err(), context.DeadlineExceeded) {
			return false, fmt.Errorf("devmap at %s did not answer `access --help` within %s", c.Binary, timeout)
		}
		// Older devmap binaries exit non-zero on unknown subcommand `access`.
		return false, nil
	}
	help := string(out.Bytes())
	if strings.Contains(help, "access") && (strings.Contains(help, "--depth") || strings.Contains(help, "--budget")) {
		return true, nil
	}
	return false, nil
}
