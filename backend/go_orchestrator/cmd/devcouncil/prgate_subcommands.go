package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"net/http"
	"os"
	"os/signal"
	"path/filepath"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/console"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgateapp"
)

const (
	prGateMetaSchema      = "devcouncil.pr_gate_meta/v1"
	prGateStickyBotLogin  = "github-actions[bot]"
	prGateStickyBotType   = "Bot"
	prGateMaxMetaBytes    = 65536   // <= 65536
	prGateMaxReportBytes  = 2097152 // <= 2 MiB
	prGateMaxMarkdownSize = 65536   // strictly < 65536
)

// prGateAuthHTTPClient allows unit tests to inject an httptest.NewTLSServer
// client while production always uses a fresh standard https client.
var prGateAuthHTTPClient *http.Client

type prGateMeta struct {
	Schema     string `json:"schema"`
	PRNumber   int    `json:"pr_number"`
	HeadSHA    string `json:"head_sha"`
	BaseSHA    string `json:"base_sha"`
	HeadRepoID int64  `json:"head_repo_id"`
	BaseRepoID int64  `json:"base_repo_id"`
}

type prGatePublishReport struct {
	Schema            string `json:"schema"`
	Outcome           string `json:"outcome"`
	ShouldPost        *bool  `json:"should_post"`
	StatusState       string `json:"status_state"`
	StatusDescription string `json:"status_description"`
	HeadSHA           string `json:"head_sha"`
}

