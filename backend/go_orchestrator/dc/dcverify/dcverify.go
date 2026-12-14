// Package dcverify is the harness's rigor boundary.
//
// It does not implement the gates. `dcverify` already parses the unified diff,
// classifies it against planned scope, scans added lines for secrets, detects
// stubs, and intersects added lines with a coverage profile; a second
// implementation here would be a second set of verdicts to keep in step with
// the first. This package execs that binary and reads its JSON, exactly as the
// store and search boundaries do, and for the same reason: a process keeps
// CGO_ENABLED=0 and the single static binary intact, and a diff that makes the
// parser misbehave cannot take the agent loop with it.
//
// What this package owns is the part a verifier must not get wrong, which is
// refusing to report a gate it did not run:
//
//   - A missing binary is an error naming what to build, never a clean
//     `findings: []`. An empty finding list means "these gates ran and found
//     nothing", and a verifier that records that for gates which never ran has
//     turned "unexamined" into "approved" — which is the whole failure the
//     rigor layer exists to catch, committed by the layer itself.
//
//   - Coverage is measured only when a profile was supplied. Without one the
//     binary still answers, with every changed file in `coverage_unmeasured`
//     and `coverage_gaps` empty — which is byte-for-byte what a fully exercised
//     diff looks like to a caller that reads only the gaps. So Measured is set
//     from the request rather than off the wire, and a reply carrying gaps
//     nobody could have measured is refused instead of believed.
//
//   - A finding naming a gate this client cannot map is refused rather than
//     dropped. A caller turns gates into gap types; an unmapped one is a
//     blocking finding that disappears between the two processes.
//
//   - A binary speaking a different schema is refused rather than decoded
//     through the wrong shape.
package dcverify

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"strconv"
	"strings"
	"sync"
	"time"
	"unicode/utf8"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/safefile"
)

// BinaryEnv overrides binary discovery, so an operator who names a path means
// it. It is declared here rather than at the call site so the message that
// names the remedy and the code that reads it cannot drift apart.
const BinaryEnv = "MANVI_VERIFY_BINARY"

// The gates a reply may attribute a finding to. Both are spelled by
// dc-verify/src/rigor.rs and matched exactly: a gate this client does not know
// is refused in validate rather than silently carried to a caller that has no
// gap type for it.
const (
	GateStubDetection = "stub_detection"
	GateSecretScan    = "secret_scan"
	// GateAssertFreeTest and GateSkippedTest are the test-rigor checks in
	// dc-verify/src/stub_ast.rs: an added test with no assertion in its body,
	// and an added test that is unconditionally skipped.
	GateAssertFreeTest = "assert_free_test"
	GateSkippedTest    = "skipped_test"
	// GateRunnerHijack blocks test-runner hijacks (`conftest.py` `os._exit`,
	// `TestMain` omitting `m.Run()` or calling `os.Exit(0)`, `exitstatus = 0`,
	// stack-frame inspection for `pytest`/`unittest`, etc.).
	GateRunnerHijack = "runner_hijack"
	// GateLeanTCB blocks Lean 4 (`.lean`) Trusted Computing Base soundness holes
	// (`sorry`, `sorryAx`, `admit`, `native_decide`, `Lean.ofReduceBool`,
	// `Lean.trustCompiler`, `axiom`, `opaque`, `unsafe`, `@[extern]`,
	// `@[implemented_by]`, `@[csimp]`, unclosed lexical constructs, or cap truncation).
	GateLeanTCB = "lean_tcb"
	// GateStubAllowed is not a check that runs. It is where a stub-family
	// finding lands when an `allow-stub: <reason>` marker covers it: advisory,
	// carrying the reason, so the report records the decision instead of
	// losing the stub.
	GateStubAllowed = "stub_allowed"
)

// GateDiffCoverage names the coverage half of the rigor layer. It is not a
// findings gate — coverage arrives as its own arrays rather than as findings —
// so it is spelled here for the caller that reports which gates ran, and never
// compared against a finding's gate field.
const GateDiffCoverage = "diff_coverage"

// GateSubstance names the informativeness measurement. Like GateDiffCoverage it
// is not a findings gate — it arrives as its own object — so it is spelled here
// for the caller that reports which gates ran, and never compared against a
// finding's gate field.
const GateSubstance = "substance"

// The severities a finding may carry, spelled by dc-verify's Severity enum.
// Anything else is refused: Go would decode an unknown string without
// complaint, and the caller's "is this blocking" test would then answer false
// for a finding the verifier meant to block on.
const (
	SeverityBlocking = "blocking"
	SeverityAdvisory = "advisory"
)

// The strengths a finding may carry, spelled by dc-verify's Strength enum.
//
// Severity says how much a finding matters; strength says how much it can be
// trusted. Both are refused when unrecognised, and for the same reason: Go
// would decode an unknown string without complaint, and a consumer weighing a
// blocking finding would then read an unrecognised strength as the empty
// string rather than learning that the verifier speaks a vocabulary this
// client does not.
//
// StrengthDerived is the one every findings gate currently reports —
// `secret_scan` matches a credential's shape and `stub_detection` matches text,
// and neither is a measurement. That is a true and slightly uncomfortable
// description of the rigor layer, which is the point of putting it on the wire.
const (
	// StrengthProven follows from the parsed structure of the diff.
	StrengthProven = "proven"
	// StrengthObserved is read from an execution artifact the caller supplied.
	StrengthObserved = "observed"
	// StrengthDerived is a textual pattern that correlates with the thing
	// being looked for, and can match something else.
	StrengthDerived = "derived"
)

