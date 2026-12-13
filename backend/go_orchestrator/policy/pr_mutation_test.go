package policy

import "testing"

func TestClauseInvokesRemotePRMutation(t *testing.T) {
	blocked := [][]string{
		// Raw gh pr merge / close
		{"gh", "pr", "merge", "42"},
		{"gh", "pr", "close", "7", "--delete-branch"},
		{"/usr/local/bin/gh", "-R", "acme/app", "pr", "merge", "12"},
		{"gh", "--repo=acme/app", "--hostname", "ghe.local", "pr", "close", "12"},
		{"GH_TOKEN=secret", "env", "FOO=1", "gh", "pr", "merge", "1"},
		{"command", "gh.exe", "pr", "close", "2"},
		{"exec", "nohup", "gh", "-Racme/app", "pr", "merge", "3"},

		// REST merge endpoints
		{"gh", "api", "-X", "PUT", "repos/acme/app/pulls/42/merge"},
		{"gh", "api", "--method=PUT", "/repos/acme/app/pulls/42/merge", "-f", "merge_method=squash"},
		{"gh", "api", "repos/{owner}/{repo}/pulls/42/merge", "-XPUT"},
		{"gh", "api", "https://api.github.com/repos/acme/app/pulls/42/merge?commit_title=x"},
		{"gh", "api", "https://ghe.example.com/api/v3/repos/acme/app/pulls/99/merge"},
		{"gh", "--hostname=ghe.example.com", "api", "repos/acme/app/pulls/5/merge"},
		{"gh", "api", "repos/acme/app/pulls/42/merge"},

		// REST close writes
		{"gh", "api", "-X", "PATCH", "repos/acme/app/pulls/42", "-f", "state=closed"},
		{"gh", "api", "--method", "PATCH", "/repos/{owner}/{repo}/pulls/42", "-F", "state=closed"},
		{"gh", "api", "-X", "POST", "repos/acme/app/pulls/42", "--raw-field=state=closed"},
		{"gh", "api", "-X", "PUT", "repos/acme/app/pulls/42", "-fstate=closed"},
		{"gh", "api", "-X", "DELETE", "repos/acme/app/pulls/42", "-f", "state=closed"},
		{"gh", "api", "repos/acme/app/pulls/42", "-f", "state=closed"},
		{"gh", "api", "-X", "PATCH", "https://api.github.com/repos/acme/app/pulls/42?foo=bar", "--input", "close.json"},
		{"gh", "api", "repos/acme/app/pulls/42", "--input=-"},
		{"gh", "api", "-X", "PATCH", "repos/acme/app/pulls/42", "-F", "state=@state.txt"},

		// GraphQL mutations & fail-closed payloads
		{"gh", "api", "graphql", "-f", "query=mutation { mergePullRequest(input: {pullRequestId: \"PR_1\"}) { clientMutationId } }"},
		{"gh", "api", "/graphql", "-F", "query=mutation { closePullRequest(input: {pullRequestId: \"PR_1\"}) { clientMutationId } }"},
		{"gh", "api", "https://api.github.com/graphql", "--raw-field", "query=mutation { enablePullRequestAutoMerge(input: {pullRequestId: \"PR_1\"}) { clientMutationId } }"},
		{"gh", "api", "graphql", "--input", "payload.json"},
		{"gh", "api", "graphql", "--input=-"},
		{"gh", "api", "graphql", "-F", "query=@mutation.graphql"},
		{"gh", "api", "graphql", "--field=query=@-"},
	}

	for _, tokens := range blocked {
		if !ClauseInvokesRemotePRMutation(tokens) {
			t.Errorf("ClauseInvokesRemotePRMutation(%q) = false, want true", tokens)
		}
	}

	allowed := [][]string{
		// Non-mutating gh pr commands
		{"gh", "pr", "view", "42"},
		{"gh", "pr", "list", "--state", "open"},
		{"gh", "pr", "create", "--title", "test", "--body", "body"},
		{"gh", "pr", "review", "42", "--approve"},
		{"gh", "pr", "checkout", "42"},

		// Read-only gh api REST queries
		{"gh", "api", "repos/acme/app/pulls/42"},
		{"gh", "api", "-X", "GET", "repos/acme/app/pulls/42"},
		{"gh", "api", "-X", "GET", "repos/acme/app/pulls/42", "-f", "per_page=10"},
		{"gh", "api", "/repos/{owner}/{repo}/pulls"},
		{"gh", "api", "repos/acme/app/issues"},
		{"gh", "api", "repos/acme/app/issues/42"},
		{"gh", "api", "-X", "PATCH", "repos/acme/app/pulls/42", "-f", "title=updated"},
		{"gh", "api", "-X", "POST", "repos/acme/app/pulls/42/comments", "-f", "body=looks good"},

		// Read-only gh api GraphQL queries
		{"gh", "api", "graphql", "-f", "query=query { viewer { login } }"},
		{"gh", "api", "graphql", "-F", "owner=acme", "-F", "repo=app", "-f", "query=query($owner:String!,$repo:String!){repository(owner:$owner,name:$repo){pullRequest(number:42){state}}}"},

		// Non-gh commands
		{"echo", "gh", "pr", "merge", "42"},
		{"git", "status"},
	}

	for _, tokens := range allowed {
		if ClauseInvokesRemotePRMutation(tokens) {
			t.Errorf("ClauseInvokesRemotePRMutation(%q) = true, want false", tokens)
		}
	}
}
