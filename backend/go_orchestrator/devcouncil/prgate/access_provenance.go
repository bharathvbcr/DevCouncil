package prgate

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os/exec"
	"sort"
	"strings"
	"time"
	"unicode/utf8"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// Advisory access-provenance notice codes (fixed vocabulary).
const (
	AccessNoticeUnavailable     = "access_provenance_unavailable"
	AccessNoticeMutatingSeeds   = "access_mutating_seeds"
	AccessNoticeReadOnlySeeds   = "access_readonly_seeds"
	AccessNoticeTruncated       = "access_walk_truncated"
	AccessNoticeUnrecordedSites = "access_unrecorded_sites"

	DefaultAccessTimeout        = 10 * time.Second
	DefaultAccessProbeTimeout   = 5 * time.Second
	DefaultAccessMaxSeeds       = 32
	DefaultAccessMaxOutputBytes = 256 << 10
	DefaultAccessMaxStderrBytes = 32 << 10
	accessProcWaitDelay         = 5 * time.Second
)

// AccessProvenanceOptions bounds CLI execution for the advisory access-provenance
// adapter. Zero values fall back to package defaults.
type AccessProvenanceOptions struct {
	Timeout        time.Duration
	ProbeTimeout   time.Duration
	MaxSeeds       int
	MaxOutputBytes int
}

func (o AccessProvenanceOptions) withDefaults() AccessProvenanceOptions {
	if o.Timeout <= 0 {
		o.Timeout = DefaultAccessTimeout
	}
	if o.ProbeTimeout <= 0 {
		o.ProbeTimeout = DefaultAccessProbeTimeout
	}
	if o.MaxSeeds <= 0 {
		o.MaxSeeds = DefaultAccessMaxSeeds
	}
	if o.MaxOutputBytes <= 0 {
		o.MaxOutputBytes = DefaultAccessMaxOutputBytes
	}
	return o
}

// AccessProvenanceSummary holds deterministic, privacy-safe aggregate counts
// produced by the advisory access-provenance adapter. It never carries symbol
// names, owner emails, or subprocess stderr.
type AccessProvenanceSummary struct {
	Probed          bool `json:"probed"`
	Available       bool `json:"available"`
	SeedsChecked    int  `json:"seeds_checked"`
	SeedsOmitted    int  `json:"seeds_omitted"`
	MutatingSeeds   int  `json:"mutating_seeds"`
	ReadOnlySeeds   int  `json:"readonly_seeds"`
	UnrecordedSites int  `json:"unrecorded_sites"`
	TruncatedWalks  int  `json:"truncated_walks"`
}

// ProbeAccessSupport probes whether devmapBin supports the additive `access`
// subcommand by invoking `devmap access --help` with bounded output and timeout.
func ProbeAccessSupport(ctx context.Context, devmapBin, root string, timeout time.Duration) bool {
	if strings.TrimSpace(devmapBin) == "" {
		return false
	}
	if timeout <= 0 {
		timeout = DefaultAccessProbeTimeout
	}
	runCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	// #nosec G204 -- devmapBin is already validated outside the repository under analysis.
	cmd := exec.CommandContext(runCtx, devmapBin, "access", "--help")
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = accessProcWaitDelay
	if root != "" {
		cmd.Dir = root
	}
	stdout := &proc.CappedBuffer{Limit: DefaultAccessMaxStderrBytes}
	stderr := &proc.CappedBuffer{Limit: DefaultAccessMaxStderrBytes}
	cmd.Stdout = stdout
	cmd.Stderr = stderr

	runErr, timedOut := proc.RunBounded(runCtx, func() error {
		err := cmd.Run()
		if cmd.Process != nil {
			proc.KillGroup(cmd.Process.Pid)
		}
		return err
	})
	if timedOut {
		return false
	}
	if runErr != nil && !errors.Is(runErr, exec.ErrWaitDelay) {
		return false
	}
	return true
}

