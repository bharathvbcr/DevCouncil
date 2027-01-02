package policy

import (
	"errors"
	"fmt"
	"regexp"
	"strconv"
	"strings"
	"sync"
)

// approvalCommand is everything a pull-request command does that a signed plan
// has to agree to.
type approvalCommand struct {
	action       string
	number       uint64 // 0 only for create
	repo         string // owner/repo
	method       string // as BulkPlanItem.Method
	deleteBranch bool
	headOID      string // --match-head-commit, merge only
}

// ticketFlag describes one flag a ticket may cover. A flag that is not listed
// for its verb is refused, so an option gh adds later is refused too.
type ticketFlag struct {
	valued bool
	method string // the plan method this flag selects, if it selects one
}

var (
	ticketValue = ticketFlag{valued: true}
	ticketBool  = ticketFlag{}

	// ticketFlags lists the flags per `gh pr` verb. --admin and --auto are left
	// out on purpose: a plan has no field for either, so the person who signed
	// was never shown them.
	ticketFlags = map[string]map[string]ticketFlag{
		"create": {
			"--title": ticketValue, "-t": ticketValue,
			"--body": ticketValue, "-b": ticketValue,
			"--body-file": ticketValue, "-F": ticketValue,
			"--base": ticketValue, "-B": ticketValue,
			"--head": ticketValue, "-H": ticketValue,
			"--draft": ticketBool, "-d": ticketBool,
		},
		"review": {
			"--approve": {method: "approve"}, "-a": {method: "approve"},
			"--comment": {method: "comment"}, "-c": {method: "comment"},
			"--request-changes": {method: "request-changes"}, "-r": {method: "request-changes"},
			"--body": ticketValue, "-b": ticketValue,
			"--body-file": ticketValue, "-F": ticketValue,
		},
		"merge": {
			"--merge": {method: "merge"}, "-m": {method: "merge"},
			"--squash": {method: "squash"}, "-s": {method: "squash"},
			"--rebase": {method: "rebase"}, "-r": {method: "rebase"},
			"--delete-branch": ticketBool, "-d": ticketBool,
			"--match-head-commit": ticketValue,
			"--subject":           ticketValue, "-t": ticketValue,
			"--body": ticketValue, "-b": ticketValue,
			"--body-file": ticketValue, "-F": ticketValue,
			"--author-email": ticketValue, "-A": ticketValue,
		},
		"close": {
			"--comment": ticketValue, "-c": ticketValue,
			"--delete-branch": ticketBool, "-d": ticketBool,
		},
		"reopen": {
			"--comment": ticketValue, "-c": ticketValue,
		},
		"ready": {
			"--undo": {method: "undo"},
		},
	}

	repoSlugPattern = sync.OnceValue(func() *regexp.Regexp {
		return regexp.MustCompile(`^(?:github\.com/)?([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)$`)
	})
	prURLPattern = sync.OnceValue(func() *regexp.Regexp {
		return regexp.MustCompile(`^https://github\.com/([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)/pull/([0-9]+)$`)
	})
	prReviewsAPIPattern = sync.OnceValue(func() *regexp.Regexp {
		return regexp.MustCompile(`^repos/([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)/pulls/([0-9]+)/reviews$`)
	})
	apiHostnamePattern = sync.OnceValue(func() *regexp.Regexp {
		return regexp.MustCompile(`^[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?(?:\.[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?)*$`)
	})
	allowedReviewAPIHeaders = map[string]string{
		"Accept: application/vnd.github+json": "header:accept",
		"X-GitHub-Api-Version: 2022-11-28":    "header:api-version",
	}
)

