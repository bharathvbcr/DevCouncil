package verify

import (
	"bufio"
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
	"unicode"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
)

const (
	// TestAttestationSchemaVersion is the schema version for the deterministic
	// Go test-attestation JSON format. Its fields (schema_version, head_sha,
	// subject_hash, targets with status and SHA-256 log digests) map cleanly
	// onto dc-evidence bundle artifacts and observations for future migration.
	TestAttestationSchemaVersion = 1

	maxTestAttestationBytes = 4 << 20
	maxTestTargetBytes      = 512
)

// TestTargetStatus is the recorded outcome of one executed test target.
type TestTargetStatus string

const (
	TestTargetPassed  TestTargetStatus = "passed"
	TestTargetFailed  TestTargetStatus = "failed"
	TestTargetSkipped TestTargetStatus = "skipped"
)

// TestTargetAttestation records the execution status and raw log SHA-256
// digests for one test target path or test identifier.
type TestTargetAttestation struct {
	Target       string           `json:"target"`
	Status       TestTargetStatus `json:"status"`
	Command      string           `json:"command,omitempty"`
	ExitCode     int              `json:"exit_code"`
	LogSHA256    string           `json:"log_sha256"`
	StdoutSHA256 string           `json:"stdout_sha256,omitempty"`
	StderrSHA256 string           `json:"stderr_sha256,omitempty"`
}

// TestAttestation is a deterministic, commit- or working-tree-bound manifest
// of executed test targets, their pass/fail status, and SHA-256 digests of raw
// test logs.
type TestAttestation struct {
	SchemaVersion int                     `json:"schema_version"`
	HeadSHA       string                  `json:"head_sha,omitempty"`
	SubjectHash   string                  `json:"subject_hash,omitempty"`
	Targets       []TestTargetAttestation `json:"targets"`
}

// HashTestLogs returns deterministic SHA-256 hex digests for combined logs,
// stdout, and stderr.
func HashTestLogs(stdout, stderr string) (logSHA256, stdoutSHA256, stderrSHA256 string) {
	outSum := sha256.Sum256([]byte(stdout))
	errSum := sha256.Sum256([]byte(stderr))
	h := sha256.New()
	_, _ = h.Write([]byte(stdout))
	_, _ = h.Write([]byte{0})
	_, _ = h.Write([]byte(stderr))
	return hex.EncodeToString(h.Sum(nil)),
		hex.EncodeToString(outSum[:]),
		hex.EncodeToString(errSum[:])
}

// DecodeTestAttestation strictly decodes and validates a TestAttestation JSON
// payload. Unknown fields, trailing JSON tokens, duplicate targets, invalid
// digests, and malformed identifiers are rejected fail-closed.
func DecodeTestAttestation(data []byte) (*TestAttestation, error) {
	if len(data) > maxTestAttestationBytes {
		return nil, fmt.Errorf("test attestation exceeds %d bytes", maxTestAttestationBytes)
	}
	dec := json.NewDecoder(bytes.NewReader(data))
	dec.DisallowUnknownFields()
	var att TestAttestation
	if err := dec.Decode(&att); err != nil {
		return nil, fmt.Errorf("decode test attestation: %w", err)
	}
	var extra any
	if err := dec.Decode(&extra); err != io.EOF {
		return nil, fmt.Errorf("decode test attestation: trailing data after JSON object")
	}
	if err := att.Validate(); err != nil {
		return nil, err
	}
	if att.Targets == nil {
		att.Targets = []TestTargetAttestation{}
	}
	sortTestTargets(att.Targets)
	return &att, nil
}

// LoadTestAttestation reads and strictly validates a TestAttestation JSON file.
func LoadTestAttestation(path string) (*TestAttestation, error) {
	f, err := os.Open(path)
	if err != nil {
		return nil, fmt.Errorf("open test attestation: %w", err)
	}
	defer f.Close()
	data, err := io.ReadAll(io.LimitReader(f, maxTestAttestationBytes+1))
	if err != nil {
		return nil, fmt.Errorf("read test attestation: %w", err)
	}
	if len(data) > maxTestAttestationBytes {
		return nil, fmt.Errorf("test attestation exceeds %d bytes", maxTestAttestationBytes)
	}
	return DecodeTestAttestation(data)
}

