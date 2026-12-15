package policy

import (
	"net/url"
	"path"
	"strconv"
	"strings"
)

// RemotePrMutation describes a detected remote pull-request mutation command.
type RemotePrMutation struct {
	// Action is "merge", "close", "reopen", or "api_mutation".
	Action string
	// Number is the pull request number when statically parseable (0 if unknown).
	Number uint64
	// Repo is the repository the command itself names, normalised by
	// normalizeRepoRef (-R/--repo, a PR URL, or a gh api repos/{o}/{r}
	// path), or "" when it names none and gh uses the checkout's.
	Repo string
	// HeadOID is the commit SHA pinned via --match-head-commit (or sha field), if present.
	HeadOID string
	// Method is the merge method the command selects ("merge", "squash" or
	// "rebase") for a merge, or "" when it names none.
	Method string
	// DeleteBranch reports whether the command deletes the head branch.
	DeleteBranch bool
	// Reason is a human-readable description of why the command was flagged.
	Reason string

	// unresolved explains why the command's effective options could not be
	// read exactly (a conflicting or unparseable flag), or is "" when they
	// were. A ticket is never matched against an unresolved command.
	unresolved string
}

// ParseRemotePrMutation inspects a shell command line and reports whether any
// clause invokes a mutating GitHub PR command (`gh pr merge`, `gh pr close`,
// `gh pr reopen`, or a mutating `gh api` call against pull requests).
func ParseRemotePrMutation(command string) (RemotePrMutation, bool) {
	return parseRemotePrMutationOf(newClauseSegments(command))
}

// parseRemotePrMutationOf is ParseRemotePrMutation over a clause whose words
// another rule may already have read (clauseSegments).
func parseRemotePrMutationOf(c *clauseSegments) (RemotePrMutation, bool) {
	if m, ok := remotePrMutationInSegments(c.words(), 0); ok {
		return m, true
	}
	if c.hasBackslash() {
		if m, ok := remotePrMutationInSegments(c.slashedWords(), 0); ok {
			return m, true
		}
	}
	return RemotePrMutation{}, false
}

// remotePrMutationViolation reports why a clause mutates a remote pull request
// without a signed approval ticket, or "" when it does not.
func remotePrMutationViolation(c *clauseSegments) string {
	if m, ok := parseRemotePrMutationOf(c); ok {
		return m.Reason
	}
	return ""
}

func remotePrMutationIn(text string, depth int) (RemotePrMutation, bool) {
	return remotePrMutationInSegments(commandSegmentWords(text), depth)
}

func remotePrMutationInSegments(segments [][]shellWord, depth int) (RemotePrMutation, bool) {
	for _, words := range segments {
		if m, ok := remotePrMutationInCommand(words, depth); ok {
			return m, true
		}
	}
	return RemotePrMutation{}, false
}