const (
	// defaultTimeout bounds one check. The work is linear in the diff plus the
	// coverage profile — a scan of added lines and a binary search per line —
	// so a large change is seconds; anything past this is a wedged child rather
	// than a slow one.
	defaultTimeout = 60 * time.Second

	// maxOutput bounds the reply. A legitimate result is the findings for one
	// diff, which is kilobytes; this is the bound on a child gone wrong,
	// applied during the copy rather than checked after it so a runaway cannot
	// allocate the whole thing before anyone looks.
	maxOutput = 16 << 20

	// maxStderr bounds the diagnostic half. It exists to make a failure
	// reportable, not to capture a log.
	maxStderr = 64 << 10

	// defaultHealthTimeout bounds the health handshake probe.
	defaultHealthTimeout = 10 * time.Second

	// defaultHealthMaxOutput bounds the health handshake reply, which is a
	// single small JSON object.
	defaultHealthMaxOutput = 64 << 10

	// waitDelay matches the other process boundaries. Killing a child does not
	// unblock Wait while something still holds its stdout pipe.
	waitDelay = 2 * time.Second
)

// ErrTimeout is wrapped by TimeoutError when a dcverify invocation exceeds its
// deadline. Callers can detect timeouts with errors.Is(err, dcverify.ErrTimeout).
var ErrTimeout = errors.New("verifier timed out")

// TimeoutError reports that a dcverify subprocess exceeded its configured bound.
type TimeoutError struct {
	Timeout time.Duration
}

func (e *TimeoutError) Error() string {
	return fmt.Sprintf("verifier timed out after %s", e.Timeout)
}

func (e *TimeoutError) Unwrap() error { return ErrTimeout }

// ExecRequest describes one bounded dcverify subprocess invocation.
type ExecRequest struct {
	Binary      string
	Args        []string
	Stdin       string
	StdinReader io.Reader
	Timeout     time.Duration
	StdoutLimit int
	StderrLimit int
}

// ExecResult is the bounded output of one dcverify subprocess invocation.
type ExecResult struct {
	Stdout           []byte
	Stderr           []byte
	StdoutOverflowed bool
	TimedOut         bool
	Err              error
}

// Runner executes a dcverify subprocess. Hosts with custom process-group or
// environment scrubbing policies (such as Manvi's runProc + childenv.Inherit)
// inject a Runner on Client rather than re-implementing wire decoding.
type Runner func(ctx context.Context, req ExecRequest) ExecResult

// TimeoutFunc computes the invocation timeout for a given subcommand ("health",
// "check", "evidence-check") and stdin payload. When nil on Client,
// Client.effectiveTimeout() is used.
type TimeoutFunc func(command string, stdin string) time.Duration

// Client runs the dcverify binary against one diff or evidence bundle.
type Client struct {
	// Binary is the path to `dcverify`.
	Binary string
	// Root is the repository the diff came from. Coverage profiles carrying
	// absolute paths are reduced against it; without it the binary uses its own
	// working directory, which a host driving it from elsewhere cannot rely on.
	Root string
	// Timeout bounds one invocation. Zero means defaultTimeout (or Lean-expanded
	// timeout when DC_VERIFY_LEAN_KERNEL is set).
	Timeout time.Duration
	// TimeoutFunc optionally overrides per-request timeout calculation.
	TimeoutFunc TimeoutFunc
	// Runner optionally overrides subprocess execution (process groups, env
	// scrubbing, capture caps). Nil uses the default proc.RunBounded runner.
	Runner Runner
	// HealthTimeout optionally overrides the health probe deadline. Zero means
	// defaultHealthTimeout (10s).
	HealthTimeout time.Duration
	// HealthMaxOutput optionally overrides the health reply byte cap. Zero means
	// defaultHealthMaxOutput (64 KiB).
	HealthMaxOutput int

	// maxOutput and maxStderr bound what one invocation may hand back, in
	// bytes. They are fields rather than the constants they shadow so a test
	// can drive the bound without generating megabytes to reach it — the same
	// reason the search and devmap boundaries carry them as fields. Nothing
	// outside this package sets them.
	maxOutput int
	maxStderr int

	// verifiedMu guards verifiedBinary, which records the Binary path that
	// passed strict SchemaVersion negotiation via Available so CheckStream
	// never invokes a v1 binary with v2 streaming flags.
	verifiedMu     sync.Mutex
	verifiedBinary string
}

// New builds a client with defaults.
func New(binary, root string) *Client {
	return &Client{
		Binary: binary, Root: root,
		maxOutput: maxOutput, maxStderr: maxStderr,
	}
}

func (c *Client) effectiveTimeout() time.Duration {
	if c != nil && c.Timeout > 0 {
		return c.Timeout
	}
	mode := strings.ToLower(strings.TrimSpace(os.Getenv("DC_VERIFY_LEAN_KERNEL")))
	if mode == "auto" || mode == "require" || mode == "1" || mode == "true" {
		step := 180 * time.Second
		if raw := strings.TrimSpace(os.Getenv("DC_LEAN_KERNEL_TIMEOUT_MS")); raw != "" {
			// ParseUint's result is uint64. time.Duration is int64, so the
			// conversion is only reached inside a constant upper bound.
			if ms, err := strconv.ParseUint(raw, 10, 64); err == nil && ms <= 600_000 {
				if ms < 50 {
					ms = 50
				}
				step = time.Duration(ms) * time.Millisecond
			} else if err == nil {
				step = 600_000 * time.Millisecond
			}
		}
		expanded := step + 60*time.Second
		if expanded < 240*time.Second {
			expanded = 240 * time.Second
		}
		return expanded
	}
	return defaultTimeout
}

// Request is one rigor check.
type Request struct {
	// Diff is the unified diff, handed to the binary on stdin.
	Diff string
	// Planned is the task's planned file paths. Scope classification splits the
	// diff against them: a changed file matching none of them is an orphan, and
	// a planned path no file matched is untouched.
	Planned []string
	// CoveragePath is an LCOV profile for the same change. Empty means the
	// coverage gate does not run — see Coverage.Measured for why that is not
	// the same as a diff with no coverage gaps.
	CoveragePath string
}

