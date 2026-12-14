package devmap

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// Host integration and skill installation belong to `devmap`.
//
// DevCouncil used to carry a Go copy of both: the per-host MCP document table
// for its own `devcouncil` server, and a second skill installer writing the
// same `.devcouncil-skills.json` receipt and lock as `devmap skills install`.
// Two writers of one receipt and two tables of one set of host documents were
// kept in step only by tests that parsed the Rust source. Both now have one
// owner: DevCouncil hands its server and its embedded skill library to the
// calls below, over stdin, and DevMap writes them through its own table and
// its own installer.

// installBudget bounds one integrate or skill install. A cold install is the
// slow case; anything past this is a hang, not work.
const installBudget = 5 * time.Minute

// InstallMode is how an installing command treats the tree.
type InstallMode string

const (
	InstallApply  InstallMode = "apply"
	InstallCheck  InstallMode = "check"
	InstallDryRun InstallMode = "dry-run"
)

// Server is one MCP server for `devmap integrate --servers-stdin` to register
// in a host's project document, in that host's own spelling.
type Server struct {
	Name    string            `json:"name"`
	Command string            `json:"command"`
	Args    []string          `json:"args,omitempty"`
	Env     map[string]string `json:"env,omitempty"`
	Cwd     string            `json:"cwd,omitempty"`
}

// Asset is one host file an install examined.
type Asset struct {
	Path           string `json:"path"`
	Changed        bool   `json:"changed"`
	NeedsAttention bool   `json:"needs_attention"`
	Note           string `json:"note"`
}

// Guide is one agent guide an install examined.
type Guide struct {
	Path        string `json:"path"`
	Disposition string `json:"disposition"`
}

// IntegrateReport is what `devmap --json integrate` reports.
type IntegrateReport struct {
	Host                 string   `json:"host"`
	Guides               []Guide  `json:"guides"`
	SkillsWritten        []string `json:"skills_written"`
	SkillsDiffering      []string `json:"skills_differing"`
	SkillsRetired        []string `json:"skills_retired"`
	SkillsDuplicate      []string `json:"skills_duplicate"`
	SkillsNeedsAttention []string `json:"skills_needs_attention"`
	GlobalMCP            []Asset  `json:"global_mcp"`
	ProjectMCP           []Asset  `json:"project_mcp"`
	Hooks                []Asset  `json:"hooks"`
	Servers              []Asset  `json:"servers"`
	Notes                []string `json:"notes"`
	// KeptForeign names files devmap left alone because it did not generate
	// them: its own asset is not installed there, whatever Changed says.
	KeptForeign []string `json:"kept_foreign"`
	CheckOK     bool     `json:"check_ok"`
}

// DoctorReport is the subset of `devmap --root <root> doctor --json`
// diagnostics that DevCouncil surfaces in `devcouncil doctor`.
type DoctorReport struct {
	DuplicateMCPRegistrationWarning *string `json:"duplicate_mcp_registration_warning"`
	DuplicateSkillsWarning          *string `json:"duplicate_skills_warning"`
	DuplicateClaudeSkillsWarning    *string `json:"duplicate_claude_skills_warning"`
	SkillsReceiptWarning            *string `json:"skills_receipt_warning"`
}

// RetiredMCPEntry is one MCP registration planned for or retired by
// `devmap migrate claude-plugin`.
type RetiredMCPEntry struct {
	Path    string `json:"path"`
	Scope   string `json:"scope"`
	Reason  string `json:"reason"`
	Removed bool   `json:"removed"`
}

// RetiredSkillFile is one `.claude/skills/` file planned for or retired by
// `devmap migrate claude-plugin`.
type RetiredSkillFile struct {
	Path    string `json:"path"`
	Skill   string `json:"skill"`
	Removed bool   `json:"removed"`
}

// ManualFollowup is a pinned MCP entry or locally modified skill left untouched
// by `devmap migrate claude-plugin`.
type ManualFollowup struct {
	Path   string `json:"path"`
	Kind   string `json:"kind"`
	Reason string `json:"reason"`
}

// ClaudePluginMigrationReport is what `devmap --json migrate claude-plugin`
// reports.
type ClaudePluginMigrationReport struct {
	Mode            string             `json:"mode"`
	ProjectRoot     string             `json:"project_root"`
	PluginMCP       string             `json:"plugin_mcp"`
	PluginSkills    *string            `json:"plugin_skills"`
	BackupDir       *string            `json:"backup_dir"`
	Backups         map[string]string  `json:"backups"`
	RetiredMCP      []RetiredMCPEntry  `json:"retired_mcp"`
	RetiredSkills   []RetiredSkillFile `json:"retired_skills"`
	ReceiptUpdated  bool               `json:"receipt_updated"`
	ManualFollowups []ManualFollowup   `json:"manual_followups"`
	OK              bool               `json:"ok"`
}