func runPRGateAuth(args []string) int {
	fs := flag.NewFlagSet("pr-gate auth", flag.ContinueOnError)
	fs.SetOutput(os.Stderr)
	fs.Usage = func() {
		console.Errorf(`Usage:
  devcouncil pr-gate auth --relay-url URL [--relay-audience AUD]
                          [--repo-visibility VIS] [--repo-private BOOL]
                          [--timeout 15s]
`)
	}

	var (
		relayURL       string
		relayAudience  string
		repoVisibility string
		repoPrivate    string
		timeout        time.Duration
	)
	fs.StringVar(&relayURL, "relay-url", os.Getenv("RELAY_URL"), "GitPulse Relay base URL (https://...)")
	fs.StringVar(&relayAudience, "relay-audience", os.Getenv("RELAY_AUDIENCE"), "Optional OIDC audience (defaults to relay-url)")
	fs.StringVar(&repoVisibility, "repo-visibility", os.Getenv("REPO_VISIBILITY"), "GitHub repository visibility (public, private, internal)")
	fs.StringVar(&repoPrivate, "repo-private", os.Getenv("REPO_PRIVATE"), "GitHub repository private flag (true/false)")
	fs.DurationVar(&timeout, "timeout", 15*time.Second, "HTTP timeout for OIDC and relay authorization")

	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			return prgate.ExitPass
		}
		return prgate.ExitUsage
	}
	if fs.NArg() > 0 {
		console.Errorf("pr-gate auth: unexpected positional argument(s): %s\n", strings.Join(fs.Args(), " "))
		return prgate.ExitUsage
	}

	// Public repositories ALWAYS bypass the relay and run 100% free.
	vis := strings.ToLower(strings.TrimSpace(repoVisibility))
	priv := strings.ToLower(strings.TrimSpace(repoPrivate))
	if vis == "public" || (vis == "" && priv == "false") {
		fmt.Fprintln(os.Stdout, "::notice::DevCouncil PR Gate: public repository detected; bypassing relay authorization (free tier).")
		return prgate.ExitPass
	}

	ctx, stop := signal.NotifyContext(console.Context(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	httpClient := prGateAuthHTTPClient
	if httpClient == nil {
		if timeout <= 0 {
			timeout = 15 * time.Second
		}
		httpClient = &http.Client{Timeout: timeout}
	}

	err := prgateapp.AuthorizeActionsOIDC(ctx, prgateapp.ActionsOIDCConfig{
		RelayURL:         relayURL,
		Audience:         relayAudience,
		OIDCRequestURL:   os.Getenv("ACTIONS_ID_TOKEN_REQUEST_URL"),
		OIDCRequestToken: os.Getenv("ACTIONS_ID_TOKEN_REQUEST_TOKEN"),
		HTTPClient:       httpClient,
	})
	if err != nil {
		fmt.Fprintf(os.Stdout, "::error::devcouncil pr-gate: %s\n", sanitizeWorkflowMessage(err.Error()))
		return prgate.ExitError
	}
	return prgate.ExitPass
}

func runPRGatePublish(args []string) int {
	fs := flag.NewFlagSet("pr-gate publish", flag.ContinueOnError)
	fs.SetOutput(os.Stderr)
	fs.Usage = func() {
		console.Errorf(`Usage:
  devcouncil pr-gate publish [--workflow-run]
                             --repo OWNER/REPO --head-sha SHA
                             [--repo-id ID] [--head-repo-id ID] [--pr-number N]
                             [--report-json PATH] [--report-markdown PATH]
                             [--meta-json PATH] [--artifacts-dir DIR]
                             [--analysis-result RESULT]
                             [--post-status=true|false] [--post-comment=true|false]
                             [--api-base URL] [--timeout 30s]
`)
	}

	defaultPRNum := 0
	if raw := strings.TrimSpace(os.Getenv("PR_NUMBER")); raw != "" {
		if n, err := strconv.Atoi(raw); err == nil && n > 0 {
			defaultPRNum = n
		}
	}
	defaultHeadRepoID := os.Getenv("PR_HEAD_REPO_ID")
	if defaultHeadRepoID == "" {
		defaultHeadRepoID = os.Getenv("WORKFLOW_RUN_HEAD_REPO_ID")
	}
	defaultHeadSHA := os.Getenv("HEAD_SHA")
	if defaultHeadSHA == "" {
		defaultHeadSHA = os.Getenv("WORKFLOW_RUN_HEAD_SHA")
	}
	defaultAPIBase := strings.TrimSpace(os.Getenv("GITHUB_API_URL"))
	if defaultAPIBase == "" {
		defaultAPIBase = prgateapp.DefaultGitHubAPIBase
	}

	var (
		workflowRun    bool
		repoSlug       string
		repoID         string
		headRepoID     string
		prNumber       int
		headSHA        string
		reportJSON     string
		reportMarkdown string
		metaJSON       string
		artifactsDir   string
		analysisResult string
		postStatus     bool
		postComment    bool
		apiBase        string
		timeout        time.Duration
	)
	fs.BoolVar(&workflowRun, "workflow-run", false, "run in trusted two-job workflow_run mode (validates pr-gate-meta.json and live PR API; fails closed with error status)")
	fs.StringVar(&repoSlug, "repo", os.Getenv("GITHUB_REPOSITORY"), "GitHub repository in owner/repo format")
	fs.StringVar(&repoID, "repo-id", os.Getenv("GITHUB_REPO_ID"), "Base repository numeric ID")
	fs.StringVar(&headRepoID, "head-repo-id", defaultHeadRepoID, "PR head repository numeric ID")
	fs.IntVar(&prNumber, "pr-number", defaultPRNum, "Pull request number (direct mode)")
	fs.StringVar(&headSHA, "head-sha", defaultHeadSHA, "Verified 40-hex commit SHA")
	fs.StringVar(&reportJSON, "report-json", "", "Path to devcouncil.pr_gate/v1 JSON report")
	fs.StringVar(&reportMarkdown, "report-markdown", "", "Path to Markdown summary report")
	fs.StringVar(&metaJSON, "meta-json", "", "Path to devcouncil.pr_gate_meta/v1 metadata JSON (workflow-run mode)")
	fs.StringVar(&artifactsDir, "artifacts-dir", os.Getenv("ART_DIR"), "Directory containing pr-gate-meta.json, pr-gate.json, and pr-gate.md")
	fs.StringVar(&analysisResult, "analysis-result", os.Getenv("ANALYSIS_RESULT"), "Upstream analysis job result (workflow-run mode)")
	fs.BoolVar(&postStatus, "post-status", true, "Post devcouncil/pr-gate commit status")
	fs.BoolVar(&postComment, "post-comment", true, "Upsert bot-authored sticky PR comment")
	fs.StringVar(&apiBase, "api-base", defaultAPIBase, "GitHub REST API base URL")
	fs.DurationVar(&timeout, "timeout", 30*time.Second, "HTTP timeout for GitHub API calls")

	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			return prgate.ExitPass
		}
		return prgate.ExitUsage
	}
	if fs.NArg() > 0 {
		console.Errorf("pr-gate publish: unexpected positional argument(s): %s\n", strings.Join(fs.Args(), " "))
		return prgate.ExitUsage
	}

	ctx, stop := signal.NotifyContext(console.Context(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	if timeout <= 0 {
		timeout = 30 * time.Second
	}
	ghClient := &prgateapp.HTTPGitHubClient{
		APIBase:    apiBase,
		HTTPClient: &http.Client{Timeout: timeout},
	}

	token := strings.TrimSpace(os.Getenv("GH_TOKEN"))
	if token == "" {
		token = strings.TrimSpace(os.Getenv("GITHUB_TOKEN"))
	}

	if workflowRun {
		return runPRGatePublishWorkflowRun(ctx, ghClient, token, repoSlug, repoID, headRepoID, headSHA, artifactsDir, metaJSON, reportJSON, reportMarkdown, analysisResult, postStatus, postComment)
	}
	return runPRGatePublishDirect(ctx, ghClient, token, repoSlug, repoID, headRepoID, prNumber, headSHA, reportJSON, reportMarkdown, postStatus, postComment)
}

func runPRGatePublishDirect(
	ctx context.Context,
	gh *prgateapp.HTTPGitHubClient,
	token, repoSlug, repoID, headRepoID string,
	prNumber int,
	headSHA, reportJSONPath, reportMDPath string,
	postStatus, postComment bool,
) int {
	// Fork PRs receive Job Summary + SARIF + exit code only; never attempt GitHub API writes.
	repoID = strings.TrimSpace(repoID)
	headRepoID = strings.TrimSpace(headRepoID)
	if headRepoID == "" || repoID == "" || headRepoID != repoID {
		fmt.Fprintln(os.Stdout, "::notice::DevCouncil PR Gate: fork pull request detected; skipping PR comment and commit status writes (Job Summary written).")
		return prgate.ExitPass
	}

	if !postStatus && !postComment {
		return prgate.ExitPass
	}

	owner, repoName, err := splitRepoSlug(repoSlug)
	if err != nil {
		fmt.Fprintf(os.Stdout, "::error::DevCouncil PR Gate: %s\n", sanitizeWorkflowMessage(err.Error()))
		return prgate.ExitError
	}
	if token == "" {
		fmt.Fprintln(os.Stdout, "::error::DevCouncil PR Gate: GH_TOKEN or GITHUB_TOKEN is required to publish results")
		return prgate.ExitError
	}
	if !gitrev.IsSHA40(headSHA) {
		fmt.Fprintln(os.Stdout, "::error::DevCouncil PR Gate: refusing to post status without a valid 40-hex pull_request.head.sha")
		return prgate.ExitError
	}

	rep, err := loadPRGatePublishReport(reportJSONPath)
	if err != nil {
		fmt.Fprintf(os.Stdout, "::error::devcouncil pr-gate: %s\n", sanitizeWorkflowMessage(err.Error()))
		return prgate.ExitError
	}
	if rep.Outcome == prgate.OutcomeSkipped || rep.ShouldPost == nil || !*rep.ShouldPost {
		return prgate.ExitPass
	}
	if rep.HeadSHA != "" && rep.HeadSHA != headSHA {
		fmt.Fprintln(os.Stdout, "::error::devcouncil pr-gate: report head_sha does not match head-sha")
		return prgate.ExitError
	}

	if postStatus {
		if !isValidCommitStatusState(rep.StatusState) {
			fmt.Fprintf(os.Stdout, "::error::DevCouncil PR Gate: refusing invalid commit status state '%s'\n", sanitizeWorkflowMessage(rep.StatusState))
			return prgate.ExitError
		}
		if err := gh.PostCommitStatus(ctx, token, owner, repoName, headSHA, rep.StatusState, rep.StatusDescription); err != nil {
			fmt.Fprintf(os.Stdout, "::error::DevCouncil PR Gate: failed to post commit status: %s\n", sanitizeWorkflowMessage(err.Error()))
			return prgate.ExitError
		}
	}

	if postComment && prNumber > 0 && strings.TrimSpace(reportMDPath) != "" {
		mdBody, err := loadPRGateMarkdown(reportMDPath)
		if err != nil {
			fmt.Fprintf(os.Stdout, "::error::devcouncil pr-gate: %s\n", sanitizeWorkflowMessage(err.Error()))
			return prgate.ExitError
		}
		if err := upsertBotStickyComment(ctx, gh, token, owner, repoName, prNumber, mdBody); err != nil {
			fmt.Fprintf(os.Stdout, "::error::DevCouncil PR Gate: failed to upsert sticky PR comment: %s\n", sanitizeWorkflowMessage(err.Error()))
			return prgate.ExitError
		}
	}
	return prgate.ExitPass
}

func runPRGatePublishWorkflowRun(
	ctx context.Context,
	gh *prgateapp.HTTPGitHubClient,
	token, repoSlug, repoID, headRepoID, workflowRunHeadSHA string,
	artifactsDir, metaPath, reportJSONPath, reportMDPath, analysisResult string,
	postStatus, postComment bool,
) int {
	if !gitrev.IsSHA40(workflowRunHeadSHA) {
		fmt.Fprintln(os.Stdout, "::error::DevCouncil PR Gate: invalid workflow_run.head_sha")
		return prgate.ExitError
	}
	owner, repoName, err := splitRepoSlug(repoSlug)
	if err != nil {
		fmt.Fprintf(os.Stdout, "::error::DevCouncil PR Gate: %s\n", sanitizeWorkflowMessage(err.Error()))
		return prgate.ExitError
	}
	if token == "" {
		fmt.Fprintln(os.Stdout, "::error::DevCouncil PR Gate: GH_TOKEN or GITHUB_TOKEN is required to publish results")
		return prgate.ExitError
	}

	failClosed := func(desc string) int {
		safeDesc := sanitizeWorkflowMessage(desc)
		fmt.Fprintf(os.Stdout, "::error::%s\n", safeDesc)
		if err := gh.PostCommitStatus(ctx, token, owner, repoName, workflowRunHeadSHA, prgate.OutcomeError, safeDesc); err != nil {
			console.Errorf("pr-gate publish: fail-closed status post failed: %v\n", err)
		}
		return prgate.ExitError
	}

	if metaPath == "" && artifactsDir != "" {
		metaPath = filepath.Join(artifactsDir, "pr-gate-meta.json")
	}
	if reportJSONPath == "" && artifactsDir != "" {
		reportJSONPath = filepath.Join(artifactsDir, "pr-gate.json")
	}
	if reportMDPath == "" && artifactsDir != "" {
		reportMDPath = filepath.Join(artifactsDir, "pr-gate.md")
	}

	// Require regular, non-symlink artifact files and enforce strict size caps BEFORE parsing.
	metaBytes, err := readRegularFileCapped(metaPath, prGateMaxMetaBytes, false)
	if err != nil {
		if errors.Is(err, errArtifactTooLarge) {
			return failClosed("devcouncil pr-gate: report artifact exceeded size cap")
		}
		return failClosed("devcouncil pr-gate: analysis failed before producing required artifacts")
	}
	jsonBytes, err := readRegularFileCapped(reportJSONPath, prGateMaxReportBytes, false)
	if err != nil {
		if errors.Is(err, errArtifactTooLarge) {
			return failClosed("devcouncil pr-gate: report artifact exceeded size cap")
		}
		return failClosed("devcouncil pr-gate: analysis failed before producing required artifacts")
	}
	mdBytes, err := readRegularFileCapped(reportMDPath, prGateMaxMarkdownSize, true)
	if err != nil {
		if errors.Is(err, errArtifactTooLarge) {
			return failClosed("devcouncil pr-gate: report artifact exceeded size cap")
		}
		return failClosed("devcouncil pr-gate: analysis failed before producing required artifacts")
	}

	// Strictly validate pr-gate-meta.json.
	meta, err := parsePRGateMeta(metaBytes)
	if err != nil {
		return failClosed(err.Error())
	}
	if meta.Schema != prGateMetaSchema {
		return failClosed("devcouncil pr-gate: invalid metadata schema")
	}
	if meta.PRNumber <= 0 {
		return failClosed("devcouncil pr-gate: invalid pr_number in metadata")
	}
	if !gitrev.IsSHA40(meta.HeadSHA) || meta.HeadSHA != workflowRunHeadSHA {
		return failClosed("devcouncil pr-gate: metadata head_sha does not match workflow_run head_sha")
	}
	if meta.HeadRepoID <= 0 || meta.BaseRepoID <= 0 ||
		strconv.FormatInt(meta.HeadRepoID, 10) != strings.TrimSpace(headRepoID) ||
		strconv.FormatInt(meta.BaseRepoID, 10) != strings.TrimSpace(repoID) {
		return failClosed("devcouncil pr-gate: metadata repo IDs do not match workflow_run")
	}

	// Strictly validate pr-gate.json.
	rep, err := parsePRGatePublishReport(jsonBytes)
	if err != nil {
		return failClosed(err.Error())
	}
	if rep.Schema != prgate.SchemaVersion {
		return failClosed("devcouncil pr-gate: invalid report schema")
	}
	if rep.Outcome == prgate.OutcomeSkipped || rep.ShouldPost == nil || !*rep.ShouldPost {
		return prgate.ExitPass
	}
	if rep.HeadSHA != meta.HeadSHA {
		return failClosed("devcouncil pr-gate: report head_sha does not match metadata head_sha")
	}
	if !isValidCommitStatusState(rep.StatusState) {
		return failClosed("devcouncil pr-gate: invalid status_state in report")
	}
	// Defense in depth: never post success if the analysis job itself did not succeed.
	if rep.StatusState == prgate.OutcomeSuccess && strings.TrimSpace(analysisResult) != "success" {
		return failClosed("devcouncil pr-gate: analysis job did not succeed")
	}

	// Verify pr-gate.md carries the sticky comment marker on line 1.
	mdBody := string(mdBytes)
	if !hasStickyMarkerOnLine1(mdBody) {
		return failClosed("devcouncil pr-gate: invalid markdown report marker")
	}

	// Cross-check BOTH head_sha AND head.repo.id against the live GitHub PR API
	// so stale artifacts or cross-PR SHA reuse are rejected.
	livePR, err := gh.GetPullRequest(ctx, token, owner, repoName, meta.PRNumber)
	if err != nil {
		return failClosed("devcouncil pr-gate: failed to verify live PR metadata")
	}
	if !gitrev.IsSHA40(livePR.Head.SHA) || livePR.Head.SHA != meta.HeadSHA {
		return failClosed("devcouncil pr-gate: artifact head_sha does not match live PR head SHA")
	}
	if livePR.Head.Repo.ID != meta.HeadRepoID {
		return failClosed("devcouncil pr-gate: live PR head repo ID does not match metadata")
	}

	if postStatus {
		if err := gh.PostCommitStatus(ctx, token, owner, repoName, meta.HeadSHA, rep.StatusState, rep.StatusDescription); err != nil {
			fmt.Fprintf(os.Stdout, "::error::DevCouncil PR Gate: failed to post commit status: %s\n", sanitizeWorkflowMessage(err.Error()))
			return prgate.ExitError
		}
	}

	if postComment {
		if err := upsertBotStickyComment(ctx, gh, token, owner, repoName, meta.PRNumber, mdBody); err != nil {
			fmt.Fprintf(os.Stdout, "::error::DevCouncil PR Gate: failed to upsert sticky PR comment: %s\n", sanitizeWorkflowMessage(err.Error()))
			return prgate.ExitError
		}
	}
	return prgate.ExitPass
}

var errArtifactTooLarge = errors.New("artifact exceeded size cap")

// readRegularFileCapped enforces os.Lstat non-symlink regular file checks and
// byte size caps before reading the file into memory.
func readRegularFileCapped(path string, maxBytes int64, strictLess bool) ([]byte, error) {
	if strings.TrimSpace(path) == "" {
		return nil, errors.New("empty artifact path")
	}
	linfo, err := os.Lstat(path)
	if err != nil {
		return nil, err
	}
	if linfo.Mode()&os.ModeSymlink != 0 || !linfo.Mode().IsRegular() {
		return nil, errors.New("artifact is not a regular non-symlink file")
	}
	if (strictLess && linfo.Size() >= maxBytes) || (!strictLess && linfo.Size() > maxBytes) {
		return nil, errArtifactTooLarge
	}

	f, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	defer f.Close()

	finfo, err := f.Stat()
	if err != nil {
		return nil, err
	}
	if !os.SameFile(linfo, finfo) || !finfo.Mode().IsRegular() {
		return nil, errors.New("artifact changed during open")
	}

	limit := maxBytes + 1
	if strictLess {
		limit = maxBytes
	}
	data, err := io.ReadAll(io.LimitReader(f, limit))
	if err != nil {
		return nil, err
	}
	if (strictLess && int64(len(data)) >= maxBytes) || (!strictLess && int64(len(data)) > maxBytes) {
		return nil, errArtifactTooLarge
	}
	return data, nil
}

func parsePRGateMeta(raw []byte) (prGateMeta, error) {
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 || trimmed[0] != '{' {
		return prGateMeta{}, errors.New("devcouncil pr-gate: malformed pr-gate-meta.json")
	}
	var meta prGateMeta
	if err := json.Unmarshal(trimmed, &meta); err != nil {
		return prGateMeta{}, errors.New("devcouncil pr-gate: malformed pr-gate-meta.json")
	}
	return meta, nil
}

func parsePRGatePublishReport(raw []byte) (prGatePublishReport, error) {
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 || trimmed[0] != '{' {
		return prGatePublishReport{}, errors.New("devcouncil pr-gate: malformed pr-gate.json")
	}
	var rep prGatePublishReport
	if err := json.Unmarshal(trimmed, &rep); err != nil {
		return prGatePublishReport{}, errors.New("devcouncil pr-gate: malformed pr-gate.json")
	}
	return rep, nil
}

func loadPRGatePublishReport(path string) (prGatePublishReport, error) {
	data, err := readRegularFileCapped(path, prGateMaxReportBytes, false)
	if err != nil {
		return prGatePublishReport{}, fmt.Errorf("read report json: %w", err)
	}
	rep, err := parsePRGatePublishReport(data)
	if err != nil {
		return prGatePublishReport{}, err
	}
	if rep.Schema != prgate.SchemaVersion {
		return prGatePublishReport{}, errors.New("invalid report schema")
	}
	return rep, nil
}

func loadPRGateMarkdown(path string) (string, error) {
	data, err := readRegularFileCapped(path, prGateMaxMarkdownSize, true)
	if err != nil {
		return "", fmt.Errorf("read markdown report: %w", err)
	}
	body := string(data)
	if !hasStickyMarkerOnLine1(body) {
		return "", errors.New("invalid markdown report marker")
	}
	return body, nil
}

func hasStickyMarkerOnLine1(body string) bool {
	firstLine := body
	if idx := strings.IndexByte(body, '\n'); idx >= 0 {
		firstLine = body[:idx]
	}
	firstLine = strings.TrimSuffix(firstLine, "\r")
	return firstLine == prgate.StickyMarker
}

func upsertBotStickyComment(ctx context.Context, gh *prgateapp.HTTPGitHubClient, token, owner, repo string, prNumber int, body string) error {
	comments, err := gh.ListIssueComments(ctx, token, owner, repo, prNumber)
	if err != nil {
		return err
	}
	// Match sticky comment by BOTH hidden marker AND bot author so a PR author
	// cannot plant the marker in their own comment to hijack updates.
	for _, c := range comments {
		if c.User.Type == prGateStickyBotType &&
			c.User.Login == prGateStickyBotLogin &&
			strings.Contains(c.Body, prgate.StickyMarker) {
			_, err := gh.UpdateIssueComment(ctx, token, owner, repo, c.ID, body)
			return err
		}
	}
	_, err = gh.CreateIssueComment(ctx, token, owner, repo, prNumber, body)
	return err
}

func splitRepoSlug(slug string) (string, string, error) {
	owner, repo, ok := strings.Cut(strings.TrimSpace(slug), "/")
	if !ok || owner == "" || repo == "" || strings.Contains(repo, "/") {
		return "", "", fmt.Errorf("invalid repository slug %q (expected owner/repo)", slug)
	}
	return owner, repo, nil
}

func isValidCommitStatusState(state string) bool {
	return state == prgate.OutcomeSuccess || state == prgate.OutcomeFailure || state == prgate.OutcomeError
}

func sanitizeWorkflowMessage(s string) string {
	r := strings.NewReplacer("\r", " ", "\n", " ", "::", " ")
	return strings.TrimSpace(r.Replace(s))
}