// StreamRequest is one streaming v2 rigor check (`dcverify check-stream`).
type StreamRequest struct {
	// DiffReader streams a unified diff directly to `dcverify check-stream`
	// stdin without buffering the full diff in Go memory.
	DiffReader io.Reader
	// Planned is the task's planned file paths (or binary paths in range mode).
	Planned []string
	// CoveragePath is an optional LCOV profile for the same change.
	CoveragePath string
	// MaxFileBytes overrides the per-file section byte ceiling when > 0.
	MaxFileBytes int
	// DeadlineMS overrides the overall stream wall-clock deadline when > 0.
	DeadlineMS int64
}

// Blocking reports whether this finding is one the verifier meant to block on.
//
// It reads the severity the gate assigned rather than inferring one from the
// gate name, because the assignment is the verifier's to make: dc-verify scales
// strictness by what the gate found, and a client that decided for itself would
// be a second opinion nobody asked for.
func (f Finding) Blocking() bool { return f.Severity == SeverityBlocking }

// Coverage is the diff-versus-coverage answer, with the one fact that decides
// whether any of it means anything attached to it.
type Coverage struct {
	// Measured reports whether a coverage profile was supplied at all. It is
	// set by the client from the request and never decoded from the wire: with
	// no profile the binary answers with empty Gaps, which is indistinguishable
	// from a fully exercised diff for anyone reading Gaps alone.
	Measured bool
	// Gaps are the files with unexecuted added lines. Meaningful only when
	// Measured; empty and meaningless otherwise.
	Gaps []CoverageGap
	// Unmeasured are executable changed files the profile said nothing about.
	// When Measured is false this is every executable changed file, which is
	// the honest reading of "the gate did not run".
	Unmeasured []string
	// SkippedByType are changed files coverage does not apply to at all — a
	// Markdown file has no executable lines. Reported rather than dropped,
	// because a file the gate never asked about otherwise reads exactly like a
	// file that was measured and clean.
	SkippedByType []string
}

// Result is what the verifier returned.
type Result struct {
	OK    bool   `json:"ok"`
	Error string `json:"error"`

	// SchemaVersion is the protocol version reported by the verifier (2 for
	// streaming-capable builds).
	SchemaVersion int `json:"schema_version"`
	// ScanComplete is true only when every file section in the stream was
	// scanned within the per-file byte limit (FilesSkipped is empty).
	ScanComplete bool `json:"scan_complete"`
	// FilesScanned is how many file sections were parsed and scanned.
	FilesScanned int `json:"files_scanned"`
	// FilesSkipped lists paths whose diff section exceeded the per-file cap.
	FilesSkipped []string `json:"files_skipped"`

	// Files is how many paths the diff touched: a rename counts its source
	// and its destination, both of which scope classification judges.
	Files int `json:"files"`
	// InScope and Orphans partition those files against Request.Planned, and
	// UntouchedPlanned is the planned paths no file matched.
	InScope          []string `json:"in_scope"`
	Orphans          []string `json:"orphans"`
	UntouchedPlanned []string `json:"untouched_planned"`

	Findings []Finding `json:"findings"`

	// Substance is the informativeness measurement. Unlike the coverage
	// arrays it is safe to read straight off the wire: it carries its own
	// Judged flag, so there is no "supplied by the caller" fact this client
	// has to attach before it can be acted on.
	Substance Substance `json:"substance"`

	// StubASTParsedFiles is how many changed files the test-rigor checks ran
	// on: files the stub checks parsed, in a language those checks exist for.
	// A parsed Java or C# file is not counted, since no test check reads it.
	// GatesRun names the test-rigor gates only when it is above zero.
	StubASTParsedFiles int `json:"stub_ast_parsed_files"`
	// RunnerHijackChecked reports whether the verifier ran the runner_hijack
	// gate on this invocation.
	RunnerHijackChecked bool `json:"runner_hijack_checked"`
	// LeanTCBChecked reports whether the verifier audited at least one `.lean`
	// file in this diff with the Lean 4 TCB soundness gate.
	LeanTCBChecked bool `json:"lean_tcb_checked"`

	// StubASTDegraded lists changed files, as "path: reason", that the stub
	// checks could not analyse from the syntax tree (a syntax error, a source
	// too large, a parse past its time budget) and read with the weaker line
	// checks instead.
	StubASTDegraded []string `json:"stub_ast_degraded"`

	// BinaryScanDegraded lists binary diff paths whose working-tree bytes could
	// not be read by the secret scanner, each with its structured path and reason.
	BinaryScanDegraded []BinaryScanDegradedEntry `json:"binary_scan_degraded"`

	// The coverage arrays as they arrive. Callers read Coverage instead, which
	// carries the same data with the measured/unmeasured distinction that makes
	// it safe to act on; these stay unexported-by-intent behind that accessor.
	coverageGaps          []CoverageGap
	coverageUnmeasured    []string
	coverageSkippedByType []string
	coverageMeasured      bool
}

// stderrEchoLimit bounds how much of the verifier's stderr an error carries.
const stderrEchoLimit = 512

// boundedHead is the first limit bytes of b, trimmed and cut on a rune
// boundary, marked when it was cut.
func boundedHead(b []byte, limit int) string {
	b = bytes.TrimSpace(b)
	if len(b) <= limit {
		return string(b)
	}
	cut := limit
	for cut > 0 && !utf8.RuneStart(b[cut]) {
		cut--
	}
	return string(b[:cut]) + "…"
}

// Coverage returns the coverage answer together with whether it was measured.
func (r *Result) Coverage() Coverage {
	return Coverage{
		Measured:      r.coverageMeasured,
		Gaps:          r.coverageGaps,
		Unmeasured:    r.coverageUnmeasured,
		SkippedByType: r.coverageSkippedByType,
	}
}

