package dc

import (
	"fmt"
	"path"
	"slices"
	"strings"
)

// ReportFormat identifies the machine-readable report format emitted by a
// structured verification runner.
type ReportFormat string

const (
	ReportFormatNone       ReportFormat = ""
	ReportFormatGoTestJSON ReportFormat = "go_test_json"
	ReportFormatJUnitXML   ReportFormat = "junit_xml"
	ReportFormatCargoJSON  ReportFormat = "cargo_json"
	ReportFormatVitestJSON ReportFormat = "vitest_json"
	ReportFormatJestJSON   ReportFormat = "jest_json"
)

// Valid reports whether f is empty or a supported structured report format.
func (f ReportFormat) Valid() bool {
	switch f {
	case ReportFormatNone,
		ReportFormatGoTestJSON,
		ReportFormatJUnitXML,
		ReportFormatCargoJSON,
		ReportFormatVitestJSON,
		ReportFormatJestJSON:
		return true
	}
	return false
}

// RunnerDescriptor declares one verification command executed directly via exec
// without a shell wrapper.
type RunnerDescriptor struct {
	// ID optionally names this check so static_check acceptance criteria can
	// bind to it via check_ids.
	ID string `json:"id,omitempty"`
	// Runner is the executable to invoke directly (e.g. "go", "pytest", "cargo", "npx").
	Runner string `json:"runner"`
	// Args are the argv elements passed directly to Runner without shell expansion.
	Args []string `json:"args,omitempty"`
	// Env carries optional KEY=VALUE overrides extracted from legacy commands or
	// declared explicitly on the descriptor.
	Env map[string]string `json:"env,omitempty"`
	// ReportFormat declares the structured report parser to apply to the runner's
	// output or generated report file. Empty leaves custom wrappers untouched.
	ReportFormat ReportFormat `json:"report_format,omitempty"`
}

// Display returns a deterministic human-readable representation of the descriptor.
func (d RunnerDescriptor) Display() string {
	parts := make([]string, 0, 1+len(d.Args))
	if d.Runner != "" {
		parts = append(parts, d.Runner)
	}
	parts = append(parts, d.Args...)
	return strings.Join(parts, " ")
}

// Validate checks that the descriptor can be executed directly without a shell
// wrapper and does not carry shell metacharacters or quiet flags that suppress
// test reporting.
func (d RunnerDescriptor) Validate() error {
	runner := strings.TrimSpace(d.Runner)
	if runner == "" {
		return fmt.Errorf("verification runner must not be empty")
	}
	if strings.ContainsAny(runner, " \t\r\n|>&;()`") {
		return fmt.Errorf("verification runner %q contains shell syntax or whitespace", d.Runner)
	}
	if !d.ReportFormat.Valid() {
		return fmt.Errorf("unsupported report_format %q", d.ReportFormat)
	}
	for k, v := range d.Env {
		if !isEnvVarName(k) {
			return fmt.Errorf("invalid environment variable name %q", k)
		}
		if strings.ContainsAny(v, "\x00\r\n") {
			return fmt.Errorf("environment variable %q contains control characters", k)
		}
	}
	base := baseExecutable(runner)
	if isShellExecutable(base) {
		for _, arg := range d.Args {
			if arg == "-c" || arg == "/c" || arg == "/C" || arg == "-lc" {
				return fmt.Errorf("shell wrapper %q %q is not allowed; declare the runner and args directly", d.Runner, arg)
			}
		}
	}
	if kind, isTest := ClassifyRunnerDescriptor(d); isTest {
		for _, arg := range d.Args {
			if strings.ContainsAny(arg, "\r\n\x00") {
				return fmt.Errorf("test runner argument %q contains control characters", arg)
			}
			if isQuietFlag(arg) {
				return fmt.Errorf("quiet flag %q is rejected on %s because it suppresses structured test reporting", arg, kind)
			}
			if isNonExecutionTestFlag(kind, arg) {
				return fmt.Errorf("non-execution flag %q is rejected on %s because it does not run tests", arg, kind)
			}
		}
	}
	return nil
}

