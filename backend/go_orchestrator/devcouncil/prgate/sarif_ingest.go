package prgate

import (
	"bytes"
	"cmp"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/url"
	"os"
	"path"
	"path/filepath"
	"slices"
	"strconv"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
)

const (
	// GapTypeExternalSAST marks a finding ingested from an external SARIF report.
	GapTypeExternalSAST = "external_sast"

	// MaxSARIFInputBytes bounds one external SARIF report file (16 MiB).
	MaxSARIFInputBytes = 16 << 20
	// MaxSARIFResultsPerFile bounds the results read from one SARIF report. A
	// report over the cap is refused whole: dropping its tail could drop the one
	// result that blocks.
	MaxSARIFResultsPerFile = 5000

	maxSARIFToolBytes   = 48
	maxSARIFRuleIDBytes = 96
	// maxSARIFBaseDepth bounds a chain of originalUriBaseIds, which may be cyclic.
	maxSARIFBaseDepth = 8

	// Degraded codes for fail-closed SARIF ingestion.
	DegradedSARIFUnreadable         = "sarif_input_unreadable"
	DegradedSARIFTooLarge           = "sarif_input_too_large"
	DegradedSARIFParseFailed        = "sarif_parse_failed"
	DegradedSARIFUnsupportedVersion = "sarif_unsupported_version"
	DegradedSARIFTooManyResults     = "sarif_too_many_results"
	DegradedSARIFRunIncomplete      = "sarif_run_incomplete"

	noticeSARIFOutsideDiff = "external_sast_outside_diff"
)

// SARIFError is a fail-closed SARIF ingestion error carrying a fixed,
// privacy-safe degraded code.
type SARIFError struct {
	Code string
	Err  error
}

func (e *SARIFError) Error() string { return fmt.Sprintf("%s: %v", e.Code, e.Err) }

func (e *SARIFError) Unwrap() error { return e.Err }

func sarifErrorf(code, format string, args ...any) error {
	return &SARIFError{Code: code, Err: fmt.Errorf(format, args...)}
}

// SARIFLocation is one place a result points at. Path is repo-relative and not
// yet redacted.
type SARIFLocation struct {
	Path string
	Line int
}

// SARIFResultItem is one normalized external finding. The tool's message text
// and code snippets are deliberately not decoded, so they cannot reach a report.
type SARIFResultItem struct {
	Tool     string
	RuleID   string
	Severity string // "high" | "medium" | "low"
	// Locations holds only the places that resolve inside the repository. It is
	// empty when the result names none.
	Locations []SARIFLocation
}

// SARIFInputResult is the outcome of loading one `--sarif-input` file. Results
// are meaningful only when Err is nil.
type SARIFInputResult struct {
	Path    string
	Results []SARIFResultItem
	Err     error
}

// SARIF 2.1.0 wire structs, holding only the fields ingestion reads.
type sarifIngestLog struct {
	Version                  string            `json:"version"`
	Runs                     []sarifIngestRun  `json:"runs"`
	InlineExternalProperties []json.RawMessage `json:"inlineExternalProperties"`
}

type sarifIngestRun struct {
	Tool struct {
		Driver     sarifIngestComponent   `json:"driver"`
		Extensions []sarifIngestComponent `json:"extensions"`
	} `json:"tool"`
	Invocations []struct {
		ExecutionSuccessful *bool `json:"executionSuccessful"`
	} `json:"invocations"`
	Artifacts []struct {
		Location sarifIngestArtifactLocation `json:"location"`
	} `json:"artifacts"`
	OriginalURIBaseIDs map[string]sarifIngestArtifactLocation `json:"originalUriBaseIds"`
	ExternalFiles      *struct {
		Driver      json.RawMessage   `json:"driver"`
		Extensions  []json.RawMessage `json:"extensions"`
		Artifacts   []json.RawMessage `json:"artifacts"`
		Invocations []json.RawMessage `json:"invocations"`
		Results     []json.RawMessage `json:"results"`
	} `json:"externalPropertyFileReferences"`
	// Results is nil when the property is absent or null, which SARIF defines as
	// "no scan ran" and "the scan failed"; an empty array means a clean scan.
	Results *[]sarifIngestResult `json:"results"`
}

type sarifIngestComponent struct {
	Name  string            `json:"name"`
	Rules []sarifIngestRule `json:"rules"`
}

type sarifIngestRule struct {
	ID                   string `json:"id"`
	DefaultConfiguration *struct {
		Level string `json:"level"`
	} `json:"defaultConfiguration"`
	Properties sarifIngestProps `json:"properties"`
}

