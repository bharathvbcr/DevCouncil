package devmap

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"math"
	"os/exec"
	"strconv"
	"strings"
	"sync/atomic"
	"time"
	"unicode/utf8"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

type QueryKind string

const (
	QueryExplore  QueryKind = "explore"
	QueryImpact   QueryKind = "impact"
	QueryTrace    QueryKind = "trace"
	QueryAffected QueryKind = "affected"
	// QueryAskEvidence answers a question about a behaviour whose name the
	// caller does not know: `devmap ask --evidence`, ranked files with their
	// source, the call edges between the hits and the tests that reach them.
	// It walks no fixed depth, so Depth must be zero for it.
	QueryAskEvidence QueryKind = "ask_evidence"

	// Extended DevMap query kinds exposed alongside the core 5 over the same
	// warm MCP transport and versioned host contract.
	QueryBlast     QueryKind = "blast"
	QuerySuspects  QueryKind = "suspects"
	QuerySkeleton  QueryKind = "skeleton"
	QueryLiterals  QueryKind = "literals"
	QueryDocDrift  QueryKind = "doc_drift"
	QueryRoutes    QueryKind = "routes"
	QueryAPIImpact QueryKind = "api_impact"
	QueryCypher    QueryKind = "cypher"
	QueryPreview   QueryKind = "preview"

	maxPreviewContentBytes = 512 << 10
	maxCypherLimit         = 500
)

// AdvancedQuery is the bounded, typed DevMap graph API exposed to embedding
// hosts across all 14 query kinds. It deliberately cannot name an arbitrary
// subprocess command.
type AdvancedQuery struct {
	Kind          QueryKind
	Query         string
	To            string
	Targets       []string
	Depth         int
	Budget        int
	MinConfidence float64
	MinRung       string

	// Extended query parameters:
	Since   string
	At      string
	File    string
	Content string
	Route   string
	Filter  string
	Exact   bool
	Limit   int
}

// AdvancedResult preserves the producer's complete JSON envelope and pairs it
// with the observed index/schema snapshot metadata. Over warm MCP, the
// snapshot is captured atomically on the same store handle in a single
// round-trip; over the legacy CLI fallback, before/after status calls verify
// matching store identity and generation.
type AdvancedResult struct {
	Data  json.RawMessage `json:"data"`
	Index *Status         `json:"index"`
}

func isExtendedQueryKind(kind QueryKind) bool {
	switch kind {
	case QueryBlast, QuerySuspects, QuerySkeleton, QueryLiterals,
		QueryDocDrift, QueryRoutes, QueryAPIImpact, QueryCypher, QueryPreview:
		return true
	default:
		return false
	}
}

func validateSafeToken(name, value string, allowDash bool) error {
	trimmed := strings.TrimSpace(value)
	if trimmed == "" {
		return nil
	}
	if !utf8.ValidString(trimmed) || strings.ContainsRune(trimmed, 0) {
		return fmt.Errorf("%s contains invalid Unicode or NUL", name)
	}
	if !allowDash && strings.HasPrefix(trimmed, "-") {
		return fmt.Errorf("%s must not start with '-'", name)
	}
	return nil
}