// Validate checks the structural and digest invariants of a TestAttestation.
func (a *TestAttestation) Validate() error {
	if a == nil {
		return fmt.Errorf("test attestation is nil")
	}
	if a.SchemaVersion != TestAttestationSchemaVersion {
		return fmt.Errorf("test attestation schema_version %d is not %d", a.SchemaVersion, TestAttestationSchemaVersion)
	}
	if a.HeadSHA != "" && !gitrev.IsSHA40(a.HeadSHA) {
		return fmt.Errorf("test attestation head_sha %q is not a 40-character lowercase hex SHA", a.HeadSHA)
	}
	if a.SubjectHash != "" && !dc.ValidSubjectHash(a.SubjectHash) {
		return fmt.Errorf("test attestation subject_hash %q is invalid", a.SubjectHash)
	}
	seen := make(map[string]struct{}, len(a.Targets))
	for i, t := range a.Targets {
		if err := validateTargetID(t.Target); err != nil {
			return fmt.Errorf("test attestation targets[%d]: %w", i, err)
		}
		norm := normalizeTestTarget(t.Target)
		if _, dup := seen[norm]; dup {
			return fmt.Errorf("test attestation lists duplicate target %q", t.Target)
		}
		seen[norm] = struct{}{}
		switch t.Status {
		case TestTargetPassed:
			if t.ExitCode != 0 {
				return fmt.Errorf("test attestation target %q claims passed with exit_code %d", t.Target, t.ExitCode)
			}
		case TestTargetFailed, TestTargetSkipped:
		default:
			return fmt.Errorf("test attestation target %q has invalid status %q", t.Target, t.Status)
		}
		if !isHexSHA256(t.LogSHA256) {
			return fmt.Errorf("test attestation target %q has invalid log_sha256", t.Target)
		}
		if t.StdoutSHA256 != "" && !isHexSHA256(t.StdoutSHA256) {
			return fmt.Errorf("test attestation target %q has invalid stdout_sha256", t.Target)
		}
		if t.StderrSHA256 != "" && !isHexSHA256(t.StderrSHA256) {
			return fmt.Errorf("test attestation target %q has invalid stderr_sha256", t.Target)
		}
	}
	return nil
}

// Encode marshals the attestation as deterministic, canonically sorted JSON.
func (a *TestAttestation) Encode() ([]byte, error) {
	if err := a.Validate(); err != nil {
		return nil, err
	}
	cp := *a
	cp.Targets = make([]TestTargetAttestation, len(a.Targets))
	copy(cp.Targets, a.Targets)
	sortTestTargets(cp.Targets)
	b, err := json.MarshalIndent(cp, "", "  ")
	if err != nil {
		return nil, err
	}
	return append(b, '\n'), nil
}

// TargetStatus looks up a target path or test identifier in the attestation.
func (a *TestAttestation) TargetStatus(target string) (TestTargetAttestation, bool) {
	if a == nil {
		return TestTargetAttestation{}, false
	}
	want := normalizeTestTarget(target)
	if want == "" {
		return TestTargetAttestation{}, false
	}
	for _, t := range a.Targets {
		if t.Target == target || normalizeTestTarget(t.Target) == want {
			return t, true
		}
	}
	return TestTargetAttestation{}, false
}

// commandExecution captures one executed verification command for attestation
// construction.
type commandExecution struct {
	Command    string
	Outcome    CommandOutcome
	Unattested bool
}