// GatesRun names the gates this invocation actually performed.
//
// The two findings gates are unconditional in `dcverify check`, which calls
// scan_secrets and then detect_stubs on every parsed diff — see
// rust/dc-verify/src/bin/dcverify.rs. That is a claim about another program in
// another language, so it is not left to this comment: the interop test plants
// a stub and a secret in one diff and fails if either gate stops reporting.
//
// Coverage is the conditional one, and it is named here only when a profile
// was supplied. A caller records this list as the rigor it applied, so a gate
// named here that did not run is a gate reported as passed without examining
// anything.
func (r *Result) GatesRun() []string {
	// Substance is unconditional: it reads the diff the other gates already
	// read and needs nothing from the caller, so unlike coverage there is no
	// state in which it was configured away. It is named here so a report that
	// lists the gates it applied does not leave out the one measurement that
	// ran on every pass.
	gates := []string{GateSecretScan, GateStubDetection, GateSubstance}
	if r.RunnerHijackChecked {
		gates = append(gates, GateRunnerHijack)
	}
	if r.LeanTCBChecked {
		gates = append(gates, GateLeanTCB)
	}
	// The test-rigor checks run only on files the verifier parsed in a
	// language they exist for (Rust, Go, Python, TypeScript with a source that
	// matched the diff; Java and C# are parsed for placeholders only). A diff with
	// none of those ran neither check, and naming them would report a test
	// examination that never happened. GateStubAllowed is an outcome of the
	// stub gate, not a gate of its own, and is never listed.
	if r.StubASTParsedFiles > 0 {
		gates = append(gates, GateAssertFreeTest, GateSkippedTest)
	}
	if r.coverageMeasured {
		gates = append(gates, GateDiffCoverage)
	}
	return gates
}

// ErrNoBinary is returned when no verifier is configured or none can be found.
// Callers turn it into a message naming the remedy rather than into an empty
// finding list.
var ErrNoBinary = errors.New("no dcverify binary configured")

// Check runs the rigor gates over one diff.
//
// Every error here names a fault, and none of them is reachable by a diff that
// simply earned no findings: that is a Result with an empty Findings slice.
func (c *Client) Check(ctx context.Context, req Request) (*Result, error) {
	if c == nil || c.Binary == "" {
		return nil, ErrNoBinary
	}

	args := []string{"check"}
	if len(req.Planned) > 0 {
		encoded, err := encodePlanned(req.Planned)
		if err != nil {
			return nil, err
		}
		args = append(args, "--planned", encoded)
	}
	if req.CoveragePath != "" {
		args = append(args, "--coverage", req.CoveragePath)
	}
	if c.Root != "" {
		args = append(args, "--root", c.Root)
	}

	var wire wireResult
	if err := c.run(ctx, "check", args, req.Diff, c.outputBound(), &wire); err != nil {
		return nil, err
	}
	if wire.SchemaVersion == nil {
		return nil, fmt.Errorf(
			"the verifier at %s returned no schema_version in check reply; expected schema %d. "+
				"Rebuild it from this tree (`cargo build -p dc-verify --bin dcverify`) or point %s at a v%d binary",
			c.Binary, SchemaVersion, BinaryEnv, SchemaVersion)
	}
	if *wire.SchemaVersion != SchemaVersion {
		return nil, fmt.Errorf(
			"%s check reply speaks schema %d, this harness speaks %d",
			c.Binary, *wire.SchemaVersion, SchemaVersion)
	}
	out := &Result{
		OK:                    wire.OK,
		Error:                 wire.Error,
		SchemaVersion:         *wire.SchemaVersion,
		ScanComplete:          true,
		FilesScanned:          wire.FilesScanned,
		FilesSkipped:          wire.FilesSkipped,
		Files:                 wire.Files,
		InScope:               wire.InScope,
		Orphans:               wire.Orphans,
		UntouchedPlanned:      wire.UntouchedPlanned,
		Findings:              wire.Findings,
		StubASTParsedFiles:    wire.StubASTParsedFiles,
		RunnerHijackChecked:   wire.RunnerHijackChecked,
		LeanTCBChecked:        wire.LeanTCBChecked,
		StubASTDegraded:       wire.StubASTDegraded,
		BinaryScanDegraded:    wire.BinaryScanDegraded,
		coverageGaps:          wire.CoverageGaps,
		coverageUnmeasured:    wire.CoverageUnmeasured,
		coverageSkippedByType: wire.CoverageSkippedByType,
		coverageMeasured:      req.CoveragePath != "",
	}
	if wire.ScanComplete != nil {
		out.ScanComplete = *wire.ScanComplete
	}
	if wire.Substance == nil {
		return nil, fmt.Errorf(
			"the verifier at %s returned no substance measurement; it predates the "+
				"substance gate. Rebuild it from this tree (`cargo build -p dc-verify "+
				"--bin dcverify`) or point %s at one that has it — an absent "+
				"measurement must not be read as a diff too small to measure",
			c.Binary, BinaryEnv)
	}
	out.Substance = *wire.Substance
	if err := validate(out); err != nil {
		return nil, err
	}
	return out, nil
}

// ensureStreamCapable enforces strict schema version negotiation so an older
// v1 dcverify binary is never invoked with v2 streaming flags.
func (c *Client) ensureStreamCapable(ctx context.Context) error {
	c.verifiedMu.Lock()
	already := c.verifiedBinary == c.Binary && c.Binary != ""
	c.verifiedMu.Unlock()
	if already {
		return nil
	}
	if err := c.Available(ctx); err != nil {
		return fmt.Errorf("verifier at %s does not support streaming schema %d: %w", c.Binary, SchemaVersion, err)
	}
	c.verifiedMu.Lock()
	c.verifiedBinary = c.Binary
	c.verifiedMu.Unlock()
	return nil
}

