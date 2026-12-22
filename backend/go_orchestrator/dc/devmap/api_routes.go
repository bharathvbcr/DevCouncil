package devmap

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"sort"
	"strings"
)

// RouteScanStatus captures the producer's completeness report for route scans.
type RouteScanStatus struct {
	Complete     bool `json:"complete"`
	ScannedFiles int  `json:"scanned_files,omitempty"`
	Truncated    bool `json:"truncated,omitempty"`
}

// ShapeCheckItem is one route's response-shape comparison from `devmap shape-check --json`.
type ShapeCheckItem struct {
	Route                string   `json:"route"`
	Verb                 string   `json:"verb"`
	RouteID              string   `json:"route_id"`
	File                 string   `json:"file,omitempty"`
	SpanStart            int      `json:"span_start,omitempty"`
	SpanEnd              int      `json:"span_end,omitempty"`
	HandlerKeys          []string `json:"handler_keys"`
	HandlerKeysAvailable bool     `json:"handler_keys_available"`
	ConsumerKeys         []string `json:"consumer_keys"`
	MissingInHandler     []string `json:"missing_in_handler"`
	UnusedByConsumers    []string `json:"unused_by_consumers"`
	Mismatch             bool     `json:"mismatch"`
	Verdict              string   `json:"verdict"`
	ConsumerCount        int      `json:"consumer_count"`
}

// ShapeCheckReport is the decoded JSON output of `devmap shape-check --json`.
type ShapeCheckReport struct {
	Checks        []ShapeCheckItem `json:"checks"`
	MismatchCount int              `json:"mismatch_count"`
	Mismatches    []ShapeCheckItem `json:"mismatches"`
	Scan          RouteScanStatus  `json:"scan"`
}

// APIImpactConsumer is one client call site referencing a route.
type APIImpactConsumer struct {
	Path         string   `json:"path"`
	Line         int      `json:"line"`
	AccessedKeys []string `json:"accessed_keys,omitempty"`
}

// APIImpactReport is the decoded JSON output of `devmap api-impact <route> --json`.
type APIImpactReport struct {
	Route           string              `json:"route"`
	RouteID         string              `json:"route_id,omitempty"`
	Verb            string              `json:"verb,omitempty"`
	Found           bool                `json:"found"`
	MatchedRoutes   int                 `json:"matched_routes,omitempty"`
	HandlerKeys     []string            `json:"handler_keys,omitempty"`
	Consumers       []APIImpactConsumer `json:"consumers"`
	ShapeMismatches []ShapeCheckItem    `json:"shape_mismatches"`
	Risk            string              `json:"risk"`
	RiskReason      string              `json:"risk_reason"`
	Scan            RouteScanStatus     `json:"scan"`
}

// DecodeShapeCheck validates and decodes `devmap shape-check --json` output.
func DecodeShapeCheck(raw []byte) (*ShapeCheckReport, error) {
	if len(raw) > defaultMaxOutput {
		return nil, fmt.Errorf("devmap shape-check document exceeds %d bytes", defaultMaxOutput)
	}
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 || trimmed[0] != '{' {
		return nil, errors.New("devmap shape-check did not return a JSON object")
	}
	var w struct {
		Checks        *[]ShapeCheckItem `json:"checks"`
		MismatchCount *int              `json:"mismatch_count"`
		Mismatches    *[]ShapeCheckItem `json:"mismatches"`
		Scan          *struct {
			Complete     *bool `json:"complete"`
			ScannedFiles int   `json:"scanned_files"`
			Truncated    bool  `json:"truncated"`
		} `json:"scan"`
	}
	if err := json.Unmarshal(trimmed, &w); err != nil {
		return nil, fmt.Errorf("devmap shape-check returned unparseable output: %w", err)
	}
	var missing []string
	for name, present := range map[string]bool{
		"checks":         w.Checks != nil,
		"mismatch_count": w.MismatchCount != nil,
		"mismatches":     w.Mismatches != nil,
		"scan":           w.Scan != nil && w.Scan.Complete != nil,
	} {
		if !present {
			missing = append(missing, name)
		}
	}
	if len(missing) > 0 {
		sort.Strings(missing)
		return nil, fmt.Errorf("devmap shape-check lacks required field(s) %s", strings.Join(missing, ", "))
	}
	return &ShapeCheckReport{
		Checks:        *w.Checks,
		MismatchCount: *w.MismatchCount,
		Mismatches:    *w.Mismatches,
		Scan: RouteScanStatus{
			Complete:     *w.Scan.Complete,
			ScannedFiles: w.Scan.ScannedFiles,
			Truncated:    w.Scan.Truncated,
		},
	}, nil
}