// captureCommandAttestation builds a deterministic TestAttestation from the
// executed verification commands and their raw outputs.
func captureCommandAttestation(headSHA, subjectHash string, runs []commandExecution) *TestAttestation {
	att := &TestAttestation{
		SchemaVersion: TestAttestationSchemaVersion,
		HeadSHA:       headSHA,
		SubjectHash:   subjectHash,
		Targets:       []TestTargetAttestation{},
	}
	byTarget := make(map[string]TestTargetAttestation)
	record := func(entry TestTargetAttestation) {
		norm := normalizeTestTarget(entry.Target)
		if norm == "" || validateTargetID(entry.Target) != nil {
			return
		}
		entry.Target = norm
		prev, exists := byTarget[norm]
		switch {
		case !exists, targetStatusRank(entry.Status) > targetStatusRank(prev.Status):
			byTarget[norm] = entry
		case targetStatusRank(entry.Status) == targetStatusRank(prev.Status) &&
			!isPureTestRunnerCommand(prev.Command) && isPureTestRunnerCommand(entry.Command):
			// Same status: keep the entry a test runner produced, so a
			// non-runner command naming the target cannot mask runner evidence.
			byTarget[norm] = entry
		}
	}

	for _, r := range runs {
		logSHA, outSHA, errSHA := HashTestLogs(r.Outcome.Stdout, r.Outcome.Stderr)
		cmdStatus := TestTargetPassed
		switch {
		case r.Outcome.Skipped:
			cmdStatus = TestTargetSkipped
		case r.Outcome.TimedOut || r.Outcome.ExitCode != 0 || r.Unattested:
			cmdStatus = TestTargetFailed
		}

		trimmedCmd := strings.TrimSpace(r.Command)
		if trimmedCmd != "" {
			record(TestTargetAttestation{
				Target:       trimmedCmd,
				Status:       cmdStatus,
				Command:      trimmedCmd,
				ExitCode:     r.Outcome.ExitCode,
				LogSHA256:    logSHA,
				StdoutSHA256: outSHA,
				StderrSHA256: errSHA,
			})
		}

		// A run that selected a subset of tests (a filter flag, a node id on
		// the command line, or tests the runner reports as deselected) proves
		// only the tests it ran, never a whole file or package. A go test
		// -list run ran no test at all and proves nothing about its packages.
		flagFiltered := commandFiltersTests(trimmedCmd) || commandListsGoTests(trimmedCmd) ||
			outputReportsDeselected(r.Outcome.Stdout)
		nodeSelected := false
		cmdTargets := extractCommandPathTargets(trimmedCmd)
		for _, tok := range cmdTargets {
			if strings.Contains(tok, "::") {
				nodeSelected = true
			}
		}

		pytestTargets := pytestStagePathTargets(trimmedCmd)

		// Record explicit file or package path targets named on the command line.
		for _, tok := range cmdTargets {
			if flagFiltered || (nodeSelected && !strings.Contains(tok, "::")) {
				continue
			}
			status := cmdStatus
			if status == TestTargetPassed && pytestTargets[normalizeTestTarget(tok)] {
				// A pytest run exits 0 when every selected test was skipped;
				// the exit status alone does not show this path's tests passed.
				var ok bool
				if status, ok = pytestCommandPathStatus(tok, r.Outcome.Stdout, len(pytestTargets)); !ok {
					continue
				}
			}
			record(TestTargetAttestation{
				Target:       tok,
				Status:       status,
				Command:      trimmedCmd,
				ExitCode:     r.Outcome.ExitCode,
				LogSHA256:    logSHA,
				StdoutSHA256: outSHA,
				StderrSHA256: errSHA,
			})
		}

		// Extract per-test targets from structured runner output when present.
		// Only a command made entirely of test-runner stages may contribute:
		// stdout is shared by every stage, so any other stage (echo, cat, a
		// backgrounded job) could print runner-shaped pass lines.
		if !r.Outcome.Skipped && !r.Unattested && isPureTestRunnerCommand(trimmedCmd) {
			for _, parsed := range extractOutputTestTargets(r.Outcome.Stdout) {
				status := parsed.status
				if parsed.wholeFile && status == TestTargetPassed && (flagFiltered || nodeSelected) {
					continue
				}
				exitCode := 0
				if status == TestTargetFailed {
					exitCode = r.Outcome.ExitCode
					if exitCode == 0 {
						exitCode = 1
					}
				} else if r.Outcome.TimedOut {
					status = TestTargetFailed
					exitCode = r.Outcome.ExitCode
				}
				record(TestTargetAttestation{
					Target:       parsed.target,
					Status:       status,
					Command:      trimmedCmd,
					ExitCode:     exitCode,
					LogSHA256:    logSHA,
					StdoutSHA256: outSHA,
					StderrSHA256: errSHA,
				})
			}
		}
	}

	att.Targets = make([]TestTargetAttestation, 0, len(byTarget))
	for _, entry := range byTarget {
		att.Targets = append(att.Targets, entry)
	}
	sortTestTargets(att.Targets)
	return att
}

// isPureTestRunnerCommand reports whether every shell stage and pipeline
// segment of cmd is a recognized test runner, with no command substitution and
// no backgrounded job. Only such a command's output and exit status attest to
// tests having run.
func isPureTestRunnerCommand(cmd string) bool {
	if strings.ContainsAny(cmd, "`") || strings.Contains(cmd, "$(") || strings.Contains(cmd, "<(") || strings.Contains(cmd, ">(") {
		return false
	}
	runners := 0
	for _, rawStage := range splitUnquotedShellStages(cmd) {
		for _, rawPipe := range splitUnquotedPipeline(rawStage) {
			stage := trimOuterSubshellParens(rawPipe)
			if stage == "" {
				continue
			}
			cleaned, _ := stripUnquotedRedirects(stage)
			cleaned = strings.TrimSpace(cleaned)
			if cleaned == "" {
				continue
			}
			if hasUnquotedByte(cleaned, '&') {
				return false
			}
			if kind, _ := classifySingleRunnerStage(cleaned); kind == "" {
				return false
			}
			runners++
		}
	}
	return runners > 0
}