// ParseLegacyCommand is the deprecation adapter for legacy task manifests that
// store raw command strings in expected_tests or allowed_commands.
//
// It tokenizes a single command without invoking a shell and rejects any
// unquoted shell redirects (> or <), pipes (|), command chaining (& or ;),
// subshells, command substitutions, or test-runner quiet flags at validation
// time.
func ParseLegacyCommand(raw string) (RunnerDescriptor, error) {
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" {
		return RunnerDescriptor{}, fmt.Errorf("verification command must not be empty")
	}
	if strings.ContainsAny(trimmed, "\r\n\x00") {
		return RunnerDescriptor{}, fmt.Errorf("verification command contains line breaks or NUL bytes")
	}
	tokens, err := splitDirectCommandTokens(trimmed)
	if err != nil {
		return RunnerDescriptor{}, err
	}
	if len(tokens) == 0 {
		return RunnerDescriptor{}, fmt.Errorf("verification command has no executable")
	}

	env := map[string]string{}
	for len(tokens) > 0 && isEnvAssignmentToken(tokens[0]) {
		k, v, _ := strings.Cut(tokens[0], "=")
		env[k] = v
		tokens = tokens[1:]
	}
	if len(tokens) > 1 && (tokens[0] == "env" || tokens[0] == "time") {
		rest := tokens[1:]
		extraEnv := map[string]string{}
		for len(rest) > 0 {
			if isEnvAssignmentToken(rest[0]) {
				k, v, _ := strings.Cut(rest[0], "=")
				extraEnv[k] = v
				rest = rest[1:]
				continue
			}
			if strings.HasPrefix(rest[0], "-") {
				rest = rest[1:]
				continue
			}
			break
		}
		if len(rest) > 0 {
			for k, v := range extraEnv {
				env[k] = v
			}
			tokens = rest
		}
	}
	if len(tokens) == 0 {
		return RunnerDescriptor{}, fmt.Errorf("verification command has no executable after environment assignments")
	}

	desc := RunnerDescriptor{
		Runner: tokens[0],
		Args:   tokens[1:],
	}
	if len(env) > 0 {
		desc.Env = env
	}
	desc.ReportFormat = InferReportFormat(desc)
	if err := desc.Validate(); err != nil {
		return RunnerDescriptor{}, err
	}
	return desc, nil
}

// InferReportFormat returns the standard structured report format for known
// built-in test runners, or ReportFormatNone for custom wrappers / non-test
// commands so custom wrappers are never broken by unexpected flags.
func InferReportFormat(d RunnerDescriptor) ReportFormat {
	if d.ReportFormat != ReportFormatNone {
		return d.ReportFormat
	}
	kind, ok := ClassifyRunnerDescriptor(d)
	if !ok {
		return ReportFormatNone
	}
	switch kind {
	case "go_test":
		return ReportFormatGoTestJSON
	case "pytest":
		return ReportFormatJUnitXML
	case "cargo_test":
		if slices.Contains(d.Args, "--format=json") || containsAdjacent(d.Args, "--format", "json") ||
			slices.Contains(d.Args, "--message-format=json") {
			return ReportFormatCargoJSON
		}
		return ReportFormatCargoJSON
	case "vitest":
		return ReportFormatVitestJSON
	case "jest":
		return ReportFormatJestJSON
	default:
		return ReportFormatNone
	}
}

// ClassifyRunnerDescriptor identifies recognized test runners from a structured
// descriptor (handling wrappers like `uv run`, `poetry run`, `npx`, `pnpm`,
// `yarn`, `bun`, `python -m pytest`, etc.).
func ClassifyRunnerDescriptor(d RunnerDescriptor) (string, bool) {
	fields := make([]string, 0, 1+len(d.Args))
	if d.Runner != "" {
		fields = append(fields, d.Runner)
	}
	fields = append(fields, d.Args...)
	if len(fields) == 0 {
		return "", false
	}
	if len(fields) >= 2 && (baseExecutable(fields[0]) == "uv" || baseExecutable(fields[0]) == "poetry") && fields[1] == "run" {
		fields = fields[2:]
	}
	if len(fields) == 0 {
		return "", false
	}
	prog := baseExecutable(fields[0])
	switch prog {
	case "pytest", "py.test":
		return "pytest", true
	case "python", "python3":
		for i := 1; i+1 < len(fields); i++ {
			if fields[i] == "-m" {
				switch fields[i+1] {
				case "pytest":
					return "pytest", true
				case "unittest":
					return "unittest", true
				}
				break
			}
		}
	case "cargo":
		if idx := firstCargoSubcommand(fields[1:]); idx >= 0 && fields[1+idx] == "test" {
			return "cargo_test", true
		}
	case "go":
		rest := skipGoGlobalFlags(fields[1:])
		if len(rest) > 0 && rest[0] == "test" {
			return "go_test", true
		}
	case "vitest":
		return "vitest", true
	case "jest":
		return "jest", true
	case "npx":
		rest := fields[1:]
		for len(rest) > 0 && strings.HasPrefix(rest[0], "-") {
			rest = rest[1:]
		}
		if len(rest) > 0 {
			switch baseExecutable(rest[0]) {
			case "vitest":
				return "vitest", true
			case "jest":
				return "jest", true
			}
		}
	case "bun":
		if len(fields) >= 2 && fields[1] == "test" {
			return "bun_test", true
		}
	case "npm", "pnpm", "yarn":
		if len(fields) >= 2 && (fields[1] == "test" || (fields[1] == "run" && len(fields) >= 3 && fields[2] == "test")) {
			return "npm_test", true
		}
		if len(fields) >= 2 && fields[1] == "exec" && len(fields) >= 3 {
			switch baseExecutable(fields[2]) {
			case "vitest":
				return "vitest", true
			case "jest":
				return "jest", true
			}
		}
	case "swift":
		if len(fields) >= 2 && fields[1] == "test" && (len(fields) < 3 || fields[2] != "list") {
			return "swift_test", true
		}
	}
	return "", false
}

