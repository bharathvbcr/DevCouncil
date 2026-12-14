package prgateapp

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"sort"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

const (
	// OpManviHello negotiates the Manvi serve NDJSON protocol version.
	OpManviHello = "hello"
	// OpWorkReviewPR invokes Manvi's metered, multi-persona PR review handler.
	OpWorkReviewPR = "work.review.pr"
	// ManviProtocolVersion is the NDJSON protocol version negotiated with `manvi serve`.
	ManviProtocolVersion = 1
	// DefaultManviReviewTimeout bounds a single work.review.pr NDJSON call.
	DefaultManviReviewTimeout = 3 * time.Minute
	// StickyReviewMarker identifies the GitHub App's sticky AI review summary comment.
	StickyReviewMarker = "<!-- devcouncil:pr-review -->"

	lastReviewedSHAPrefix = "<!-- devcouncil:last_reviewed_sha="
	lastReviewedSHASuffix = " -->"
	maxNDJSONLineBytes    = 4 << 20 // 4 MiB bounded NDJSON response line
	maxManviStderrBytes   = 64 << 10
)

// PRDevMapSlice carries one DevMap call-graph slice for a changed or impacted file.
// Wire-compatible with Manvi/manvi/serve.PRDevMapSlice.
type PRDevMapSlice struct {
	Path            string   `json:"path"`
	ImpactedSymbols []string `json:"impacted_symbols,omitempty"`
	Callers         []string `json:"callers,omitempty"`
	AffectedTests   []string `json:"affected_tests,omitempty"`
	Snippet         string   `json:"snippet,omitempty"`
}

// PRReviewPersona defines one independent read-only reviewer persona.
// Wire-compatible with Manvi/manvi/serve.PRReviewPersona.
type PRReviewPersona struct {
	ID            string `json:"id"`
	Persona       string `json:"persona"`
	SystemPrompt  string `json:"system_prompt,omitempty"`
	Model         string `json:"model,omitempty"`
	InferenceTier string `json:"inference_tier,omitempty"`
	MaxTokens     int    `json:"max_tokens,omitempty"`
}

// PRReviewBudgetEnvelope bounds LLM spend for one work.review.pr execution.
// Wire-compatible with Manvi/manvi/serve.PRReviewBudgetEnvelope.
type PRReviewBudgetEnvelope struct {
	MaxSpendNanoUSD int64  `json:"max_spend_nano_usd"`
	LedgerPath      string `json:"ledger_path,omitempty"`
	RunID           string `json:"run_id,omitempty"`
	EnvelopeToken   string `json:"envelope_token,omitempty"`
}

// PRReviewAutoFixConfig enables opt-in, verified patch generation for localized findings.
// Wire-compatible with Manvi/manvi/serve.PRReviewAutoFixConfig.
type PRReviewAutoFixConfig struct {
	Enabled    bool     `json:"enabled"`
	IsFork     bool     `json:"is_fork,omitempty"`
	MaxFiles   int      `json:"max_files,omitempty"`
	AllowPaths []string `json:"allow_paths,omitempty"`
}

// PRReviewParams are the wire parameters for work.review.pr.
// Wire-compatible with Manvi/manvi/serve.PRReviewParams (strict unknown-member decoding).
type PRReviewParams struct {
	CheckoutPath    string                 `json:"checkout_path"`
	BaseSHA         string                 `json:"base_sha"`
	HeadSHA         string                 `json:"head_sha"`
	LastReviewedSHA string                 `json:"last_reviewed_sha,omitempty"`
	Repository      string                 `json:"repository,omitempty"`
	PullNumber      int                    `json:"pull_number,omitempty"`
	TaskID          string                 `json:"task_id,omitempty"`
	DevMapSlices    []PRDevMapSlice        `json:"devmap_slices,omitempty"`
	Personas        []PRReviewPersona      `json:"personas,omitempty"`
	BudgetEnvelope  PRReviewBudgetEnvelope `json:"budget_envelope"`
	Rubric          *dc.ReviewRubric       `json:"rubric,omitempty"`
	AutoFix         *PRReviewAutoFixConfig `json:"auto_fix,omitempty"`
}