// hasUnquotedByte reports whether b occurs in s outside single or double
// quotes and not escaped.
func hasUnquotedByte(s string, b byte) bool {
	inSingle, inDouble, escaped := false, false, false
	for i := 0; i < len(s); i++ {
		c := s[i]
		switch {
		case escaped:
			escaped = false
		case !inSingle && c == '\\':
			escaped = true
		case !inDouble && c == '\'':
			inSingle = !inSingle
		case !inSingle && c == '"':
			inDouble = !inDouble
		case !inSingle && !inDouble && c == b:
			return true
		}
	}
	return false
}

// targetStatusRank orders statuses so failures dominate skips and passes.
func targetStatusRank(s TestTargetStatus) int {
	switch s {
	case TestTargetPassed:
		return 1
	case TestTargetSkipped:
		return 2
	case TestTargetFailed:
		return 3
	default:
		return 0
	}
}

type parsedTestTarget struct {
	target string
	status TestTargetStatus
	// wholeFile marks a file-level status derived from one of its nodes.
	wholeFile bool
}

// commandFiltersTests reports whether a test-runner stage of cmd carries a
// flag that selects a subset of the tests it would otherwise run.
func commandFiltersTests(cmd string) bool {
	for _, st := range classifyTestRunnerStages(cmd) {
		for _, raw := range st.tokens {
			tok := strings.Trim(raw, `"'`)
			if !strings.HasPrefix(tok, "-") {
				continue
			}
			name := goTestFlagShortForm(tok)
			if i := strings.IndexByte(name, '='); i > 0 {
				name = name[:i]
			}
			// go test's -run selects tests, including behind a package-script
			// wrapper; vitest's --run only disables watch mode, so the
			// double-dash form filters only in a go test stage.
			if name == "-run" || (name == "--run" && st.kind == "go_test") {
				return true
			}
			switch name {
			case "-k", "-m", "--deselect", "--lf", "--last-failed", "--sw", "--stepwise",
				"-skip", "--skip",
				"-t", "--testNamePattern", "--test-name-pattern", "--filter", "--exact":
				return true
			}
			// pytest also takes -k/-m with the value attached (-ksmoke).
			if st.kind == "pytest" && len(tok) > 2 && tok[1] != '-' && (tok[1] == 'k' || tok[1] == 'm') {
				return true
			}
		}
	}
	return false
}

// commandListsGoTests reports whether a stage of cmd is a go test run carrying
// -list (see goTestArgsList). Such a stage is not a test-runner stage at all
// (classifySingleRunnerStage), so it is found here from the stage's own words.
func commandListsGoTests(cmd string) bool {
	for _, rawStage := range splitUnquotedShellStages(cmd) {
		for _, rawPipe := range splitUnquotedPipeline(rawStage) {
			cleaned, _ := stripUnquotedRedirects(trimOuterSubshellParens(rawPipe))
			fields := runnerStageFields(strings.TrimSpace(cleaned))
			if len(fields) == 0 || baseProg(fields[0]) != "go" {
				continue
			}
			rest := skipGoGlobalFlags(fields[1:])
			if len(rest) > 0 && rest[0] == "test" && goTestArgsList(rest[1:]) {
				return true
			}
		}
	}
	return false
}