// parseApprovalCommand reads the one command a ticket may authorize.
//
// It is not ParseRemotePrMutation. That one decides what to block, so it finds
// a mutation anywhere in a line and may read too much. This one decides what to
// let through, so it has to account for every word: one plain `gh pr <verb>`
// naming its repository, or the strictly scoped `gh api --method POST` PR
// review creation call (`repos/{owner}/{repo}/pulls/{number}/reviews` with
// `--input -`), and nothing it does not know. All other `gh api` paths,
// methods, and flags are refused.
func parseApprovalCommand(command string) (approvalCommand, error) {
	words, err := plainWords(command)
	if err != nil {
		return approvalCommand{}, err
	}
	if len(words) < 3 || (words[0] != "gh" && words[0] != "gh.exe") {
		return approvalCommand{}, errors.New("an approval ticket covers only a plain `gh pr <command>` or scoped PR review `gh api` call")
	}
	if words[1] == "api" {
		return parseApprovalAPICommand(words)
	}
	if words[1] != "pr" {
		return approvalCommand{}, errors.New("an approval ticket covers only a plain `gh pr <command>` or scoped PR review `gh api` call")
	}
	verb := words[2]
	flags, ok := ticketFlags[verb]
	if !ok {
		return approvalCommand{}, fmt.Errorf("`gh pr %s` cannot be authorized by an approval ticket", verb)
	}

	cmd := approvalCommand{action: verb}
	var target string
	seen := map[string]bool{}
	for i := 3; i < len(words); i++ {
		word := words[i]
		if !strings.HasPrefix(word, "-") {
			if target != "" || word == "" {
				return approvalCommand{}, fmt.Errorf("unexpected argument %q", word)
			}
			target = word
			continue
		}
		name, value, hasValue := word, "", false
		if strings.HasPrefix(word, "--") {
			name, value, hasValue = strings.Cut(word, "=")
		}
		flag, known := flags[name]
		isRepo := name == "--repo" || name == "-R"
		if isRepo {
			flag, known = ticketValue, true
		}
		if !known {
			return approvalCommand{}, fmt.Errorf("%q is not covered by an approval ticket for `gh pr %s`", word, verb)
		}
		if flag.valued && !hasValue {
			i++
			if i >= len(words) {
				return approvalCommand{}, fmt.Errorf("%s needs a value", name)
			}
			value = words[i]
		}
		if !flag.valued && hasValue {
			return approvalCommand{}, fmt.Errorf("%q must be written without a value", name)
		}

		key := name
		switch {
		case isRepo:
			key = "repo"
			m := repoSlugPattern().FindStringSubmatch(value)
			if m == nil {
				return approvalCommand{}, fmt.Errorf("%q is not an owner/repo on github.com", value)
			}
			cmd.repo = m[1]
		case flag.method != "":
			key = "method"
			cmd.method = flag.method
		case name == "--delete-branch" || (name == "-d" && verb != "create"):
			key = "delete-branch"
			cmd.deleteBranch = true
		case name == "--match-head-commit":
			cmd.headOID = strings.ToLower(value)
			if !isHexOID(cmd.headOID) {
				return approvalCommand{}, fmt.Errorf("--match-head-commit %q is not a full commit SHA", value)
			}
		}
		// gh keeps the last of a repeated flag. Refusing the repeat leaves no
		// doubt about which one was checked.
		if seen[key] {
			return approvalCommand{}, fmt.Errorf("%s is given more than once", name)
		}
		seen[key] = true
	}

	if verb == "create" {
		if target != "" {
			return approvalCommand{}, fmt.Errorf("unexpected argument %q", target)
		}
	} else if err := cmd.setTarget(target); err != nil {
		return approvalCommand{}, err
	}
	if cmd.repo == "" {
		return approvalCommand{}, errors.New("the command must name its repository with --repo owner/repo; without it, gh picks one from its environment")
	}
	return cmd, nil
}