// PRInlineComment is one structured inline PR comment returned by work.review.pr.
type PRInlineComment struct {
	Path     string `json:"path"`
	Line     int    `json:"line"`
	Side     string `json:"side,omitempty"`
	Severity string `json:"severity"`
	Persona  string `json:"persona"`
	Body     string `json:"body"`
}

// PRReviewBudgetSummary reports authoritative budget ledger settlement for the run.
type PRReviewBudgetSummary struct {
	CeilingNanoUSD  int64  `json:"ceiling_nano_usd"`
	SettledNanoUSD  int64  `json:"settled_nano_usd"`
	RetainedNanoUSD int64  `json:"retained_nano_usd,omitempty"`
	SettledCalls    int64  `json:"settled_calls"`
	InputTokens     int    `json:"input_tokens"`
	OutputTokens    int    `json:"output_tokens"`
	InferenceTier   string `json:"inference_tier"`
}

// PRAutoFixResult describes the verified patch returned for opt-in auto-fix.
type PRAutoFixResult struct {
	Requested     bool     `json:"requested"`
	Verified      bool     `json:"verified"`
	SkippedReason string   `json:"skipped_reason,omitempty"`
	PatchDiff     string   `json:"patch_diff,omitempty"`
	FilesChanged  []string `json:"files_changed,omitempty"`
	CommitMessage string   `json:"commit_message,omitempty"`
	VerifySummary string   `json:"verify_summary,omitempty"`
}

// PRReviewResult is the structured answer from work.review.pr.
type PRReviewResult struct {
	OK                 bool                  `json:"ok"`
	ReviewRecord       dc.ReviewRecord       `json:"review_record"`
	SigningPublicKey   string                `json:"signing_public_key,omitempty"`
	Comments           []PRInlineComment     `json:"comments,omitempty"`
	Summary            string                `json:"summary"`
	ReviewedHeadSHA    string                `json:"reviewed_head_sha"`
	IncrementalFromSHA string                `json:"incremental_from_sha,omitempty"`
	FilesReviewed      []string              `json:"files_reviewed,omitempty"`
	FilesSkipped       []string              `json:"files_skipped,omitempty"`
	Budget             PRReviewBudgetSummary `json:"budget"`
	AutoFix            *PRAutoFixResult      `json:"auto_fix,omitempty"`
}

// ManviError is an error line returned by `manvi serve`.
type ManviError struct {
	Code      string `json:"code"`
	Message   string `json:"message"`
	Retryable bool   `json:"retryable,omitempty"`
}

func (e *ManviError) Error() string {
	if e == nil {
		return ""
	}
	return fmt.Sprintf("manvi serve error (%s): %s", e.Code, e.Message)
}

type ndjsonRequest struct {
	ID     string          `json:"id"`
	Op     string          `json:"op"`
	Params json.RawMessage `json:"params,omitempty"`
}

type ndjsonResponse struct {
	ID     string          `json:"id"`
	OK     bool            `json:"ok"`
	Result json.RawMessage `json:"result,omitempty"`
	Error  *ManviError     `json:"error,omitempty"`
}

type manviHelloParams struct {
	Protocol    int    `json:"protocol"`
	MinProtocol int    `json:"min_protocol,omitempty"`
	MaxProtocol int    `json:"max_protocol,omitempty"`
	Host        string `json:"host,omitempty"`
}

// ManviReviewer invokes `work.review.pr` against a Manvi serve backend.
type ManviReviewer interface {
	ReviewPR(ctx context.Context, params PRReviewParams) (PRReviewResult, error)
}