// goTestArgsList reports whether go test arguments carry -list with a
// non-empty pattern, in any of the spellings go test accepts: -list or
// --list, with the test. prefix or without, and with its pattern after '='
// or as the next word. go test -list prints the matching test names and runs
// none of them, yet exits 0. An empty pattern lists nothing and runs the tests
// as usual, so it is not a listing run. When -list is given more than once
// the last one decides, as it does for go test (checked against go 1.27 for
// every spelling pair, both value forms, before and after the package and
// after -args). Flags stop where go stops reading them (goTestFlagsEndAt):
// after a "--" word, and after -args at the test binary's first word that is
// not a flag; a -list past that point decides nothing (checked against go
// 1.27 for "--" before and after -args and for a plain word after -args).
// When the stopping word may instead be the value of the flag before it, or
// quoted text, an empty -list after it no longer undoes an earlier one.
//
// Each word is read once, the way sh reads it (readShellWord), and only then
// split into flag name and value, so a quote character that survives the
// reading is a literal pattern character: double quotes around -list= and two
// apostrophes leave a pattern of two apostrophes, which lists. A word that
// starts a comment ends the arguments, as it does for the shell, unless an
// earlier word may have left a quote open.
//
// Whatever cannot be bounded is taken as a listing run, which attests
// nothing: a word the reading cannot bound (an unterminated quote, a word cut
// at a space inside quotes, an expansion, a glob) that is or may become a
// -list word or its value, any such word in a command that gives -list at
// all, a missing value, and an unprefixed -list after -args, which the test
// binary rejects. An empty pattern overrides an earlier non-empty one only
// when the word before it cannot have taken it as its own value: in
// `-list=. -run -list=` the last word is the -run pattern and go lists.
func goTestArgsList(args []string) bool {
	listing, sawList, sawUnknown, afterArgs := false, false, false, false
	// mayHaveStopped: an earlier word may have ended flag parsing
	// (goTestFlagsEndAt), or may have been taken as a value instead.
	mayHaveStopped := false
	// prevMayTakeValue: the word before may be a flag that takes the next
	// word as its value.
	prevMayTakeValue := false
	for i := 0; i < len(args); i++ {
		if strings.HasPrefix(args[i], "#") {
			if sawUnknown {
				// An earlier word may have opened a quote that this word
				// is still inside, so it may not start a comment.
				return true
			}
			// The shell drops the rest of the stage as a comment.
			break
		}
		word, partial, ok := readShellWord(args[i])
		if !ok {
			if mayBeGoTestListWord(partial) {
				return true
			}
			sawUnknown = true
			prevMayTakeValue = true
			continue
		}
		if !afterArgs && (word == "-args" || word == "--args") {
			// The rest goes to the test binary as is, which reads only the
			// test.-prefixed spellings.
			afterArgs = true
			prevMayTakeValue = false
			continue
		}
		if goTestFlagsEndAt(word, afterArgs) {
			if !prevMayTakeValue && !sawUnknown {
				// Neither go test nor the test binary reads a flag after
				// this word.
				break
			}
			// The word may be the value of the flag before it, or quoted
			// text, so parsing may go on: a later -list may still list, but
			// a later empty one cannot be shown to run the tests.
			mayHaveStopped = true
			prevMayTakeValue = false
			continue
		}
		name, value, hasValue := strings.Cut(word, "=")
		short := goTestFlagShortForm(name)
		if short != "-list" && short != "--list" {
			prevMayTakeValue = goTestFlagMayTakeNextWord(word)
			continue
		}
		if afterArgs && name == short {
			return true
		}
		sawList = true
		if !hasValue {
			if i+1 >= len(args) || strings.HasPrefix(args[i+1], "#") {
				return true
			}
			i++
			if value, _, ok = readShellWord(args[i]); !ok {
				return true
			}
		}
		switch {
		case value != "":
			listing = true
		case !prevMayTakeValue && !mayHaveStopped:
			listing = false
		}
		prevMayTakeValue = false
	}
	return listing || (sawList && sawUnknown)
}

// goTestFlagsEndAt reports whether word, read and not taken as a flag value,
// ends flag parsing for what follows: go test reads no flag of its own after
// "--" (the rest goes to the test binary after the "--", which then reads none
// either), and after -args the test binary's flag parsing stops at "--", at
// "-" and at the first word that is not a flag.
func goTestFlagsEndAt(word string, afterArgs bool) bool {
	if word == "--" {
		return true
	}
	return afterArgs && (word == "-" || !strings.HasPrefix(word, "-"))
}

// goTestBoolFlags are the go test and build flags (short form, without
// dashes) that take no value, so the word after one of them is never its
// value.
var goTestBoolFlags = map[string]bool{
	"v": true, "short": true, "failfast": true, "fullpath": true, "json": true,
	"cover": true, "benchmem": true, "a": true, "n": true, "x": true,
	"race": true, "msan": true, "asan": true, "work": true, "trimpath": true,
	"linkshared": true, "modcacherw": true,
}

