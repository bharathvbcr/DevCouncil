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

// CollectAccessProvenance runs the isolated, advisory access-provenance
// adapter for blast seeds. When dm has an active warm MCP session advertising
// `devmap_access`, it skips the `devmap access --help` probe and evaluates up
// to MaxSeeds (default 32) sorted seeds in one batched call. Otherwise it
// probes subcommand availability first, falls back cleanly on older devmap
// binaries (including binaries without multi-target batch support), bounds
// seeds/output/timeouts, and never collapses unrecorded access sites or
// truncated walks into read-only counts.
func CollectAccessProvenance(
	ctx context.Context,
	dm *devmap.Client,
	seeds []devmap.BlastSeed,
	opts AccessProvenanceOptions,
) *AccessProvenanceSummary {
	o := opts.withDefaults()
	summary := &AccessProvenanceSummary{Probed: true}

	if dm == nil || strings.TrimSpace(dm.Binary) == "" {
		summary.Available = false
		return summary
	}

	probeCtx, probeCancel := context.WithTimeout(ctx, o.ProbeTimeout)
	warmAccess := dm.HasWarmTool(probeCtx, "devmap_access")
	warmBatch := warmAccess && dm.HasWarmToolParam(probeCtx, "devmap_access", "targets")
	probeCancel()

	if !warmAccess {
		if !ProbeAccessSupport(ctx, dm.Binary, dm.Root, o.ProbeTimeout) {
			summary.Available = false
			return summary
		}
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

	validSymbols := make([]string, 0, len(ordered))
	for _, seed := range ordered {
		sym, ok := safeAccessSymbol(seed.QualifiedName)
		if !ok {
			summary.TruncatedWalks++
			continue
		}
		validSymbols = append(validSymbols, sym)
	}
	if len(validSymbols) == 0 {
		return summary
	}

	overallCtx, cancel := context.WithTimeout(ctx, o.Timeout)
	defer cancel()

	// Scale the default output cap when batching multiple targets, while still
	// honoring an explicit caller-supplied MaxOutputBytes limit.
	batchMaxOut := o.MaxOutputBytes
	if opts.MaxOutputBytes <= 0 && len(validSymbols) > 1 {
		batchMaxOut = o.MaxOutputBytes * len(validSymbols)
	}

	// Fast path: evaluate all valid symbols in one batched request when there
	// are multiple symbols and either warm MCP advertises batch `targets` or we
	// are on the CLI path (where older binaries without multi-target support
	// cleanly fall back below).
	if len(validSymbols) > 1 && (!warmAccess || warmBatch) {
		raw, err := dm.AccessRaw(overallCtx, o.Timeout, batchMaxOut, validSymbols...)
		if err == nil {
			recs, batchOK := decodeBatchAccessResponse(raw, len(validSymbols))
			if batchOK {
				summary.SeedsChecked += len(validSymbols)
				for _, rec := range recs {
					recordAccessResult(summary, rec)
				}
				return summary
			}
		} else if overallCtx.Err() != nil || errors.Is(err, context.DeadlineExceeded) || isAccessOutputCapped(err) {
			summary.SeedsChecked += len(validSymbols)
			summary.TruncatedWalks++
			return summary
		}
		// Batch was rejected or returned a single-target object (older binary):
		// fall back cleanly to sequential single-target calls under overallCtx.
	}

	for _, sym := range validSymbols {
		if overallCtx.Err() != nil {
			summary.TruncatedWalks++
			break
		}
		summary.SeedsChecked++
		raw, err := dm.AccessRaw(overallCtx, o.Timeout, o.MaxOutputBytes, sym)
		if err != nil {
			summary.TruncatedWalks++
			continue
		}
		rec, err := decodeAccessResponse(raw)
		if err != nil {
			summary.TruncatedWalks++
			continue
		}
		recordAccessResult(summary, rec)
	}

	return summary
}

func recordAccessResult(summary *AccessProvenanceSummary, rec decodedAccessRecord) {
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

func decodeBatchAccessResponse(raw []byte, expectedCount int) ([]decodedAccessRecord, bool) {
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 || trimmed[0] != '{' {
		return nil, false
	}
	var envelope struct {
		Results []json.RawMessage `json:"results"`
	}
	if err := json.Unmarshal(trimmed, &envelope); err != nil || len(envelope.Results) != expectedCount {
		return nil, false
	}
	out := make([]decodedAccessRecord, 0, len(envelope.Results))
	for _, item := range envelope.Results {
		rec, err := decodeAccessResponse(item)
		if err != nil {
			return nil, false
		}
		out = append(out, rec)
	}
	return out, true
}

func isAccessOutputCapped(err error) bool {
	if err == nil {
		return false
	}
	msg := strings.ToLower(err.Error())
	return strings.Contains(msg, "exceeded") || strings.Contains(msg, "output cap") || strings.Contains(msg, "capped")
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