// IntegrateOptions configures optional flags forwarded to `devmap integrate`.
type IntegrateOptions struct {
	// Command, when set, is passed as `--binary`: the devmap path written into
	// host entries. Empty sends no flag, and devmap writes its own path.
	Command string
	// RetireDuplicates forwards `--retire-duplicates` to retire self-owned
	// project duplicates beside an enabled Claude plugin.
	RetireDuplicates bool
	// Scope, when set, is passed as `--scope` (for example "project", which
	// leaves user-level host configuration untouched).
	Scope string
}

// RemovedDocument is one host document `devmap integrate --remove` examined.
type RemovedDocument struct {
	Path    string   `json:"path"`
	Servers []string `json:"servers"`
	Changed bool     `json:"changed"`
	Deleted bool     `json:"deleted"`
	Note    string   `json:"note"`
}

// RemoveReport is what `devmap --json integrate --remove` reports.
type RemoveReport struct {
	Host    string            `json:"host"`
	Removed []RemovedDocument `json:"removed"`
	Notes   []string          `json:"notes"`
	CheckOK bool              `json:"check_ok"`
}

// SkillsReport is what `devmap --json skills install` reports.
type SkillsReport struct {
	Written   []string `json:"written"`
	Differing []string `json:"differing"`
	Receipt   string   `json:"receipt"`
	CheckOK   bool     `json:"check_ok"`
}

// AgentsReport is what `devmap --json agents install` reports.
//
// Managed names every content path the document owns, matching or not, so a
// check can record the ones that already agree. Written includes the receipt
// when that file's bytes changed.
type AgentsReport struct {
	Written   []string `json:"written"`
	Differing []string `json:"differing"`
	Managed   []string `json:"managed"`
	Receipt   string   `json:"receipt"`
	CheckOK   bool     `json:"check_ok"`
}

// AgentFile is one agent or rule in an `--agents-stdin` document.
type AgentFile struct {
	Name    string `json:"name"`
	Content string `json:"content"`
}

// Skill is one skill of a library handed to `skills install --library-stdin`.
type Skill struct {
	Name    string `json:"name"`
	Content string `json:"content"`
}

// Integrate runs `devmap integrate <host>` for the client's repository and
// registers `servers` beside DevMap's own entry.
//
// command, when set, is passed as `--binary`: the devmap path written into the
// host entries. Empty sends no flag, and devmap writes its own path.
//
// Under InstallCheck a tree that differs is an answer, not a failure: the
// report comes back with CheckOK false. Anything else that exits non-zero is
// an error, and so is a check that produced no report — a check that could
// not run must not read as one that ran.
func (c *Client) Integrate(ctx context.Context, host string, mode InstallMode, servers []Server, command string) (*IntegrateReport, error) {
	return c.IntegrateWithOptions(ctx, host, mode, servers, IntegrateOptions{Command: command})
}

// IntegrateProject runs `devmap integrate <host> --scope project` so only
// project-scoped documents (such as `.codex/config.toml`) are inspected or
// updated, leaving user-level host configuration untouched.
func (c *Client) IntegrateProject(ctx context.Context, host string, mode InstallMode, servers []Server, command string) (*IntegrateReport, error) {
	return c.IntegrateWithOptions(ctx, host, mode, servers, IntegrateOptions{Command: command, Scope: "project"})
}

// IntegrateWithOptions runs `devmap integrate <host>` with the given options.
func (c *Client) IntegrateWithOptions(ctx context.Context, host string, mode InstallMode, servers []Server, opts IntegrateOptions) (*IntegrateReport, error) {
	args := []string{"integrate", host, "--project-root", c.Root}
	if opts.Scope != "" {
		args = append(args, "--scope", opts.Scope)
	}
	if opts.Command != "" {
		args = append(args, "--binary", opts.Command)
	}
	if opts.RetireDuplicates {
		args = append(args, "--retire-duplicates")
	}
	var stdin []byte
	if len(servers) > 0 {
		encoded, err := json.Marshal(map[string]any{"servers": servers})
		if err != nil {
			return nil, err
		}
		stdin = encoded
		args = append(args, "--servers-stdin")
	}
	args, err := withMode(args, mode)
	if err != nil {
		return nil, err
	}
	var report IntegrateReport
	if err := c.install(ctx, &report, mode, stdin, args...); err != nil {
		return nil, err
	}
	return &report, nil
}