func splitDirectCommandTokens(raw string) ([]string, error) {
	var tokens []string
	var cur strings.Builder
	inSingle, inDouble, escaped := false, false, false
	hasToken := false

	for i := 0; i < len(raw); i++ {
		c := raw[i]
		if escaped {
			cur.WriteByte(c)
			escaped = false
			hasToken = true
			continue
		}
		if !inSingle && c == '\\' {
			escaped = true
			hasToken = true
			continue
		}
		if !inDouble && c == '\'' {
			inSingle = !inSingle
			hasToken = true
			continue
		}
		if !inSingle && c == '"' {
			inDouble = !inDouble
			hasToken = true
			continue
		}
		if !inSingle {
			if c == '`' {
				return nil, fmt.Errorf("shell command substitution (`...`) is not allowed in verification commands")
			}
			if c == '$' && i+1 < len(raw) && raw[i+1] == '(' {
				return nil, fmt.Errorf("shell command substitution ($(...)) is not allowed in verification commands")
			}
		}
		if !inSingle && !inDouble {
			switch c {
			case '|':
				return nil, fmt.Errorf("shell pipe '|' is not allowed in verification commands")
			case '>', '<':
				return nil, fmt.Errorf("shell redirect %q is not allowed in verification commands", string(c))
			case '&':
				return nil, fmt.Errorf("shell operator '&' is not allowed in verification commands")
			case ';':
				return nil, fmt.Errorf("shell command separator ';' is not allowed in verification commands")
			case '(', ')':
				return nil, fmt.Errorf("shell subshell syntax %q is not allowed in verification commands", string(c))
			case ' ', '\t':
				if hasToken {
					tokens = append(tokens, cur.String())
					cur.Reset()
					hasToken = false
				}
				continue
			}
		}
		cur.WriteByte(c)
		hasToken = true
	}
	if escaped || inSingle || inDouble {
		return nil, fmt.Errorf("unterminated quote or escape in verification command")
	}
	if hasToken {
		tokens = append(tokens, cur.String())
	}
	return tokens, nil
}

func isQuietFlag(arg string) bool {
	switch arg {
	case "-q", "-qq", "-qqq", "--quiet", "--silent", "-quiet":
		return true
	}
	return false
}

func isNonExecutionTestFlag(kind, arg string) bool {
	switch arg {
	case "--help", "-h", "--version", "-V", "--collect-only", "--no-run", "--list", "--list-tests":
		return true
	}
	if kind == "go_test" {
		if arg == "-c" || arg == "-i" || arg == "-list" || strings.HasPrefix(arg, "-list=") {
			return true
		}
	}
	return false
}

func isShellExecutable(base string) bool {
	switch strings.ToLower(base) {
	case "sh", "bash", "zsh", "dash", "ash", "ksh", "fish", "cmd", "cmd.exe", "powershell", "powershell.exe", "pwsh", "pwsh.exe":
		return true
	}
	return false
}

func baseExecutable(p string) string {
	p = strings.ReplaceAll(p, `\`, "/")
	return path.Base(p)
}

func isEnvAssignmentToken(tok string) bool {
	eq := strings.IndexByte(tok, '=')
	if eq <= 0 {
		return false
	}
	return isEnvVarName(tok[:eq])
}

func isEnvVarName(name string) bool {
	if name == "" {
		return false
	}
	for i := 0; i < len(name); i++ {
		c := name[i]
		if !((c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || c == '_' || (i > 0 && c >= '0' && c <= '9')) {
			return false
		}
	}
	return true
}

func firstCargoSubcommand(args []string) int {
	for i := 0; i < len(args); i++ {
		a := args[i]
		if a == "--manifest-path" || a == "--target" || a == "--profile" || a == "-C" {
			i++
			continue
		}
		if strings.HasPrefix(a, "-") || strings.HasPrefix(a, "+") {
			continue
		}
		return i
	}
	return -1
}

func skipGoGlobalFlags(args []string) []string {
	for len(args) > 0 {
		if args[0] == "-C" && len(args) >= 2 {
			args = args[2:]
			continue
		}
		if strings.HasPrefix(args[0], "-C=") {
			args = args[1:]
			continue
		}
		break
	}
	return args
}

func containsAdjacent(args []string, a, b string) bool {
	for i := 0; i+1 < len(args); i++ {
		if args[i] == a && args[i+1] == b {
			return true
		}
	}
	return false
}
