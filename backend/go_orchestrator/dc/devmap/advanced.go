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
	// QuerySlicePR is the host-contract capability name for `devmap slice-pr`.
	QuerySlicePR QueryKind = "slice_pr"

	// Extended DevMap query kinds routed through Client.Advanced and the warm
	// MCP session (with bounded CLI fallback).
	QueryBlast     QueryKind = "blast"
	QuerySuspects  QueryKind = "suspects"
	QuerySkeleton  QueryKind = "skeleton"
	QueryLiterals  QueryKind = "literals"
	QueryDocDrift  QueryKind = "doc_drift"
	QueryRoutes    QueryKind = "routes"
	QueryAPIImpact QueryKind = "api_impact"
	QueryCypher    QueryKind = "cypher"
	QueryPreview   QueryKind = "preview"
	QueryAccess    QueryKind = "access"
	QueryWriters   QueryKind = "writers"
	QueryClones    QueryKind = "clones"
	QueryRepoMap   QueryKind = "repo_map"

	maxPreviewContentBytes = 512 << 10
	maxCypherLimit         = 500
	maxDocDriftTargets     = 64

	// QueryDiagnostics returns the unified, diff-scoped structural diagnostics
	// envelope (`devmap diagnostics`) over a single index generation. It takes
	// no traversal depth, so Depth must be zero for it.
	QueryDiagnostics QueryKind = "diagnostics"
)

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
	Since         string
	At            string
	File          string
	Content       string
	Route         string
	Filter        string
	Exact         bool
	Limit         int
}

func isExtendedQueryKind(kind QueryKind) bool {
	switch kind {
	case QueryBlast, QuerySuspects, QuerySkeleton, QueryLiterals,
		QueryDocDrift, QueryRoutes, QueryAPIImpact, QueryCypher, QueryPreview,
		QueryAccess, QueryWriters, QueryClones, QueryRepoMap:
		return true
	default:
		return false
	}
}