// ManviClient is a pure-stdlib Go NDJSON client for `manvi serve --posture host`.
//
// It supports two transports:
//   - Local Unix socket (`SocketPath != ""`): maintains one multiplexed
//     controller connection correlated by request ID, respecting `manvi serve --listen`
//     single-controller semantics.
//   - Per-job stdio subprocess (`Binary != ""`): spawns `manvi serve --posture host`
//     with process-group isolation and strict secret-stripped environment,
//     negotating `hello` and sending `work.review.pr` before closing stdin.
type ManviClient struct {
	// Binary is the path to the pinned `manvi` executable (stdio mode).
	Binary string
	// SocketPath is the path to a running `manvi serve --listen` Unix socket.
	// When non-empty, socket mode takes precedence over Binary.
	SocketPath string
	// Timeout bounds each work.review.pr call. Zero uses DefaultManviReviewTimeout.
	Timeout time.Duration

	seq atomic.Uint64

	sockMu  sync.Mutex
	conn    net.Conn
	writeMu sync.Mutex
	pendMu  sync.Mutex
	pending map[string]chan ndjsonResponse
	closed  bool
}

// Close shuts down any persistent Unix socket connection held by the client.
func (c *ManviClient) Close() error {
	c.sockMu.Lock()
	c.closed = true
	conn := c.conn
	c.conn = nil
	c.sockMu.Unlock()
	if conn != nil {
		return conn.Close()
	}
	return nil
}

// ReviewPR executes `work.review.pr` over NDJSON and returns the decoded result.
func (c *ManviClient) ReviewPR(ctx context.Context, params PRReviewParams) (PRReviewResult, error) {
	if params.BudgetEnvelope.MaxSpendNanoUSD <= 0 {
		return PRReviewResult{}, errors.New("refusing unbudgeted work.review.pr: budget_envelope.max_spend_nano_usd must be positive")
	}
	if strings.TrimSpace(params.CheckoutPath) == "" {
		return PRReviewResult{}, errors.New("work.review.pr requires a non-empty checkout_path")
	}
	timeout := c.Timeout
	if timeout <= 0 {
		timeout = DefaultManviReviewTimeout
	}
	callCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	if strings.TrimSpace(c.SocketPath) != "" {
		return c.callViaSocket(callCtx, params)
	}
	if strings.TrimSpace(c.Binary) != "" {
		return c.callViaStdio(callCtx, params)
	}
	return PRReviewResult{}, errors.New("manvi client is not configured (neither socket path nor binary path is set)")
}

func (c *ManviClient) nextID(prefix string) string {
	return prefix + "-" + strconv.FormatUint(c.seq.Add(1), 10)
}

func (c *ManviClient) callViaSocket(ctx context.Context, params PRReviewParams) (PRReviewResult, error) {
	if err := c.ensureSocketConn(ctx); err != nil {
		return PRReviewResult{}, err
	}
	resp, err := c.roundTripSocket(ctx, OpWorkReviewPR, params)
	if err != nil {
		return PRReviewResult{}, err
	}
	return decodePRReviewResponse(resp)
}

func (c *ManviClient) ensureSocketConn(ctx context.Context) error {
	c.sockMu.Lock()
	defer c.sockMu.Unlock()

	if c.closed {
		return errors.New("manvi client is closed")
	}
	if c.conn != nil {
		return nil
	}
	var dialer net.Dialer
	conn, err := dialer.DialContext(ctx, "unix", strings.TrimSpace(c.SocketPath))
	if err != nil {
		return fmt.Errorf("dial manvi unix socket: %w", err)
	}
	c.conn = conn
	c.pendMu.Lock()
	c.pending = make(map[string]chan ndjsonResponse)
	c.pendMu.Unlock()

	go c.readSocketLoop(conn)

	// Perform protocol handshake on the freshly connected controller stream.
	helloResp, err := c.roundTripSocket(ctx, OpManviHello, manviHelloParams{
		Protocol:    ManviProtocolVersion,
		MinProtocol: ManviProtocolVersion,
		MaxProtocol: ManviProtocolVersion,
		Host:        "devcouncil-prgateapp",
	})
	if err != nil {
		_ = conn.Close()
		c.conn = nil
		return fmt.Errorf("manvi serve hello handshake failed: %w", err)
	}
	if !helloResp.OK {
		_ = conn.Close()
		c.conn = nil
		if helloResp.Error != nil {
			return fmt.Errorf("manvi serve hello rejected: %w", helloResp.Error)
		}
		return errors.New("manvi serve hello rejected")
	}
	return nil
}

