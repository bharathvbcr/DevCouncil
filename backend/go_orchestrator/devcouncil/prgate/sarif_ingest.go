package prgate

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/url"
	"os"
	"path"
	"sort"
	"strconv"
	"strings"
)

const (
	// SARIFVersion210 is the only supported SARIF schema version for ingestion.
	SARIFVersion210 = "2.1.0"

	// MaxSARIFInputBytes bounds any single external SARIF report file (16 MiB).
	MaxSARIFInputBytes = 16 << 20

	// MaxSARIFResultsPerFile bounds results ingested from one SARIF report to
	// prevent memory exhaustion on adversarial inputs.
	MaxSARIFResultsPerFile = 5000

	// MaxSARIFToolBytes bounds sanitized tool driver names.
	MaxSARIFToolBytes = 48

	// MaxSARIFRuleIDBytes bounds sanitized external rule IDs.
	MaxSARIFRuleIDBytes = 96

	// Degraded codes for fail-closed SARIF ingestion.
	DegradedSARIFUnreadable         = "sarif_input_unreadable"
	DegradedSARIFTooLarge           = "sarif_input_too_large"
	DegradedSARIFParseFailed        = "sarif_parse_failed"
	DegradedSARIFUnsupportedVersion = "sarif_unsupported_version"
)

// SARIFError is a structured fail-closed SARIF ingestion error carrying a fixed
// privacy-safe degraded code.
type SARIFError struct {
	Code string
	Path string
	Err  error
}

func (e *SARIFError) Error() string {
	if e == nil {
		return ""
	}
	if e.Err != nil {
		return fmt.Sprintf("sarif %s: %v", e.Code, e.Err)
	}
	return "sarif " + e.Code
}

func (e *SARIFError) Unwrap() error {
	if e == nil {
		return nil
	}
	return e.Err
}

// SARIFResultItem is one normalized, privacy-safe external SAST/linter finding
// parsed from a SARIF 2.1.0 document. Raw tool message text and code snippets
// are intentionally excluded so they can never bypass egress scrubbing.
type SARIFResultItem struct {
	Tool     string `json:"tool"`
	RuleID   string `json:"rule_id"`
	Level    string `json:"level"`    // "error" | "warning" | "note"
	Severity string `json:"severity"` // "high" | "medium" | "low"
	Path     string `json:"path,omitempty"`
	Line     int    `json:"line,omitempty"`
}

// SARIFReport is the normalized result of parsing one SARIF 2.1.0 document.
type SARIFReport struct {
	Version string            `json:"version"`
	Tools   []string          `json:"tools,omitempty"`
	Results []SARIFResultItem `json:"results,omitempty"`
}

// SARIFInputResult holds the outcome of loading one `--sarif-input` file.
type SARIFInputResult struct {
	Path   string
	Report *SARIFReport
	Err    error
}

// SARIF 2.1.0 wire structs for ingestion (stdlib encoding/json only).
type sarifIngestLog struct {
	Version string           `json:"version"`
	Runs    []sarifIngestRun `json:"runs"`
}

type sarifIngestRun struct {
	Tool    sarifIngestTool     `json:"tool"`
	Results []sarifIngestResult `json:"results"`
}

type sarifIngestTool struct {
	Driver     sarifIngestDriver   `json:"driver"`
	Extensions []sarifIngestDriver `json:"extensions,omitempty"`
}

type sarifIngestDriver struct {
	Name  string            `json:"name"`
	Rules []sarifIngestRule `json:"rules,omitempty"`
}

type sarifIngestRule struct {
	ID                   string                 `json:"id"`
	DefaultConfiguration *sarifIngestDefaultCfg `json:"defaultConfiguration,omitempty"`
	Properties           *sarifIngestRuleProps  `json:"properties,omitempty"`
}

type sarifIngestDefaultCfg struct {
	Level string `json:"level"`
}

type sarifIngestRuleProps struct {
	SecuritySeverity json.RawMessage `json:"security-severity,omitempty"`
}

type sarifIngestResult struct {
	RuleID       string                `json:"ruleId"`
	RuleIndex    *int                  `json:"ruleIndex,omitempty"`
	Level        string                `json:"level"`
	Kind         string                `json:"kind,omitempty"`
	Locations    []sarifIngestLocation `json:"locations,omitempty"`
	Suppressions []sarifIngestSuppress `json:"suppressions,omitempty"`
	Properties   *sarifIngestRuleProps `json:"properties,omitempty"`
}