// CollectAccessProvenance runs the isolated, advisory access-provenance CLI
// adapter for blast seeds. It probes subcommand availability first, falls back
// cleanly on older devmap binaries, bounds seeds/output/timeouts, and never
// collapses unrecorded access sites or truncated walks into read-only counts.
func CollectAccessProvenance(
	ctx context.Context,
	devmapBin, root string,
	seeds []devmap.BlastSeed,
	opts AccessProvenanceOptions,
) *AccessProvenanceSummary {
	o := opts.withDefaults()
	summary := &AccessProvenanceSummary{Probed: true}

	if !ProbeAccessSupport(ctx, devmapBin, root, o.ProbeTimeout) {
		summary.Available = false
		return summary
	}
	summary.Available = true

	if len(seeds) == 0 {
		return summary
	}

	ordered := sortBlastSeeds(seeds)
	if len(ordered) > o.MaxSeeds {
		summary.SeedsOmitted = len(ordered) - o.MaxSeeds
		ordered = ordered[:o.MaxSeeds]
		summary.TruncatedWalks++
	}

	overallCtx, cancel := context.WithTimeout(ctx, o.Timeout)
	defer cancel()

	for _, seed := range ordered {
		if overallCtx.Err() != nil {
			summary.TruncatedWalks++
			break
		}
		sym, ok := safeAccessSymbol(seed.QualifiedName)
		if !ok {
			summary.TruncatedWalks++
			continue
		}
		summary.SeedsChecked++
		raw, err := invokeAccessCLI(overallCtx, devmapBin, root, sym, o.MaxOutputBytes)
		if err != nil {
			summary.TruncatedWalks++
			continue
		}
		rec, err := decodeAccessResponse(raw)
		if err != nil {
			summary.TruncatedWalks++
			continue
		}

		if rec.unrecordedSites > 0 {
			summary.UnrecordedSites += rec.unrecordedSites
		}
		if rec.truncated {
			summary.TruncatedWalks++
		}
		if rec.mutating {
			summary.MutatingSeeds++
		} else if rec.unrecordedSites == 0 && !rec.truncated {
			// Strict invariant: never collapse unrecorded access sites or
			// truncated walks into read-only counts.
			summary.ReadOnlySeeds++
		}
	}

	return summary
}

type decodedAccessRecord struct {
	mutating        bool
	truncated       bool
	unrecordedSites int
}

func decodeAccessResponse(raw []byte) (decodedAccessRecord, error) {
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 || trimmed[0] != '{' {
		return decodedAccessRecord{}, errors.New("access response is not a JSON object")
	}
	var payload struct {
		Mutates         *bool           `json:"mutates"`
		Writes          json.RawMessage `json:"writes"`
		Writers         json.RawMessage `json:"writers"`
		WriteCount      int             `json:"write_count"`
		Truncated       bool            `json:"truncated"`
		WalkIncomplete  json.RawMessage `json:"walk_incomplete"`
		UnrecordedSites json.RawMessage `json:"unrecorded_sites"`
	}
	if err := json.Unmarshal(trimmed, &payload); err != nil {
		return decodedAccessRecord{}, err
	}

	writes := countJSONArrayOrInt(payload.Writes)
	writers := countJSONArrayOrInt(payload.Writers)
	mutating := payload.WriteCount > 0 || writes > 0 || writers > 0
	if payload.Mutates != nil && *payload.Mutates {
		mutating = true
	}

	unrecorded := countJSONArrayOrInt(payload.UnrecordedSites)
	truncated := payload.Truncated || isWalkIncomplete(payload.WalkIncomplete)

	return decodedAccessRecord{
		mutating:        mutating,
		truncated:       truncated,
		unrecordedSites: unrecorded,
	}, nil
}

func countJSONArrayOrInt(raw json.RawMessage) int {
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 || bytes.Equal(trimmed, []byte("null")) {
		return 0
	}
	switch trimmed[0] {
	case '[':
		var items []json.RawMessage
		if err := json.Unmarshal(trimmed, &items); err == nil {
			return len(items)
		}
	default:
		var n int
		if err := json.Unmarshal(trimmed, &n); err == nil && n > 0 {
			return n
		}
	}
	return 0
}

func isWalkIncomplete(raw json.RawMessage) bool {
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 || bytes.Equal(trimmed, []byte("null")) {
		return false
	}
	var b bool
	if err := json.Unmarshal(trimmed, &b); err == nil {
		return b
	}
	var s string
	if err := json.Unmarshal(trimmed, &s); err == nil {
		return strings.TrimSpace(s) != ""
	}
	return false
}