// ShapeCheck runs `devmap --json shape-check .` (optionally filtered by route).
func (c *Client) ShapeCheck(ctx context.Context, filter string) (*ShapeCheckReport, error) {
	args := []string{"shape-check", "."}
	if filter != "" {
		if strings.HasPrefix(filter, "-") || strings.ContainsAny(filter, "\x00\r\n") {
			return nil, fmt.Errorf("shape-check --filter rejected unsafe value %q", filter)
		}
		args = append(args, "--filter="+filter)
	}
	var raw json.RawMessage
	if _, err := c.decode(ctx, &raw, c.Timeout, args...); err != nil {
		return nil, err
	}
	return DecodeShapeCheck(raw)
}

// DecodeAPIImpact validates and decodes `devmap api-impact <route> --json` output.
func DecodeAPIImpact(raw []byte) (*APIImpactReport, error) {
	if len(raw) > defaultMaxOutput {
		return nil, fmt.Errorf("devmap api-impact document exceeds %d bytes", defaultMaxOutput)
	}
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 || trimmed[0] != '{' {
		return nil, errors.New("devmap api-impact did not return a JSON object")
	}
	var w struct {
		Route           *string              `json:"route"`
		RouteID         string               `json:"route_id"`
		Verb            string               `json:"verb"`
		Found           *bool                `json:"found"`
		MatchedRoutes   int                  `json:"matched_routes"`
		HandlerKeys     []string             `json:"handler_keys"`
		Consumers       *[]APIImpactConsumer `json:"consumers"`
		ShapeMismatches *[]ShapeCheckItem    `json:"shape_mismatches"`
		Risk            *string              `json:"risk"`
		RiskReason      *string              `json:"risk_reason"`
		Scan            *struct {
			Complete     *bool `json:"complete"`
			ScannedFiles int   `json:"scanned_files"`
			Truncated    bool  `json:"truncated"`
		} `json:"scan"`
	}
	if err := json.Unmarshal(trimmed, &w); err != nil {
		return nil, fmt.Errorf("devmap api-impact returned unparseable output: %w", err)
	}
	var missing []string
	for name, present := range map[string]bool{
		"route":            w.Route != nil,
		"found":            w.Found != nil,
		"consumers":        w.Consumers != nil,
		"shape_mismatches": w.ShapeMismatches != nil,
		"risk":             w.Risk != nil,
		"risk_reason":      w.RiskReason != nil,
		"scan":             w.Scan != nil && w.Scan.Complete != nil,
	} {
		if !present {
			missing = append(missing, name)
		}
	}
	if len(missing) > 0 {
		sort.Strings(missing)
		return nil, fmt.Errorf("devmap api-impact lacks required field(s) %s", strings.Join(missing, ", "))
	}
	for i, c := range *w.Consumers {
		if c.Path != "" {
			if err := checkRepoPath(c.Path); err != nil {
				return nil, fmt.Errorf("devmap api-impact consumers[%d]: %w", i, err)
			}
		}
	}
	return &APIImpactReport{
		Route:           *w.Route,
		RouteID:         w.RouteID,
		Verb:            w.Verb,
		Found:           *w.Found,
		MatchedRoutes:   w.MatchedRoutes,
		HandlerKeys:     w.HandlerKeys,
		Consumers:       *w.Consumers,
		ShapeMismatches: *w.ShapeMismatches,
		Risk:            *w.Risk,
		RiskReason:      *w.RiskReason,
		Scan: RouteScanStatus{
			Complete:     *w.Scan.Complete,
			ScannedFiles: w.Scan.ScannedFiles,
			Truncated:    w.Scan.Truncated,
		},
	}, nil
}

// APIImpact runs `devmap --json api-impact -- <route> .`.
func (c *Client) APIImpact(ctx context.Context, route string) (*APIImpactReport, error) {
	if route == "" || strings.HasPrefix(route, "-") || strings.ContainsAny(route, "\x00\r\n") {
		return nil, fmt.Errorf("api-impact needs a route path or id, got %q", route)
	}
	out, err := c.invoke(ctx, c.Timeout, nil, "api-impact", "--", route, ".")
	if err != nil {
		return nil, err
	}
	if out.runErr != nil {
		return nil, out.failure("api-impact")
	}
	return DecodeAPIImpact(out.stdout)
}
