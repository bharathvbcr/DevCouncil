package verify

import (
	"bytes"
	"encoding/json"
	"encoding/xml"
	"fmt"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

// TestCaseResult is one test case attested by a machine-readable runner report.
type TestCaseResult struct {
	Name    string `json:"name"`
	Package string `json:"package,omitempty"`
	Status  string `json:"status"` // "pass", "fail", "skip"
}

// StructuredTestReport is the normalized result of parsing a machine-readable
// test runner report (go test -json, JUnit XML, Cargo JSON, Vitest/Jest JSON).
type StructuredTestReport struct {
	Format       dc.ReportFormat  `json:"format"`
	Runner       string           `json:"runner,omitempty"`
	Cases        []TestCaseResult `json:"cases"`
	PassedCount  int              `json:"passed_count"`
	FailedCount  int              `json:"failed_count"`
	SkippedCount int              `json:"skipped_count"`
}

// MatchesSelector reports whether this structured report attests a passing test
// matching selector.
func (r StructuredTestReport) MatchesSelector(selector string) bool {
	sel := strings.TrimSpace(selector)
	if sel == "" {
		return false
	}
	for _, c := range r.Cases {
		if c.Status != "pass" {
			continue
		}
		if testCaseMatchesSelector(c, sel) {
			return true
		}
	}
	return false
}

func testCaseMatchesSelector(c TestCaseResult, sel string) bool {
	name := strings.TrimSpace(c.Name)
	pkg := strings.TrimSpace(c.Package)
	if name == "" {
		return false
	}
	if name == sel {
		return true
	}
	// Go subtest prefix: selector "TestFoo" matches "TestFoo/subcase".
	if strings.HasPrefix(name, sel+"/") {
		return true
	}
	// Rust module path or pytest nodeid suffix: "mod::test_a" matched by "test_a".
	if strings.HasSuffix(name, "::"+sel) {
		return true
	}
	// Jest/Vitest fullName suffix: "Suite test_a" or "Suite > test_a".
	if strings.HasSuffix(name, " "+sel) || strings.HasSuffix(name, " > "+sel) {
		return true
	}
	if pkg != "" {
		if pkg+"::"+name == sel || pkg+"/"+name == sel || pkg+"."+name == sel {
			return true
		}
		// Match package-qualified Go test selector against subtest.
		if strings.HasPrefix(pkg+"/"+name, sel+"/") {
			return true
		}
		// Match JUnit classname suffix (e.g. "tests.test_auth" + "test_login" vs "test_auth::test_login").
		if strings.HasSuffix(pkg, "."+strings.TrimSuffix(sel, "::"+name)) && strings.HasSuffix(sel, "::"+name) {
			return true
		}
	}
	return false
}

// ParseStructuredReport parses machine-readable test output according to format.
func ParseStructuredReport(format dc.ReportFormat, runner string, data []byte) (StructuredTestReport, error) {
	var rep StructuredTestReport
	var err error
	switch format {
	case dc.ReportFormatGoTestJSON:
		rep, err = ParseGoTestJSON(data)
	case dc.ReportFormatJUnitXML:
		rep, err = ParseJUnitXML(data)
	case dc.ReportFormatCargoJSON:
		rep, err = ParseCargoJSON(data)
	case dc.ReportFormatVitestJSON, dc.ReportFormatJestJSON:
		rep, err = ParseVitestOrJestJSON(format, data)
	default:
		return StructuredTestReport{}, fmt.Errorf("unsupported structured report format %q", format)
	}
	if err != nil {
		return StructuredTestReport{}, err
	}
	rep.Format = format
	rep.Runner = runner
	return rep, nil
}

// ParseGoTestJSON parses newline-delimited JSON output from `go test -json`.
func ParseGoTestJSON(data []byte) (StructuredTestReport, error) {
	type goTestEvent struct {
		Action  string `json:"Action"`
		Package string `json:"Package"`
		Test    string `json:"Test"`
	}
	type key struct {
		pkg  string
		test string
	}
	order := make([]key, 0)
	statusByKey := make(map[key]string)
	validEvents := 0

	for _, rawLine := range bytes.Split(data, []byte("\n")) {
		line := bytes.TrimSpace(rawLine)
		if len(line) == 0 || line[0] != '{' {
			continue
		}
		var ev goTestEvent
		if err := json.Unmarshal(line, &ev); err != nil || ev.Action == "" {
			continue
		}
		validEvents++
		if ev.Test == "" {
			continue
		}
		var st string
		switch ev.Action {
		case "pass":
			st = "pass"
		case "fail":
			st = "fail"
		case "skip":
			st = "skip"
		default:
			continue
		}
		k := key{pkg: ev.Package, test: ev.Test}
		if _, exists := statusByKey[k]; !exists {
			order = append(order, k)
		}
		statusByKey[k] = st
	}
	if validEvents == 0 {
		return StructuredTestReport{}, fmt.Errorf("no valid go test -json events found")
	}

	rep := StructuredTestReport{
		Format: dc.ReportFormatGoTestJSON,
		Cases:  make([]TestCaseResult, 0, len(order)),
	}
	for _, k := range order {
		st := statusByKey[k]
		rep.Cases = append(rep.Cases, TestCaseResult{
			Name:    k.test,
			Package: k.pkg,
			Status:  st,
		})
		switch st {
		case "pass":
			rep.PassedCount++
		case "fail":
			rep.FailedCount++
		case "skip":
			rep.SkippedCount++
		}
	}
	return rep, nil
}

// ParseJUnitXML parses JUnit XML reports emitted by `pytest --junitxml=...` and
// other JUnit-compatible runners.
func ParseJUnitXML(data []byte) (StructuredTestReport, error) {
	trimmed := bytes.TrimSpace(data)
	if len(trimmed) == 0 {
		return StructuredTestReport{}, fmt.Errorf("empty junit xml report")
	}

	type junitFailure struct {
		Message string `xml:"message,attr"`
	}
	type junitTestCase struct {
		Name      string         `xml:"name,attr"`
		Classname string         `xml:"classname,attr"`
		Failure   []junitFailure `xml:"failure"`
		Error     []junitFailure `xml:"error"`
		Skipped   []junitFailure `xml:"skipped"`
	}
	type junitTestSuite struct {
		Name      string           `xml:"name,attr"`
		TestCases []junitTestCase  `xml:"testcase"`
		Suites    []junitTestSuite `xml:"testsuite"`
	}
	type junitTestSuites struct {
		Suites []junitTestSuite `xml:"testsuite"`
	}

	var suites []junitTestSuite
	var wrapper junitTestSuites
	if err := xml.Unmarshal(trimmed, &wrapper); err == nil && len(wrapper.Suites) > 0 {
		suites = wrapper.Suites
	} else {
		var single junitTestSuite
		if err2 := xml.Unmarshal(trimmed, &single); err2 != nil {
			return StructuredTestReport{}, fmt.Errorf("invalid junit xml report: %w", err2)
		}
		if single.Name == "" && len(single.TestCases) == 0 && len(single.Suites) == 0 {
			return StructuredTestReport{}, fmt.Errorf("junit xml report contained no testsuite elements")
		}
		suites = []junitTestSuite{single}
	}

	rep := StructuredTestReport{Format: dc.ReportFormatJUnitXML}
	var collect func(s junitTestSuite)
	collect = func(s junitTestSuite) {
		for _, tc := range s.TestCases {
			st := "pass"
			switch {
			case len(tc.Failure) > 0 || len(tc.Error) > 0:
				st = "fail"
				rep.FailedCount++
			case len(tc.Skipped) > 0:
				st = "skip"
				rep.SkippedCount++
			default:
				rep.PassedCount++
			}
			rep.Cases = append(rep.Cases, TestCaseResult{
				Name:    tc.Name,
				Package: tc.Classname,
				Status:  st,
			})
		}
		for _, child := range s.Suites {
			collect(child)
		}
	}
	for _, s := range suites {
		collect(s)
	}
	return rep, nil
}

// ParseCargoJSON parses newline-delimited libtest JSON events emitted by Cargo
// (`cargo test -- -Z unstable-options --format json` / `--format json`).
func ParseCargoJSON(data []byte) (StructuredTestReport, error) {
	type cargoEvent struct {
		Type  string `json:"type"`
		Event string `json:"event"`
		Name  string `json:"name"`
	}
	order := make([]string, 0)
	statusByName := make(map[string]string)
	validEvents := 0

	for _, rawLine := range bytes.Split(data, []byte("\n")) {
		line := bytes.TrimSpace(rawLine)
		if len(line) == 0 || line[0] != '{' {
			continue
		}
		var ev cargoEvent
		if err := json.Unmarshal(line, &ev); err != nil || ev.Type == "" {
			continue
		}
		if ev.Type != "test" && ev.Type != "suite" {
			continue
		}
		validEvents++
		if ev.Type != "test" || ev.Name == "" {
			continue
		}
		var st string
		switch ev.Event {
		case "ok":
			st = "pass"
		case "failed":
			st = "fail"
		case "ignored":
			st = "skip"
		default:
			continue
		}
		if _, exists := statusByName[ev.Name]; !exists {
			order = append(order, ev.Name)
		}
		statusByName[ev.Name] = st
	}
	if validEvents == 0 {
		return StructuredTestReport{}, fmt.Errorf("no valid cargo test json events found")
	}

	rep := StructuredTestReport{
		Format: dc.ReportFormatCargoJSON,
		Cases:  make([]TestCaseResult, 0, len(order)),
	}
	for _, name := range order {
		st := statusByName[name]
		rep.Cases = append(rep.Cases, TestCaseResult{
			Name:   name,
			Status: st,
		})
		switch st {
		case "pass":
			rep.PassedCount++
		case "fail":
			rep.FailedCount++
		case "skip":
			rep.SkippedCount++
		}
	}
	return rep, nil
}

// ParseVitestOrJestJSON parses the JSON report emitted by `vitest --reporter=json`
// or `jest --json`.
func ParseVitestOrJestJSON(format dc.ReportFormat, data []byte) (StructuredTestReport, error) {
	type assertionResult struct {
		AncestorTitles []string `json:"ancestorTitles"`
		FullName       string   `json:"fullName"`
		Title          string   `json:"title"`
		Status         string   `json:"status"`
	}
	type suiteResult struct {
		Name             string            `json:"name"`
		AssertionResults []assertionResult `json:"assertionResults"`
	}
	type jsReport struct {
		Success     *bool         `json:"success"`
		TestResults []suiteResult `json:"testResults"`
	}

	payload := bytes.TrimSpace(data)
	var parsed jsReport
	if err := json.Unmarshal(payload, &parsed); err != nil {
		// Runners invoked via npx/npm may print preamble text before the JSON object.
		start := bytes.IndexByte(payload, '{')
		end := bytes.LastIndexByte(payload, '}')
		if start < 0 || end <= start {
			return StructuredTestReport{}, fmt.Errorf("no valid %s json payload found: %w", format, err)
		}
		if err2 := json.Unmarshal(payload[start:end+1], &parsed); err2 != nil {
			return StructuredTestReport{}, fmt.Errorf("invalid %s json payload: %w", format, err2)
		}
	}
	if parsed.TestResults == nil {
		return StructuredTestReport{}, fmt.Errorf("%s json payload missing testResults array", format)
	}

	rep := StructuredTestReport{Format: format}
	for _, sr := range parsed.TestResults {
		for _, ar := range sr.AssertionResults {
			name := strings.TrimSpace(ar.FullName)
			if name == "" {
				if len(ar.AncestorTitles) > 0 && ar.Title != "" {
					name = strings.Join(append(append([]string(nil), ar.AncestorTitles...), ar.Title), " ")
				} else {
					name = strings.TrimSpace(ar.Title)
				}
			}
			var st string
			switch strings.ToLower(strings.TrimSpace(ar.Status)) {
			case "passed":
				st = "pass"
				rep.PassedCount++
			case "failed":
				st = "fail"
				rep.FailedCount++
			default:
				st = "skip"
				rep.SkippedCount++
			}
			rep.Cases = append(rep.Cases, TestCaseResult{
				Name:    name,
				Package: sr.Name,
				Status:  st,
			})
		}
	}
	return rep, nil
}