type sarifIngestProps struct {
	SecuritySeverity json.RawMessage `json:"security-severity"`
}

type sarifIngestResult struct {
	RuleID    string `json:"ruleId"`
	RuleIndex *int   `json:"ruleIndex"`
	Rule      struct {
		ID string `json:"id"`
	} `json:"rule"`
	Level         string `json:"level"`
	Kind          string `json:"kind"`
	BaselineState string `json:"baselineState"`
	Locations     []struct {
		PhysicalLocation struct {
			ArtifactLocation sarifIngestArtifactLocation `json:"artifactLocation"`
			Region           struct {
				StartLine int `json:"startLine"`
			} `json:"region"`
		} `json:"physicalLocation"`
	} `json:"locations"`
	Suppressions []struct {
		Status string `json:"status"`
	} `json:"suppressions"`
	Properties sarifIngestProps `json:"properties"`
}

type sarifIngestArtifactLocation struct {
	URI       string `json:"uri"`
	URIBaseID string `json:"uriBaseId"`
	Index     *int   `json:"index"`
}

// LoadSARIFInputs reads SARIF 2.1.0 files produced for the checkout at root. A
// file that cannot be used keeps its error in the result, so Evaluate records a
// degraded check instead of treating the scan as clean.
func LoadSARIFInputs(root string, paths []string) []SARIFInputResult {
	out := make([]SARIFInputResult, 0, len(paths))
	for _, p := range paths {
		res := SARIFInputResult{Path: p}
		data, err := readSARIFFile(p)
		if err == nil {
			res.Results, err = ParseSARIF(root, data)
		}
		res.Err = err
		out = append(out, res)
	}
	return out
}

func readSARIFFile(filePath string) ([]byte, error) {
	info, err := os.Stat(filePath)
	if err != nil {
		return nil, &SARIFError{Code: DegradedSARIFUnreadable, Err: err}
	}
	// A pipe or device could block the gate for ever.
	if !info.Mode().IsRegular() {
		return nil, sarifErrorf(DegradedSARIFUnreadable, "not a regular file")
	}
	f, err := os.Open(filePath)
	if err != nil {
		return nil, &SARIFError{Code: DegradedSARIFUnreadable, Err: err}
	}
	defer f.Close()
	// One byte over the cap is enough for ParseSARIF to refuse the file.
	data, err := io.ReadAll(io.LimitReader(f, MaxSARIFInputBytes+1))
	if err != nil {
		return nil, &SARIFError{Code: DegradedSARIFUnreadable, Err: err}
	}
	return data, nil
}

// ParseSARIF decodes one SARIF 2.1.0 document. It returns an error for anything
// that leaves the scan's real outcome unknown: a malformed or oversize document,
// another version, too many results, a run that failed or never reported, or
// results kept in files this document only refers to.
func ParseSARIF(root string, data []byte) ([]SARIFResultItem, error) {
	if len(data) > MaxSARIFInputBytes {
		return nil, sarifErrorf(DegradedSARIFTooLarge, "input exceeds %d bytes", MaxSARIFInputBytes)
	}
	// Some .NET analyzers write a UTF-8 byte order mark.
	data = bytes.TrimPrefix(data, []byte("\xef\xbb\xbf"))

	var doc sarifIngestLog
	if err := json.Unmarshal(data, &doc); err != nil {
		return nil, &SARIFError{Code: DegradedSARIFParseFailed, Err: err}
	}
	if doc.Version != "2.1.0" {
		return nil, sarifErrorf(DegradedSARIFUnsupportedVersion, "unsupported version %q", doc.Version)
	}
	if doc.Runs == nil {
		return nil, sarifErrorf(DegradedSARIFParseFailed, "missing runs array")
	}
	if len(doc.Runs) == 0 {
		return nil, sarifErrorf(DegradedSARIFRunIncomplete, "document holds no run")
	}
	if len(doc.InlineExternalProperties) > 0 {
		return nil, sarifErrorf(DegradedSARIFRunIncomplete, "inline external properties are not supported")
	}

	paths := newSARIFPathResolver(root)
	var results []SARIFResultItem
	for i := range doc.Runs {
		run := &doc.Runs[i]
		if err := checkSARIFRunComplete(run); err != nil {
			return nil, err
		}
		tool := sanitizeSARIFTool(run.Tool.Driver.Name)
		rules := indexSARIFRules(run)
		for _, res := range *run.Results {
			if sarifResultInactive(res) {
				continue
			}
			if len(results) >= MaxSARIFResultsPerFile {
				return nil, sarifErrorf(DegradedSARIFTooManyResults, "more than %d results", MaxSARIFResultsPerFile)
			}
			ruleID, rule := resolveSARIFRule(run, rules, res)
			item := SARIFResultItem{
				Tool:     tool,
				RuleID:   sanitizeSARIFRuleID(ruleID),
				Severity: sarifSeverity(res, rule),
			}
			for _, loc := range res.Locations {
				p := paths.resolve(run, loc.PhysicalLocation.ArtifactLocation)
				if p == "" {
					continue
				}
				item.Locations = append(item.Locations, SARIFLocation{
					Path: p,
					Line: max(loc.PhysicalLocation.Region.StartLine, 0),
				})
			}
			results = append(results, item)
		}
	}
	return results, nil
}