// goTestFlagMayTakeNextWord reports whether word, read, is a flag that may
// take the next word as its value: a flag without '=' that is not known to
// be boolean.
func goTestFlagMayTakeNextWord(word string) bool {
	if !strings.HasPrefix(word, "-") || word == "-" || word == "--" || strings.Contains(word, "=") {
		return false
	}
	return !goTestBoolFlags[strings.TrimLeft(goTestFlagShortForm(word), "-")]
}

// goTestListSpellings are the flag names go test reads as -list.
var goTestListSpellings = []string{"-list", "--list", "-test.list", "--test.list"}

// mayBeGoTestListWord reports whether a word whose reading stopped at
// something unbounded, after reading partial, may still be a -list word: its
// text names list, or what was read is the start of a -list spelling (so
// `-l$X` may become -list=x). A word that starts with the unbounded part has
// nothing read to judge by and is not counted here.
func mayBeGoTestListWord(partial string) bool {
	if partial == "" {
		return false
	}
	if strings.Contains(partial, "list") {
		return true
	}
	for _, s := range goTestListSpellings {
		if strings.HasPrefix(s, partial) {
			return true
		}
	}
	return false
}

// readShellWord reads one word of a stage the way sh does, once: text inside
// single quotes is literal; inside double quotes a backslash escapes only $,
// `, " and \ (and is kept before anything else); outside quotes a backslash
// makes the next character literal; adjacent quoted and unquoted parts join.
// The word comes from a split at every space, so it may have been cut inside
// quotes.
//
// ok is false when the reading is not bounded: an unterminated quote (which
// is also how a word cut at a space inside quotes looks), a trailing
// backslash, a parameter, command or arithmetic expansion ($ or a backtick,
// quoted or not), an unquoted glob or brace character (* ? [ ] { }), a
// leading tilde or #, or an unquoted shell operator character (& ( ) < > | ;).
// partial is then what was read before that point, for the caller to judge
// whether the word may still matter.
func readShellWord(w string) (word, partial string, ok bool) {
	var b strings.Builder
	for i := 0; i < len(w); i++ {
		c := w[i]
		switch c {
		case '\'':
			end := strings.IndexByte(w[i+1:], '\'')
			if end < 0 {
				b.WriteString(w[i+1:])
				return "", b.String(), false
			}
			b.WriteString(w[i+1 : i+1+end])
			i += end + 1
		case '"':
			closed := false
			for i++; i < len(w); i++ {
				d := w[i]
				if d == '"' {
					closed = true
					break
				}
				if d == '$' || d == '`' {
					return "", b.String(), false
				}
				if d == '\\' && i+1 < len(w) {
					switch w[i+1] {
					case '$', '`', '"', '\\':
						i++
						d = w[i]
					}
				}
				b.WriteByte(d)
			}
			if !closed {
				return "", b.String(), false
			}
		case '\\':
			if i+1 >= len(w) {
				return "", b.String(), false
			}
			i++
			b.WriteByte(w[i])
		case '$', '`', '*', '?', '[', ']', '{', '}', '&', '(', ')', '<', '>', '|', ';':
			return "", b.String(), false
		case '~', '#':
			if i == 0 {
				return "", "", false
			}
			b.WriteByte(c)
		default:
			b.WriteByte(c)
		}
	}
	return b.String(), "", true
}

// goTestFlagShortForm drops the test. prefix go test accepts on every test
// flag (-test.run is -run), so the prefixed spelling is judged exactly like
// the short one.
func goTestFlagShortForm(tok string) string {
	for _, dashes := range []string{"--", "-"} {
		if rest, ok := strings.CutPrefix(tok, dashes+"test."); ok {
			return dashes + rest
		}
	}
	return tok
}

var pytestDeselectedRe = regexp.MustCompile(`\b[1-9][0-9]* deselected\b`)

// outputReportsDeselected reports whether pytest's output says some collected
// tests were deselected (for example by -k or -m in its configured addopts).
func outputReportsDeselected(stdout string) bool {
	return pytestDeselectedRe.MatchString(stripANSI(stdout))
}

