package devmap

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"math"
	"strconv"
	"strings"
	"time"
	"unicode/utf8"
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

	// Extended query kinds beyond the core 5 AdvancedQuery operations.
	QueryBlast     QueryKind = "blast"
	QuerySuspects  QueryKind = "suspects"
	QuerySkeleton  QueryKind = "skeleton"
	QueryLiterals  QueryKind = "literals"
	QueryDocDrift  QueryKind = "doc_drift"
	QueryRoutes    QueryKind = "routes"
	QueryAPIImpact QueryKind = "api_impact"
	QueryCypher    QueryKind = "cypher"
	QueryPreview   QueryKind = "preview"

	maxExtendedPreviewBytes = 512 << 10
	maxExtendedLimit        = 500
	maxExtendedTargets      = 128
)

// IsExtendedQueryKind reports whether kind is one of the 9 extended DevMap
// query operations.
func IsExtendedQueryKind(kind QueryKind) bool {
	switch kind {
	case QueryBlast, QuerySuspects, QuerySkeleton, QueryLiterals,
		QueryDocDrift, QueryRoutes, QueryAPIImpact, QueryCypher, QueryPreview:
		return true
	default:
		return false
	}
}

// ExtendedQuery carries validated arguments for the 9 extended DevMap
// operations beyond the core 5 AdvancedQuery kinds.
type ExtendedQuery struct {
	Kind          QueryKind
	Query         string
	Targets       []string
	Depth         int
	Budget        int
	MinConfidence float64
	Since         string
	At            string
	File          string
	Content       string
	Route         string
	Filter        string
	Exact         bool
	Limit         int
}

// AdvancedQuery is the bounded, typed subset of devmap's graph API exposed to
// embedding hosts. It deliberately cannot name an arbitrary subprocess command.
type AdvancedQuery struct {
	Kind          QueryKind
	Query         string
	To            string
	Targets       []string
	Depth         int
	Budget        int
	MinConfidence float64
	MinRung       string
}

// AdvancedResult preserves the producer's complete JSON envelope and pairs it
// with the observed post-query index/schema report. Advanced verifies matching
// store identity and generation before and after the query; it does not claim a
// database transaction spans the subprocess calls.
type AdvancedResult struct {
	Data  json.RawMessage `json:"data"`
	Index *Status         `json:"index"`
}