// ValidateAdvancedQuery validates host-controlled query fields without
// invoking a dependency. A zero budget is valid and means the client's
// configured default; all other bounds are complete here so every adapter can
// classify caller errors the same way.
func ValidateAdvancedQuery(q AdvancedQuery) error {
	if isExtendedQueryKind(q.Kind) {
		if q.Depth < 0 || q.Depth > 64 {
			return fmt.Errorf("depth must be in 0..64, got %d", q.Depth)
		}
	} else if q.Kind == QueryAskEvidence {
		// ask ranks by PageRank over the whole graph; it takes no depth, and
		// a depth the producer would ignore is a bound the caller believes in
		// and nothing enforces.
		if q.Depth != 0 {
			return fmt.Errorf("ask_evidence takes no depth, got %d", q.Depth)
		}
	} else if q.Depth < 1 || q.Depth > 64 {
		return fmt.Errorf("depth must be in 1..64, got %d", q.Depth)
	}
	if q.Budget < 0 || q.Budget > 1_000_000 {
		return fmt.Errorf("budget must be zero (configured default) or in 1..1000000, got %d", q.Budget)
	}
	if math.IsNaN(q.MinConfidence) || math.IsInf(q.MinConfidence, 0) || q.MinConfidence < 0 || q.MinConfidence > 1 {
		return fmt.Errorf("min_confidence must be in 0..1, got %g", q.MinConfidence)
	}
	if q.MinRung != "" && q.MinRung != "deterministic" && q.MinRung != "high" && q.MinRung != "speculative" {
		return fmt.Errorf("unknown min_rung %q", q.MinRung)
	}
	if len(q.Query) > 4096 || len(q.To) > 4096 {
		return fmt.Errorf("query endpoints must be at most 4096 bytes")
	}
	if q.Limit < 0 || q.Limit > maxCypherLimit {
		return fmt.Errorf("limit must be in 0..%d, got %d", maxCypherLimit, q.Limit)
	}

	switch q.Kind {
	case QueryExplore:
		if q.Query == "" {
			return fmt.Errorf("explore query is empty")
		}
	case QueryImpact:
		if q.Query == "" {
			return fmt.Errorf("impact target is empty")
		}
	case QueryTrace:
		if q.Query == "" || q.To == "" {
			return fmt.Errorf("trace requires from and to")
		}
	case QueryAskEvidence:
		if strings.TrimSpace(q.Query) == "" {
			return fmt.Errorf("ask_evidence question is empty")
		}
	case QueryAffected:
		if len(q.Targets) == 0 || len(q.Targets) > 128 {
			return fmt.Errorf("affected requires 1..128 targets, got %d", len(q.Targets))
		}
		for _, target := range q.Targets {
			if target == "" || len(target) > 4096 {
				return fmt.Errorf("affected targets must be 1..4096 bytes each")
			}
		}
	case QueryBlast:
		since := strings.TrimSpace(q.Since)
		at := strings.TrimSpace(q.At)
		if err := validateSafeToken("since", since, false); err != nil {
			return err
		}
		if err := validateSafeToken("at", at, false); err != nil {
			return err
		}
		if since == "" && at == "" {
			return fmt.Errorf("blast requires since or at")
		}
		if since != "" && at != "" {
			return fmt.Errorf("blast accepts either since or at, not both")
		}
	case QuerySuspects:
		if err := validateSafeToken("query", q.Query, false); err != nil {
			return err
		}
		if err := validateSafeToken("since", q.Since, false); err != nil {
			return err
		}
		if strings.TrimSpace(q.Query) == "" || strings.TrimSpace(q.Since) == "" {
			return fmt.Errorf("suspects requires query (symptom) and since")
		}
	case QuerySkeleton:
		file := strings.TrimSpace(q.File)
		if file == "" {
			file = strings.TrimSpace(q.Query)
		}
		if err := validateSafeToken("file", file, false); err != nil {
			return err
		}
		if file == "" {
			return fmt.Errorf("skeleton requires file (or query)")
		}
	case QueryLiterals:
		if err := validateSafeToken("query", q.Query, true); err != nil {
			return err
		}
		if strings.TrimSpace(q.Query) == "" {
			return fmt.Errorf("literals requires query")
		}
	case QueryDocDrift:
		if len(q.Targets) > 64 {
			return fmt.Errorf("doc_drift accepts at most 64 targets, got %d", len(q.Targets))
		}
		for _, target := range q.Targets {
			if err := validateSafeToken("targets", target, false); err != nil {
				return err
			}
			if len(target) > 4096 {
				return fmt.Errorf("doc_drift targets must be at most 4096 bytes each")
			}
		}
	case QueryRoutes:
		filter := strings.TrimSpace(q.Filter)
		if filter == "" {
			filter = strings.TrimSpace(q.Query)
		}
		if err := validateSafeToken("filter", filter, false); err != nil {
			return err
		}
	case QueryAPIImpact:
		route := strings.TrimSpace(q.Route)
		if route == "" {
			route = strings.TrimSpace(q.Query)
		}
		if err := validateSafeToken("route", route, false); err != nil {
			return err
		}
		if route == "" {
			return fmt.Errorf("api_impact requires route (or query)")
		}
	case QueryCypher:
		if err := validateSafeToken("query", q.Query, false); err != nil {
			return err
		}
		if strings.TrimSpace(q.Query) == "" {
			return fmt.Errorf("cypher requires query")
		}
	case QueryPreview:
		if err := validateSafeToken("file", q.File, false); err != nil {
			return err
		}
		if strings.TrimSpace(q.File) == "" {
			return fmt.Errorf("preview requires file")
		}
		if q.Content == "" {
			return fmt.Errorf("preview requires content")
		}
		if !utf8.ValidString(q.Content) || strings.ContainsRune(q.Content, 0) {
			return fmt.Errorf("content contains invalid Unicode or NUL")
		}
		if len(q.Content) > maxPreviewContentBytes {
			return fmt.Errorf("preview content exceeds %d bytes", maxPreviewContentBytes)
		}
	default:
		return fmt.Errorf("unsupported advanced query %q", q.Kind)
	}
	return nil
}