// parseApprovalAPICommand parses the only `gh api` invocation an approval
// ticket may cover: a POST to `repos/{owner}/{repo}/pulls/{number}/reviews`
// with `--input -`, optional fixed GitHub REST headers, and optional
// `--hostname`. Every other endpoint, HTTP method, header, or flag is refused.
func parseApprovalAPICommand(words []string) (approvalCommand, error) {
	var (
		endpoint  string
		hasMethod bool
		hasInput  bool
		seen      = map[string]bool{}
	)
	for i := 2; i < len(words); i++ {
		word := words[i]
		if !strings.HasPrefix(word, "-") {
			if endpoint != "" || word == "" {
				return approvalCommand{}, fmt.Errorf("unexpected argument %q", word)
			}
			endpoint = word
			continue
		}
		name, value, hasValue := word, "", false
		if strings.HasPrefix(word, "--") {
			name, value, hasValue = strings.Cut(word, "=")
		}
		switch name {
		case "--method", "--input", "-H", "--header", "--hostname":
		default:
			return approvalCommand{}, fmt.Errorf("%q is not covered by an approval ticket for `gh api`", word)
		}
		if !hasValue {
			i++
			if i >= len(words) {
				return approvalCommand{}, fmt.Errorf("%s needs a value", name)
			}
			value = words[i]
		}

		var key string
		switch name {
		case "--method":
			key = "method"
			if value != "POST" {
				return approvalCommand{}, fmt.Errorf("`gh api` approval ticket only allows --method POST, got %q", value)
			}
			hasMethod = true
		case "--input":
			key = "input"
			if value != "-" {
				return approvalCommand{}, fmt.Errorf("`gh api` approval ticket only allows --input -, got %q", value)
			}
			hasInput = true
		case "-H", "--header":
			headerKey, ok := allowedReviewAPIHeaders[value]
			if !ok {
				return approvalCommand{}, fmt.Errorf("header %q is not covered by an approval ticket for `gh api`", value)
			}
			key = headerKey
		case "--hostname":
			key = "hostname"
			if !apiHostnamePattern().MatchString(value) {
				return approvalCommand{}, fmt.Errorf("--hostname %q is not a valid host name", value)
			}
		}
		if seen[key] {
			return approvalCommand{}, fmt.Errorf("%s is given more than once", name)
		}
		seen[key] = true
	}

	if !hasMethod {
		return approvalCommand{}, errors.New("`gh api` approval ticket requires --method POST")
	}
	if !hasInput {
		return approvalCommand{}, errors.New("`gh api` approval ticket requires --input -")
	}
	m := prReviewsAPIPattern().FindStringSubmatch(endpoint)
	if m == nil {
		return approvalCommand{}, fmt.Errorf("endpoint %q is not covered by an approval ticket for `gh api`", endpoint)
	}
	owner, repoName, _ := strings.Cut(m[1], "/")
	if owner == "." || owner == ".." || repoName == "." || repoName == ".." {
		return approvalCommand{}, fmt.Errorf("endpoint %q has an invalid repository slug", endpoint)
	}
	n, err := strconv.ParseUint(m[2], 10, 64)
	if err != nil || n == 0 {
		return approvalCommand{}, errors.New("the command must name a concrete PR number")
	}
	return approvalCommand{
		action: "api_mutation",
		number: n,
		repo:   m[1],
	}, nil
}

// setTarget reads the pull request: a number, or its github.com URL, which also
// names the repository.
func (c *approvalCommand) setTarget(target string) error {
	number := target
	if m := prURLPattern().FindStringSubmatch(target); m != nil {
		if c.repo != "" && !strings.EqualFold(c.repo, m[1]) {
			return fmt.Errorf("the command names two repositories, %s and %s", c.repo, m[1])
		}
		c.repo, number = m[1], m[2]
	}
	n, err := strconv.ParseUint(number, 10, 64)
	if err != nil || n == 0 {
		return errors.New("the command must name a concrete PR number")
	}
	c.number = n
	return nil
}

// plainWords splits a command a POSIX shell would run exactly as it is written:
// words, single quotes and double quotes. Anything the shell would act on (a
// second command, an expansion, a glob, a redirection, an escape) is an error.
func plainWords(command string) ([]string, error) {
	var (
		words  []string
		word   strings.Builder
		inWord bool
		quote  rune
	)
	for _, r := range command {
		switch {
		case r == 0:
			return nil, errors.New("the command contains a NUL byte")
		case quote != 0 && r == quote:
			quote = 0
		case quote == '\'':
			word.WriteRune(r)
		case strings.ContainsRune("$`\\!", r):
			return nil, fmt.Errorf("the shell could act on %q; put it in single quotes", r)
		case quote == '"':
			word.WriteRune(r)
		case r == '\'' || r == '"':
			quote, inWord = r, true
		case r == ' ' || r == '\t':
			if inWord {
				words = append(words, word.String())
				word.Reset()
				inWord = false
			}
		case strings.ContainsRune("\n\r;&|<>(){}*?[]#~^%", r):
			return nil, fmt.Errorf("an approval ticket covers one plain command; quote or remove %q", r)
		default:
			word.WriteRune(r)
			inWord = true
		}
	}
	if quote != 0 {
		return nil, errors.New("the command has an unclosed quote")
	}
	if inWord {
		words = append(words, word.String())
	}
	return words, nil
}