type sarifIngestSuppress struct {
	Kind   string `json:"kind,omitempty"`
	Status string `json:"status,omitempty"`
}

type sarifIngestLocation struct {
	PhysicalLocation *sarifIngestPhysicalLocation `json:"physicalLocation,omitempty"`
}

type sarifIngestPhysicalLocation struct {
	ArtifactLocation *sarifIngestArtifactLocation `json:"artifactLocation,omitempty"`
	Region           *sarifIngestRegion           `json:"region,omitempty"`
}

type sarifIngestArtifactLocation struct {
	URI string `json:"uri"`
}

type sarifIngestRegion struct {
	StartLine int `json:"startLine"`
}

// LoadSARIFInputs reads and parses one or more SARIF 2.1.0 files, preserving
// any per-file error in SARIFInputResult so Evaluate can record degraded items
// fail-closed.
func LoadSARIFInputs(paths []string) []SARIFInputResult {
	if len(paths) == 0 {
		return nil
	}
	out := make([]SARIFInputResult, 0, len(paths))
	for _, p := range paths {
		cleanPath := strings.TrimSpace(p)
		rep, err := ParseSARIFFile(cleanPath)
		out = append(out, SARIFInputResult{
			Path:   cleanPath,
			Report: rep,
			Err:    err,
		})
	}
	return out
}

// ParseSARIFFile reads a SARIF 2.1.0 file with strict size bounds and parses it.
func ParseSARIFFile(filePath string) (*SARIFReport, error) {
	if strings.TrimSpace(filePath) == "" {
		return nil, &SARIFError{Code: DegradedSARIFUnreadable, Path: filePath, Err: errors.New("empty sarif path")}
	}
	info, err := os.Stat(filePath)
	if err != nil {
		return nil, &SARIFError{Code: DegradedSARIFUnreadable, Path: filePath, Err: err}
	}
	if info.IsDir() {
		return nil, &SARIFError{Code: DegradedSARIFUnreadable, Path: filePath, Err: errors.New("sarif path is a directory")}
	}
	if info.Size() > MaxSARIFInputBytes {
		return nil, &SARIFError{
			Code: DegradedSARIFTooLarge,
			Path: filePath,
			Err:  fmt.Errorf("file size %d exceeds %d-byte cap", info.Size(), MaxSARIFInputBytes),
		}
	}
	f, err := os.Open(filePath)
	if err != nil {
		return nil, &SARIFError{Code: DegradedSARIFUnreadable, Path: filePath, Err: err}
	}
	defer f.Close()

	data, err := io.ReadAll(io.LimitReader(f, MaxSARIFInputBytes+1))
	if err != nil {
		return nil, &SARIFError{Code: DegradedSARIFUnreadable, Path: filePath, Err: err}
	}
	if len(data) > MaxSARIFInputBytes {
		return nil, &SARIFError{
			Code: DegradedSARIFTooLarge,
			Path: filePath,
			Err:  fmt.Errorf("content exceeds %d-byte cap", MaxSARIFInputBytes),
		}
	}
	rep, err := ParseSARIF(data)
	if err != nil {
		var se *SARIFError
		if errors.As(err, &se) {
			se.Path = filePath
			return nil, se
		}
		return nil, &SARIFError{Code: DegradedSARIFParseFailed, Path: filePath, Err: err}
	}
	return rep, nil
}