// extractOutputTestTargets parses deterministic per-test pass/fail/skip events
// from go test -json, go test -v, and pytest -v stdout streams.
func extractOutputTestTargets(stdout string) []parsedTestTarget {
	if strings.TrimSpace(stdout) == "" {
		return nil
	}
	var out []parsedTestTarget
	scanner := bufio.NewScanner(strings.NewReader(stdout))
	scanner.Buffer(make([]byte, 0, 64*1024), 1<<20)
	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		if line == "" {
			continue
		}
		// 1. go test -json
		if strings.HasPrefix(line, "{") && strings.HasSuffix(line, "}") {
			var ev struct {
				Action  string `json:"Action"`
				Package string `json:"Package"`
				Test    string `json:"Test"`
			}
			if err := json.Unmarshal([]byte(line), &ev); err == nil && ev.Test != "" {
				if st, ok := goTestActionStatus(ev.Action); ok {
					out = append(out, parsedTestTarget{target: ev.Test, status: st})
					if ev.Package != "" {
						out = append(out, parsedTestTarget{target: ev.Package + "/" + ev.Test, status: st})
					}
					continue
				}
			}
		}
		// 2. go test -v: "--- PASS: TestName (0.00s)"
		for prefix, st := range map[string]TestTargetStatus{
			"--- PASS: ": TestTargetPassed,
			"--- FAIL: ": TestTargetFailed,
			"--- SKIP: ": TestTargetSkipped,
		} {
			if strings.HasPrefix(line, prefix) {
				rest := strings.TrimSpace(strings.TrimPrefix(line, prefix))
				if idx := strings.IndexByte(rest, ' '); idx > 0 {
					rest = rest[:idx]
				}
				if rest != "" {
					out = append(out, parsedTestTarget{target: rest, status: st})
				}
			}
		}
		// 3. pytest -v: "tests/test_a.py::test_one PASSED"
		if strings.Contains(line, "::") {
			fields := strings.Fields(line)
			if len(fields) >= 2 {
				nodeID := fields[0]
				switch fields[1] {
				case "PASSED":
					out = append(out, parsedTestTarget{target: nodeID, status: TestTargetPassed})
					if file, _, ok := strings.Cut(nodeID, "::"); ok && file != "" {
						out = append(out, parsedTestTarget{target: file, status: TestTargetPassed, wholeFile: true})
					}
				case "FAILED", "ERROR":
					out = append(out, parsedTestTarget{target: nodeID, status: TestTargetFailed})
					if file, _, ok := strings.Cut(nodeID, "::"); ok && file != "" {
						out = append(out, parsedTestTarget{target: file, status: TestTargetFailed, wholeFile: true})
					}
				case "SKIPPED":
					out = append(out, parsedTestTarget{target: nodeID, status: TestTargetSkipped})
				}
			}
		}
	}
	return out
}

// pytestStagePathTargets returns the normalized path targets named in the
// pytest stages of cmd.
func pytestStagePathTargets(cmd string) map[string]bool {
	var out map[string]bool
	for _, st := range classifyTestRunnerStages(cmd) {
		if st.kind != "pytest" {
			continue
		}
		for _, tok := range extractCommandPathTargets("pytest " + strings.Join(st.tokens, " ")) {
			if out == nil {
				out = make(map[string]bool)
			}
			out[normalizeTestTarget(tok)] = true
		}
	}
	return out
}

// pytestCommandPathStatus decides what a pytest run that exited 0 proves about
// a path named on its command line. With per-node output, the path passed only
// if at least one of its nodes passed; if every node seen for it was skipped
// it is skipped, and with no node seen it is not attested (ok is false).
// Without per-node output, a session summary that reports skips and no passes
// marks the path skipped. Any other summary proves the path passed only when
// it is the run's sole pytest path target (pathTargets); with several, the
// passes and skips cannot be placed, a path that ran no test still exits 0
// beside one that passed, and the path is not attested.
func pytestCommandPathStatus(tok, stdout string, pathTargets int) (TestTargetStatus, bool) {
	prefix := strings.TrimSuffix(normalizeTestTarget(tok), "/")
	sawNodes, sawPassed, sawSkipped := false, false, false
	for _, p := range extractOutputTestTargets(stdout) {
		if p.wholeFile || !strings.Contains(p.target, "::") {
			continue
		}
		sawNodes = true
		node := normalizeTestTarget(p.target)
		if node != prefix && !strings.HasPrefix(node, prefix+"::") &&
			!strings.HasPrefix(node, prefix+"[") && !strings.HasPrefix(node, prefix+"/") {
			continue
		}
		switch p.status {
		case TestTargetPassed:
			sawPassed = true
		case TestTargetSkipped:
			sawSkipped = true
		}
	}
	switch {
	case sawPassed:
		return TestTargetPassed, true
	case sawSkipped:
		return TestTargetSkipped, true
	case sawNodes:
		return "", false
	}
	for _, line := range strings.Split(stripANSI(stdout), "\n") {
		t := strings.TrimSpace(line)
		if hasPytestDurationSuffix(t) && positiveCountBeforeWord(t, "skipped") > 0 &&
			positiveCountBeforeWord(t, "passed") <= 0 {
			return TestTargetSkipped, true
		}
	}
	if pathTargets != 1 {
		return "", false
	}
	return TestTargetPassed, true
}