// RemoveServers runs `devmap integrate <host> --remove`: it takes `devmap` and
// `servers` back out of the host documents named in `only`, and only those.
// `only` is the receipt of the apply that wrote them; an empty list is refused
// by devmap rather than read as "everywhere". Under InstallCheck a document
// that still holds a server is an answer (CheckOK false), not a failure.
func (c *Client) RemoveServers(ctx context.Context, host string, mode InstallMode, servers []Server, only []string) (*RemoveReport, error) {
	args := []string{"integrate", host, "--project-root", c.Root, "--remove"}
	for _, path := range only {
		args = append(args, "--only-path", path)
	}
	var stdin []byte
	if len(servers) > 0 {
		encoded, err := json.Marshal(map[string]any{"servers": servers})
		if err != nil {
			return nil, err
		}
		stdin = encoded
		args = append(args, "--servers-stdin")
	}
	args, err := withMode(args, mode)
	if err != nil {
		return nil, err
	}
	var report RemoveReport
	if err := c.install(ctx, &report, mode, stdin, args...); err != nil {
		return nil, err
	}
	return &report, nil
}

// InstallSkills installs `library` under each destination through `devmap
// skills install --library-stdin`, the one writer of the skill receipt.
// Destinations empty means DevMap's defaults.
func (c *Client) InstallSkills(ctx context.Context, destinations []string, library []Skill, mode InstallMode) (*SkillsReport, error) {
	if len(library) == 0 {
		return nil, errors.New("no skills to install")
	}
	encoded, err := json.Marshal(map[string]any{"skills": library})
	if err != nil {
		return nil, err
	}
	args := []string{"skills", "install", "--project-root", c.Root, "--library-stdin"}
	for _, dest := range destinations {
		args = append(args, "--destination", dest)
	}
	args, err = withMode(args, mode)
	if err != nil {
		return nil, err
	}
	var report SkillsReport
	if err := c.install(ctx, &report, mode, encoded, args...); err != nil {
		return nil, err
	}
	return &report, nil
}

// InstallAgents installs agents and rules through `devmap agents install
// --agents-stdin`, the one writer of `.devcouncil-agents.json`. The document
// is bounded like a skill library. An empty set is refused here: DevMap would
// treat it as nothing to do and report that as current.
func (c *Client) InstallAgents(ctx context.Context, agents, rules []AgentFile, mode InstallMode) (*AgentsReport, error) {
	if len(agents) == 0 && len(rules) == 0 {
		return nil, errors.New("no agents to install")
	}
	encoded, err := json.Marshal(map[string]any{"agents": agents, "rules": rules})
	if err != nil {
		return nil, err
	}
	args := []string{"agents", "install", "--project-root", c.Root, "--agents-stdin"}
	args, err = withMode(args, mode)
	if err != nil {
		return nil, err
	}
	var report AgentsReport
	if err := c.install(ctx, &report, mode, encoded, args...); err != nil {
		return nil, err
	}
	return &report, nil
}

// Doctor runs `devmap --root <root> doctor --json` and decodes its
// integration-health warnings (duplicate MCP registrations and duplicate
// project `.claude/skills/` copies beside an enabled Claude plugin).
func (c *Client) Doctor(ctx context.Context) (*DoctorReport, error) {
	absRoot, err := filepath.Abs(c.Root)
	if err != nil {
		return nil, fmt.Errorf("cannot make --root %q absolute: %w", c.Root, err)
	}
	out, err := c.invokeIn(ctx, os.TempDir(), 30*time.Second, nil, "--root", absRoot, "doctor")
	if err != nil {
		return nil, err
	}
	if out.runErr != nil {
		return nil, out.failure("doctor")
	}
	var report DoctorReport
	if err := json.NewDecoder(bytes.NewReader(out.stdout)).Decode(&report); err != nil {
		return nil, fmt.Errorf("devmap doctor returned unparseable output: %w", err)
	}
	return &report, nil
}