// CheckStream runs the rigor gates by streaming a unified diff directly into
// `dcverify check-stream` without buffering the whole diff in Go memory.
//
// Strict schema version negotiation via Available runs before `check-stream`
// is ever invoked, so a v1 binary is refused rather than invoked with v2 flags
// or silently downgraded to a partial v1 read.
func (c *Client) CheckStream(ctx context.Context, req StreamRequest) (*Result, error) {
	if c == nil || c.Binary == "" {
		return nil, ErrNoBinary
	}
	if req.DiffReader == nil {
		return nil, errors.New("CheckStream requires a non-nil DiffReader")
	}
	if err := c.ensureStreamCapable(ctx); err != nil {
		return nil, err
	}

	args := []string{"check-stream"}
	if len(req.Planned) > 0 {
		encoded, err := encodePlanned(req.Planned)
		if err != nil {
			return nil, err
		}
		args = append(args, "--planned", encoded)
	}
	if req.CoveragePath != "" {
		args = append(args, "--coverage", req.CoveragePath)
	}
	if c.Root != "" {
		args = append(args, "--root", c.Root)
	}
	if req.MaxFileBytes > 0 {
		args = append(args, "--max-file-bytes", strconv.Itoa(req.MaxFileBytes))
	}
	if req.DeadlineMS > 0 {
		args = append(args, "--deadline-ms", strconv.FormatInt(req.DeadlineMS, 10))
	}

	var wire wireResult
	if err := c.runReader(ctx, "check-stream", args, req.DiffReader, c.outputBound(), &wire); err != nil {
		return nil, err
	}
	if wire.SchemaVersion == nil || *wire.SchemaVersion != SchemaVersion {
		got := 0
		if wire.SchemaVersion != nil {
			got = *wire.SchemaVersion
		}
		return nil, fmt.Errorf("verifier at %s replied with schema_version %d, expected %d", c.Binary, got, SchemaVersion)
	}
	if wire.ScanComplete == nil {
		return nil, fmt.Errorf("verifier at %s omitted scan_complete in check-stream response", c.Binary)
	}
	if len(wire.FilesSkipped) > 0 && *wire.ScanComplete {
		return nil, fmt.Errorf("verifier at %s reported scan_complete=true with %d skipped file(s)", c.Binary, len(wire.FilesSkipped))
	}
	for _, skipped := range wire.FilesSkipped {
		if err := validPath(skipped); err != nil {
			return nil, fmt.Errorf("skipped path: %w", err)
		}
	}

	out := &Result{
		OK:                    wire.OK,
		Error:                 wire.Error,
		SchemaVersion:         *wire.SchemaVersion,
		ScanComplete:          *wire.ScanComplete,
		FilesScanned:          wire.FilesScanned,
		FilesSkipped:          wire.FilesSkipped,
		Files:                 wire.Files,
		InScope:               wire.InScope,
		Orphans:               wire.Orphans,
		UntouchedPlanned:      wire.UntouchedPlanned,
		Findings:              wire.Findings,
		StubASTParsedFiles:    wire.StubASTParsedFiles,
		RunnerHijackChecked:   wire.RunnerHijackChecked,
		LeanTCBChecked:        wire.LeanTCBChecked,
		StubASTDegraded:       wire.StubASTDegraded,
		BinaryScanDegraded:    wire.BinaryScanDegraded,
		coverageGaps:          wire.CoverageGaps,
		coverageUnmeasured:    wire.CoverageUnmeasured,
		coverageSkippedByType: wire.CoverageSkippedByType,
		coverageMeasured:      req.CoveragePath != "",
	}
	if wire.Substance == nil {
		return nil, fmt.Errorf(
			"the verifier at %s returned no substance measurement; rebuild it from this tree (`cargo build -p dc-verify --bin dcverify`)",
			c.Binary)
	}
	out.Substance = *wire.Substance
	if err := validate(out); err != nil {
		return nil, err
	}
	return out, nil
}

// encodePlanned renders the planned paths for the `--planned` flag, which
// separates them by newline.
//
// A path containing a newline cannot be represented: the far side would split
// it into two patterns, and a file the task planned would be classified as an
// orphan of a path that names nothing. Unix filenames may contain newlines, so
// this is refused at the boundary rather than assumed away — the whole point of
// the newline-separated encoding is that a path with a comma or a space
// survives, and silently mangling the one case it cannot carry would undo that.
func encodePlanned(planned []string) (string, error) {
	for _, path := range planned {
		if strings.ContainsAny(path, "\n\r") {
			return "", fmt.Errorf(
				"planned path %q contains a line break, which the verifier's path list cannot carry",
				path)
		}
	}
	return strings.Join(planned, "\n"), nil
}

// run is the one place this package execs the verifier.
//
// Every command (health, check, check-stream, evidence-check) goes through it
// so the bound, the caps, the group isolation, strict unknown-field decoding
// and — most of all — the refusal to read a reply as an answer unless it says
// ok cannot be present at one call site and missing at another.
func (c *Client) run(ctx context.Context, command string, args []string, stdin string, stdoutLimit int, out any) error {
	timeout := c.timeoutFor(command, stdin)
	if stdoutLimit <= 0 {
		stdoutLimit = c.outputBound()
	}
	return c.runExec(ctx, ExecRequest{
		Binary:      c.Binary,
		Args:        args,
		Stdin:       stdin,
		Timeout:     timeout,
		StdoutLimit: stdoutLimit,
		StderrLimit: c.stderrBound(),
	}, out)
}

func (c *Client) runReader(ctx context.Context, command string, args []string, stdin io.Reader, stdoutLimit int, out any) error {
	timeout := c.timeoutFor(command, "")
	if stdoutLimit <= 0 {
		stdoutLimit = c.outputBound()
	}
	return c.runExec(ctx, ExecRequest{
		Binary:      c.Binary,
		Args:        args,
		StdinReader: stdin,
		Timeout:     timeout,
		StdoutLimit: stdoutLimit,
		StderrLimit: c.stderrBound(),
	}, out)
}

