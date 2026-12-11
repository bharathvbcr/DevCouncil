package policy

import (
	"fmt"
	"path"
	"strings"
)

// remotePrSubcommands are `gh pr <subcommand>` verbs that mutate remote PR
// lifecycle state and therefore require hard policy enforcement.
var remotePrSubcommands = map[string]bool{
	"merge":  true,
	"close":  true,
	"ready":  true,
	"reopen": true,
}

// graphqlPrMutations are GraphQL mutation names that mutate remote PR state.
var graphqlPrMutations = []string{
	"mergepullrequest",
	"closepullrequest",
	"reopenpullrequest",
	"markpullrequestreadyforreview",
	"convertpullrequesttodraft",
	"enablepullrequestautomerge",
	"disablepullrequestautomerge",
}

// remotePrMutationViolation reports why a clause performs a remote pull-request
// mutation (`gh pr merge|close|ready|reopen` or a mutating `gh api` PR call),
// or "" when it does not.
func remotePrMutationViolation(clause string) string {
	if reason := remotePrMutationIn(clause, 0); reason != "" {
		return reason
	}
	if strings.Contains(clause, `\`) {
		return remotePrMutationIn(strings.ReplaceAll(clause, `\`, "/"), 0)
	}
	return ""
}

func remotePrMutationIn(text string, depth int) string {
	for _, segment := range commandSegments(text) {
		if reason := remotePrMutationInCommand(shellWords(segment), depth); reason != "" {
			return reason
		}
	}
	return ""
}

func isGhBinary(word string) bool {
	cleaned := strings.TrimLeft(word, "({")
	cleaned = strings.ReplaceAll(cleaned, `\`, "/")
	base := strings.ToLower(path.Base(cleaned))
	return base == "gh" || base == "gh.exe"
}

func remotePrMutationInCommand(words []shellWord, depth int) string {
	commandPosition, wrapped := true, false
	runner := false
	for i, word := range words {
		base := strings.ToLower(path.Base(strings.ReplaceAll(strings.TrimLeft(word.text, "({"), `\`, "/")))
		if (commandPosition || wrapped || depth > 0) && isGhBinary(word.text) {
			if reason := ghRemotePrViolation(words[i+1:]); reason != "" {
				return reason
			}
		}
		if i > 0 && (words[0].expands || codeFlag(words[i-1].text)) {
			runner = true
		}
		if runner && strings.ContainsAny(word.text, " \t\n;&|") {
			if depth >= maxHarnessDepth {
				return "a command line nested more than four levels deep cannot be read to the end, so " +
					"whether it mutates a remote pull request cannot be told."
			}
			line := word.text
			if strings.HasPrefix(line, "-") {
				if _, value, ok := strings.Cut(line, "="); ok {
					line = value
				}
			}
			if reason := remotePrMutationIn(codeWords(line), depth+1); reason != "" {
				return reason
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
	return ""
}

// ghRemotePrViolation inspects the arguments following `gh`.
func ghRemotePrViolation(args []shellWord) string {
	idx := 0
	// Skip leading global flags such as `-R owner/repo` or `--repo owner/repo`.
	for idx < len(args) {
		w := args[idx].text
		if w == "--" {
			idx++
			break
		}
		if w == "-R" || w == "--repo" {
			idx += 2
			continue
		}
		if strings.HasPrefix(w, "--repo=") || strings.HasPrefix(w, "-R") && len(w) > 2 {
			idx++
			continue
		}
		if strings.HasPrefix(w, "-") {
			idx++
			continue
		}
		break
	}
	if idx >= len(args) {
		return ""
	}
	sub := strings.ToLower(args[idx].text)
	rest := args[idx+1:]
	switch sub {
	case "pr":
		return ghPrSubcommandViolation(rest)
	case "api":
		return ghApiPrMutationViolation(rest)
	default:
		return ""
	}
}

func ghPrSubcommandViolation(args []shellWord) string {
	for i := 0; i < len(args); i++ {
		w := args[i].text
		if w == "--" {
			if i+1 < len(args) {
				sub := strings.ToLower(args[i+1].text)
				if remotePrSubcommands[sub] {
					return fmt.Sprintf("Remote pull-request mutation (`gh pr %s`) requires explicit operator approval.", sub)
				}
			}
			return ""
		}
		if w == "-R" || w == "--repo" {
			i++
			continue
		}
		if strings.HasPrefix(w, "-") {
			continue
		}
		sub := strings.ToLower(w)
		if remotePrSubcommands[sub] {
			return fmt.Sprintf("Remote pull-request mutation (`gh pr %s`) requires explicit operator approval.", sub)
		}
		return ""
	}
	return ""
}

// ghApiPrMutationViolation flags `gh api` calls that mutate GitHub pull-request
// endpoints (REST `/pulls` with a mutating HTTP method or implicit POST fields,
// or GraphQL PR mutations).
func ghApiPrMutationViolation(args []shellWord) string {
	method := ""
	implicitPost := false
	var endpoint string
	var fields []string

	for i := 0; i < len(args); i++ {
		w := args[i].text
		switch {
		case w == "-X" || w == "--method":
			if i+1 < len(args) {
				method = strings.ToUpper(args[i+1].text)
				i++
			}
		case strings.HasPrefix(w, "--method="):
			method = strings.ToUpper(strings.TrimPrefix(w, "--method="))
		case strings.HasPrefix(w, "-X") && len(w) > 2:
			method = strings.ToUpper(strings.TrimPrefix(w, "-X"))
		case w == "-f" || w == "-F" || w == "--field" || w == "--raw-field" || w == "--input":
			implicitPost = true
			if i+1 < len(args) {
				fields = append(fields, args[i+1].text)
				i++
			}
		case strings.HasPrefix(w, "--field=") || strings.HasPrefix(w, "--raw-field=") || strings.HasPrefix(w, "--input="):
			implicitPost = true
			if _, v, ok := strings.Cut(w, "="); ok {
				fields = append(fields, v)
			}
		case (strings.HasPrefix(w, "-f") || strings.HasPrefix(w, "-F")) && len(w) > 2:
			implicitPost = true
			fields = append(fields, w[2:])
		case w == "-H" || w == "--header" || w == "-q" || w == "--jq" || w == "-t" || w == "--template" || w == "--hostname" || w == "--cache":
			if i+1 < len(args) {
				i++
			}
		case strings.HasPrefix(w, "-"):
			// Other boolean or attached flags.
		default:
			if endpoint == "" {
				endpoint = w
			}
		}
	}

	if endpoint == "" {
		return ""
	}

	effectiveMethod := method
	if effectiveMethod == "" {
		if implicitPost {
			effectiveMethod = "POST"
		} else {
			effectiveMethod = "GET"
		}
	}

	isMutatingMethod := effectiveMethod == "POST" || effectiveMethod == "PUT" || effectiveMethod == "PATCH" || effectiveMethod == "DELETE"
	if !isMutatingMethod {
		return ""
	}

	normalizedEndpoint := strings.ToLower(strings.TrimSpace(endpoint))
	// Strip query string if present.
	if base, _, ok := strings.Cut(normalizedEndpoint, "?"); ok {
		normalizedEndpoint = base
	}

	// GraphQL endpoint: inspect mutation payloads for PR mutation operations.
	if normalizedEndpoint == "graphql" || strings.HasSuffix(normalizedEndpoint, "/graphql") {
		joined := strings.ToLower(strings.Join(fields, " "))
		for _, mut := range graphqlPrMutations {
			if strings.Contains(joined, mut) {
				return fmt.Sprintf("Remote pull-request mutation via `gh api graphql` (%s) requires explicit operator approval.", mut)
			}
		}
		return ""
	}

	// REST PR endpoints: e.g. `repos/{owner}/{repo}/pulls/123/merge`,
	// `/repos/{owner}/{repo}/pulls/123`, `pulls/123/merge`.
	if isRestPrEndpoint(normalizedEndpoint) {
		return fmt.Sprintf("Remote pull-request mutation via `gh api` (%s %s) requires explicit operator approval.", effectiveMethod, endpoint)
	}
	return ""
}

func isRestPrEndpoint(ep string) bool {
	trimmed := strings.TrimPrefix(ep, "/")
	if trimmed == "pulls" || strings.HasPrefix(trimmed, "pulls/") {
		return true
	}
	return strings.Contains(trimmed, "/pulls/") || strings.HasSuffix(trimmed, "/pulls")
}
