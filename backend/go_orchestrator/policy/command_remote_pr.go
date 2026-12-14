package policy

import (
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
	// HeadOID is the commit SHA pinned via --match-head-commit (or sha field), if present.
	HeadOID string
	// Reason is a human-readable description of why the command was flagged.
	Reason string
}

// ParseRemotePrMutation inspects a shell command line and reports whether any
// clause invokes a mutating GitHub PR command (`gh pr merge`, `gh pr close`,
// `gh pr reopen`, or a mutating `gh api` call against pull requests).
func ParseRemotePrMutation(command string) (RemotePrMutation, bool) {
	if m, ok := remotePrMutationIn(command, 0); ok {
		return m, true
	}
	if strings.Contains(command, `\`) {
		if m, ok := remotePrMutationIn(strings.ReplaceAll(command, `\`, "/"), 0); ok {
			return m, true
		}
	}
	return RemotePrMutation{}, false
}

// remotePrMutationViolation reports why a clause mutates a remote pull request
// without a signed approval ticket, or "" when it does not.
func remotePrMutationViolation(clause string) string {
	if m, ok := ParseRemotePrMutation(clause); ok {
		return m.Reason
	}
	return ""
}

func remotePrMutationIn(text string, depth int) (RemotePrMutation, bool) {
	for _, segment := range commandSegments(text) {
		if m, ok := remotePrMutationInCommand(shellWords(segment), depth); ok {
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
	if len(args) == 0 {
		return RemotePrMutation{}, false
	}
	// Step over any leading global gh flags (none currently take a separate arg except --help/-h).
	idx := 0
	for idx < len(args) && strings.HasPrefix(args[idx].text, "-") {
		idx++
	}
	if idx >= len(args) {
		return RemotePrMutation{}, false
	}
	sub := strings.ToLower(args[idx].text)
	rest := args[idx+1:]
	switch sub {
	case "pr":
		return inspectGhPrArgs(rest)
	case "api":
		return inspectGhApiArgs(rest)
	default:
		return RemotePrMutation{}, false
	}
}

func inspectGhPrArgs(args []shellWord) (RemotePrMutation, bool) {
	if len(args) == 0 {
		return RemotePrMutation{}, false
	}
	idx := 0
	for idx < len(args) && strings.HasPrefix(args[idx].text, "-") {
		idx++
	}
	if idx >= len(args) {
		return RemotePrMutation{}, false
	}
	verb := strings.ToLower(args[idx].text)
	switch verb {
	case "merge", "close", "reopen":
		num, headOID := extractGhPrNumberAndHead(verb, args[idx+1:])
		return RemotePrMutation{
			Action:  verb,
			Number:  num,
			HeadOID: headOID,
			Reason:  "Remote pull-request mutation (`gh pr " + verb + "`) requires a valid, single-use signed approval ticket.",
		}, true
	default:
		return RemotePrMutation{}, false
	}
}

func extractGhPrNumberAndHead(verb string, args []shellWord) (uint64, string) {
	valuedFlags := map[string]bool{
		"-R": true, "--repo": true,
		"-b": true, "--body": true,
		"-F": true, "--body-file": true,
		"-t": true, "--subject": true,
		"-c": true, "--comment": true,
		"--match-head-commit": true,
		"--author-email":      true,
	}
	var num uint64
	var headOID string
	for i := 0; i < len(args); i++ {
		tok := args[i].text
		if tok == "--" {
			if i+1 < len(args) && num == 0 {
				num = parsePrNumberToken(args[i+1].text)
			}
			break
		}
		if strings.HasPrefix(tok, "--match-head-commit=") {
			headOID = strings.ToLower(strings.TrimPrefix(tok, "--match-head-commit="))
			continue
		}
		if tok == "--match-head-commit" && i+1 < len(args) {
			headOID = strings.ToLower(args[i+1].text)
			i++
			continue
		}
		if strings.HasPrefix(tok, "-") {
			if !strings.Contains(tok, "=") && valuedFlags[tok] && i+1 < len(args) {
				i++
			}
			continue
		}
		if num == 0 {
			num = parsePrNumberToken(tok)
		}
	}
	_ = verb
	return num, headOID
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
	return RemotePrMutation{
		Action:  action,
		Number:  prNum,
		HeadOID: headOID,
		Reason:  "Mutating GitHub pull-request API call (`gh api " + endpoint + "`) requires a valid, single-use signed approval ticket.",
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