// ParseSARIF parses raw SARIF 2.1.0 JSON bytes into a deterministic, privacy-safe
// SARIFReport. Fails closed on oversize input, malformed JSON, unsupported
// version, or missing runs array.
func ParseSARIF(data []byte) (*SARIFReport, error) {
	if len(data) > MaxSARIFInputBytes {
		return nil, &SARIFError{
			Code: DegradedSARIFTooLarge,
			Err:  fmt.Errorf("sarif input (%d bytes) exceeds %d-byte limit", len(data), MaxSARIFInputBytes),
		}
	}
	trimmed := bytes.TrimSpace(data)
	if len(trimmed) == 0 {
		return nil, &SARIFError{Code: DegradedSARIFParseFailed, Err: errors.New("empty sarif payload")}
	}

	var logDoc sarifIngestLog
	if err := json.Unmarshal(trimmed, &logDoc); err != nil {
		return nil, &SARIFError{Code: DegradedSARIFParseFailed, Err: err}
	}
	if strings.TrimSpace(logDoc.Version) != SARIFVersion210 {
		return nil, &SARIFError{
			Code: DegradedSARIFUnsupportedVersion,
			Err:  fmt.Errorf("unsupported sarif version %q (expected %q)", logDoc.Version, SARIFVersion210),
		}
	}
	if logDoc.Runs == nil {
		return nil, &SARIFError{Code: DegradedSARIFParseFailed, Err: errors.New("sarif document missing runs array")}
	}

	toolSet := make(map[string]struct{})
	var results []SARIFResultItem

	for _, run := range logDoc.Runs {
		toolName := sanitizeSARIFTool(run.Tool.Driver.Name)
		if toolName != "" {
			toolSet[toolName] = struct{}{}
		}
		rulesByID := make(map[string]sarifIngestRule, len(run.Tool.Driver.Rules))
		for _, r := range run.Tool.Driver.Rules {
			if r.ID != "" {
				rulesByID[r.ID] = r
			}
		}
		for _, ext := range run.Tool.Extensions {
			for _, r := range ext.Rules {
				if r.ID != "" {
					if _, exists := rulesByID[r.ID]; !exists {
						rulesByID[r.ID] = r
					}
				}
			}
		}

		for _, res := range run.Results {
			if len(results) >= MaxSARIFResultsPerFile {
				break
			}
			if isSARIFResultSkipped(res) {
				continue
			}

			rawRuleID := strings.TrimSpace(res.RuleID)
			var matchedRule *sarifIngestRule
			if rawRuleID == "" && res.RuleIndex != nil && *res.RuleIndex >= 0 && *res.RuleIndex < len(run.Tool.Driver.Rules) {
				r := run.Tool.Driver.Rules[*res.RuleIndex]
				rawRuleID = strings.TrimSpace(r.ID)
				matchedRule = &r
			} else if rawRuleID != "" {
				if r, ok := rulesByID[rawRuleID]; ok {
					matchedRule = &r
				}
			}

			ruleID := sanitizeSARIFRuleID(rawRuleID)
			level, severity := resolveSARIFLevelAndSeverity(res, matchedRule)

			filePath, line := extractSARIFLocation(res.Locations)
			if line < 0 {
				line = 0
			}

			results = append(results, SARIFResultItem{
				Tool:     toolName,
				RuleID:   ruleID,
				Level:    level,
				Severity: severity,
				Path:     filePath,
				Line:     line,
			})
		}
	}

	tools := make([]string, 0, len(toolSet))
	for t := range toolSet {
		tools = append(tools, t)
	}
	sort.Strings(tools)

	sortSARIFResults(results)

	return &SARIFReport{
		Version: SARIFVersion210,
		Tools:   tools,
		Results: results,
	}, nil
}

func isSARIFResultSkipped(res sarifIngestResult) bool {
	switch strings.ToLower(strings.TrimSpace(res.Kind)) {
	case "pass", "notapplicable", "informational":
		return true
	}
	for _, sup := range res.Suppressions {
		st := strings.ToLower(strings.TrimSpace(sup.Status))
		if st == "" || st == "accepted" {
			return true
		}
	}
	return false
}

func resolveSARIFLevelAndSeverity(res sarifIngestResult, rule *sarifIngestRule) (string, string) {
	level := strings.ToLower(strings.TrimSpace(res.Level))
	if level == "" && rule != nil && rule.DefaultConfiguration != nil {
		level = strings.ToLower(strings.TrimSpace(rule.DefaultConfiguration.Level))
	}

	// CodeQL and Semgrep attach CVSS-style numeric `security-severity` in properties.
	secScore := parseSecuritySeverity(res.Properties)
	if secScore < 0 && rule != nil {
		secScore = parseSecuritySeverity(rule.Properties)
	}
	if secScore >= 7.0 {
		return "error", "high"
	}

	switch level {
	case "error":
		return "error", "high"
	case "warning", "":
		if secScore >= 4.0 {
			return "warning", "medium"
		}
		return "warning", "medium"
	case "note", "none":
		return "note", "low"
	default:
		return "warning", "medium"
	}
}