func (c *ManviClient) readSocketLoop(conn net.Conn) {
	defer func() {
		c.sockMu.Lock()
		if c.conn == conn {
			c.conn = nil
		}
		c.sockMu.Unlock()
		c.pendMu.Lock()
		for id, ch := range c.pending {
			close(ch)
			delete(c.pending, id)
		}
		c.pendMu.Unlock()
	}()

	scanner := bufio.NewScanner(conn)
	scanner.Buffer(make([]byte, 64*1024), maxNDJSONLineBytes)
	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		if line == "" {
			continue
		}
		var resp ndjsonResponse
		if err := json.Unmarshal([]byte(line), &resp); err != nil {
			continue
		}
		c.pendMu.Lock()
		ch, ok := c.pending[resp.ID]
		if ok {
			delete(c.pending, resp.ID)
		}
		c.pendMu.Unlock()
		if ok {
			ch <- resp
			close(ch)
		}
	}
}

func (c *ManviClient) roundTripSocket(ctx context.Context, op string, params any) (ndjsonResponse, error) {
	rawParams, err := json.Marshal(params)
	if err != nil {
		return ndjsonResponse{}, fmt.Errorf("marshal %s params: %w", op, err)
	}
	id := c.nextID(op)
	reqLine, err := json.Marshal(ndjsonRequest{
		ID:     id,
		Op:     op,
		Params: rawParams,
	})
	if err != nil {
		return ndjsonResponse{}, fmt.Errorf("marshal %s request: %w", op, err)
	}
	reqLine = append(reqLine, '\n')

	ch := make(chan ndjsonResponse, 1)
	c.pendMu.Lock()
	if c.pending == nil {
		c.pending = make(map[string]chan ndjsonResponse)
	}
	c.pending[id] = ch
	c.pendMu.Unlock()

	c.writeMu.Lock()
	conn := c.conn
	if conn == nil {
		c.writeMu.Unlock()
		c.pendMu.Lock()
		delete(c.pending, id)
		c.pendMu.Unlock()
		return ndjsonResponse{}, errors.New("manvi socket connection closed")
	}
	_, writeErr := conn.Write(reqLine)
	c.writeMu.Unlock()
	if writeErr != nil {
		c.pendMu.Lock()
		delete(c.pending, id)
		c.pendMu.Unlock()
		return ndjsonResponse{}, fmt.Errorf("write %s to manvi socket: %w", op, writeErr)
	}

	select {
	case resp, ok := <-ch:
		if !ok {
			return ndjsonResponse{}, fmt.Errorf("manvi socket closed while awaiting %s response", op)
		}
		return resp, nil
	case <-ctx.Done():
		c.pendMu.Lock()
		delete(c.pending, id)
		c.pendMu.Unlock()
		return ndjsonResponse{}, ctx.Err()
	}
}