func validateSafeToken(name, value string, allowLeadingDash bool) error {
	trimmed := strings.TrimSpace(value)
	if trimmed == "" {
		return nil
	}
	if len(trimmed) > 4096 {
		return fmt.Errorf("%s must be at most 4096 bytes", name)
	}
	if !utf8.ValidString(trimmed) || strings.ContainsRune(trimmed, 0) {
		return fmt.Errorf("%s contains invalid Unicode or NUL", name)
	}
	if !allowLeadingDash && strings.HasPrefix(trimmed, "-") {
		return fmt.Errorf("%s must not start with '-'", name)
	}
	return nil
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
	switch {
	case q.Kind == QueryAskEvidence || q.Kind == QueryDiagnostics:
		// ask ranks by PageRank over the whole graph; it takes no depth, and
		// a depth the producer would ignore is a bound the caller believes in
		// and nothing enforces.
		if q.Depth != 0 {
			return fmt.Errorf("%s takes no depth, got %d", q.Kind, q.Depth)
		}
	case isExtendedQueryKind(q.Kind):
		if q.Depth < 0 || q.Depth > 64 {
			return fmt.Errorf("depth must be in 0..64, got %d", q.Depth)
		}
	default:
		if q.Depth < 1 || q.Depth > 64 {
			return fmt.Errorf("depth must be in 1..64, got %d", q.Depth)
		}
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
	if q.Limit < 0 || q.Limit > maxCypherLimit {
		return fmt.Errorf("limit must be in 0..%d, got %d", maxCypherLimit, q.Limit)
	}
	if len(q.Query) > 4096 || len(q.To) > 4096 {
		return fmt.Errorf("query endpoints must be at most 4096 bytes")
	}
	if isExtendedQueryKind(q.Kind) {
		if err := validateSafeToken("query", q.Query, q.Kind == QueryLiterals); err != nil {
			return err
		}
		if err := validateSafeToken("since", q.Since, false); err != nil {
			return err
		}
		if err := validateSafeToken("at", q.At, false); err != nil {
			return err
		}
		if err := validateSafeToken("file", q.File, false); err != nil {
			return err
		}
		if err := validateSafeToken("route", q.Route, false); err != nil {
			return err
		}
		if err := validateSafeToken("filter", q.Filter, false); err != nil {
			return err
		}
		if q.Content != "" {
			if !utf8.ValidString(q.Content) || strings.ContainsRune(q.Content, 0) {
				return fmt.Errorf("content contains invalid Unicode or NUL")
			}
			if len(q.Content) > maxPreviewContentBytes {
				return fmt.Errorf("preview content exceeds %d bytes", maxPreviewContentBytes)
			}
		}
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
		since, at := strings.TrimSpace(q.Since), strings.TrimSpace(q.At)
		if since == "" && at == "" {
			return fmt.Errorf("blast requires since or at")
		}
		if since != "" && at != "" {
			return fmt.Errorf("blast accepts either since or at, not both")
		}
	case QuerySuspects:
		if strings.TrimSpace(q.Query) == "" {
			return fmt.Errorf("suspects requires query (symptom)")
		}
		if strings.TrimSpace(q.Since) == "" {
			return fmt.Errorf("suspects requires since")
		}
	case QuerySkeleton:
		file := strings.TrimSpace(q.File)
		if file == "" {
			file = strings.TrimSpace(q.Query)
		}
		if file == "" {
			return fmt.Errorf("skeleton requires file (or query)")
		}
	case QueryLiterals:
		if strings.TrimSpace(q.Query) == "" {
			return fmt.Errorf("literals requires query")
		}
	case QueryDocDrift:
		if len(q.Targets) > maxDocDriftTargets {
			return fmt.Errorf("doc_drift accepts at most %d targets, got %d", maxDocDriftTargets, len(q.Targets))
		}
		for _, target := range q.Targets {
			if err := validateSafeToken("targets", target, false); err != nil {
				return err
			}
		}
	case QueryRoutes:
		// Optional filter (or query) and budget.
	case QueryAPIImpact:
		route := strings.TrimSpace(q.Route)
		if route == "" {
			route = strings.TrimSpace(q.Query)
		}
		if route == "" {
			return fmt.Errorf("api_impact requires route (or query)")
		}
	case QueryCypher:
		if strings.TrimSpace(q.Query) == "" {
			return fmt.Errorf("cypher requires query")
		}
	case QueryPreview:
		if strings.TrimSpace(q.File) == "" {
			return fmt.Errorf("preview requires file")
		}
		if q.Content == "" {
			return fmt.Errorf("preview requires content")
		}
	case QueryAccess:
		target := strings.TrimSpace(q.Query)
		if target == "" {
			target = strings.TrimSpace(q.File)
		}
		if target == "" {
			return fmt.Errorf("access requires query (symbol or file)")
		}
	case QueryWriters:
		target := strings.TrimSpace(q.Query)
		if target == "" {
			target = strings.TrimSpace(q.File)
		}
		if target == "" {
			return fmt.Errorf("writers requires query (symbol or field)")
		}
	case QueryClones:
		// Optional file (or query) path filter and budget.
	case QueryRepoMap:
		if len(q.Targets) > maxDocDriftTargets {
			return fmt.Errorf("repo_map accepts at most %d targets, got %d", maxDocDriftTargets, len(q.Targets))
		}
		for _, target := range q.Targets {
			if err := validateSafeToken("targets", target, false); err != nil {
				return err
			}
		}
	case QueryDiagnostics:
		if len(q.Targets) > 256 {
			return fmt.Errorf("diagnostics accepts at most 256 path targets, got %d", len(q.Targets))
		}
		for _, target := range q.Targets {
			if target == "" || len(target) > 4096 {
				return fmt.Errorf("diagnostics targets must be 1..4096 bytes each")
			}
		}
	default:
		return fmt.Errorf("unsupported advanced query %q", q.Kind)
	}
	return nil
}

func advancedCLIArgs(q AdvancedQuery, budget int) (args []string, stdin []byte) {
	switch q.Kind {
	case QueryExplore:
		return []string{"explore", "--budget", strconv.Itoa(budget), "--depth", strconv.Itoa(q.Depth),
			"--min-confidence", strconv.FormatFloat(q.MinConfidence, 'g', -1, 64), "--", q.Query}, nil
	case QueryImpact:
		args = []string{"impact", "--budget", strconv.Itoa(budget), "--depth", strconv.Itoa(q.Depth)}
		if q.MinRung != "" {
			args = append(args, "--min-rung", q.MinRung)
		}
		return append(args, "--", q.Query), nil
	case QueryTrace:
		args = []string{"trace", "--budget", strconv.Itoa(budget), "--depth", strconv.Itoa(q.Depth)}
		if q.MinRung != "" {
			args = append(args, "--min-rung", q.MinRung)
		}
		return append(args, "--", q.Query, q.To), nil
	case QueryAffected:
		args = []string{"affected", "--budget", strconv.Itoa(budget), "--depth", strconv.Itoa(q.Depth),
			"--min-confidence", strconv.FormatFloat(q.MinConfidence, 'g', -1, 64), "--"}
		return append(args, q.Targets...), nil
	case QueryAskEvidence:
		args = []string{"ask", "--evidence", "--budget", strconv.Itoa(budget)}
		// MinConfidence zero means the producer's default (the deterministic
		// rung), not "every speculative edge": an unset float is not a choice.
		if q.MinConfidence > 0 {
			args = append(args, "--min-confidence", strconv.FormatFloat(q.MinConfidence, 'g', -1, 64))
		}
		return append(args, "--", q.Query), nil
	case QueryDiagnostics:
		args = []string{"diagnostics", "--budget", strconv.Itoa(budget)}
		for _, target := range q.Targets {
			args = append(args, "--path", target)
		}
		return args, nil
	case QueryBlast:
		args = []string{"blast"}
		if since := strings.TrimSpace(q.Since); since != "" {
			args = append(args, "--since", since)
		}
		if at := strings.TrimSpace(q.At); at != "" {
			args = append(args, "--at", at)
		}
		if q.Depth > 0 {
			args = append(args, "--depth", strconv.Itoa(q.Depth))
		}
		return args, nil
	case QuerySuspects:
		args = []string{"suspects", "--since", strings.TrimSpace(q.Since)}
		if q.Depth > 0 {
			args = append(args, "--depth", strconv.Itoa(q.Depth))
		}
		return append(args, "--", strings.TrimSpace(q.Query)), nil
	case QuerySkeleton:
		file := strings.TrimSpace(q.File)
		if file == "" {
			file = strings.TrimSpace(q.Query)
		}
		return []string{"skeleton", "--budget", strconv.Itoa(budget), "--", file}, nil
	case QueryLiterals:
		args = []string{"literals"}
		if q.Exact {
			args = append(args, "--exact")
		}
		return append(args, "--budget", strconv.Itoa(budget), "--", strings.TrimSpace(q.Query)), nil
	case QueryDocDrift:
		args = []string{"doc-drift", "--budget", strconv.Itoa(budget)}
		var cleanTargets []string
		for _, target := range q.Targets {
			if tok := strings.TrimSpace(target); tok != "" {
				cleanTargets = append(cleanTargets, tok)
			}
		}
		if len(cleanTargets) > 0 {
			args = append(args, "--")
			args = append(args, cleanTargets...)
		}
		return args, nil
	case QueryRoutes:
		args = []string{"routes", "--budget", strconv.Itoa(budget)}
		filter := strings.TrimSpace(q.Filter)
		if filter == "" {
			filter = strings.TrimSpace(q.Query)
		}
		if filter != "" {
			args = append(args, "--filter", filter)
		}
		return args, nil
	case QueryAPIImpact:
		route := strings.TrimSpace(q.Route)
		if route == "" {
			route = strings.TrimSpace(q.Query)
		}
		return []string{"api-impact", "--", route}, nil
	case QueryCypher:
		args = []string{"cypher"}
		if q.Limit > 0 {
			args = append(args, "--limit", strconv.Itoa(q.Limit))
		}
		return append(args, "--", strings.TrimSpace(q.Query)), nil
	case QueryPreview:
		args = []string{"preview", "--file", strings.TrimSpace(q.File), "--content", "-", "--budget", strconv.Itoa(budget)}
		if q.MinConfidence > 0 {
			args = append(args, "--min-confidence", strconv.FormatFloat(q.MinConfidence, 'g', -1, 64))
		}
		return args, []byte(q.Content)
	case QueryAccess:
		target := strings.TrimSpace(q.Query)
		if target == "" {
			target = strings.TrimSpace(q.File)
		}
		args = []string{"access"}
		if q.Depth > 0 {
			args = append(args, "--depth", strconv.Itoa(q.Depth))
		}
		if q.Budget > 0 {
			args = append(args, "--budget", strconv.Itoa(q.Budget))
		}
		if q.Limit > 0 {
			args = append(args, "--limit", strconv.Itoa(q.Limit))
		}
		return append(args, "--", target), nil
	case QueryWriters:
		target := strings.TrimSpace(q.Query)
		if target == "" {
			target = strings.TrimSpace(q.File)
		}
		args = []string{"writers"}
		if q.Depth > 0 {
			args = append(args, "--depth", strconv.Itoa(q.Depth))
		}
		if q.Budget > 0 {
			args = append(args, "--budget", strconv.Itoa(q.Budget))
		}
		if q.Limit > 0 {
			args = append(args, "--limit", strconv.Itoa(q.Limit))
		}
		return append(args, "--", target), nil
	case QueryClones:
		args = []string{"clones"}
		if q.Budget > 0 {
			args = append(args, "--budget", strconv.Itoa(q.Budget))
		}
		file := strings.TrimSpace(q.File)
		if file == "" {
			file = strings.TrimSpace(q.Query)
		}
		if file != "" {
			args = append(args, "--path", file)
		}
		return args, nil
	case QueryRepoMap:
		args = []string{"repo-map"}
		if q.Budget > 0 {
			args = append(args, "--budget", strconv.Itoa(q.Budget))
		}
		for _, focus := range q.Targets {
			if tok := strings.TrimSpace(focus); tok != "" {
				args = append(args, "--focus-path", tok)
			}
		}
		if q.MinConfidence > 0 {
			args = append(args, "--min-confidence", strconv.FormatFloat(q.MinConfidence, 'g', -1, 64))
		}
		return args, nil
	default:
		return nil, nil
	}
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

	args, stdin := advancedCLIArgs(q, budget)

	statusCtx := withWarmStatus(ctx)
	before, err := c.Status(statusCtx)
	if err != nil {
		return AdvancedResult{}, fmt.Errorf("check %s readiness: %w", q.Kind, err)
	}
	if !isExtendedQueryKind(q.Kind) && before != nil && before.Capabilities == nil {
		// Core kinds require explicit capability advertisement in status; fall
		// back to CLI status if warm MCP status omitted capabilities.
		statusCtx = withCLIStatus(ctx)
		before, err = c.Status(statusCtx)
		if err != nil {
			return AdvancedResult{}, fmt.Errorf("check %s readiness: %w", q.Kind, err)
		}
	}
	if err := validateAdvancedStatus(before, q.Kind); err != nil {
		return AdvancedResult{}, err
	}

	var data json.RawMessage
	if _, err := c.decodeWithStdin(ctx, &data, c.Timeout, stdin, args...); err != nil {
		return AdvancedResult{}, err
	}
	if err := validateAdvancedEnvelope(q.Kind, data); err != nil {
		return AdvancedResult{}, err
	}
	status, err := c.Status(statusCtx)
	if err != nil {
		return AdvancedResult{}, fmt.Errorf("qualify %s result with index status: %w", q.Kind, err)
	}
	if !isExtendedQueryKind(q.Kind) && status != nil && status.Capabilities == nil {
		status, err = c.Status(withCLIStatus(ctx))
		if err != nil {
			return AdvancedResult{}, fmt.Errorf("qualify %s result with index status: %w", q.Kind, err)
		}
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
	case QueryBlast, QuerySuspects, QuerySkeleton, QueryLiterals,
		QueryDocDrift, QueryRoutes, QueryAPIImpact, QueryCypher, QueryPreview,
		QueryAccess, QueryWriters, QueryClones, QueryRepoMap:
		// Extended kinds return structured JSON objects whose per-kind shapes
		// vary (e.g. routes, findings, rows, symbols, found). Top-level object
		// decoding above already verified a valid JSON object.
		return nil
	case QueryDiagnostics:
		if err := validateCountedEnvelope(kind, "dead", top["dead"]); err != nil {
			return err
		}
		if !rawJSONObject(top["unwired"]) || !rawJSONObject(top["graph_intel"]) || !rawJSONObject(top["clones"]) {
			return fmt.Errorf("devmap diagnostics envelope lacks unwired, clones, or graph_intel objects")
		}
		var clones map[string]json.RawMessage
		if err := json.Unmarshal(top["clones"], &clones); err != nil {
			return fmt.Errorf("devmap diagnostics clones is malformed: %w", err)
		}
		return validateCountedEnvelope(kind, "clones.groups", clones["groups"])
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

// HostContractVersion is the devmap status contract this build reads. It
// mirrors devmap_query::contract::HOST_CONTRACT_VERSION, which moved from 1 to
// 2 when status `source_freshness` became the 4-field object (fresh,
// generation_id, reason, verified_age_ms), from 2 to 3 when `access_result`
// and `writers_result` retyped `walk_incomplete` from boolean to nullable
// string (`["string", "null"]`) and removed `items` and
// `walk_incomplete_reason`, and from 3 to 4 when `protocols/devmap/stdio.v4.json`
// added `repo_map_result` and `lean_tcb_result` and unified `walk_incomplete`
// across all `devmap --json` reports and `DevMapCompletenessEnvelope` v2.
const (
	HostContractVersion             = 4
	MinSupportedHostContractVersion = 3
)

// IsSupportedHostContractVersion reports whether version falls within the
// inclusive host contract range [MinSupportedHostContractVersion, HostContractVersion]
// supported by this build.
func IsSupportedHostContractVersion(version int) bool {
	return version >= MinSupportedHostContractVersion && version <= HostContractVersion
}

// QualifiesWarmStatus reports whether a warm MCP `devmap_status` response
// carries all host-contract fields required to qualify a query snapshot
// directly without spawning a cold CLI `devmap --json status` process.
func QualifiesWarmStatus(status *Status) bool {
	return status != nil &&
		IsSupportedHostContractVersion(status.HostContractVersion) &&
		strings.TrimSpace(status.DBPath) != "" &&
		status.GenerationID > 0 &&
		status.ReaderReady &&
		status.QueryReady
}

// ValidateHostContractStatus verifies that status is non-nil, advertises a
// supported host contract version, is reader- and query-ready, and names a
// concrete snapshot identity (database path and positive generation).
func ValidateHostContractStatus(status *Status) error {
	if status == nil {
		return fmt.Errorf("devmap status is missing")
	}
	if !IsSupportedHostContractVersion(status.HostContractVersion) {
		return fmt.Errorf("devmap host contract %d is unsupported; this build requires %d..=%d", status.HostContractVersion, MinSupportedHostContractVersion, HostContractVersion)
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
	return nil
}

func validateAdvancedStatus(status *Status, kind QueryKind) error {
	if err := ValidateHostContractStatus(status); err != nil {
		return err
	}
	if isExtendedQueryKind(kind) {
		if raw, exists := status.Capabilities[string(kind)]; exists {
			if available, ok := raw.(bool); !ok || !available {
				return fmt.Errorf("devmap did not advertise capability %q; this operation is unavailable", kind)
			}
		}
		return nil
	}
	available, ok := status.Capabilities[string(kind)].(bool)
	if !ok || !available {
		return fmt.Errorf("devmap did not advertise capability %q; this operation is unavailable", kind)
	}
	return nil
}