// MigrateClaudePlugin runs `devmap migrate claude-plugin --project-root <root>`
// in dry-run (`apply == false`) or apply (`apply == true`) mode and returns
// its structured migration receipt.
func (c *Client) MigrateClaudePlugin(ctx context.Context, apply bool) (*ClaudePluginMigrationReport, error) {
	args := []string{"migrate", "claude-plugin", "--project-root", c.Root}
	if apply {
		args = append(args, "--apply")
	} else {
		args = append(args, "--dry-run")
	}
	args, err := absolutePathArgs(args)
	if err != nil {
		return nil, err
	}
	out, err := c.invokeIn(ctx, os.TempDir(), installBudget, nil, args...)
	if err != nil {
		return nil, err
	}
	const command = "migrate claude-plugin"
	var first map[string]json.RawMessage
	decodeErr := json.NewDecoder(bytes.NewReader(out.stdout)).Decode(&first)
	if decodeErr == nil {
		if raw, hasErr := first["error"]; hasErr {
			var message string
			if json.Unmarshal(raw, &message) != nil {
				message = string(raw)
			}
			return nil, &Reported{Command: command, Message: message}
		}
	}
	if out.runErr != nil {
		return nil, out.failure(command)
	}
	if decodeErr != nil {
		return nil, fmt.Errorf("devmap %s returned unparseable output: %w", command, decodeErr)
	}
	var report ClaudePluginMigrationReport
	if err := json.NewDecoder(bytes.NewReader(out.stdout)).Decode(&report); err != nil {
		return nil, fmt.Errorf("devmap %s returned unparseable output: %w", command, err)
	}
	return &report, nil
}

func withMode(args []string, mode InstallMode) ([]string, error) {
	switch mode {
	case InstallApply:
		return args, nil
	case InstallCheck:
		return append(args, "--check"), nil
	case InstallDryRun:
		return append(args, "--dry-run"), nil
	}
	return nil, fmt.Errorf("unknown install mode %q", mode)
}

// Reported is DevMap reporting that it could not do the work — a document it
// will not rewrite, an unknown host, a malformed request — as opposed to
// reporting on a tree that differs. It is the CLI's error envelope, and
// Message is DevMap's own text, which names the file at fault.
type Reported struct {
	Command string
	Message string
}

func (r *Reported) Error() string {
	return fmt.Sprintf("devmap %s refused: %s", r.Command, r.Message)
}

// absolutePathArgs makes every path argument absolute against this process's
// working directory. devmap no longer starts in the repository, so a relative
// --project-root, --only-path or --binary would otherwise mean a different file
// than the caller named. A path that cannot be made absolute is an error.
func absolutePathArgs(args []string) ([]string, error) {
	out := slices.Clone(args)
	for i := 0; i+1 < len(out); i++ {
		switch out[i] {
		case "--project-root", "--only-path", "--binary":
			abs, err := filepath.Abs(out[i+1])
			if err != nil {
				return nil, fmt.Errorf("cannot make %s %q absolute: %w", out[i], out[i+1], err)
			}
			out[i+1] = abs
			i++
		}
	}
	return out, nil
}

// install runs one installing command and decodes its report.
//
// The report is the first JSON document on stdout, and it is a report only if
// it carries `check_ok`. A failing `--json` run that wrote no report prints the
// CLI's error envelope instead, which has no such field; decoding it as a
// report made every refusal read as a tree that differs (CheckOK defaults to
// false) and dropped the reason. Such a document is a *Reported, in every mode.
// When a report was printed first, the envelope after it is not parsed.
func (c *Client) install(ctx context.Context, into any, mode InstallMode, stdin []byte, args ...string) error {
	// Not in the repository: every installing command is handed the repository
	// as --project-root, and a working directory that is the repository is one
	// more place a file of its own could be found by name. The binary itself was
	// resolved outside it (ResolveOutside), and devmap now registers its own
	// canonical path, never a name looked up from here.
	args, err := absolutePathArgs(args)
	if err != nil {
		return err
	}
	out, err := c.invokeIn(ctx, os.TempDir(), installBudget, stdin, args...)
	if err != nil {
		return err
	}
	command := strings.Join(args[:2], " ")
	var first map[string]json.RawMessage
	decodeErr := json.NewDecoder(bytes.NewReader(out.stdout)).Decode(&first)
	_, isReport := first["check_ok"]
	if decodeErr == nil && !isReport {
		if raw, ok := first["error"]; ok {
			var message string
			if json.Unmarshal(raw, &message) != nil {
				message = string(raw)
			}
			return &Reported{Command: command, Message: message}
		}
	}
	if decodeErr == nil && isReport {
		decodeErr = json.NewDecoder(bytes.NewReader(out.stdout)).Decode(into)
	} else if decodeErr == nil {
		decodeErr = fmt.Errorf("no check_ok field: not a report")
	}
	if out.runErr != nil {
		if mode == InstallCheck && decodeErr == nil && reportsDrift(into) {
			return nil
		}
		return predatesFlag(out.failure(command), out.stderr.text)
	}
	if decodeErr != nil {
		return fmt.Errorf("devmap %s returned unparseable output: %w", command, decodeErr)
	}
	return nil
}