func checkSARIFRunComplete(run *sarifIngestRun) error {
	for _, inv := range run.Invocations {
		if inv.ExecutionSuccessful != nil && !*inv.ExecutionSuccessful {
			return sarifErrorf(DegradedSARIFRunIncomplete, "tool reported executionSuccessful=false")
		}
	}
	if ext := run.ExternalFiles; ext != nil {
		hasDriver := len(ext.Driver) > 0 && string(ext.Driver) != "null"
		if hasDriver || len(ext.Extensions)+len(ext.Artifacts)+len(ext.Invocations)+len(ext.Results) > 0 {
			return sarifErrorf(DegradedSARIFRunIncomplete, "run is split across external property files")
		}
	}
	if run.Results == nil {
		return sarifErrorf(DegradedSARIFRunIncomplete, "run has no results array")
	}
	return nil
}

// sarifResultInactive reports whether a result is not a live finding: the check
// passed, the baseline comparison says it is gone, or it is suppressed. As SARIF
// defines it, a suppression that is rejected or under review suppresses nothing.
func sarifResultInactive(res sarifIngestResult) bool {
	switch res.Kind {
	case "pass", "notApplicable", "informational":
		return true
	}
	if res.BaselineState == "absent" {
		return true
	}
	for _, s := range res.Suppressions {
		if s.Status != "" && s.Status != "accepted" {
			return false
		}
	}
	return len(res.Suppressions) > 0
}

func indexSARIFRules(run *sarifIngestRun) map[string]*sarifIngestRule {
	byID := make(map[string]*sarifIngestRule)
	add := func(rules []sarifIngestRule) {
		for i := range rules {
			if _, dup := byID[rules[i].ID]; !dup && rules[i].ID != "" {
				byID[rules[i].ID] = &rules[i]
			}
		}
	}
	add(run.Tool.Driver.Rules)
	for i := range run.Tool.Extensions {
		add(run.Tool.Extensions[i].Rules)
	}
	return byID
}

func resolveSARIFRule(run *sarifIngestRun, byID map[string]*sarifIngestRule, res sarifIngestResult) (string, *sarifIngestRule) {
	id := cmp.Or(res.RuleID, res.Rule.ID)
	// A hierarchical result ID ("CA1000/1") refers to the rule that prefixes it.
	for key := id; key != ""; {
		if rule, ok := byID[key]; ok {
			return id, rule
		}
		cut := strings.LastIndexByte(key, '/')
		if cut < 0 {
			break
		}
		key = key[:cut]
	}
	if i := res.RuleIndex; i != nil && *i >= 0 && *i < len(run.Tool.Driver.Rules) {
		rule := &run.Tool.Driver.Rules[*i]
		return cmp.Or(id, rule.ID), rule
	}
	return id, nil
}

// sarifSeverity maps a result to the gate's severities. CodeQL and others put a
// CVSS-style score beside the level; a score of 7.0 or more counts as high
// whatever the level says.
func sarifSeverity(res sarifIngestResult, rule *sarifIngestRule) string {
	level := res.Level
	score, scored := parseSecuritySeverity(res.Properties)
	if rule != nil {
		if level == "" && rule.DefaultConfiguration != nil {
			level = rule.DefaultConfiguration.Level
		}
		if !scored {
			score, scored = parseSecuritySeverity(rule.Properties)
		}
	}
	switch {
	case scored && score >= 7.0, level == "error":
		return "high"
	case level == "note", level == "none":
		return "low"
	default: // SARIF's default level is "warning".
		return "medium"
	}
}

func parseSecuritySeverity(props sarifIngestProps) (float64, bool) {
	if len(props.SecuritySeverity) == 0 {
		return 0, false
	}
	// The property is a number in some tools and a quoted number in others.
	// Decode it as JSON so an escaped spelling of a string still counts.
	var raw any
	if err := json.Unmarshal(props.SecuritySeverity, &raw); err != nil {
		return 0, false
	}
	switch v := raw.(type) {
	case float64:
		return v, true
	case string:
		f, err := strconv.ParseFloat(strings.TrimSpace(v), 64)
		return f, err == nil
	}
	return 0, false
}