func (c *Client) runExec(ctx context.Context, execReq ExecRequest, out any) error {
	var res ExecResult
	if c.Runner != nil {
		res = c.Runner(ctx, execReq)
	} else {
		res = defaultRun(ctx, execReq)
	}

	if res.TimedOut {
		return &TimeoutError{Timeout: execReq.Timeout}
	}
	if res.StdoutOverflowed {
		// Refused rather than decoded from the prefix. A truncated reply can
		// still be valid JSON — the findings array simply ends early — and
		// accepting it would report a capped sample of the gates' findings as
		// everything they found.
		return fmt.Errorf("verifier produced more than %d bytes", execReq.StdoutLimit)
	}

	if err := decodeStrictJSON(res.Stdout, out); err != nil {
		// Neither stream is echoed whole. The verifier reads a diff that may
		// hold a credential, and what it printed instead of JSON is not known
		// to be free of it; the error reaches the agent and the JSON report.
		// A bounded head of stderr stays, because that is where the verifier's
		// own diagnostics (a panic message) go, and the sizes say the rest.
		if res.Err != nil {
			return fmt.Errorf("verifier failed: %w (stderr, %d bytes: %s)", res.Err, len(res.Stderr), boundedHead(res.Stderr, stderrEchoLimit))
		}
		return fmt.Errorf("verifier returned unparseable output: %w (%d bytes on stdout)", err, len(res.Stdout))
	}
	// The OK flag is the only thing separating a real clean answer from a reply
	// that decoded into a zero value — `{}` unmarshals without error, leaving
	// every field at zero and the finding list empty.
	if ok, reason := okOf(out); !ok {
		if reason == "" {
			reason = "no reason given"
		}
		return errors.New(reason)
	}
	return nil
}

func (c *Client) timeoutFor(command, stdin string) time.Duration {
	if c.TimeoutFunc != nil {
		if d := c.TimeoutFunc(command, stdin); d > 0 {
			return d
		}
	}
	if command == "health" {
		if c.HealthTimeout > 0 {
			return c.HealthTimeout
		}
		return defaultHealthTimeout
	}
	return c.effectiveTimeout()
}

func defaultRun(ctx context.Context, req ExecRequest) ExecResult {
	ctx, cancel := context.WithTimeout(ctx, req.Timeout)
	defer cancel()

	// #nosec G204 -- req.Binary is the verifier this harness configured, and the
	// arguments are literals from this file plus paths the caller supplied as
	// flag *values*. None of them is a command, and none reaches here from a
	// model.
	cmd := exec.CommandContext(ctx, req.Binary, req.Args...)
	// See proc.ConfigureGroup. The verifier spawns nothing today, which is
	// exactly the argument that was made at the boundaries where a grandchild
	// later appeared and held the pipe open past the deadline.
	proc.ConfigureGroup(cmd)
	if req.StdinReader != nil {
		cmd.Stdin = req.StdinReader
	} else {
		cmd.Stdin = strings.NewReader(req.Stdin)
	}
	stdout := &proc.CappedBuffer{Limit: req.StdoutLimit}
	stderr := &proc.CappedBuffer{Limit: req.StderrLimit}
	cmd.Stdout = stdout
	cmd.Stderr = stderr
	cmd.WaitDelay = waitDelay

	runErr, timedOut := proc.RunBounded(ctx, cmd.Run)
	if timedOut {
		// RunBounded abandons the goroutine on a deadline, so the buffers may
		// still be written. Nothing below reads them on this path.
		return ExecResult{TimedOut: true}
	}
	return ExecResult{
		Stdout:           stdout.Bytes(),
		Stderr:           stderr.Bytes(),
		StdoutOverflowed: stdout.Overflowed(),
		Err:              runErr,
	}
}

// decodeStrictJSON decodes exactly one JSON object into out, rejecting unknown
// fields, JSON null, and trailing tokens.
func decodeStrictJSON(raw []byte, out any) error {
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 {
		return errors.New("empty stdout")
	}
	if bytes.Equal(trimmed, []byte("null")) {
		return errors.New("JSON null is not a valid verifier object")
	}
	dec := json.NewDecoder(bytes.NewReader(trimmed))
	dec.DisallowUnknownFields()
	if err := dec.Decode(out); err != nil {
		return err
	}
	var trailing any
	if err := dec.Decode(&trailing); err != io.EOF {
		return errors.New("unexpected trailing data after JSON object")
	}
	return nil
}