func (c *Client) Advanced(ctx context.Context, q AdvancedQuery) (AdvancedResult, error) {
	if err := ValidateAdvancedQuery(q); err != nil {
		return AdvancedResult{}, err
	}
	timeout := c.Timeout
	if timeout <= 0 {
		timeout = 30 * time.Second
	}
	ctx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()
	budget := q.Budget
	if budget == 0 {
		budget = c.Budget
	}
	if budget < 1 || budget > 1_000_000 {
		return AdvancedResult{}, fmt.Errorf("budget must be in 1..1000000, got %d", budget)
	}

	// Single warm MCP round-trip: every MCP tool response under host contract
	// v2 carries atomic snapshot metadata (`db_path`, `generation_id`,
	// `is_fresh`, `host_contract_version`, schema readiness), eliminating the
	// three-call `status` + query + `status` bracketing.
	if res, handled, err := c.advancedWarmMCP(ctx, q, budget); handled {
		if err != nil {
			return AdvancedResult{}, err
		}
		if err := validateAdvancedEnvelope(q.Kind, res.Data); err != nil {
			return AdvancedResult{}, err
		}
		return res, nil
	}

	// CLI fallback for non-warm clients (or binaries without MCP support).
	args, stdinContent := buildAdvancedCLIArgs(q, budget)

	statusCtx := withCLIStatus(ctx)
	before, err := c.Status(statusCtx)
	if err != nil {
		return AdvancedResult{}, fmt.Errorf("check %s readiness: %w", q.Kind, err)
	}
	if err := validateAdvancedStatus(before, q.Kind); err != nil {
		return AdvancedResult{}, err
	}

	var data json.RawMessage
	if q.Kind == QueryPreview {
		data, err = c.runCLIWithStdin(ctx, timeout, stdinContent, args...)
	} else {
		_, err = c.decode(ctx, &data, c.Timeout, args...)
	}
	if err != nil {
		return AdvancedResult{}, err
	}
	if err := validateAdvancedEnvelope(q.Kind, data); err != nil {
		return AdvancedResult{}, err
	}
	status, err := c.Status(statusCtx)
	if err != nil {
		return AdvancedResult{}, fmt.Errorf("qualify %s result with index status: %w", q.Kind, err)
	}
	if err := validateAdvancedStatus(status, q.Kind); err != nil {
		return AdvancedResult{}, err
	}
	if status.DBPath != before.DBPath || status.GenerationID != before.GenerationID {
		return AdvancedResult{}, fmt.Errorf("devmap index changed during %s (before db=%q generation=%d; after db=%q generation=%d); the answer cannot be qualified atomically",
			q.Kind, before.DBPath, before.GenerationID, status.DBPath, status.GenerationID)
	}
	return AdvancedResult{Data: data, Index: status}, nil
}