func (c *ManviClient) callViaStdio(ctx context.Context, params PRReviewParams) (PRReviewResult, error) {
	bin := strings.TrimSpace(c.Binary)
	if err := ensurePathOutside(params.CheckoutPath, bin); err != nil {
		return PRReviewResult{}, err
	}

	scratchDir, err := os.MkdirTemp("", "devcouncil-manvi-stdio-*")
	if err != nil {
		return PRReviewResult{}, fmt.Errorf("create manvi scratch dir: %w", err)
	}
	defer os.RemoveAll(scratchDir)

	// #nosec G204 -- bin is a pinned manvi binary validated to live outside the untrusted checkout.
	cmd := exec.CommandContext(ctx, bin, "serve", "--posture", "host")
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = subprocessWaitDelay
	cmd.Dir = scratchDir
	cmd.Env = allowlistedManviEnv(scratchDir)

	stderrBuf := &proc.CappedBuffer{Limit: maxManviStderrBytes}
	cmd.Stderr = stderrBuf

	stdin, err := cmd.StdinPipe()
	if err != nil {
		return PRReviewResult{}, fmt.Errorf("open manvi stdin pipe: %w", err)
	}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		_ = stdin.Close()
		return PRReviewResult{}, fmt.Errorf("open manvi stdout pipe: %w", err)
	}

	if err := cmd.Start(); err != nil {
		_ = stdin.Close()
		return PRReviewResult{}, fmt.Errorf("start manvi serve: %w", err)
	}

	helloID := c.nextID("hello")
	reviewID := c.nextID("review")

	helloParams, err := json.Marshal(manviHelloParams{
		Protocol:    ManviProtocolVersion,
		MinProtocol: ManviProtocolVersion,
		MaxProtocol: ManviProtocolVersion,
		Host:        "devcouncil-prgateapp",
	})
	if err != nil {
		_ = stdin.Close()
		_ = cmd.Wait()
		return PRReviewResult{}, err
	}
	reviewParams, err := json.Marshal(params)
	if err != nil {
		_ = stdin.Close()
		_ = cmd.Wait()
		return PRReviewResult{}, err
	}

	writeReq := func(r ndjsonRequest) error {
		b, mErr := json.Marshal(r)
		if mErr != nil {
			return mErr
		}
		_, wErr := stdin.Write(append(b, '\n'))
		return wErr
	}
	if err := writeReq(ndjsonRequest{ID: helloID, Op: OpManviHello, Params: helloParams}); err != nil {
		_ = stdin.Close()
		_ = cmd.Wait()
		return PRReviewResult{}, fmt.Errorf("write hello request: %w", err)
	}
	if err := writeReq(ndjsonRequest{ID: reviewID, Op: OpWorkReviewPR, Params: reviewParams}); err != nil {
		_ = stdin.Close()
		_ = cmd.Wait()
		return PRReviewResult{}, fmt.Errorf("write work.review.pr request: %w", err)
	}
	// Closing stdin signals `manvi serve` to finish in-flight work and exit cleanly.
	_ = stdin.Close()

	var (
		gotHello  bool
		gotReview bool
		helloResp ndjsonResponse
		revResp   ndjsonResponse
	)
	scanner := bufio.NewScanner(io.LimitReader(stdout, 2*maxNDJSONLineBytes))
	scanner.Buffer(make([]byte, 64*1024), maxNDJSONLineBytes)
	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		if line == "" {
			continue
		}
		var resp ndjsonResponse
		if err := json.Unmarshal([]byte(line), &resp); err != nil {
			continue
		}
		switch resp.ID {
		case helloID:
			helloResp = resp
			gotHello = true
		case reviewID:
			revResp = resp
			gotReview = true
		}
	}
	scanErr := scanner.Err()
	waitErr := cmd.Wait()

	if ctx.Err() != nil {
		return PRReviewResult{}, fmt.Errorf("manvi serve timed out or cancelled: %w", ctx.Err())
	}
	if scanErr != nil {
		return PRReviewResult{}, fmt.Errorf("read manvi serve stdout: %w", scanErr)
	}
	if gotHello && !helloResp.OK {
		if helloResp.Error != nil {
			return PRReviewResult{}, fmt.Errorf("manvi serve hello failed: %w", helloResp.Error)
		}
		return PRReviewResult{}, errors.New("manvi serve hello failed")
	}
	if !gotReview {
		if waitErr != nil {
			return PRReviewResult{}, fmt.Errorf("manvi serve exited without work.review.pr response: %w", waitErr)
		}
		return PRReviewResult{}, errors.New("manvi serve closed stdout without work.review.pr response")
	}
	return decodePRReviewResponse(revResp)
}

