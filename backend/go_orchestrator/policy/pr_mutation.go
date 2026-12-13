package policy

import "strings"

// ClauseInvokesRemotePRMutation reports whether a tokenized shell clause
// invokes a remote pull-request mutation via `gh pr merge`, `gh pr close`, or
// `gh api` (REST merge endpoints, REST close writes, or GraphQL PR mutations).
//
// Uninspectable payloads (`--input` or `@`-prefixed files on `/pulls/<n>` or
// `graphql`) are treated as mutations fail-closed so callers cannot hide merge
// or close requests in external files or stdin.
func ClauseInvokesRemotePRMutation(tokens []string) bool {
	i := skipPRMutationWrappers(tokens)
	if i >= len(tokens) {
		return false
	}
	prog := prMutationCommandBasename(tokens[i])
	if prog != "gh" && prog != "gh.exe" {
		return false
	}
	args := skipGhGlobalFlags(tokens[i+1:])
	if len(args) == 0 {
		return false
	}
	switch args[0] {
	case "pr":
		return len(args) >= 2 && (args[1] == "merge" || args[1] == "close")
	case "api":
		return ghAPIArgsInvokeRemotePRMutation(args[1:])
	default:
		return false
	}
}

func skipPRMutationWrappers(tokens []string) int {
	i := 0
	for i < len(tokens) {
		t := tokens[i]
		if isPRMutationEnvAssignment(t) {
			i++
			continue
		}
		base := prMutationCommandBasename(t)
		switch base {
		case "env":
			i++
			for i < len(tokens) && (strings.HasPrefix(tokens[i], "-") || isPRMutationEnvAssignment(tokens[i])) {
				i++
			}
			continue
		case "command", "exec":
			i++
			for i < len(tokens) && strings.HasPrefix(tokens[i], "-") {
				i++
			}
			continue
		case "nohup":
			i++
			continue
		}
		break
	}
	return i
}

// skipGhGlobalFlags skips global `gh` flags that may precede `pr` or `api`
// (`-R`, `--repo`, `--hostname`, and their `=` / attached forms).
func skipGhGlobalFlags(args []string) []string {
	i := 0
	for i < len(args) {
		tok := args[i]
		if tok == "-R" || tok == "--repo" || tok == "--hostname" {
			i += 2
			continue
		}
		if strings.HasPrefix(tok, "--repo=") || strings.HasPrefix(tok, "--hostname=") ||
			(strings.HasPrefix(tok, "-R") && len(tok) > 2) {
			i++
			continue
		}
		break
	}
	if i >= len(args) {
		return nil
	}
	return args[i:]
}

func ghAPIArgsInvokeRemotePRMutation(args []string) bool {
	var (
		endpoint       string
		explicitMethod string
		hasInput       bool
		hasBodyField   bool
		fields         []string
		endOfFlags     bool
	)

	for i := 0; i < len(args); i++ {
		tok := args[i]
		if !endOfFlags {
			if tok == "--" {
				endOfFlags = true
				continue
			}
			if val, consumed, ok := consumeGhAPIFlagValue(args, i, "-X", "--method"); ok {
				explicitMethod = val
				i += consumed
				continue
			}
			if val, consumed, ok := consumeGhAPIFlagValue(args, i, "-f", "--raw-field"); ok {
				hasBodyField = true
				fields = append(fields, val)
				i += consumed
				continue
			}
			if val, consumed, ok := consumeGhAPIFlagValue(args, i, "-F", "--field"); ok {
				hasBodyField = true
				fields = append(fields, val)
				i += consumed
				continue
			}
			if _, consumed, ok := consumeGhAPIFlagValue(args, i, "", "--input"); ok {
				hasInput = true
				i += consumed
				continue
			}
			if consumed, ok := skipGhAPIOtherValueFlag(args, i); ok {
				i += consumed
				continue
			}
			if strings.HasPrefix(tok, "-") && tok != "-" {
				// Boolean flags (`-i`, `--paginate`, `--silent`, `--slurp`, `--verbose`, etc.).
				continue
			}
		}
		if endpoint == "" {
			endpoint = tok
		}
	}

	if endpoint == "" {
		return false
	}

	segs := normalizeGhAPIEndpointSegments(endpoint)
	if len(segs) == 0 {
		return false
	}

	if isGraphQLEndpoint(segs) {
		if hasInput {
			return true
		}
		for _, f := range fields {
			if ghAPIFieldIsGraphQLPRMutation(f) {
				return true
			}
		}
		return false
	}

	if isRESTPullMergeEndpoint(segs) {
		return true
	}

	if isRESTPullItemEndpoint(segs) {
		method := effectiveGhAPIMethod(explicitMethod, hasInput || hasBodyField)
		if !isPRWriteHTTPMethod(method) {
			return false
		}
		if hasInput {
			return true
		}
		for _, f := range fields {
			if ghAPIFieldClosesPR(f) {
				return true
			}
		}
	}

	return false
}