func buildAdvancedCLIArgs(q AdvancedQuery, budget int) (args []string, stdinContent string) {
	switch q.Kind {
	case QueryExplore:
		return []string{
			"explore", "--budget", strconv.Itoa(budget), "--depth", strconv.Itoa(q.Depth),
			"--min-confidence", strconv.FormatFloat(q.MinConfidence, 'g', -1, 64), "--", q.Query,
		}, ""
	case QueryImpact:
		out := []string{"impact", "--budget", strconv.Itoa(budget), "--depth", strconv.Itoa(q.Depth)}
		if q.MinRung != "" {
			out = append(out, "--min-rung", q.MinRung)
		}
		return append(out, "--", q.Query), ""
	case QueryTrace:
		out := []string{"trace", "--budget", strconv.Itoa(budget), "--depth", strconv.Itoa(q.Depth)}
		if q.MinRung != "" {
			out = append(out, "--min-rung", q.MinRung)
		}
		return append(out, "--", q.Query, q.To), ""
	case QueryAffected:
		out := []string{
			"affected", "--budget", strconv.Itoa(budget), "--depth", strconv.Itoa(q.Depth),
			"--min-confidence", strconv.FormatFloat(q.MinConfidence, 'g', -1, 64), "--",
		}
		return append(out, q.Targets...), ""
	case QueryAskEvidence:
		out := []string{"ask", "--evidence", "--budget", strconv.Itoa(budget)}
		if q.MinConfidence > 0 {
			out = append(out, "--min-confidence", strconv.FormatFloat(q.MinConfidence, 'g', -1, 64))
		}
		return append(out, "--", q.Query), ""
	case QueryBlast:
		out := []string{"blast"}
		if since := strings.TrimSpace(q.Since); since != "" {
			out = append(out, "--since", since)
		}
		if at := strings.TrimSpace(q.At); at != "" {
			out = append(out, "--at", at)
		}
		if q.Depth > 0 {
			out = append(out, "--depth", strconv.Itoa(q.Depth))
		}
		return out, ""
	case QuerySuspects:
		out := []string{"suspects", "--since", strings.TrimSpace(q.Since)}
		if q.Depth > 0 {
			out = append(out, "--depth", strconv.Itoa(q.Depth))
		}
		return append(out, strings.TrimSpace(q.Query)), ""
	case QuerySkeleton:
		file := strings.TrimSpace(q.File)
		if file == "" {
			file = strings.TrimSpace(q.Query)
		}
		return []string{"skeleton", "--budget", strconv.Itoa(budget), file}, ""
	case QueryLiterals:
		out := []string{"literals"}
		if q.Exact {
			out = append(out, "--exact")
		}
		return append(out, "--budget", strconv.Itoa(budget), "--", strings.TrimSpace(q.Query)), ""
	case QueryDocDrift:
		out := []string{"doc-drift", "--budget", strconv.Itoa(budget)}
		return append(out, q.Targets...), ""
	case QueryRoutes:
		filter := strings.TrimSpace(q.Filter)
		if filter == "" {
			filter = strings.TrimSpace(q.Query)
		}
		out := []string{"routes"}
		if filter != "" {
			out = append(out, "--filter", filter)
		}
		return out, ""
	case QueryAPIImpact:
		route := strings.TrimSpace(q.Route)
		if route == "" {
			route = strings.TrimSpace(q.Query)
		}
		return []string{"api-impact", route}, ""
	case QueryCypher:
		out := []string{"cypher"}
		if q.Limit > 0 {
			out = append(out, "--limit", strconv.Itoa(q.Limit))
		}
		return append(out, strings.TrimSpace(q.Query)), ""
	case QueryPreview:
		out := []string{"preview", "--file", strings.TrimSpace(q.File), "--content", "-", "--budget", strconv.Itoa(budget)}
		if q.MinConfidence > 0 {
			out = append(out, "--min-confidence", strconv.FormatFloat(q.MinConfidence, 'f', -1, 64))
		}
		return out, q.Content
	default:
		return nil, ""
	}
}

func (c *Client) runCLIWithStdin(ctx context.Context, timeout time.Duration, stdinContent string, args ...string) (json.RawMessage, error) {
	if c.Binary == "" {
		return nil, fmt.Errorf("no devmap binary configured")
	}
	if timeout <= 0 {
		timeout = 30 * time.Second
	}
	runCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	fullArgs := append([]string{"--json"}, args...)
	// #nosec G204 -- c.Binary is the operator-configured devmap binary; args are validated above.
	cmd := exec.CommandContext(runCtx, c.Binary, fullArgs...)
	proc.ConfigureGroup(cmd)
	cmd.Dir = c.Root
	cmd.WaitDelay = 2 * time.Second
	cmd.Stdin = strings.NewReader(stdinContent)
	outLimit := c.maxOutput
	if outLimit <= 0 {
		outLimit = defaultMaxOutput
	}
	errLimit := c.maxStderr
	if errLimit <= 0 {
		errLimit = defaultMaxStderr
	}
	stdout := &proc.CappedBuffer{Limit: outLimit}
	stderr := &proc.CappedBuffer{Limit: errLimit}
	cmd.Stdout = stdout
	cmd.Stderr = stderr
	var returned atomic.Bool
	runErr, timedOut := proc.RunBoundedWithCleanup(runCtx, func() error {
		defer returned.Store(true)
		return cmd.Run()
	})
	if timedOut {
		if returned.Load() {
			return nil, fmt.Errorf("devmap %s was cancelled or passed its %s deadline; the child was stopped and reaped: %w",
				args[0], timeout, runCtx.Err())
		}
		return nil, fmt.Errorf("devmap %s did not return within %s and its child was not reaped within the cleanup wait (the process could not be started or reaped): %w",
			args[0], timeout, runCtx.Err())
	}
	if runErr != nil {
		detail := strings.TrimSpace(stderr.String())
		if detail == "" {
			detail = strings.TrimSpace(stdout.String())
		}
		if detail != "" {
			return nil, fmt.Errorf("devmap %s failed: %w: %s", args[0], runErr, detail)
		}
		return nil, fmt.Errorf("devmap %s failed: %w", args[0], runErr)
	}
	if stdout.Overflowed() {
		return nil, fmt.Errorf("devmap %s failed: %w", args[0], errCapped)
	}
	raw := bytes.TrimSpace(stdout.Bytes())
	if !json.Valid(raw) {
		return nil, fmt.Errorf("devmap %s returned invalid JSON", args[0])
	}
	return json.RawMessage(append([]byte(nil), raw...)), nil
}