// validate refuses a reply that said ok but cannot be believed.
//
// Everything below is a property the caller is about to rely on, checked here
// rather than assumed because the thing that produced it is a separate program
// in a different language that this build does not compile. Each is a way for a
// misbehaving verifier to produce a report that reads as rigor applied:
//
//   - A gate name this client cannot map. The caller turns gates into gap
//     types; an unmapped gate is a blocking finding that reaches no gap.
//   - A severity outside the two the enum has. Go decodes any string into the
//     field, and `Blocking()` then answers false for a finding meant to block.
//   - A file count that does not match the scope split, since classify_scope
//     puts every file in exactly one of in_scope and orphans. A mismatch means
//     the reply is about a different set of files than the one it counted.
//   - Coverage gaps with no profile supplied, which is a measurement nobody
//     could have made.
//   - A coverage gap reporting more uncovered lines than the file had added, or
//     none at all, which makes the ratio a caller enforces on meaningless.
//   - An absolute or climbing path presented as repository contents. The
//     verifier does not emit these; that is exactly why the client must not
//     depend on it not emitting them. Containment asserted at one end only is
//     containment that a change at the other end silently removes.
func validate(out *Result) error {
	for _, finding := range out.Findings {
		switch finding.Gate {
		case GateStubDetection, GateSecretScan, GateAssertFreeTest, GateSkippedTest, GateRunnerHijack, GateLeanTCB, GateStubAllowed:
		default:
			return fmt.Errorf(
				"verifier reported a finding from gate %q, which this client cannot map to a gap; "+
					"a gate added there must be added here in the same change or its findings vanish",
				finding.Gate)
		}
		switch finding.Severity {
		case SeverityBlocking, SeverityAdvisory:
		default:
			return fmt.Errorf("finding from %s carries severity %q, which is neither %q nor %q",
				finding.Gate, finding.Severity, SeverityBlocking, SeverityAdvisory)
		}
		switch finding.Strength {
		case StrengthProven, StrengthObserved, StrengthDerived:
		default:
			return fmt.Errorf(
				"finding from %s carries strength %q, which is none of %q, %q, %q; "+
					"an unlabelled finding reads as a measurement to any caller that "+
					"weighs the field",
				finding.Gate, finding.Strength,
				StrengthProven, StrengthObserved, StrengthDerived)
		}
		if err := validPath(finding.Path); err != nil {
			return fmt.Errorf("finding path: %w", err)
		}
		if finding.Line < 1 {
			return fmt.Errorf("finding in %s carries line number %d, which names no line",
				finding.Path, finding.Line)
		}
	}

	if out.Files < 0 {
		return fmt.Errorf("verifier reported %d files, which is not a count", out.Files)
	}
	if out.StubASTParsedFiles < 0 || out.StubASTParsedFiles > out.Files {
		return fmt.Errorf("verifier reported %d parsed files for a diff of %d files",
			out.StubASTParsedFiles, out.Files)
	}

	// The substance classes must partition the added lines. Checked here as
	// well as in the crate that computes them, because this is the boundary
	// between two processes: a verifier from a different build, or one whose
	// classifier gained a class this client does not know about, would
	// otherwise hand over a ratio whose denominator does not match its parts
	// and every number derived from it would be quietly wrong.
	s := out.Substance
	if s.AddedLines < 0 || s.SubstantiveLines < 0 {
		return fmt.Errorf("substance reports %d added and %d substantive lines, which are not counts",
			s.AddedLines, s.SubstantiveLines)
	}
	if sum := s.SubstantiveLines + s.Trivial + s.Moved + s.Repeated + s.Generated; sum != s.AddedLines {
		return fmt.Errorf(
			"substance classes sum to %d but the diff added %d lines "+
				"(substantive %d, trivial %d, moved %d, repeated %d, generated %d); "+
				"every added line must fall in exactly one class or the ratio means nothing",
			sum, s.AddedLines, s.SubstantiveLines, s.Trivial, s.Moved, s.Repeated, s.Generated)
	}
	if s.Low && !s.Judged {
		return fmt.Errorf(
			"substance reports low on an unjudged diff; a diff too small to judge " +
				"has no ratio to be under a threshold")
	}
	for _, f := range s.Files {
		if err := validPath(f.Path); err != nil {
			return fmt.Errorf("substance path: %w", err)
		}
		if f.SubstantiveLines > f.AddedLines {
			return fmt.Errorf("substance reports %d substantive of %d added lines in %s",
				f.SubstantiveLines, f.AddedLines, f.Path)
		}
	}
	if total := len(out.InScope) + len(out.Orphans); total != out.Files {
		return fmt.Errorf(
			"verifier counted %d files but classified %d (%d in scope, %d orphaned); "+
				"every changed file belongs to exactly one of the two",
			out.Files, total, len(out.InScope), len(out.Orphans))
	}
	for label, paths := range map[string][]string{
		"in-scope":          out.InScope,
		"orphan":            out.Orphans,
		"unmeasured":        out.coverageUnmeasured,
		"type-skipped":      out.coverageSkippedByType,
		"untouched planned": out.UntouchedPlanned,
	} {
		for _, path := range paths {
			if err := validPath(path); err != nil {
				return fmt.Errorf("%s path: %w", label, err)
			}
		}
	}

	if !out.coverageMeasured && len(out.coverageGaps) > 0 {
		return fmt.Errorf(
			"verifier reported %d coverage gaps without a coverage profile; nothing was "+
				"measured, so nothing could be found uncovered", len(out.coverageGaps))
	}
	for _, gap := range out.coverageGaps {
		if err := validPath(gap.Path); err != nil {
			return fmt.Errorf("coverage gap path: %w", err)
		}
		if gap.AddedLines < 1 {
			return fmt.Errorf("coverage gap in %s reports %d added lines, so there was nothing to cover",
				gap.Path, gap.AddedLines)
		}
		if len(gap.UncoveredLines) == 0 {
			return fmt.Errorf("coverage gap in %s lists no uncovered line, so it is not a gap", gap.Path)
		}
		if len(gap.UncoveredLines) > gap.AddedLines {
			return fmt.Errorf(
				"coverage gap in %s reports %d uncovered lines out of %d added; a covered "+
					"proportion above one is not a measurement",
				gap.Path, len(gap.UncoveredLines), gap.AddedLines)
		}
		for _, line := range gap.UncoveredLines {
			if line < 1 {
				return fmt.Errorf("coverage gap in %s names line %d, which names no line", gap.Path, line)
			}
		}
	}
	for _, entry := range out.BinaryScanDegraded {
		if strings.TrimSpace(entry.Path) == "" {
			return errors.New("binary_scan_degraded entry has empty path")
		}
		if strings.TrimSpace(entry.Reason) == "" {
			return fmt.Errorf("binary_scan_degraded entry for %s has empty reason", entry.Path)
		}
	}
	return nil
}

// validPath refuses anything that is not a repository-relative file path.
//
// The rule is the same one the search boundary applies, asserted again here
// because this is where bytes from another process become a path a caller will
// open, quote in a gap, or hand to a repair loop.
//
// A thin adapter over safefile.ValidRepoPath, which owns the rule — see the
// twin of this comment in dc/dcgrep. "The same rule as the search boundary" is
// now true by construction rather than by two copies happening to agree.
func validPath(path string) error {
	return safefile.ValidRepoPath(path)
}