// sarifPathResolver turns SARIF artifact locations into repo-relative paths.
type sarifPathResolver struct {
	roots []string // slash-separated absolute spellings of the repository root
}

func newSARIFPathResolver(root string) sarifPathResolver {
	var r sarifPathResolver
	abs, err := filepath.Abs(root)
	if root == "" || err != nil {
		return r
	}
	r.roots = append(r.roots, filepath.ToSlash(abs))
	if real, err := filepath.EvalSymlinks(abs); err == nil && real != abs {
		r.roots = append(r.roots, filepath.ToSlash(real))
	}
	return r
}

// resolve returns the repo-relative path loc names, or "" when it names no file
// in the repository.
func (r sarifPathResolver) resolve(run *sarifIngestRun, loc sarifIngestArtifactLocation) string {
	if loc.URI == "" && loc.Index != nil && *loc.Index >= 0 && *loc.Index < len(run.Artifacts) {
		loc = run.Artifacts[*loc.Index].Location
	}
	if loc.URI == "" {
		return ""
	}
	uri := loc.URI
	for depth, base := 0, loc.URIBaseID; base != "" && depth < maxSARIFBaseDepth && isRelativeSARIFURI(uri); depth++ {
		def, ok := run.OriginalURIBaseIDs[base]
		if !ok {
			break
		}
		if def.URI != "" {
			uri = strings.TrimSuffix(def.URI, "/") + "/" + uri
		}
		base = def.URIBaseID
	}
	if p := r.repoPath(uri); p != "" {
		return p
	}
	// The base may be the root of another checkout of this repository, such as a
	// container mount, or a placeholder like "file:///". The relative part is
	// then the best spelling of the path there is.
	if uri != loc.URI {
		return r.repoPath(loc.URI)
	}
	return ""
}

func isRelativeSARIFURI(uri string) bool {
	_, abs, ok := splitSARIFURI(uri)
	return ok && !abs
}

// splitSARIFURI decodes uri into a slash-separated path and reports whether that
// path is absolute. ok is false for a URI that names no local file.
func splitSARIFURI(uri string) (p string, abs, ok bool) {
	p = strings.ReplaceAll(strings.TrimSpace(uri), "\\", "/")
	if len(p) >= 5 && strings.EqualFold(p[:5], "file:") {
		p = p[5:]
		if rest, found := strings.CutPrefix(p, "//"); found {
			host, _, _ := strings.Cut(rest, "/")
			switch {
			case host == "" || hasDriveLetter(host):
				p = rest
			case strings.EqualFold(host, "localhost"):
				p = rest[len(host):]
			default:
				return "", false, false
			}
		}
		if !strings.HasPrefix(p, "/") && !hasDriveLetter(p) {
			return "", false, false
		}
	} else if strings.Contains(p, "://") {
		return "", false, false
	}
	if decoded, err := url.PathUnescape(p); err == nil {
		p = decoded
	}
	if strings.HasPrefix(p, "/") && hasDriveLetter(p[1:]) {
		p = p[1:]
	}
	return p, strings.HasPrefix(p, "/") || hasDriveLetter(p), p != ""
}

func hasDriveLetter(p string) bool {
	return len(p) >= 2 && p[1] == ':' && (p[0]|0x20) >= 'a' && (p[0]|0x20) <= 'z'
}

func (r sarifPathResolver) repoPath(uri string) string {
	p, abs, ok := splitSARIFURI(uri)
	if !ok {
		return ""
	}
	p = path.Clean(p)
	if abs {
		p = r.relativize(p)
	}
	if p == "" || p == "." || p == ".." || strings.HasPrefix(p, "../") {
		return ""
	}
	if strings.ContainsFunc(p, func(c rune) bool { return c < 0x20 || c == 0x7f }) {
		return ""
	}
	return p
}

func (r sarifPathResolver) relativize(abs string) string {
	for _, root := range r.roots {
		prefix := strings.TrimSuffix(root, "/") + "/"
		if len(abs) <= len(prefix) {
			continue
		}
		head := abs[:len(prefix)]
		if head == prefix || (hasDriveLetter(prefix) && strings.EqualFold(head, prefix)) {
			return abs[len(prefix):]
		}
	}
	return ""
}

// sanitizeSARIFTool reduces a tool name to a short lowercase slug.
func sanitizeSARIFTool(name string) string {
	name = strings.Join(strings.Fields(strings.ToLower(name)), "-")
	return sanitizeSARIFToken(name, maxSARIFToolBytes, "-_.")
}