// ValidateAdvancedResult checks an interchangeable adapter's success value at
// the module boundary. A nil status or a payload lacking the producer's
// completeness envelope is a dependency contract failure, never ok:true.
func ValidateAdvancedResult(kind QueryKind, result AdvancedResult) error {
	if err := validateAdvancedStatus(result.Index, kind); err != nil {
		return fmt.Errorf("devmap %s adapter returned incompatible index status: %w", kind, err)
	}
	return validateAdvancedEnvelope(kind, result.Data)
}

func validateAdvancedEnvelope(kind QueryKind, data json.RawMessage) error {
	trimmed := bytes.TrimSpace(data)
	if len(trimmed) == 0 || trimmed[0] != '{' {
		return fmt.Errorf("devmap %s did not return a JSON object; completeness fields cannot be qualified", kind)
	}
	var top map[string]json.RawMessage
	if err := json.Unmarshal(trimmed, &top); err != nil || top == nil {
		return fmt.Errorf("devmap %s did not return a JSON object", kind)
	}
	if isExtendedQueryKind(kind) {
		return nil
	}
	var envelope json.RawMessage
	switch kind {
	case QueryExplore:
		envelope = top["definitions"]
		if !rawJSONObject(top["blast_radius"]) {
			return fmt.Errorf("devmap explore envelope lacks object blast_radius completeness data")
		}
		var blast map[string]json.RawMessage
		if err := json.Unmarshal(top["blast_radius"], &blast); err != nil {
			return fmt.Errorf("devmap explore blast_radius is malformed: %w", err)
		}
		if err := validateCountedEnvelope(kind, "blast_radius.layers", blast["layers"]); err != nil {
			return err
		}
	case QueryImpact, QueryTrace:
		envelope = trimmed
	case QueryAskEvidence:
		// The pack's ranked hits are under files, not items, and its counts
		// are of units (see validateAskPack). related_tests is a counted
		// envelope of its own and is checked as one.
		if err := validateAskPack(kind, trimmed); err != nil {
			return err
		}
		if raw, ok := top["related_tests"]; ok {
			return validateCountedEnvelope(kind, "related_tests", raw)
		}
		return nil
	case QueryAffected:
		envelope = top["tests"]
		if !rawJSONArray(top["targets"]) || !rawJSONObject(top["blast_radius"]) {
			return fmt.Errorf("devmap affected envelope lacks targets or blast_radius completeness data")
		}
		var blast map[string]json.RawMessage
		if err := json.Unmarshal(top["blast_radius"], &blast); err != nil {
			return fmt.Errorf("devmap affected blast_radius is malformed: %w", err)
		}
		if err := validateCountedEnvelope(kind, "blast_radius.layers", blast["layers"]); err != nil {
			return err
		}
	default:
		return fmt.Errorf("unsupported advanced query %q", kind)
	}
	return validateCountedEnvelope(kind, "result", envelope)
}

func validateCountedEnvelope(kind QueryKind, section string, envelope json.RawMessage) error {
	var list struct {
		Items json.RawMessage `json:"items"`
	}
	if err := json.Unmarshal(envelope, &list); err != nil || !rawJSONArray(list.Items) {
		return fmt.Errorf("devmap %s %s lacks required completeness fields items, resolution, shown, total, hidden, truncated, or tokens_used", kind, section)
	}
	var items []json.RawMessage
	if err := json.Unmarshal(list.Items, &items); err != nil {
		return fmt.Errorf("devmap %s %s items are not an array", kind, section)
	}
	return validateCounts(kind, section, envelope, len(items))
}