func decodePRReviewResponse(resp ndjsonResponse) (PRReviewResult, error) {
	if !resp.OK {
		if resp.Error != nil {
			return PRReviewResult{}, resp.Error
		}
		return PRReviewResult{}, errors.New("manvi serve returned ok=false")
	}
	var result PRReviewResult
	if err := json.Unmarshal(resp.Result, &result); err != nil {
		return PRReviewResult{}, fmt.Errorf("decode work.review.pr result: %w", err)
	}
	return result, nil
}

// allowlistedManviEnv builds a strict subprocess environment for `manvi serve`
// that preserves AWS Bedrock / Manvi tool configuration while NEVER passing
// GitHub App private keys, webhook secrets, relay secrets, or installation tokens.
func allowlistedManviEnv(scratchDir string) []string {
	env := []string{
		"HOME=" + scratchDir,
		"TMPDIR=" + scratchDir,
		"MANVI_HARNESS_INIT_ENABLED=false",
	}
	exactAllow := map[string]bool{
		"PATH": true, "LANG": true, "LC_ALL": true, "LC_CTYPE": true, "TZ": true,
		"SSL_CERT_FILE": true, "SSL_CERT_DIR": true,
	}
	prefixAllow := []string{"AWS_", "MANVI_"}
	for _, entry := range os.Environ() {
		k, v, ok := strings.Cut(entry, "=")
		if !ok || v == "" {
			continue
		}
		if isForbiddenCredentialEnv(k) {
			continue
		}
		if exactAllow[k] {
			env = append(env, k+"="+v)
			continue
		}
		for _, pfx := range prefixAllow {
			if strings.HasPrefix(k, pfx) {
				env = append(env, k+"="+v)
				break
			}
		}
	}
	return env
}

func isForbiddenCredentialEnv(key string) bool {
	upper := strings.ToUpper(strings.TrimSpace(key))
	for _, forbidden := range []string{
		"GITHUB_", "GH_", "GIT_ASKPASS", "GIT_CREDENTIALS",
		"DEVCOUNCIL_WEBHOOK", "DEVCOUNCIL_APP_", "DEVCOUNCIL_RELAY",
		"GITPULSE_PR_GATE_APP_SECRET",
	} {
		if strings.HasPrefix(upper, forbidden) || strings.Contains(upper, "GITHUB_TOKEN") {
			return true
		}
	}
	return false
}

// BuildDevMapSlices maps deterministic static gate & DevMap blast-radius output
// from prgate.Report into PRDevMapSlice entries for work.review.pr.
func BuildDevMapSlices(report prgate.Report) []PRDevMapSlice {
	byPath := make(map[string]*PRDevMapSlice)
	ensure := func(p string) *PRDevMapSlice {
		p = strings.TrimSpace(p)
		if p == "" || p == "[withheld-secret-path]" || gitrev.CheckRepoPath(p) != nil {
			return nil
		}
		if existing, ok := byPath[p]; ok {
			return existing
		}
		s := &PRDevMapSlice{Path: p}
		byPath[p] = s
		return s
	}

	affectedTests := make([]string, 0, len(report.Blast.AffectedTests))
	for _, t := range report.Blast.AffectedTests {
		if trimmed := strings.TrimSpace(t); trimmed != "" {
			affectedTests = append(affectedTests, trimmed)
		}
	}
	sort.Strings(affectedTests)

	for _, f := range report.Findings {
		s := ensure(f.Path)
		if s == nil {
			continue
		}
		if f.GapType != "" {
			s.ImpactedSymbols = appendUnique(s.ImpactedSymbols, "gate:"+f.GapType)
		}
	}
	for _, p := range report.SensitivePaths {
		if s := ensure(p); s != nil {
			s.ImpactedSymbols = appendUnique(s.ImpactedSymbols, "sensitive_path")
		}
	}
	for _, p := range report.DependencyPaths {
		if s := ensure(p); s != nil {
			s.ImpactedSymbols = appendUnique(s.ImpactedSymbols, "dependency_manifest")
		}
	}

	if len(byPath) == 0 && len(affectedTests) > 0 {
		for _, t := range affectedTests {
			if s := ensure(t); s != nil {
				s.AffectedTests = appendUnique(s.AffectedTests, t)
			}
		}
	} else if len(affectedTests) > 0 {
		for _, s := range byPath {
			s.AffectedTests = append([]string(nil), affectedTests...)
		}
	}

	if len(byPath) == 0 {
		return nil
	}
	paths := make([]string, 0, len(byPath))
	for p := range byPath {
		paths = append(paths, p)
	}
	sort.Strings(paths)

	out := make([]PRDevMapSlice, 0, len(paths))
	for _, p := range paths {
		out = append(out, *byPath[p])
	}
	return out
}