func goTestActionStatus(action string) (TestTargetStatus, bool) {
	switch action {
	case "pass":
		return TestTargetPassed, true
	case "fail":
		return TestTargetFailed, true
	case "skip":
		return TestTargetSkipped, true
	default:
		return "", false
	}
}

// runnerFlagTakesValue names test-runner flags, without leading dashes, whose
// value is a separate argument.
var runnerFlagTakesValue = map[string]bool{
	// Selection flags shared by several runners. go's -run is matched
	// separately: vitest's --run is a boolean (run once, no watch mode).
	"m": true, "k": true, "o": true, "filter": true,
	// pytest
	"ignore": true, "ignore-glob": true, "deselect": true, "p": true, "rootdir": true,
	"c": true, "junitxml": true, "junit-xml": true, "basetemp": true, "confcutdir": true,
	// go test
	"coverpkg": true, "coverprofile": true, "exec": true, "outputdir": true,
	"cpuprofile": true, "memprofile": true, "blockprofile": true, "mutexprofile": true, "trace": true,
	// jest / vitest
	"exclude": true, "testPathIgnorePatterns": true, "config": true,
}

// extractCommandPathTargets returns explicit repository path or package target
// arguments from a verification command (excluding flags and shell operators).
func extractCommandPathTargets(cmd string) []string {
	fields := strings.Fields(cmd)
	if len(fields) <= 1 {
		return nil
	}
	var out []string
	skipNext := false
	for i := 1; i < len(fields); i++ {
		tok := strings.Trim(fields[i], `"'`)
		if skipNext {
			skipNext = false
			continue
		}
		if tok == "" || strings.HasPrefix(tok, "-") {
			tok = goTestFlagShortForm(tok)
			name := strings.TrimLeft(tok, "-")
			// Everything after go test's -args goes to the test binary.
			if name == "args" {
				break
			}
			// The separate value of a value-taking flag is never a target
			// the runner ran (an ignored file, a coverage package, a config).
			if tok == "-run" || runnerFlagTakesValue[name] {
				skipNext = true
			}
			continue
		}
		if strings.ContainsAny(tok, "|&;<>") {
			break
		}
		if looksLikeTestTargetPath(tok) {
			out = append(out, tok)
		}
	}
	return out
}

func looksLikeTestTargetPath(tok string) bool {
	if tok == "." || tok == "./..." {
		return false
	}
	if strings.Contains(tok, "/") || strings.Contains(tok, "::") {
		return true
	}
	for _, suffix := range []string{"_test.go", ".test.ts", ".test.tsx", ".test.js", ".spec.ts", ".spec.js", "_test.py", ".py", ".rs"} {
		if strings.HasSuffix(tok, suffix) {
			return true
		}
	}
	return false
}

func normalizeTestTarget(s string) string {
	s = strings.TrimSpace(s)
	if s == "" {
		return ""
	}
	if strings.Contains(s, `\`) && !strings.Contains(s, " ") {
		s = filepath.ToSlash(s)
	}
	if strings.HasPrefix(s, "./") && s != "./..." {
		s = strings.TrimPrefix(s, "./")
	}
	return s
}

func validateTargetID(s string) error {
	trimmed := strings.TrimSpace(s)
	if trimmed == "" || len(trimmed) > maxTestTargetBytes {
		return fmt.Errorf("target %q must be 1-%d bytes and not blank", s, maxTestTargetBytes)
	}
	if strings.ContainsFunc(s, unicode.IsControl) {
		return fmt.Errorf("target %q contains control characters", s)
	}
	return nil
}

func isHexSHA256(s string) bool {
	if len(s) != 64 {
		return false
	}
	for i := 0; i < len(s); i++ {
		c := s[i]
		if !((c >= '0' && c <= '9') || (c >= 'a' && c <= 'f')) {
			return false
		}
	}
	return true
}

func sortTestTargets(targets []TestTargetAttestation) {
	sort.Slice(targets, func(i, j int) bool {
		if targets[i].Target != targets[j].Target {
			return targets[i].Target < targets[j].Target
		}
		return targets[i].Status < targets[j].Status
	})
}