// okOf reads the ok flag and error text off whichever reply shape was decoded.
//
// A type switch rather than reflection or an interface on the wire structs:
// every supported reply shape is listed here, and a switch that stops compiling
// or fails closed when a new one is added is the behaviour wanted.
func okOf(out any) (bool, string) {
	switch reply := out.(type) {
	case *wireResult:
		return reply.OK, reply.Error
	case *HealthReply:
		return reply.OK, reply.Error
	case *EvidenceCheckResponse:
		return reply.OK, reply.Error
	default:
		return false, "the client decoded a reply shape it does not know how to check"
	}
}

// Health queries `dcverify health` and returns the validated v2 handshake reply.
func (c *Client) Health(ctx context.Context) (*HealthReply, error) {
	if c == nil || c.Binary == "" {
		return nil, ErrNoBinary
	}

	var health HealthReply
	if err := c.run(ctx, "health", []string{"health"}, "", c.healthOutputBound(), &health); err != nil {
		return nil, err
	}
	if health.Verifier != identity {
		return nil, fmt.Errorf("%s identified itself as %q, not %q", c.Binary, health.Verifier, identity)
	}
	if health.SchemaVersion == nil {
		return nil, fmt.Errorf("%s reported no schema_version, so this harness cannot tell whether it "+
			"speaks schema %d", c.Binary, SchemaVersion)
	}
	if *health.SchemaVersion != SchemaVersion {
		return nil, fmt.Errorf("%s speaks schema %d, this harness speaks %d",
			c.Binary, *health.SchemaVersion, SchemaVersion)
	}
	return &health, nil
}

// Available reports whether the verifier can be reached, by asking it to
// identify itself rather than by the absence of an error.
func (c *Client) Available(ctx context.Context) error {
	_, err := c.Health(ctx)
	return err
}

// EvidenceCheck runs `dcverify evidence-check` over an independent contract,
// evidence bundle, and artifacts directory and returns the validated report.
func (c *Client) EvidenceCheck(ctx context.Context, req EvidenceCheckRequest) (*EvidenceCheckResponse, error) {
	if c == nil || c.Binary == "" {
		return nil, ErrNoBinary
	}
	if err := validateEvidenceCheckRequest(req); err != nil {
		return nil, err
	}
	args := []string{
		"evidence-check",
		"--contract", req.Contract,
		"--bundle", req.Bundle,
		"--artifacts-root", req.ArtifactsRoot,
		"--expected-contract-sha256", req.ExpectedContractSHA256,
		"--expected-capability-sha256", req.ExpectedCapabilitySHA256,
		"--expected-run-id", req.ExpectedRunID,
		"--expected-session-id", req.ExpectedSessionID,
		"--expected-epoch", strconv.FormatUint(req.ExpectedEpoch, 10),
	}
	var reply EvidenceCheckResponse
	if err := c.run(ctx, "evidence-check", args, "", c.outputBound(), &reply); err != nil {
		return nil, err
	}
	if err := validateEvidenceCheckResponse(c.Binary, &reply); err != nil {
		return nil, err
	}
	return &reply, nil
}

func validateEvidenceCheckRequest(req EvidenceCheckRequest) error {
	for _, field := range []struct{ name, val string }{
		{"contract", req.Contract},
		{"bundle", req.Bundle},
		{"artifacts_root", req.ArtifactsRoot},
		{"expected_contract_sha256", req.ExpectedContractSHA256},
		{"expected_capability_sha256", req.ExpectedCapabilitySHA256},
		{"expected_run_id", req.ExpectedRunID},
		{"expected_session_id", req.ExpectedSessionID},
	} {
		if strings.TrimSpace(field.val) == "" {
			return fmt.Errorf("evidence-check request missing %s", field.name)
		}
	}
	if req.ExpectedEpoch < 1 {
		return fmt.Errorf("evidence-check request expected_epoch must be >= 1, got %d", req.ExpectedEpoch)
	}
	return nil
}

func validEvidenceVerdict(v string) bool {
	switch v {
	case EvidenceVerdictPassed, EvidenceVerdictFailed, EvidenceVerdictIncomplete:
		return true
	default:
		return false
	}
}

func validateEvidenceCheckResponse(binary string, reply *EvidenceCheckResponse) error {
	if reply.EvidenceSchemaVersion == nil {
		return fmt.Errorf("%s evidence-check returned no evidence_schema_version", binary)
	}
	if *reply.EvidenceSchemaVersion != EvidenceSchemaVersion {
		return fmt.Errorf("%s evidence-check speaks schema %d, this harness speaks %d",
			binary, *reply.EvidenceSchemaVersion, EvidenceSchemaVersion)
	}
	if !validEvidenceVerdict(reply.Verdict) {
		return fmt.Errorf("%s evidence-check returned unknown verdict %q", binary, reply.Verdict)
	}
	for _, cr := range reply.Criteria {
		if !validEvidenceVerdict(cr.Verdict) {
			return fmt.Errorf("%s evidence-check criterion %q returned unknown verdict %q", binary, cr.ID, cr.Verdict)
		}
	}
	for _, iss := range reply.Issues {
		if !validEvidenceVerdict(iss.Verdict) {
			return fmt.Errorf("%s evidence-check issue %q returned unknown verdict %q", binary, iss.Code, iss.Verdict)
		}
	}
	return nil
}

// outputBound, healthOutputBound and stderrBound resolve the per-invocation
// caps, so a zero-valued Client built by a caller that did not go through New
// is bounded rather than unbounded. A cap that defaults to "none" is the
// failure the cap exists for.
func (c *Client) outputBound() int {
	if c.maxOutput <= 0 {
		return maxOutput
	}
	return c.maxOutput
}

func (c *Client) healthOutputBound() int {
	if c.HealthMaxOutput > 0 {
		return c.HealthMaxOutput
	}
	if c.maxOutput > 0 && c.maxOutput < defaultHealthMaxOutput {
		return c.maxOutput
	}
	return defaultHealthMaxOutput
}

func (c *Client) stderrBound() int {
	if c.maxStderr <= 0 {
		return maxStderr
	}
	return c.maxStderr
}