func invokeAccessCLI(ctx context.Context, devmapBin, root, symbol string, maxOutputBytes int) ([]byte, error) {
	args := []string{"access", "--root", root, "--json", symbol}
	// #nosec G204 -- devmapBin is validated outside the repository; symbol is validated by safeAccessSymbol.
	cmd := exec.CommandContext(ctx, devmapBin, args...)
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = accessProcWaitDelay
	if root != "" {
		cmd.Dir = root
	}
	stdout := &proc.CappedBuffer{Limit: maxOutputBytes}
	stderr := &proc.CappedBuffer{Limit: DefaultAccessMaxStderrBytes}
	cmd.Stdout = stdout
	cmd.Stderr = stderr

	runErr, timedOut := proc.RunBounded(ctx, func() error {
		err := cmd.Run()
		if cmd.Process != nil {
			proc.KillGroup(cmd.Process.Pid)
		}
		return err
	})
	if timedOut {
		return nil, context.DeadlineExceeded
	}
	if runErr != nil && !errors.Is(runErr, exec.ErrWaitDelay) {
		return nil, runErr
	}
	if stdout.Overflowed() {
		return nil, errors.New("access output exceeded byte limit")
	}
	return stdout.Bytes(), nil
}

func safeAccessSymbol(sym string) (string, bool) {
	trimmed := strings.TrimSpace(sym)
	if trimmed == "" || !utf8.ValidString(trimmed) || strings.ContainsRune(trimmed, 0) {
		return "", false
	}
	if strings.HasPrefix(trimmed, "-") {
		return "", false
	}
	return trimmed, true
}

func sortBlastSeeds(seeds []devmap.BlastSeed) []devmap.BlastSeed {
	out := append([]devmap.BlastSeed(nil), seeds...)
	sort.Slice(out, func(i, j int) bool {
		if out[i].FilePath != out[j].FilePath {
			return out[i].FilePath < out[j].FilePath
		}
		if out[i].QualifiedName != out[j].QualifiedName {
			return out[i].QualifiedName < out[j].QualifiedName
		}
		if out[i].StartLine != out[j].StartLine {
			return out[i].StartLine < out[j].StartLine
		}
		return out[i].EndLine < out[j].EndLine
	})
	return out
}

// ClassifyAccessProvenance turns an AccessProvenanceSummary into additive,
// deterministic, fixed-vocabulary advisory NoticeItem entries.
func ClassifyAccessProvenance(summary *AccessProvenanceSummary) []NoticeItem {
	if summary == nil || !summary.Probed {
		return nil
	}
	if !summary.Available {
		return []NoticeItem{{
			Code:    AccessNoticeUnavailable,
			Message: "DevMap binary does not support access-provenance queries; state mutations and unrecorded write sites were not checked.",
		}}
	}

	var notices []NoticeItem
	if summary.MutatingSeeds > 0 {
		notices = append(notices, NoticeItem{
			Code:    AccessNoticeMutatingSeeds,
			Message: fmt.Sprintf("Advisory access provenance: %d changed symbol seed(s) perform state mutations.", summary.MutatingSeeds),
		})
	}
	if summary.ReadOnlySeeds > 0 {
		notices = append(notices, NoticeItem{
			Code:    AccessNoticeReadOnlySeeds,
			Message: fmt.Sprintf("Advisory access provenance: %d changed symbol seed(s) had only read-only recorded accesses.", summary.ReadOnlySeeds),
		})
	}
	if summary.UnrecordedSites > 0 {
		notices = append(notices, NoticeItem{
			Code:    AccessNoticeUnrecordedSites,
			Message: fmt.Sprintf("Advisory access provenance: %d unrecorded access site(s) detected; treat unrecorded sites as unverified.", summary.UnrecordedSites),
		})
	}
	if summary.TruncatedWalks > 0 || summary.SeedsOmitted > 0 {
		msg := fmt.Sprintf("Advisory access provenance: %d access walk(s) were truncated or bounded; mutation counts are a lower bound.", summary.TruncatedWalks)
		if summary.SeedsOmitted > 0 {
			msg = fmt.Sprintf("Advisory access provenance: %d access walk(s) were truncated and %d seed(s) omitted; mutation counts are a lower bound.", summary.TruncatedWalks, summary.SeedsOmitted)
		}
		notices = append(notices, NoticeItem{
			Code:    AccessNoticeTruncated,
			Message: msg,
		})
	}
	return sortNoticeItems(notices)
}