// ValidateAdvancedQuery validates host-controlled query fields without
// invoking a dependency. A zero budget is valid and means the client's
// configured default; all other bounds are complete here so every adapter can
// classify caller errors the same way.
func ValidateAdvancedQuery(q AdvancedQuery) error {
	if q.Kind == QueryAskEvidence {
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

	args := []string{string(q.Kind), "--budget", strconv.Itoa(budget), "--depth", strconv.Itoa(q.Depth)}
	if q.Kind == QueryAskEvidence {
		args = []string{"ask", "--evidence", "--budget", strconv.Itoa(budget)}
	}
	switch q.Kind {
	case QueryExplore:
		args = append(args, "--min-confidence", strconv.FormatFloat(q.MinConfidence, 'g', -1, 64), "--", q.Query)
	case QueryImpact:
		if q.MinRung != "" {
			args = append(args, "--min-rung", q.MinRung)
		}
		args = append(args, "--", q.Query)
	case QueryTrace:
		if q.MinRung != "" {
			args = append(args, "--min-rung", q.MinRung)
		}
		args = append(args, "--", q.Query, q.To)
	case QueryAffected:
		args = append(args, "--min-confidence", strconv.FormatFloat(q.MinConfidence, 'g', -1, 64), "--")
		args = append(args, q.Targets...)
	case QueryAskEvidence:
		// MinConfidence zero means the producer's default (the deterministic
		// rung), not "every speculative edge": an unset float is not a choice.
		if q.MinConfidence > 0 {
			args = append(args, "--min-confidence", strconv.FormatFloat(q.MinConfidence, 'g', -1, 64))
		}
		args = append(args, "--", q.Query)
	}

	statusCtx := withCLIStatus(ctx)
	before, err := c.Status(statusCtx)
	if err != nil {
		return AdvancedResult{}, fmt.Errorf("check %s readiness: %w", q.Kind, err)
	}
	if err := validateAdvancedStatus(before, q.Kind); err != nil {
		return AdvancedResult{}, err
	}

	var data json.RawMessage
	if _, err := c.decode(ctx, &data, c.Timeout, args...); err != nil {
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
	if status.HostContractVersion != 1 {
		return fmt.Errorf("devmap host contract %d is unsupported; this build requires 1", status.HostContractVersion)
	}
	// The versioned host contract owns compatibility. Schema numbers and the
	// relation string are diagnostics; treating exact equality as the contract
	// would reject a future v1 producer that explicitly advertises a compatible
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

func safeExtendedToken(name, value string, allowLeadingDash bool) (string, error) {
	trimmed := strings.TrimSpace(value)
	if trimmed == "" {
		return "", nil
	}
	if !utf8.ValidString(trimmed) || strings.ContainsRune(trimmed, 0) {
		return "", fmt.Errorf("%s contains invalid Unicode or NUL", name)
	}
	if !allowLeadingDash && strings.HasPrefix(trimmed, "-") {
		return "", fmt.Errorf("%s must not start with '-'", name)
	}
	if len(trimmed) > 4096 {
		return "", fmt.Errorf("%s must be at most 4096 bytes", name)
	}
	return trimmed, nil
}

func normalizeExtendedQuery(q ExtendedQuery) (ExtendedQuery, error) {
	if q.Depth < 0 || q.Depth > 64 {
		return ExtendedQuery{}, fmt.Errorf("depth must be in 0..64, got %d", q.Depth)
	}
	if q.Budget < 0 || q.Budget > 1_000_000 {
		return ExtendedQuery{}, fmt.Errorf("budget must be zero (default) or in 1..1000000, got %d", q.Budget)
	}
	if q.Limit < 0 || q.Limit > maxExtendedLimit {
		return ExtendedQuery{}, fmt.Errorf("limit must be in 0..%d, got %d", maxExtendedLimit, q.Limit)
	}
	if math.IsNaN(q.MinConfidence) || math.IsInf(q.MinConfidence, 0) || q.MinConfidence < 0 || q.MinConfidence > 1 {
		return ExtendedQuery{}, fmt.Errorf("min_confidence must be in 0..1, got %g", q.MinConfidence)
	}
	if len(q.Targets) > maxExtendedTargets {
		return ExtendedQuery{}, fmt.Errorf("at most %d targets may be given, got %d", maxExtendedTargets, len(q.Targets))
	}

	out := ExtendedQuery{
		Kind:          q.Kind,
		Depth:         q.Depth,
		Budget:        q.Budget,
		MinConfidence: q.MinConfidence,
		Exact:         q.Exact,
		Limit:         q.Limit,
	}
	var err error
	if out.Query, err = safeExtendedToken("query", q.Query, q.Kind == QueryLiterals); err != nil {
		return ExtendedQuery{}, err
	}
	if out.Since, err = safeExtendedToken("since", q.Since, false); err != nil {
		return ExtendedQuery{}, err
	}
	if out.At, err = safeExtendedToken("at", q.At, false); err != nil {
		return ExtendedQuery{}, err
	}
	if out.File, err = safeExtendedToken("file", q.File, false); err != nil {
		return ExtendedQuery{}, err
	}
	if out.Route, err = safeExtendedToken("route", q.Route, false); err != nil {
		return ExtendedQuery{}, err
	}
	if out.Filter, err = safeExtendedToken("filter", q.Filter, false); err != nil {
		return ExtendedQuery{}, err
	}
	for _, target := range q.Targets {
		tok, err := safeExtendedToken("targets", target, false)
		if err != nil {
			return ExtendedQuery{}, err
		}
		if tok != "" {
			out.Targets = append(out.Targets, tok)
		}
	}
	if q.Content != "" {
		if !utf8.ValidString(q.Content) || strings.ContainsRune(q.Content, 0) {
			return ExtendedQuery{}, fmt.Errorf("content contains invalid Unicode or NUL")
		}
		if len(q.Content) > maxExtendedPreviewBytes {
			return ExtendedQuery{}, fmt.Errorf("content exceeds %d bytes", maxExtendedPreviewBytes)
		}
		out.Content = q.Content
	}

	switch out.Kind {
	case QueryBlast:
		if out.Since == "" && out.At == "" {
			return ExtendedQuery{}, fmt.Errorf("blast requires since or at")
		}
		if out.Since != "" && out.At != "" {
			return ExtendedQuery{}, fmt.Errorf("blast accepts either since or at, not both")
		}
	case QuerySuspects:
		if out.Query == "" {
			return ExtendedQuery{}, fmt.Errorf("suspects requires query (symptom)")
		}
		if out.Since == "" {
			return ExtendedQuery{}, fmt.Errorf("suspects requires since")
		}
	case QuerySkeleton:
		if out.File == "" {
			out.File = out.Query
		}
		if out.File == "" {
			return ExtendedQuery{}, fmt.Errorf("skeleton requires file (or query)")
		}
	case QueryLiterals:
		if out.Query == "" {
			return ExtendedQuery{}, fmt.Errorf("literals requires query")
		}
	case QueryDocDrift:
		// Optional targets and budget.
	case QueryRoutes:
		if out.Filter == "" {
			out.Filter = out.Query
		}
	case QueryAPIImpact:
		if out.Route == "" {
			out.Route = out.Query
		}
		if out.Route == "" {
			return ExtendedQuery{}, fmt.Errorf("api_impact requires route (or query)")
		}
	case QueryCypher:
		if out.Query == "" {
			return ExtendedQuery{}, fmt.Errorf("cypher requires query")
		}
	case QueryPreview:
		if out.File == "" {
			return ExtendedQuery{}, fmt.Errorf("preview requires file")
		}
		if out.Content == "" {
			return ExtendedQuery{}, fmt.Errorf("preview requires candidate content")
		}
	default:
		return ExtendedQuery{}, fmt.Errorf("unsupported extended query %q", out.Kind)
	}
	return out, nil
}

// ValidateExtendedQuery validates host-controlled fields for an extended DevMap
// query without spawning a subprocess.
func ValidateExtendedQuery(q ExtendedQuery) error {
	_, err := normalizeExtendedQuery(q)
	return err
}

// ExtendedQueryArgs validates q and returns the devmap subcommand arguments
// (excluding the global --json flag, which invoke prepends) and optional stdin
// payload for preview.
func ExtendedQueryArgs(q ExtendedQuery) ([]string, []byte, error) {
	norm, err := normalizeExtendedQuery(q)
	if err != nil {
		return nil, nil, err
	}
	switch norm.Kind {
	case QueryBlast:
		args := []string{"blast"}
		if norm.Since != "" {
			args = append(args, "--since", norm.Since)
		}
		if norm.At != "" {
			args = append(args, "--at", norm.At)
		}
		if norm.Depth > 0 {
			args = append(args, "--depth", strconv.Itoa(norm.Depth))
		}
		return args, nil, nil
	case QuerySuspects:
		args := []string{"suspects", "--since", norm.Since}
		if norm.Depth > 0 {
			args = append(args, "--depth", strconv.Itoa(norm.Depth))
		}
		return append(args, norm.Query), nil, nil
	case QuerySkeleton:
		args := []string{"skeleton"}
		if norm.Budget > 0 {
			args = append(args, "--budget", strconv.Itoa(norm.Budget))
		}
		return append(args, norm.File), nil, nil
	case QueryLiterals:
		args := []string{"literals"}
		if norm.Exact {
			args = append(args, "--exact")
		}
		if norm.Budget > 0 {
			args = append(args, "--budget", strconv.Itoa(norm.Budget))
		}
		return append(args, "--", norm.Query), nil, nil
	case QueryDocDrift:
		args := []string{"doc-drift"}
		if norm.Budget > 0 {
			args = append(args, "--budget", strconv.Itoa(norm.Budget))
		}
		return append(args, norm.Targets...), nil, nil
	case QueryRoutes:
		args := []string{"routes"}
		if norm.Filter != "" {
			args = append(args, "--filter", norm.Filter)
		}
		return args, nil, nil
	case QueryAPIImpact:
		return []string{"api-impact", norm.Route}, nil, nil
	case QueryCypher:
		args := []string{"cypher"}
		if norm.Limit > 0 {
			args = append(args, "--limit", strconv.Itoa(norm.Limit))
		}
		return append(args, norm.Query), nil, nil
	case QueryPreview:
		args := []string{"preview", "--file", norm.File, "--content", "-"}
		if norm.Budget > 0 {
			args = append(args, "--budget", strconv.Itoa(norm.Budget))
		}
		if norm.MinConfidence > 0 {
			args = append(args, "--min-confidence", strconv.FormatFloat(norm.MinConfidence, 'f', -1, 64))
		}
		return args, []byte(norm.Content), nil
	default:
		return nil, nil, fmt.Errorf("unsupported extended query %q", norm.Kind)
	}
}

// Extended executes one of the 9 extended DevMap subcommands after verifying
// that devmap status advertises the corresponding capability in
// kernel_capabilities() and that the index snapshot remains stable across the
// invocation.
func (c *Client) Extended(ctx context.Context, q ExtendedQuery) (AdvancedResult, error) {
	args, stdin, err := ExtendedQueryArgs(q)
	if err != nil {
		return AdvancedResult{}, err
	}
	timeout := c.Timeout
	if timeout <= 0 {
		timeout = 30 * time.Second
	}
	ctx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	statusCtx := withCLIStatus(ctx)
	before, err := c.Status(statusCtx)
	if err != nil {
		return AdvancedResult{}, fmt.Errorf("check %s readiness: %w", q.Kind, err)
	}
	if err := validateAdvancedStatus(before, q.Kind); err != nil {
		return AdvancedResult{}, err
	}

	out, err := c.invoke(ctx, timeout, stdin, args...)
	if err != nil {
		return AdvancedResult{}, err
	}
	if out.runErr != nil {
		return AdvancedResult{}, out.failure(string(q.Kind))
	}
	raw := bytes.TrimSpace(out.stdout)
	if err := validateExtendedEnvelope(q.Kind, raw); err != nil {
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
	return AdvancedResult{
		Data:  json.RawMessage(append([]byte(nil), raw...)),
		Index: status,
	}, nil
}

// ValidateExtendedResult checks an adapter's extended query result at the
// module boundary.
func ValidateExtendedResult(kind QueryKind, result AdvancedResult) error {
	if !IsExtendedQueryKind(kind) {
		return fmt.Errorf("unsupported extended query %q", kind)
	}
	if err := validateAdvancedStatus(result.Index, kind); err != nil {
		return fmt.Errorf("devmap %s adapter returned incompatible index status: %w", kind, err)
	}
	return validateExtendedEnvelope(kind, result.Data)
}

func validateExtendedEnvelope(kind QueryKind, data json.RawMessage) error {
	trimmed := bytes.TrimSpace(data)
	if len(trimmed) == 0 || trimmed[0] != '{' {
		return fmt.Errorf("devmap %s did not return a JSON object", kind)
	}
	var top map[string]json.RawMessage
	if err := json.Unmarshal(trimmed, &top); err != nil || top == nil {
		return fmt.Errorf("devmap %s did not return a JSON object", kind)
	}
	if _, hasErr := top["error"]; hasErr {
		return fmt.Errorf("devmap %s returned an error envelope instead of a result payload", kind)
	}
	return nil
}

// Typed extended query convenience methods that check kernel_capabilities()
// before spawning devmap.

func (c *Client) BlastQuery(ctx context.Context, since, at string, depth int) (AdvancedResult, error) {
	return c.Extended(ctx, ExtendedQuery{Kind: QueryBlast, Since: since, At: at, Depth: depth})
}

func (c *Client) Suspects(ctx context.Context, symptom, since string, depth int) (AdvancedResult, error) {
	return c.Extended(ctx, ExtendedQuery{Kind: QuerySuspects, Query: symptom, Since: since, Depth: depth})
}

func (c *Client) Skeleton(ctx context.Context, file string, budget int) (AdvancedResult, error) {
	return c.Extended(ctx, ExtendedQuery{Kind: QuerySkeleton, File: file, Budget: budget})
}

func (c *Client) Literals(ctx context.Context, query string, exact bool, budget int) (AdvancedResult, error) {
	return c.Extended(ctx, ExtendedQuery{Kind: QueryLiterals, Query: query, Exact: exact, Budget: budget})
}

func (c *Client) DocDrift(ctx context.Context, targets []string, budget int) (AdvancedResult, error) {
	return c.Extended(ctx, ExtendedQuery{Kind: QueryDocDrift, Targets: targets, Budget: budget})
}

func (c *Client) Routes(ctx context.Context, filter string) (AdvancedResult, error) {
	return c.Extended(ctx, ExtendedQuery{Kind: QueryRoutes, Filter: filter})
}

func (c *Client) APIImpact(ctx context.Context, route string) (AdvancedResult, error) {
	return c.Extended(ctx, ExtendedQuery{Kind: QueryAPIImpact, Route: route})
}

func (c *Client) Cypher(ctx context.Context, query string, limit int) (AdvancedResult, error) {
	return c.Extended(ctx, ExtendedQuery{Kind: QueryCypher, Query: query, Limit: limit})
}

func (c *Client) Preview(ctx context.Context, file, content string, budget int, minConfidence float64) (AdvancedResult, error) {
	return c.Extended(ctx, ExtendedQuery{Kind: QueryPreview, File: file, Content: content, Budget: budget, MinConfidence: minConfidence})
}