func appendUnique(items []string, val string) []string {
	for _, existing := range items {
		if existing == val {
			return items
		}
	}
	return append(items, val)
}

// ExtractLastReviewedSHA parses the 40-hex commit SHA embedded in a sticky
// DevCouncil PR review comment marker. Returns "" if absent or invalid.
func ExtractLastReviewedSHA(body string) string {
	idx := strings.Index(body, lastReviewedSHAPrefix)
	if idx < 0 {
		return ""
	}
	rest := body[idx+len(lastReviewedSHAPrefix):]
	end := strings.Index(rest, lastReviewedSHASuffix)
	if end < 0 {
		return ""
	}
	sha := strings.TrimSpace(rest[:end])
	if !gitrev.IsSHA40(sha) {
		return ""
	}
	return sha
}

// FindStickyReviewComment locates the app's sticky review summary comment
// (requiring BOTH StickyReviewMarker AND a bot author so untrusted users cannot
// spoof `last_reviewed_sha`).
func FindStickyReviewComment(comments []IssueComment) (*IssueComment, string) {
	for i := len(comments) - 1; i >= 0; i-- {
		c := comments[i]
		if !IsBotAuthor(c.User) {
			continue
		}
		if !strings.Contains(c.Body, StickyReviewMarker) {
			continue
		}
		found := c
		return &found, ExtractLastReviewedSHA(c.Body)
	}
	return nil, ""
}

// FormatStickyReviewComment renders the sticky PR summary comment embedding
// StickyReviewMarker and the reviewed head commit SHA for incremental re-pushes.
func FormatStickyReviewComment(headSHA string, res PRReviewResult) string {
	var b strings.Builder
	b.WriteString(StickyReviewMarker)
	b.WriteByte('\n')
	if gitrev.IsSHA40(headSHA) {
		b.WriteString(lastReviewedSHAPrefix)
		b.WriteString(headSHA)
		b.WriteString(lastReviewedSHASuffix)
		b.WriteByte('\n')
	}
	b.WriteString("## DevCouncil AI Review Summary\n\n")
	if strings.TrimSpace(res.Summary) != "" {
		b.WriteString(strings.TrimSpace(res.Summary))
		b.WriteString("\n\n")
	}
	if res.IncrementalFromSHA != "" {
		fmt.Fprintf(&b, "- **Scope**: incremental delta `%s..%s` (%d file(s) reviewed, %d unchanged skipped)\n",
			shortSHA(res.IncrementalFromSHA), shortSHA(headSHA), len(res.FilesReviewed), len(res.FilesSkipped))
	} else {
		fmt.Fprintf(&b, "- **Reviewed commit**: `%s` (%d file(s) reviewed)\n", shortSHA(headSHA), len(res.FilesReviewed))
	}
	fmt.Fprintf(&b, "- **Inline comments**: %d\n", len(res.Comments))
	if res.Budget.CeilingNanoUSD > 0 {
		fmt.Fprintf(&b, "- **Metered spend**: %d / %d nano-USD (%d in / %d out tokens, tier `%s`)\n",
			res.Budget.SettledNanoUSD, res.Budget.CeilingNanoUSD, res.Budget.InputTokens, res.Budget.OutputTokens, res.Budget.InferenceTier)
	}
	return b.String()
}

func shortSHA(sha string) string {
	if len(sha) > 12 {
		return sha[:12]
	}
	return sha
}