// validateAskPack checks an evidence pack. It ranks files but counts units:
// shown is the number of units across the files it shows, not the number of
// files — measured against devmap 0.2.5, where three files carried four units
// and shown said four. Counting files would refuse every real answer.
func validateAskPack(kind QueryKind, envelope json.RawMessage) error {
	var pack struct {
		Files json.RawMessage `json:"files"`
	}
	if err := json.Unmarshal(envelope, &pack); err != nil || !rawJSONArray(pack.Files) {
		return fmt.Errorf("devmap %s result lacks required completeness fields files, resolution, shown, total, hidden, truncated, or tokens_used", kind)
	}
	var files []struct {
		Units []json.RawMessage `json:"units"`
	}
	if err := json.Unmarshal(pack.Files, &files); err != nil {
		return fmt.Errorf("devmap %s files are not an array of files with units", kind)
	}
	units := 0
	for _, file := range files {
		units += len(file.Units)
	}
	return validateCounts(kind, "result", envelope, units)
}

// validateCounts checks a completeness envelope's counts against the number of
// entries it actually carries.
func validateCounts(kind QueryKind, section string, envelope json.RawMessage, carried int) error {
	var counts struct {
		Resolution json.RawMessage `json:"resolution"`
		Shown      *int            `json:"shown"`
		Total      *int            `json:"total"`
		Hidden     *int            `json:"hidden"`
		Truncated  *bool           `json:"truncated"`
		TokensUsed *int            `json:"tokens_used"`
	}
	if err := json.Unmarshal(envelope, &counts); err != nil || !rawResolution(counts.Resolution) ||
		counts.Shown == nil || counts.Total == nil || counts.Hidden == nil || counts.Truncated == nil || counts.TokensUsed == nil {
		return fmt.Errorf("devmap %s %s lacks required completeness fields items, resolution, shown, total, hidden, truncated, or tokens_used", kind, section)
	}
	if *counts.Shown < 0 || *counts.Total < 0 || *counts.Hidden < 0 || *counts.Shown > *counts.Total ||
		*counts.TokensUsed < 0 || *counts.Shown != carried ||
		*counts.Hidden != *counts.Total-*counts.Shown || *counts.Truncated != (*counts.Hidden > 0) {
		return fmt.Errorf("devmap %s %s carries impossible completeness counts", kind, section)
	}
	return nil
}

func rawJSONObject(raw json.RawMessage) bool {
	trimmed := bytes.TrimSpace(raw)
	return len(trimmed) > 0 && trimmed[0] == '{'
}

func rawJSONArray(raw json.RawMessage) bool {
	trimmed := bytes.TrimSpace(raw)
	return len(trimmed) > 0 && trimmed[0] == '['
}

func rawResolution(raw json.RawMessage) bool {
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 {
		return false
	}
	switch trimmed[0] {
	case '"':
		var value string
		return json.Unmarshal(trimmed, &value) == nil && strings.TrimSpace(value) != ""
	case '{':
		var value map[string]json.RawMessage
		return json.Unmarshal(trimmed, &value) == nil && len(value) > 0
	default:
		return false
	}
}

func validateAdvancedStatus(status *Status, kind QueryKind) error {
	if status == nil {
		return fmt.Errorf("devmap status is missing")
	}
	if status.HostContractVersion != HostContractVersion {
		return fmt.Errorf("devmap host contract %d is unsupported; this build requires %d (upgrade the devmap binary)",
			status.HostContractVersion, HostContractVersion)
	}
	// The versioned host contract owns compatibility. Schema numbers and the
	// relation string are diagnostics; treating exact equality as the contract
	// would reject a future v2 producer that explicitly advertises a compatible
	// additive reader.
	if !status.ReaderReady || !status.QueryReady {
		return fmt.Errorf("devmap query is not ready (schema_relation=%q reader_ready=%t query_ready=%t)",
			status.SchemaRelation, status.ReaderReady, status.QueryReady)
	}
	if strings.TrimSpace(status.DBPath) == "" || status.GenerationID <= 0 {
		return fmt.Errorf("devmap status lacks a concrete snapshot identity (db_path=%q generation_id=%d)",
			status.DBPath, status.GenerationID)
	}
	available, ok := status.Capabilities[string(kind)].(bool)
	if !ok || !available {
		return fmt.Errorf("devmap did not advertise capability %q; this operation is unavailable", kind)
	}
	return nil
}
