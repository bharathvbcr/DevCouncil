package policy

import (
	"path"
	"strconv"
	"strings"
)

// RemotePrMutation describes a detected remote pull-request mutation command.
type RemotePrMutation struct {
	// Action is "merge", "close", "ready" (also with --undo), "reopen",
	// "review", "edit", or "api_mutation".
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
// `gh pr ready`, `gh pr reopen`, `gh pr review`, `gh pr edit`, or a mutating
// `gh api` call against pull requests).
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
	skipTarget := false
	prefixed := 0
	for i, word := range words {
		if i < prefixed {
			continue
		}
		if commandPosition {
			if n := zshPrefix(words, i); n > 0 {
				prefixed = i + n
				continue
			}
		}
		// A redirection may stand before the command name and is not a word
		// of the command: `>/dev/null gh pr merge 5` runs gh. Its target is
		// skipped with it when it is a separate word.
		if skipTarget {
			skipTarget = false
			continue
		}
		if (commandPosition || wrapped) && !word.quotedHead {
			if targetNext, isRedirect := redirectionPrefix(word.text); isRedirect {
				skipTarget = targetNext
				continue
			}
		}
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

// ghValuedFlags are the gh flags that may stand before a subcommand or the
// pr verb and take the next word as their value: the persistent -R/--repo.
var ghValuedFlags = map[string]bool{"-R": true, "--repo": true}

// ghCommandWordCandidates returns the indexes of the words of args that may
// be gh's next command word (its subcommand, or the pr verb), read the way
// cobra reads them: flags may come first, a flag written without '=' may take
// the next word as its value, and a redirection and its target are the
// shell's. -R/--repo takes a value; for any other flag written without '='
// the gate does not know whether the next word is its value or the command
// word, so both readings are returned, the word itself first.
func ghCommandWordCandidates(args []shellWord) []int {
	var out []int
	for i := 0; i < len(args); {
		w := args[i]
		if !w.quotedHead {
			if targetNext, isRedirect := redirectionPrefix(w.text); isRedirect {
				i++
				if targetNext {
					i++
				}
				continue
			}
		}
		if !strings.HasPrefix(w.text, "-") || w.text == "-" {
			return append(out, i)
		}
		if w.text == "--" {
			if i+1 < len(args) {
				out = append(out, i+1)
			}
			return out
		}
		if !strings.Contains(w.text, "=") && i+1 < len(args) {
			if ghValuedFlags[w.text] {
				i += 2
				continue
			}
			if !strings.HasPrefix(args[i+1].text, "-") {
				out = append(out, i+1)
				i += 2
				continue
			}
		}
		i++
	}
	return out
}

// computedGhWord is the finding for a gh command word the shell computes
// (`gh $(echo pr) merge 5`, `gh pr ${v:-merge} 5`): which command runs is not
// in the line, so it may be a pull-request mutation.
func computedGhWord(w shellWord) RemotePrMutation {
	return RemotePrMutation{
		Action: "api_mutation",
		Reason: "The gh command word `" + w.text + "` is computed by the shell, so the gate cannot tell it is not a " +
			"remote pull-request mutation, which requires a valid, single-use signed approval ticket. Spell it out.",
	}
}

func inspectGhArgs(args []shellWord) (RemotePrMutation, bool) {
	if m, ok := inspectGhArgsFirstWord(args); ok {
		return m, true
	}
	for _, idx := range ghCommandWordCandidates(args) {
		word := args[idx]
		if word.expands || word.ansiC {
			return computedGhWord(word), true
		}
		rest := args[idx+1:]
		switch strings.ToLower(word.text) {
		case "pr":
			if m, ok := inspectGhPrArgs(rest); ok {
				return m, true
			}
		case "api":
			if m, ok := inspectGhApiArgs(rest); ok {
				return m, true
			}
		}
	}
	return RemotePrMutation{}, false
}

func inspectGhPrArgs(args []shellWord) (RemotePrMutation, bool) {
	if m, ok := inspectGhPrArgsFirstWord(args); ok {
		return m, true
	}
	for _, idx := range ghCommandWordCandidates(args) {
		word := args[idx]
		if word.expands || word.ansiC {
			return computedGhWord(word), true
		}
		verb := strings.ToLower(word.text)
		switch verb {
		case "merge", "close", "ready", "reopen", "review", "edit":
			num, headOID := extractGhPrNumberAndHead(verb, args[idx+1:])
			return RemotePrMutation{
				Action:  verb,
				Number:  num,
				HeadOID: headOID,
				Reason:  "Remote pull-request mutation (`gh pr " + verb + "`) requires a valid, single-use signed approval ticket.",
			}, true
		}
	}
	return RemotePrMutation{}, false
}

// inspectGhArgsFirstWord is the earlier reading of gh's subcommand, kept
// beside ghCommandWordCandidates so that reading only adds findings: the
// first word that does not start with '-' after any leading flags.
func inspectGhArgsFirstWord(args []shellWord) (RemotePrMutation, bool) {
	idx := 0
	for idx < len(args) && strings.HasPrefix(args[idx].text, "-") {
		idx++
	}
	if idx >= len(args) {
		return RemotePrMutation{}, false
	}
	rest := args[idx+1:]
	switch strings.ToLower(args[idx].text) {
	case "pr":
		return inspectGhPrArgs(rest)
	case "api":
		return inspectGhApiArgs(rest)
	}
	return RemotePrMutation{}, false
}

// inspectGhPrArgsFirstWord is the earlier reading of the pr verb, kept beside
// ghCommandWordCandidates for the same reason.
func inspectGhPrArgsFirstWord(args []shellWord) (RemotePrMutation, bool) {
	idx := 0
	for idx < len(args) && strings.HasPrefix(args[idx].text, "-") {
		idx++
	}
	if idx >= len(args) {
		return RemotePrMutation{}, false
	}
	verb := strings.ToLower(args[idx].text)
	switch verb {
	case "merge", "close", "ready", "reopen", "review", "edit":
		num, headOID := extractGhPrNumberAndHead(verb, args[idx+1:])
		return RemotePrMutation{
			Action:  verb,
			Number:  num,
			HeadOID: headOID,
			Reason:  "Remote pull-request mutation (`gh pr " + verb + "`) requires a valid, single-use signed approval ticket.",
		}, true
	}
	return RemotePrMutation{}, false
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
	methodComputed := false
	hasBodyField := false
	var endpoint string
	endpointComputed := false
	hasExtraPositional := false
	var headOID string
	var prMutationGraphQL bool
	// opaqueBody records a request body the gate cannot read from the line:
	// one gh reads from a file or stdin (--input, a -F/--field value starting
	// with @), or one the shell computes.
	opaqueBody := false

	recordPositional := func(w shellWord) {
		if endpoint == "" {
			endpoint = w.text
			if w.expands || w.ansiC {
				endpointComputed = true
			}
			return
		}
		hasExtraPositional = true
	}

	for i := 0; i < len(args); i++ {
		tok := args[i].text
		if tok == "--" {
			for _, w := range args[i+1:] {
				recordPositional(w)
			}
			break
		}
		switch {
		case tok == "--method":
			if i+1 < len(args) {
				method = strings.ToUpper(strings.TrimSpace(args[i+1].text))
				if args[i+1].expands || args[i+1].ansiC {
					methodComputed = true
				}
				i++
			}
		case strings.HasPrefix(tok, "--method="):
			method = strings.ToUpper(strings.TrimSpace(strings.TrimPrefix(tok, "--method=")))
			if args[i].expands || args[i].ansiC {
				methodComputed = true
			}
		case tok == "--field" || tok == "--raw-field" || tok == "--input":
			hasBodyField = true
			if tok == "--input" {
				opaqueBody = true
			}
			if i+1 < len(args) {
				val := args[i+1].text
				tokenOpaque := tok == "--input" || args[i+1].expands || args[i+1].ansiC || (tok == "--field" && fieldReadsFile(val))
				if tokenOpaque {
					opaqueBody = true
				}
				if oid := extractShaField(val); oid != "" {
					headOID = oid
				}
				if !tokenOpaque {
					if doc, ok := extractGraphQLQueryField(val); ok && containsPrGraphQLMutation(doc) {
						prMutationGraphQL = true
					}
				}
				i++
			}
		case strings.HasPrefix(tok, "--field=") || strings.HasPrefix(tok, "--raw-field=") ||
			strings.HasPrefix(tok, "--input="):
			hasBodyField = true
			var val string
			switch {
			case strings.HasPrefix(tok, "--field="):
				val = strings.TrimPrefix(tok, "--field=")
			case strings.HasPrefix(tok, "--raw-field="):
				val = strings.TrimPrefix(tok, "--raw-field=")
			default:
				val = strings.TrimPrefix(tok, "--input=")
			}
			tokenOpaque := strings.HasPrefix(tok, "--input=") || args[i].expands || args[i].ansiC ||
				(strings.HasPrefix(tok, "--field=") && fieldReadsFile(val))
			if tokenOpaque {
				opaqueBody = true
			}
			if oid := extractShaField(val); oid != "" {
				headOID = oid
			}
			if !tokenOpaque {
				if doc, ok := extractGraphQLQueryField(val); ok && containsPrGraphQLMutation(doc) {
					prMutationGraphQL = true
				}
			}
		case strings.HasPrefix(tok, "-") && !strings.HasPrefix(tok, "--") && len(tok) >= 2:
		cluster:
			for j := 1; j < len(tok); j++ {
				ch := tok[j]
				if ch == '=' {
					// Value assignment for the preceding boolean short flag (e.g. -i=false).
					break cluster
				}
				switch ch {
				case 'X':
					if j+1 < len(tok) {
						val := strings.TrimPrefix(tok[j+1:], "=")
						method = strings.ToUpper(strings.TrimSpace(val))
						if args[i].expands || args[i].ansiC {
							methodComputed = true
						}
					} else {
						if args[i].expands || args[i].ansiC {
							methodComputed = true
						}
						if i+1 < len(args) {
							method = strings.ToUpper(strings.TrimSpace(args[i+1].text))
							if args[i+1].expands || args[i+1].ansiC {
								methodComputed = true
							}
							i++
						}
					}
					break cluster
				case 'f', 'F':
					hasBodyField = true
					if j+1 < len(tok) {
						val := strings.TrimPrefix(tok[j+1:], "=")
						tokenOpaque := args[i].expands || args[i].ansiC || (ch == 'F' && fieldReadsFile(val))
						if tokenOpaque {
							opaqueBody = true
						}
						if oid := extractShaField(val); oid != "" {
							headOID = oid
						}
						if !tokenOpaque {
							if doc, ok := extractGraphQLQueryField(val); ok && containsPrGraphQLMutation(doc) {
								prMutationGraphQL = true
							}
						}
					} else {
						if args[i].expands || args[i].ansiC {
							opaqueBody = true
						}
						if i+1 < len(args) {
							val := args[i+1].text
							tokenOpaque := args[i+1].expands || args[i+1].ansiC || (ch == 'F' && fieldReadsFile(val))
							if tokenOpaque {
								opaqueBody = true
							}
							if oid := extractShaField(val); oid != "" {
								headOID = oid
							}
							if !tokenOpaque {
								if doc, ok := extractGraphQLQueryField(val); ok && containsPrGraphQLMutation(doc) {
									prMutationGraphQL = true
								}
							}
							i++
						}
					}
					break cluster
				case 'H', 'q', 't', 'p':
					if j+1 == len(tok) && i+1 < len(args) {
						i++
					}
					break cluster
				}
			}
		case strings.HasPrefix(tok, "-"):
			if !strings.Contains(tok, "=") && valuedFlags[tok] && i+1 < len(args) {
				i++
			}
		default:
			recordPositional(args[i])
		}
	}

	isGraphQL := isGhApiGraphQLEndpoint(endpoint)
	if isGraphQL && opaqueBody && !prMutationGraphQL {
		return RemotePrMutation{
			Action:  "api_mutation",
			HeadOID: headOID,
			Reason: "A `gh api graphql` body read from a file, stdin or a shell expansion cannot be inspected, so the " +
				"gate cannot tell it is not a pull-request mutation, which requires a valid, single-use signed approval ticket.",
		}, true
	}
	if isGraphQL && prMutationGraphQL {
		return RemotePrMutation{
			Action:  "api_mutation",
			HeadOID: headOID,
			Reason:  "Mutating GraphQL pull-request call (`gh api graphql`) requires a valid, single-use signed approval ticket.",
		}, true
	}

	mutating := methodComputed
	switch method {
	case "POST", "PUT", "PATCH", "DELETE":
		mutating = true
	case "":
		// gh api defaults to POST whenever -f, -F, or --input is passed.
		if hasBodyField {
			mutating = true
		}
	}

	// Determine if endpoint targets a pull request resource before falling
	// back on endpointComputed so an unquoted query string like
	// `repos/o/r/pulls/1/merge?foo=1` still resolves Number and Action.
	prNum, isPrEndpoint := parseApiPrEndpoint(endpoint)
	if isPrEndpoint && mutating {
		action := "api_mutation"
		lowerEp := strings.ToLower(normalizeGhApiEndpointPath(endpoint))
		if strings.HasSuffix(lowerEp, "/merge") {
			action = "merge"
		}
		return RemotePrMutation{
			Action:  action,
			Number:  prNum,
			HeadOID: headOID,
			Reason:  "Mutating GitHub pull-request API call (`gh api " + endpoint + "`) requires a valid, single-use signed approval ticket.",
		}, true
	}

	if endpointComputed && (mutating || opaqueBody || prMutationGraphQL || hasExtraPositional) {
		return RemotePrMutation{
			Action:  "api_mutation",
			HeadOID: headOID,
			Reason: "The `gh api` endpoint `" + endpoint + "` is computed by the shell, so the gate cannot tell it is not a " +
				"remote pull-request mutation, which requires a valid, single-use signed approval ticket. Spell it out.",
		}, true
	}

	return RemotePrMutation{}, false
}

// normalizeGhApiEndpointPath normalizes a `gh api` endpoint argument by
// trimming whitespace, stripping query/fragment suffixes, removing an http://
// or https:// scheme and host prefix, and trimming leading/trailing slashes.
func normalizeGhApiEndpointPath(endpoint string) string {
	ep := strings.TrimSpace(endpoint)
	if idx := strings.IndexAny(ep, "?#"); idx >= 0 {
		ep = ep[:idx]
	}
	lower := strings.ToLower(ep)
	switch {
	case strings.HasPrefix(lower, "https://"):
		ep = ep[len("https://"):]
		if slash := strings.IndexByte(ep, '/'); slash >= 0 {
			ep = ep[slash:]
		} else {
			ep = ""
		}
	case strings.HasPrefix(lower, "http://"):
		ep = ep[len("http://"):]
		if slash := strings.IndexByte(ep, '/'); slash >= 0 {
			ep = ep[slash:]
		} else {
			ep = ""
		}
	}
	return strings.Trim(ep, "/")
}

// isGhApiGraphQLEndpoint reports whether endpoint targets a GitHub GraphQL
// endpoint (bare `graphql`, full URL, GitHub Enterprise `api/graphql`, or with
// query/fragment suffixes).
func isGhApiGraphQLEndpoint(endpoint string) bool {
	norm := strings.ToLower(normalizeGhApiEndpointPath(endpoint))
	return norm == "graphql" || strings.HasSuffix(norm, "/graphql")
}

// fieldReadsFile reports whether a -F/--field value (`key=@path`,
// `key=@-`) has gh read it from a file or stdin.
func fieldReadsFile(field string) bool {
	_, value, ok := strings.Cut(field, "=")
	return ok && strings.HasPrefix(value, "@")
}

func parseApiPrEndpoint(endpoint string) (uint64, bool) {
	ep := normalizeGhApiEndpointPath(endpoint)
	if ep == "" {
		return 0, false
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
		// GitHub issues and pull requests share a single numeric namespace, so
		// mutating calls to /issues/{number} (and subpaths) can close or alter
		// a pull request.
		if strings.EqualFold(part, "issues") && i+1 < len(parts) {
			if n, err := strconv.ParseUint(parts[i+1], 10, 64); err == nil && n > 0 {
				return n, true
			}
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

func extractGraphQLQueryField(field string) (string, bool) {
	key, val, ok := strings.Cut(field, "=")
	if !ok {
		return "", false
	}
	if strings.EqualFold(strings.TrimSpace(key), "query") {
		return val, true
	}
	return "", false
}

// containsPrGraphQLMutation classifies a GraphQL document fail-closed: it
// returns false only when the document consists solely of well-formed
// read-only definitions (`query`, shorthand `{ ... }`, or `fragment`). Any
// `mutation`, `subscription`, unknown top-level operation, or malformed
// document returns true so it is gated as a remote mutation.
func containsPrGraphQLMutation(doc string) bool {
	doc = strings.TrimPrefix(doc, "\ufeff")

	const (
		stateExpectDef = iota
		stateInHeader
		stateInBody
	)
	state := stateExpectDef
	braceDepth := 0
	parenDepth := 0
	sawDef := false

	i := 0
	n := len(doc)
	for i < n {
		c := doc[i]
		if c == ' ' || c == '\t' || c == '\n' || c == '\r' || c == ',' {
			i++
			continue
		}
		if strings.HasPrefix(doc[i:], "\ufeff") {
			i += len("\ufeff")
			continue
		}
		if c == '#' {
			for i < n && doc[i] != '\n' && doc[i] != '\r' {
				i++
			}
			continue
		}
		if c == '"' {
			if state == stateExpectDef {
				return true
			}
			if i+2 < n && doc[i+1] == '"' && doc[i+2] == '"' {
				i += 3
				closed := false
				for i < n {
					if doc[i] == '\\' && i+3 < n && doc[i+1] == '"' && doc[i+2] == '"' && doc[i+3] == '"' {
						i += 4
						continue
					}
					if i+2 < n && doc[i] == '"' && doc[i+1] == '"' && doc[i+2] == '"' {
						i += 3
						closed = true
						break
					}
					i++
				}
				if !closed {
					return true
				}
				continue
			}
			i++
			closed := false
			for i < n {
				if doc[i] == '\\' {
					if i+1 >= n {
						return true
					}
					i += 2
					continue
				}
				if doc[i] == '\n' || doc[i] == '\r' {
					return true
				}
				if doc[i] == '"' {
					i++
					closed = true
					break
				}
				i++
			}
			if !closed {
				return true
			}
			continue
		}

		switch state {
		case stateExpectDef:
			if c == '{' {
				sawDef = true
				braceDepth = 1
				state = stateInBody
				i++
				continue
			}
			if isGraphQLNameStart(c) {
				start := i
				i++
				for i < n && isGraphQLNameContinue(doc[i]) {
					i++
				}
				kw := doc[start:i]
				if kw != "query" && kw != "fragment" {
					return true
				}
				sawDef = true
				state = stateInHeader
				continue
			}
			return true

		case stateInHeader:
			switch c {
			case '(':
				parenDepth++
				i++
			case ')':
				if parenDepth == 0 {
					return true
				}
				parenDepth--
				i++
			case '{':
				if parenDepth == 0 {
					braceDepth = 1
					state = stateInBody
				}
				i++
			case '}':
				if parenDepth == 0 {
					return true
				}
				i++
			default:
				i++
			}

		case stateInBody:
			switch c {
			case '{':
				braceDepth++
				i++
			case '}':
				braceDepth--
				if braceDepth == 0 {
					state = stateExpectDef
				}
				i++
			default:
				i++
			}
		}
	}

	return !sawDef || state != stateExpectDef || braceDepth != 0 || parenDepth != 0
}

func isGraphQLNameStart(c byte) bool {
	return (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || c == '_'
}

func isGraphQLNameContinue(c byte) bool {
	return isGraphQLNameStart(c) || (c >= '0' && c <= '9')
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