func sanitizeSARIFRuleID(ruleID string) string {
	return sanitizeSARIFToken(ruleID, maxSARIFRuleIDBytes, "-_./:@")
}

// sanitizeSARIFToken keeps ASCII letters, digits and the punctuation in extra.
func sanitizeSARIFToken(s string, limit int, extra string) string {
	var b strings.Builder
	for i := 0; i < len(s) && b.Len() < limit; i++ {
		c := s[i]
		if (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9') || strings.IndexByte(extra, c) >= 0 {
			b.WriteByte(c)
		}
	}
	return cmp.Or(b.String(), "unknown")
}

// sarifEvaluation is what the ingested SARIF reports add to a gate report.
type sarifEvaluation struct {
	Findings []FindingItem
	Degraded []DegradedItem
	Notices  []NoticeItem
}

// evaluateSARIF turns ingested results into findings. Only a result located in a
// changed file can block, and one located only in unchanged files is counted in
// a notice instead of listed. A result with no location in the repository cannot
// be tied to the change either way, so it is listed as advisory.
func evaluateSARIF(inputs []SARIFInputResult, changedFiles []string, mode string) sarifEvaluation {
	var out sarifEvaluation
	changed := make(map[string]bool, len(changedFiles))
	for _, p := range changedFiles {
		changed[p] = true
	}

	// The key holds the path as reported, before redaction: two secret-like
	// files share one redacted spelling and must stay two findings.
	type key struct {
		blocking             bool
		tool, rule, severity string
		loc                  SARIFLocation
	}
	seen := make(map[key]bool)
	outside := make(map[key]bool)
	var keys []key
	for _, in := range inputs {
		if in.Err != nil {
			code := DegradedSARIFParseFailed
			var se *SARIFError
			if errors.As(in.Err, &se) {
				code = se.Code
			}
			out.Degraded = append(out.Degraded, DegradedItem{
				Code: code,
				// The base name tells inputs apart without printing a local path.
				Path:    redactSecretPath(filepath.Base(in.Path)),
				Message: FixedDegradedMessage(code),
			})
			continue
		}
		for _, r := range in.Results {
			k := key{tool: r.Tool, rule: r.RuleID, severity: r.Severity}
			if len(r.Locations) > 0 {
				i := slices.IndexFunc(r.Locations, func(l SARIFLocation) bool { return changed[l.Path] })
				if i < 0 {
					k.loc = r.Locations[0]
					outside[k] = true
					continue
				}
				k.loc = r.Locations[i]
				k.blocking = mode == "enforce" && r.Severity == "high"
			}
			if !seen[k] {
				seen[k] = true
				keys = append(keys, k)
			}
		}
	}

	// Blocking findings lead, because the rendered table is cut from the end.
	slices.SortFunc(keys, func(a, b key) int {
		if a.blocking != b.blocking {
			if a.blocking {
				return -1
			}
			return 1
		}
		return cmp.Or(
			cmp.Compare(a.tool, b.tool), cmp.Compare(a.rule, b.rule),
			cmp.Compare(a.loc.Path, b.loc.Path), cmp.Compare(a.loc.Line, b.loc.Line),
			cmp.Compare(a.severity, b.severity),
		)
	})
	for i, k := range keys {
		out.Findings = append(out.Findings, FindingItem{
			ID:       fmt.Sprintf("%s_%d", GapTypeExternalSAST, i+1),
			GapType:  GapTypeExternalSAST,
			Tool:     k.tool,
			RuleID:   k.rule,
			Severity: k.severity,
			Blocking: k.blocking,
			Path:     redactSecretPath(k.loc.Path),
			Line:     k.loc.Line,
			Message:  FixedGapMessage(GapTypeExternalSAST),
		})
	}
	if n := len(outside); n > 0 {
		out.Notices = append(out.Notices, NoticeItem{
			Code:    noticeSARIFOutsideDiff,
			Message: fmt.Sprintf("External static analysis reported %d result(s) only in files this change does not touch; they are not listed.", n),
		})
	}
	return out
}

// checkStatus summarizes the evaluation as one entry of the report's checks.
func (e sarifEvaluation) checkStatus() (status, reason string) {
	switch {
	case len(e.Degraded) > 0:
		return verify.CheckStatusNotRun, e.Degraded[0].Code
	case len(e.Findings) > 0:
		return verify.CheckStatusFailed, "external_sast_findings"
	default:
		return verify.CheckStatusPassed, ""
	}
}