func parseSecuritySeverity(props *sarifIngestRuleProps) float64 {
	if props == nil || len(props.SecuritySeverity) == 0 {
		return -1
	}
	raw := strings.TrimSpace(string(props.SecuritySeverity))
	if raw == "" || raw == "null" {
		return -1
	}
	raw = strings.Trim(raw, `"`)
	v, err := strconv.ParseFloat(raw, 64)
	if err != nil {
		return -1
	}
	return v
}

func extractSARIFLocation(locs []sarifIngestLocation) (string, int) {
	for _, loc := range locs {
		if loc.PhysicalLocation == nil {
			continue
		}
		var uri string
		if loc.PhysicalLocation.ArtifactLocation != nil {
			uri = loc.PhysicalLocation.ArtifactLocation.URI
		}
		var line int
		if loc.PhysicalLocation.Region != nil && loc.PhysicalLocation.Region.StartLine > 0 {
			line = loc.PhysicalLocation.Region.StartLine
		}
		norm := normalizeSARIFPath(uri)
		if norm != "" || line > 0 {
			return norm, line
		}
	}
	return "", 0
}

func normalizeSARIFPath(rawURI string) string {
	s := strings.TrimSpace(rawURI)
	if s == "" {
		return ""
	}
	// Strip file:// URI scheme if present.
	if strings.HasPrefix(strings.ToLower(s), "file://") {
		if u, err := url.Parse(s); err == nil && u.Path != "" {
			s = u.Path
		} else {
			s = s[len("file://"):]
		}
	}
	if unesc, err := url.PathUnescape(s); err == nil {
		s = unesc
	}
	s = strings.ReplaceAll(s, "\\", "/")
	s = strings.TrimLeft(s, "/")
	cleaned := path.Clean(s)
	if cleaned == "." || cleaned == "/" || cleaned == ".." || strings.HasPrefix(cleaned, "../") {
		return ""
	}
	// Reject control characters.
	for i := 0; i < len(cleaned); i++ {
		if cleaned[i] < 0x20 || cleaned[i] == 0x7f {
			return ""
		}
	}
	return cleaned
}

func sanitizeSARIFTool(name string) string {
	s := strings.ToLower(strings.TrimSpace(name))
	if s == "" {
		return "unknown"
	}
	var b strings.Builder
	b.Grow(min(len(s), MaxSARIFToolBytes))
	lastSep := false
	for i := 0; i < len(s) && b.Len() < MaxSARIFToolBytes; i++ {
		c := s[i]
		switch {
		case (c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') || c == '-' || c == '_' || c == '.':
			b.WriteByte(c)
			lastSep = false
		case c == ' ' || c == '/':
			if !lastSep && b.Len() > 0 {
				b.WriteByte('-')
				lastSep = true
			}
		}
	}
	out := strings.Trim(b.String(), "-_.")
	if out == "" {
		return "unknown"
	}
	return out
}

func sanitizeSARIFRuleID(ruleID string) string {
	s := strings.TrimSpace(ruleID)
	if s == "" {
		return "unknown"
	}
	var b strings.Builder
	b.Grow(min(len(s), MaxSARIFRuleIDBytes))
	for i := 0; i < len(s) && b.Len() < MaxSARIFRuleIDBytes; i++ {
		c := s[i]
		if (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9') ||
			c == '.' || c == '_' || c == '-' || c == '/' || c == ':' || c == '@' {
			b.WriteByte(c)
		}
	}
	out := strings.Trim(b.String(), "/:")
	if out == "" {
		return "unknown"
	}
	return out
}

func sortSARIFResults(items []SARIFResultItem) {
	sort.Slice(items, func(i, j int) bool {
		if items[i].Tool != items[j].Tool {
			return items[i].Tool < items[j].Tool
		}
		if items[i].RuleID != items[j].RuleID {
			return items[i].RuleID < items[j].RuleID
		}
		if items[i].Path != items[j].Path {
			return items[i].Path < items[j].Path
		}
		if items[i].Line != items[j].Line {
			return items[i].Line < items[j].Line
		}
		return items[i].Severity < items[j].Severity
	})
}

func sarifErrorCode(err error) string {
	var se *SARIFError
	if errors.As(err, &se) && se.Code != "" {
		return se.Code
	}
	return DegradedSARIFParseFailed
}