func isGhBinary(raw string) bool {
	cleaned := strings.TrimLeft(raw, "({")
	base := strings.ToLower(path.Base(strings.ReplaceAll(cleaned, `\`, "/")))
	return base == "gh" || base == "gh.exe"
}

func remotePrMutationInCommand(words []shellWord, depth int) (RemotePrMutation, bool) {
	commandPosition, wrapped := true, false
	runner := false
	for i, word := range words {
		base := strings.ToLower(path.Base(strings.ReplaceAll(strings.TrimLeft(word.text, "({"), `\`, "/")))
		if commandPosition || wrapped || depth > 0 {
			if isGhBinary(word.text) {
				if m, ok := inspectGhArgs(words[i+1:]); ok {
					return m, true
				}
			}
		}
		if i > 0 && (words[0].expands || codeFlag(words[i-1].text)) {
			runner = true
		}
		if runner && strings.ContainsAny(word.text, " \t\n;&|") {
			if depth >= maxHarnessDepth {
				return RemotePrMutation{
					Action: "api_mutation",
					Reason: "Remote PR mutation check could not read a command nested more than four levels deep.",
				}, true
			}
			line := word.text
			if strings.HasPrefix(line, "-") {
				if _, value, ok := strings.Cut(line, "="); ok {
					line = value
				}
			}
			if m, ok := remotePrMutationIn(codeWords(line), depth+1); ok {
				return m, true
			}
		}
		if commandRunners[strings.TrimSuffix(base, ".exe")] {
			runner = true
		}
		switch {
		case commandPosition && isAssignmentWord(word.text):
		case commandPosition && (shellGrammar[word.text] || strings.HasSuffix(word.text, "()")):
		case commandWrappers[strings.TrimSuffix(base, ".exe")]:
			commandPosition, wrapped = true, true
		case wrapped:
		default:
			commandPosition = false
		}
	}
	return RemotePrMutation{}, false
}

func inspectGhArgs(args []shellWord) (RemotePrMutation, bool) {
	idx := skipGhFlags(args, 0)
	if idx >= len(args) {
		return RemotePrMutation{}, false
	}
	if !literalShellWord(args[idx]) {
		// Which gh command runs is not in the line (`gh $(echo pr) merge`,
		// `gh ${c:-api} …`), so it may merge, close or reopen a pull request.
		return RemotePrMutation{
			Action:     "api_mutation",
			Reason:     "The gh subcommand `" + args[idx].text + "` is computed by the shell, so it may merge, close or reopen a pull request; it requires a valid, single-use signed approval ticket. Spell the subcommand out.",
			unresolved: "computed subcommand " + args[idx].text,
		}, true
	}
	sub := strings.ToLower(args[idx].text)
	rest := args[idx+1:]
	switch sub {
	case "pr":
		// The flags before `pr` (gh takes the persistent -R/--repo there
		// too) stay with the words after it.
		return inspectGhPrArgs(append(append([]shellWord(nil), args[:idx]...), rest...))
	case "api":
		return inspectGhApiArgs(rest)
	default:
		return RemotePrMutation{}, false
	}
}

// ghBoolFlags are the gh flags that may precede a subcommand and take no
// value. gh resolves its subcommand the way cobra does: any other flag
// written without '=' (`--repo acme/app`, `-R acme/app`) consumes the next
// word as its value, so that word is never the subcommand.
var ghBoolFlags = map[string]bool{"-h": true, "--help": true, "--version": true}

// skipGhFlags returns the index of the first word at or after i that is not
// a flag or a flag's value. "--" ends the flags and is returned as the word.
func skipGhFlags(args []shellWord, i int) int {
	for i < len(args) {
		tok := args[i].text
		if tok == "--" || !strings.HasPrefix(tok, "-") || tok == "-" {
			return i
		}
		i++
		if strings.Contains(tok, "=") || ghBoolFlags[tok] {
			continue
		}
		if strings.HasPrefix(tok, "--") || len(tok) == 2 {
			i++
		}
	}
	return i
}

// ghPrNonMutatingVerbs are the gh pr subcommands (and their aliases) that do
// not merge, close or reopen a pull request. A verb in neither this set nor
// merge/close/reopen is treated as a mutation: the gate cannot tell what it
// runs.
var ghPrNonMutatingVerbs = map[string]bool{
	"create": true, "new": true, "edit": true, "comment": true, "review": true,
	"ready": true, "checkout": true, "co": true, "checks": true, "diff": true,
	"list": true, "ls": true, "status": true, "view": true, "lock": true,
	"unlock": true, "update-branch": true, "revert": true,
}

func inspectGhPrArgs(args []shellWord) (RemotePrMutation, bool) {
	idx := skipGhFlags(args, 0)
	if idx >= len(args) {
		return RemotePrMutation{}, false
	}
	verb := strings.ToLower(args[idx].text)
	switch {
	case verb == "merge" || verb == "close" || verb == "reopen":
		flags := append(append([]shellWord(nil), args[:idx]...), args[idx+1:]...)
		m := extractGhPrArgs(flags)
		m.Action = verb
		m.Reason = "Remote pull-request mutation (`gh pr " + verb + "`) requires a valid, single-use signed approval ticket."
		return m, true
	case ghPrNonMutatingVerbs[verb]:
		return RemotePrMutation{}, false
	default:
		return RemotePrMutation{
			Action: "api_mutation",
			Reason: "`gh pr " + args[idx].text + "` is not a gh pr subcommand the gate can read, so it may merge, close or reopen a pull request; it requires a valid, single-use signed approval ticket.",
		}, true
	}
}

// ghPrValuedShort maps the gh pr merge/close/reopen shorthand flags that take
// a value; ghPrBoolShort maps the boolean shorthands to their long names.
var ghPrValuedShort = map[byte]bool{'R': true, 'b': true, 'F': true, 't': true, 'A': true, 'c': true}

var ghPrBoolShort = map[byte]string{'m': "merge", 's': "squash", 'r': "rebase", 'd': "delete-branch"}

func extractGhPrArgs(args []shellWord) RemotePrMutation {
	valuedFlags := map[string]bool{
		"--body":              true,
		"--body-file":         true,
		"--subject":           true,
		"--comment":           true,
		"--match-head-commit": true,
		"--author-email":      true,
	}
	var m RemotePrMutation
	methods := map[string]bool{}
	setRepo := func(raw string) {
		repo, ok := normalizeRepoRef(raw)
		switch {
		case !ok:
			m.unresolved = "unparseable repository " + raw
		case m.Repo != "" && m.Repo != repo:
			m.unresolved = "conflicting repositories " + m.Repo + " and " + repo
		default:
			m.Repo = repo
		}
	}
	setBool := func(name, raw string, explicit bool) {
		on := true
		if explicit {
			b, err := strconv.ParseBool(raw)
			if err != nil {
				m.unresolved = "unparseable value for --" + name
				return
			}
			on = b
		}
		switch name {
		case "merge", "squash", "rebase":
			methods[name] = on
		case "delete-branch":
			m.DeleteBranch = on
		}
	}
	for i := 0; i < len(args); i++ {
		tok := args[i].text
		if tok == "--" {
			if i+1 < len(args) && m.Number == 0 {
				m.Number = parsePrNumberToken(args[i+1].text)
			}
			break
		}
		if strings.HasPrefix(tok, "--match-head-commit=") {
			m.HeadOID = strings.ToLower(strings.TrimPrefix(tok, "--match-head-commit="))
			continue
		}
		if tok == "--match-head-commit" && i+1 < len(args) {
			m.HeadOID = strings.ToLower(args[i+1].text)
			i++
			continue
		}
		if strings.HasPrefix(tok, "--") {
			name, value, explicit := strings.Cut(tok[2:], "=")
			switch name {
			case "merge", "squash", "rebase", "delete-branch":
				setBool(name, value, explicit)
			case "repo":
				if !explicit {
					if i+1 >= len(args) {
						continue
					}
					i++
					value = args[i].text
				}
				setRepo(value)
			default:
				if !explicit && valuedFlags[tok] && i+1 < len(args) {
					i++
				}
			}
			continue
		}
		if strings.HasPrefix(tok, "-") && len(tok) > 1 {
			// A shorthand cluster such as -sd or -sRowner/repo: booleans
			// first, then at most one valued flag taking the rest of the
			// word (after an optional '=') or the next word.
			for j := 1; j < len(tok); j++ {
				c := tok[j]
				if name, ok := ghPrBoolShort[c]; ok {
					setBool(name, "", false)
					continue
				}
				if ghPrValuedShort[c] {
					value := strings.TrimPrefix(tok[j+1:], "=")
					if j+1 == len(tok) && i+1 < len(args) {
						i++
						value = args[i].text
					}
					if c == 'R' {
						setRepo(value)
					}
					break
				}
				m.unresolved = "unrecognised flag " + tok
				break
			}
			continue
		}
		if m.Number == 0 {
			m.Number = parsePrNumberToken(tok)
			if strings.Contains(tok, "/pull/") {
				// gh takes the repository from a PR URL.
				repo, ok := prURLRepo(tok)
				if !ok {
					m.unresolved = "unparseable pull request URL " + tok
				} else {
					setRepo(repo)
				}
			}
		}
	}
	for _, name := range []string{"merge", "squash", "rebase"} {
		if !methods[name] {
			continue
		}
		if m.Method != "" {
			m.unresolved = "more than one merge method selected"
			break
		}
		m.Method = name
	}
	return m
}

// normalizeRepoRef normalises a gh repository reference — OWNER/REPO,
// HOST/OWNER/REPO, or an http(s) repository URL — to lower-case
// OWNER/REPO for github.com and HOST/OWNER/REPO for any other host.
func normalizeRepoRef(raw string) (string, bool) {
	raw = strings.TrimSpace(raw)
	host := ""
	rest := raw
	if strings.Contains(raw, "://") {
		u, err := url.Parse(raw)
		if err != nil || (u.Scheme != "https" && u.Scheme != "http") || u.Host == "" {
			return "", false
		}
		host = u.Host
		rest = strings.TrimSuffix(strings.Trim(u.Path, "/"), ".git")
	}
	parts := strings.Split(rest, "/")
	if host == "" && len(parts) == 3 {
		host, parts = parts[0], parts[1:]
	}
	if len(parts) != 2 || parts[0] == "" || parts[1] == "" {
		return "", false
	}
	return repoSlug(host, parts[0], parts[1]), true
}

func repoSlug(host, owner, repo string) string {
	host = strings.ToLower(host)
	slug := strings.ToLower(owner + "/" + repo)
	if host == "" || host == "github.com" || host == "www.github.com" {
		return slug
	}
	return host + "/" + slug
}

// prURLRepo returns the repository of an http(s) pull request URL
// (https://HOST/OWNER/REPO/pull/N).
func prURLRepo(tok string) (string, bool) {
	u, err := url.Parse(tok)
	if err != nil || (u.Scheme != "https" && u.Scheme != "http") || u.Host == "" {
		return "", false
	}
	parts := strings.Split(strings.Trim(u.Path, "/"), "/")
	if len(parts) < 4 || parts[2] != "pull" || parts[0] == "" || parts[1] == "" {
		return "", false
	}
	return u.Host + "/" + parts[0] + "/" + parts[1], true
}

func parsePrNumberToken(tok string) uint64 {
	trimmed := strings.TrimPrefix(strings.TrimSpace(tok), "#")
	if n, err := strconv.ParseUint(trimmed, 10, 64); err == nil && n > 0 {
		return n
	}
	// Handle full PR URL like https://github.com/owner/repo/pull/42
	if idx := strings.LastIndex(trimmed, "/pull/"); idx >= 0 {
		tail := trimmed[idx+len("/pull/"):]
		if slash := strings.IndexByte(tail, '/'); slash >= 0 {
			tail = tail[:slash]
		}
		if n, err := strconv.ParseUint(tail, 10, 64); err == nil && n > 0 {
			return n
		}
	}
	return 0
}

func inspectGhApiArgs(args []shellWord) (RemotePrMutation, bool) {
	valuedFlags := map[string]bool{
		"-X": true, "--method": true,
		"-f": true, "--raw-field": true,
		"-F": true, "--field": true,
		"-H": true, "--header": true,
		"--input": true,
		"-q":      true, "--jq": true,
		"-t": true, "--template": true,
		"--hostname": true,
		"--cache":    true,
		"-p":         true, "--preview": true,
	}
	method := ""
	hostname := ""
	hasBodyField := false
	isGraphQL := false
	var endpoint string
	var headOID string
	var prMutationGraphQL bool
	// bodyOpaque records a request body the gate cannot read from the
	// command line: --input (a file or stdin), a field whose value gh may
	// read from a file (`key=@path`, `key=@-`), or a field computed by a
	// shell expansion.
	bodyOpaque := false
	// fields holds the key=value text of every -f/-F/--field/--raw-field.
	var fields []string

	for i := 0; i < len(args); i++ {
		tok := args[i].text
		if tok == "--" {
			if i+1 < len(args) && endpoint == "" {
				endpoint = args[i+1].text
			}
			break
		}
		switch {
		case tok == "-X" || tok == "--method":
			if i+1 < len(args) {
				method = strings.ToUpper(strings.TrimSpace(args[i+1].text))
				i++
			}
		case strings.HasPrefix(tok, "--method="):
			method = strings.ToUpper(strings.TrimSpace(strings.TrimPrefix(tok, "--method=")))
		case tok == "--hostname":
			if i+1 < len(args) {
				hostname = args[i+1].text
				i++
			}
		case strings.HasPrefix(tok, "--hostname="):
			hostname = strings.TrimPrefix(tok, "--hostname=")
		case strings.HasPrefix(tok, "-X") && len(tok) > 2:
			method = strings.ToUpper(strings.TrimSpace(tok[2:]))
		case tok == "-f" || tok == "-F" || tok == "--field" || tok == "--raw-field" || tok == "--input":
			hasBodyField = true
			if tok == "--input" {
				bodyOpaque = true
			}
			if i+1 < len(args) {
				val := args[i+1].text
				if tok != "--input" {
					fields = append(fields, val)
					if apiFieldOpaque(args[i+1], val) {
						bodyOpaque = true
					}
				}
				if oid := extractShaField(val); oid != "" {
					headOID = oid
				}
				if containsPrGraphQLMutation(val) {
					prMutationGraphQL = true
				}
				i++
			}
		case strings.HasPrefix(tok, "--field=") || strings.HasPrefix(tok, "--raw-field=") ||
			strings.HasPrefix(tok, "--input=") || strings.HasPrefix(tok, "-f") || strings.HasPrefix(tok, "-F"):
			hasBodyField = true
			if strings.HasPrefix(tok, "--input=") {
				bodyOpaque = true
			} else {
				fields = append(fields, apiInlineFieldText(tok))
				if apiFieldOpaque(args[i], apiInlineFieldText(tok)) {
					bodyOpaque = true
				}
			}
			if oid := extractShaField(tok); oid != "" {
				headOID = oid
			}
			if containsPrGraphQLMutation(tok) {
				prMutationGraphQL = true
			}
		case strings.HasPrefix(tok, "-"):
			if !strings.Contains(tok, "=") && valuedFlags[tok] && i+1 < len(args) {
				i++
			}
		default:
			if endpoint == "" {
				endpoint = tok
				if strings.EqualFold(strings.TrimLeft(endpoint, "/"), "graphql") {
					isGraphQL = true
				}
			}
		}
	}

	if isGraphQL && bodyOpaque {
		return RemotePrMutation{
			Action: "api_mutation",
			Reason: "GraphQL call (`gh api graphql`) whose request body cannot be inspected from the command line (--input, an @file field, or a shell expansion) may mutate a pull request and requires a valid, single-use signed approval ticket.",
		}, true
	}
	if isGraphQL && prMutationGraphQL {
		return RemotePrMutation{
			Action:  "api_mutation",
			HeadOID: headOID,
			Reason:  "Mutating GraphQL pull-request call (`gh api graphql`) requires a valid, single-use signed approval ticket.",
		}, true
	}

	// Determine if endpoint targets a pull request resource.
	prNum, isPrEndpoint := parseApiPrEndpoint(endpoint)
	if !isPrEndpoint {
		return RemotePrMutation{}, false
	}

	mutating := false
	switch method {
	case "POST", "PUT", "PATCH", "DELETE":
		mutating = true
	case "":
		// gh api defaults to POST whenever -f, -F, or --input is passed.
		if hasBodyField {
			mutating = true
		}
	}
	if !mutating {
		return RemotePrMutation{}, false
	}

	action := "api_mutation"
	if !bodyOpaque {
		action = classifyApiPrMutation(method, endpoint, fields)
	}
	mergeMethod, unresolved, repo := "", "", ""
	if action == "merge" || action == "close" {
		repo, unresolved = apiPrRepo(endpoint, hostname)
	}
	if action == "merge" {
		// The REST merge endpoint merges with "merge" unless merge_method
		// names another, and never deletes the head branch.
		mergeMethod = "merge"
		for _, field := range fields {
			if key, value, _ := strings.Cut(field, "="); key == "merge_method" {
				mergeMethod = value
			}
		}
		if unresolved == "" && mergeMethod != "merge" && mergeMethod != "squash" && mergeMethod != "rebase" {
			unresolved = "unsupported merge_method " + mergeMethod
		}
	}
	return RemotePrMutation{
		Action:     action,
		Number:     prNum,
		Repo:       repo,
		HeadOID:    headOID,
		Method:     mergeMethod,
		unresolved: unresolved,
		Reason:     "Mutating GitHub pull-request API call (`gh api " + endpoint + "`) requires a valid, single-use signed approval ticket.",
	}, true
}

// apiInlineFieldText returns the key=value text of a gh api field flag that
// carries its value in the same word (`--field=k=v`, `--raw-field=k=v`,
// `-fk=v`, `-Fk=v`).
func apiInlineFieldText(tok string) string {
	for _, prefix := range []string{"--field=", "--raw-field=", "-f", "-F"} {
		if strings.HasPrefix(tok, prefix) {
			return strings.TrimPrefix(tok, prefix)
		}
	}
	return tok
}

// apiFieldOpaque reports whether a gh api field's value is not an inline
// literal: gh reads `@path` and `@-` from a file or stdin, and a shell
// expansion is computed at run time.
func apiFieldOpaque(word shellWord, field string) bool {
	if word.expands || word.ansiC {
		return true
	}
	_, value, _ := strings.Cut(field, "=")
	return strings.HasPrefix(value, "@")
}

// classifyApiPrMutation names the exact ticket action a REST pull-request
// call performs, or "api_mutation" when it is anything else. Only two forms
// are recognised: `PUT repos/{o}/{r}/pulls/{n}/merge` carrying no fields but
// sha, merge_method, commit_title and commit_message, and
// `PATCH repos/{o}/{r}/pulls/{n}` whose sole field is state=closed. Any other
// method, path or field leaves the call unclassified, and an unclassified
// call is never matched against a signed plan.
func classifyApiPrMutation(method, endpoint string, fields []string) string {
	ep := strings.TrimLeft(strings.TrimSpace(endpoint), "/")
	if strings.ContainsAny(ep, "?#") {
		return "api_mutation"
	}
	parts := strings.Split(ep, "/")
	if len(parts) < 5 || !strings.EqualFold(parts[0], "repos") || !strings.EqualFold(parts[3], "pulls") {
		return "api_mutation"
	}
	if n, err := strconv.ParseUint(parts[4], 10, 64); err != nil || n == 0 {
		return "api_mutation"
	}
	switch {
	case len(parts) == 6 && strings.EqualFold(parts[5], "merge") && method == "PUT":
		for _, field := range fields {
			key, _, _ := strings.Cut(field, "=")
			switch key {
			case "sha", "merge_method", "commit_title", "commit_message":
			default:
				return "api_mutation"
			}
		}
		return "merge"
	case len(parts) == 5 && method == "PATCH":
		if len(fields) == 1 && fields[0] == "state=closed" {
			return "close"
		}
	}
	return "api_mutation"
}

// apiPrRepo returns the repository a classified repos/{o}/{r}/pulls/... path
// names, "" when it uses gh's {owner}/{repo} placeholders for the checkout,
// or a reason when the target cannot be resolved exactly.
func apiPrRepo(endpoint, hostname string) (repo, unresolved string) {
	parts := strings.Split(strings.TrimLeft(strings.TrimSpace(endpoint), "/"), "/")
	owner, name := parts[1], parts[2]
	switch {
	case owner == "{owner}" && name == "{repo}":
		if hostname != "" {
			return "", "--hostname with {owner}/{repo} placeholders"
		}
		return "", ""
	case strings.ContainsAny(owner+name, "{}"):
		return "", "unresolvable repository in " + endpoint
	}
	return repoSlug(hostname, owner, name), ""
}

func parseApiPrEndpoint(endpoint string) (uint64, bool) {
	ep := strings.TrimLeft(strings.TrimSpace(endpoint), "/")
	if q := strings.IndexByte(ep, '?'); q >= 0 {
		ep = ep[:q]
	}
	parts := strings.Split(ep, "/")
	for i, part := range parts {
		if strings.EqualFold(part, "pulls") {
			var num uint64
			if i+1 < len(parts) {
				if n, err := strconv.ParseUint(parts[i+1], 10, 64); err == nil && n > 0 {
					num = n
				}
			}
			return num, true
		}
	}
	return 0, false
}

func extractShaField(field string) string {
	// Matches sha=<oid> or expectedHeadOid=<oid> or -fsha=<oid>
	idx := strings.IndexByte(field, '=')
	if idx < 0 {
		return ""
	}
	key := strings.ToLower(strings.TrimLeft(field[:idx], "-fF"))
	key = strings.TrimPrefix(key, "field=")
	key = strings.TrimPrefix(key, "raw-field=")
	val := strings.ToLower(strings.TrimSpace(field[idx+1:]))
	if key == "sha" || key == "expectedheadoid" || key == "head_oid" {
		if isHexOID(val) {
			return val
		}
	}
	return ""
}

func containsPrGraphQLMutation(s string) bool {
	lower := strings.ToLower(s)
	for _, kw := range []string{
		"mergepullrequest",
		"closepullrequest",
		"reopenpullrequest",
		"enablepullrequestautomerge",
		"disablepullrequestautomerge",
	} {
		if strings.Contains(lower, kw) {
			return true
		}
	}
	return false
}

func isHexOID(s string) bool {
	if len(s) != 40 && len(s) != 64 {
		return false
	}
	for i := 0; i < len(s); i++ {
		c := s[i]
		if !((c >= '0' && c <= '9') || (c >= 'a' && c <= 'f') || (c >= 'A' && c <= 'F')) {
			return false
		}
	}
	return true
}