// consumeGhAPIFlagValue matches short (`-X val`, `-X=val`, `-Xval`) and long
// (`--method val`, `--method=val`) flags, returning the value and how many
// extra tokens (0 or 1) were consumed beyond index i.
func consumeGhAPIFlagValue(args []string, i int, shortFlag, longFlag string) (string, int, bool) {
	tok := args[i]
	if shortFlag != "" {
		if tok == shortFlag {
			if i+1 < len(args) {
				return args[i+1], 1, true
			}
			return "", 0, true
		}
		if strings.HasPrefix(tok, shortFlag+"=") {
			return tok[len(shortFlag)+1:], 0, true
		}
		if strings.HasPrefix(tok, shortFlag) && len(tok) > len(shortFlag) {
			return tok[len(shortFlag):], 0, true
		}
	}
	if longFlag != "" {
		if tok == longFlag {
			if i+1 < len(args) {
				return args[i+1], 1, true
			}
			return "", 0, true
		}
		if strings.HasPrefix(tok, longFlag+"=") {
			return tok[len(longFlag)+1:], 0, true
		}
	}
	return "", 0, false
}

func skipGhAPIOtherValueFlag(args []string, i int) (int, bool) {
	tok := args[i]
	for _, shortFlag := range []string{"-H", "-p", "-q", "-t", "-R"} {
		if tok == shortFlag {
			if i+1 < len(args) {
				return 1, true
			}
			return 0, true
		}
		if strings.HasPrefix(tok, shortFlag) && len(tok) > len(shortFlag) {
			return 0, true
		}
	}
	for _, longFlag := range []string{
		"--header", "--preview", "--jq", "--template",
		"--cache", "--hostname", "--repo",
	} {
		if tok == longFlag {
			if i+1 < len(args) {
				return 1, true
			}
			return 0, true
		}
		if strings.HasPrefix(tok, longFlag+"=") {
			return 0, true
		}
	}
	return 0, false
}

// normalizeGhAPIEndpointSegments strips URL scheme/authority, query strings,
// and fragments, lowercases the path, and returns non-empty `/`-separated
// segments.
func normalizeGhAPIEndpointSegments(endpoint string) []string {
	s := strings.TrimSpace(endpoint)
	lower := strings.ToLower(s)
	if strings.HasPrefix(lower, "https://") || strings.HasPrefix(lower, "http://") {
		if schemeEnd := strings.Index(s, "://"); schemeEnd >= 0 {
			rest := s[schemeEnd+3:]
			if slash := strings.IndexByte(rest, '/'); slash >= 0 {
				s = rest[slash:]
			} else {
				return nil
			}
		}
	}
	if idx := strings.IndexAny(s, "?#"); idx >= 0 {
		s = s[:idx]
	}
	parts := strings.Split(strings.ToLower(s), "/")
	segs := make([]string, 0, len(parts))
	for _, p := range parts {
		if p != "" {
			segs = append(segs, p)
		}
	}
	return segs
}

func isGraphQLEndpoint(segs []string) bool {
	return len(segs) > 0 && segs[len(segs)-1] == "graphql"
}

func isRESTPullMergeEndpoint(segs []string) bool {
	n := len(segs)
	return n >= 3 && segs[n-3] == "pulls" && isAllASCIIDigits(segs[n-2]) && segs[n-1] == "merge"
}

func isRESTPullItemEndpoint(segs []string) bool {
	n := len(segs)
	return n >= 2 && segs[n-2] == "pulls" && isAllASCIIDigits(segs[n-1])
}

func isAllASCIIDigits(s string) bool {
	if s == "" {
		return false
	}
	for i := 0; i < len(s); i++ {
		if s[i] < '0' || s[i] > '9' {
			return false
		}
	}
	return true
}

func effectiveGhAPIMethod(explicit string, hasBody bool) string {
	if explicit != "" {
		return strings.ToUpper(strings.TrimSpace(explicit))
	}
	if hasBody {
		return "POST"
	}
	return "GET"
}

func isPRWriteHTTPMethod(method string) bool {
	switch method {
	case "PATCH", "POST", "PUT", "DELETE":
		return true
	default:
		return false
	}
}

func ghAPIFieldClosesPR(field string) bool {
	key, val, ok := strings.Cut(field, "=")
	if !ok {
		return false
	}
	key = strings.TrimSpace(key)
	val = strings.TrimSpace(val)
	if !strings.EqualFold(key, "state") {
		return false
	}
	return strings.EqualFold(val, "closed") || strings.HasPrefix(val, "@")
}

func ghAPIFieldIsGraphQLPRMutation(field string) bool {
	key, val, ok := strings.Cut(field, "=")
	if ok {
		key = strings.TrimSpace(key)
		val = strings.TrimSpace(val)
		if strings.EqualFold(key, "query") && strings.HasPrefix(val, "@") {
			return true
		}
	}
	lower := strings.ToLower(field)
	return strings.Contains(lower, "mergepullrequest") ||
		strings.Contains(lower, "closepullrequest") ||
		strings.Contains(lower, "enablepullrequestautomerge")
}

func isPRMutationEnvAssignment(token string) bool {
	eq := strings.IndexByte(token, '=')
	if eq <= 0 {
		return false
	}
	for idx := 0; idx < eq; idx++ {
		c := token[idx]
		isLetter := (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || c == '_'
		isDigit := c >= '0' && c <= '9'
		if idx == 0 && !isLetter {
			return false
		}
		if !isLetter && !isDigit {
			return false
		}
	}
	return true
}

func prMutationCommandBasename(token string) string {
	idx := strings.LastIndexAny(token, `/\`)
	if idx >= 0 {
		token = token[idx+1:]
	}
	return strings.ToLower(token)
}