// reportsDrift is true for a decoded check report that says the tree differs:
// the one non-zero exit that is an answer.
func reportsDrift(report any) bool {
	switch r := report.(type) {
	case *IntegrateReport:
		return !r.CheckOK
	case *SkillsReport:
		return !r.CheckOK
	case *AgentsReport:
		return !r.CheckOK
	case *RemoveReport:
		return !r.CheckOK
	}
	return false
}

// predatesFlag names the remedy when an installed devmap is older than the
// contract: clap's refusal of an unknown flag says nothing about versions.
func predatesFlag(err error, stderr []byte) error {
	for _, flag := range []string{"--servers-stdin", "--library-stdin", "--agents-stdin", "--retire-duplicates"} {
		if bytes.Contains(stderr, []byte("unexpected argument '"+flag+"'")) {
			return fmt.Errorf("%w; this devmap predates %s — install the devmap built from this release", err, flag)
		}
	}
	return err
}

// ResolveOutside names the devmap an installing command runs, through
// proc.ResolveComponent.
//
// An explicit path — the caller's flag, else DEVMAP_BIN — is used or refused,
// never replaced by a search. Otherwise PATH and then ~/.local/bin are
// searched, refusing any candidate whose canonical location is inside root: an
// install writes host configuration, and running a binary the repository
// supplied to do it is running repository content.
func ResolveOutside(explicit, root string) (string, error) {
	override := proc.EnvOverride("DEVMAP_BIN")
	if explicit != "" {
		override = proc.Override{Path: explicit, Source: "--devmap-bin"}
	}
	found, err := proc.ResolveComponent("devmap", root, override)
	if err != nil && override.Path == "" {
		return "", fmt.Errorf("no devmap outside the repository was found on PATH or ~/.local/bin (%w); pass --devmap-bin or set DEVMAP_BIN", err)
	}
	return found, err
}

// PlainPath returns a path DevMap reported in the spelling the rest of Go uses.
//
// DevMap canonicalises every path it reports, and on Windows the canonical form
// of a drive path is the verbatim one: `\\?\C:\work\x` for `C:\work\x`, and
// `\\?\UNC\host\share\x` for `\\host\share\x`. Go joins and compares paths as
// plain text, so a verbatim path never equals the plain spelling of the same
// file, and filepath.Join(root, `\\?\C:\work\x`) is a path that does not exist.
// This is the one place devmap's spelling is converted; every reader of a
// reported path goes through it. Verbatim forms that name no drive or share
// (`\\?\Volume{...}`) are returned unchanged, because stripping their prefix
// would name a different file. Off Windows no path has the prefix, so the
// result is the input.
func PlainPath(p string) string {
	const verbatim, verbatimUNC = `\\?\`, `\\?\UNC\`
	switch {
	case strings.HasPrefix(p, verbatimUNC) && len(p) > len(verbatimUNC):
		return `\\` + p[len(verbatimUNC):]
	case strings.HasPrefix(p, verbatim) && len(p) >= len(verbatim)+2 &&
		p[len(verbatim)+1] == ':' && isDriveLetter(p[len(verbatim)]):
		return p[len(verbatim):]
	}
	return p
}

func isDriveLetter(c byte) bool { return c >= 'a' && c <= 'z' || c >= 'A' && c <= 'Z' }

// RelativeTo names a path DevMap reported relative to root when it lies
// inside it, whichever spelling of root it used: DevMap canonicalises, so on
// macOS `/var/…` arrives as `/private/var/…`. A path outside — a user-level
// config — is returned unchanged.
func RelativeTo(root, p string) string {
	p = PlainPath(p)
	roots := []string{root}
	if resolved, err := filepath.EvalSymlinks(root); err == nil && resolved != root {
		roots = append(roots, resolved)
	}
	for _, base := range roots {
		// Judged in slash form: filepath.Rel answers `..\x` on Windows, which a
		// "../" prefix check never matched, so a path outside the first root
		// tried (the 8.3 spelling of a temp dir, say) came back as
		// ../../runneradmin/... instead of being tried against the next.
		rel, err := filepath.Rel(base, p)
		if err != nil {
			continue
		}
		if rel = filepath.ToSlash(rel); rel != ".." && !strings.HasPrefix(rel, "../") {
			return rel
		}
	}
	return p
}
