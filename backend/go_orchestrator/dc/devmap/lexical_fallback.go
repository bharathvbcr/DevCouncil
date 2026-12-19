package devmap

import (
	"context"
	"sort"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcgrep"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

const (
	// StrengthDerived matches dcverify.StrengthDerived: lexical fallback hits
	// are heuristic text matches and can never be upgraded above derived strength.
	StrengthDerived = "derived"

	// DefaultLexicalFallbackTimeout bounds the total dcgrep fallback pass.
	DefaultLexicalFallbackTimeout = 5 * time.Second
	// DefaultLexicalFallbackMaxHits caps the total matched file entries returned.
	DefaultLexicalFallbackMaxHits = 25
	// DefaultLexicalFallbackMaxQueries caps distinct symbol queries executed.
	DefaultLexicalFallbackMaxQueries = 5
)

// LexicalSearcher is the minimal dcgrep search interface required by
// AnnotateLexicalFallback. `*dcgrep.Client` satisfies this interface.
type LexicalSearcher interface {
	Search(ctx context.Context, req dcgrep.Request) (*dcgrep.Result, error)
}

// LexicalFallbackOptions configures bounded dcgrep lexical fallback annotation.
type LexicalFallbackOptions struct {
	// Timeout bounds the entire lexical fallback pass. Zero uses
	// DefaultLexicalFallbackTimeout.
	Timeout time.Duration
	// MaxHits caps the total number of matched file annotations returned.
	// Zero uses DefaultLexicalFallbackMaxHits.
	MaxHits int
	// MaxQueries caps the number of distinct symbols queried via dcgrep.
	// Zero uses DefaultLexicalFallbackMaxQueries.
	MaxQueries int
}

// LexicalFallbackHit is one bounded, derived lexical reference annotation
// recorded when a static DevMap walk was incomplete. It never clears
// WalkIncomplete, never sets Complete=true, and never exceeds StrengthDerived.
type LexicalFallbackHit struct {
	Query      string `json:"query"`
	FilePath   string `json:"file_path"`
	LineNumber int    `json:"line_number,omitempty"`
	Strength   string `json:"strength"`
	Withheld   string `json:"withheld,omitempty"`
}

// ResolveLexicalFallbackClient resolves an optional dcgrep client for root via
// proc.ResolveComponent. Returns nil when no dcgrep binary is installed.
func ResolveLexicalFallbackClient(root string) *dcgrep.Client {
	if strings.TrimSpace(root) == "" {
		return nil
	}
	binary, err := proc.ResolveComponent("dcgrep", root, proc.EnvOverride(dcgrep.BinaryEnv))
	if err != nil || strings.TrimSpace(binary) == "" {
		return nil
	}
	return dcgrep.New(binary, root)
}

// AnnotateLexicalFallback runs a bounded, fixed-string dcgrep fallback search
// for candidate references ONLY when env.WalkIncomplete is true.
//
// Guardrails:
//   - Returns nil immediately when !env.WalkIncomplete, searcher == nil, or
//     queries is empty.
//   - Bounds execution by an explicit timeout, MaxQueries, and MaxHits.
//   - Filters secret paths through policy.SecretPathSpelling, never leaking
//     secret file paths or contents.
//   - Tags every returned hit with Strength == StrengthDerived ("derived").
//   - Takes env by value so it can never clear WalkIncomplete or set Complete=true.
func AnnotateLexicalFallback(
	ctx context.Context,
	searcher LexicalSearcher,
	env DevMapCompletenessEnvelope,
	queries []string,
	opts LexicalFallbackOptions,
) []LexicalFallbackHit {
	if !env.IsWalkIncomplete() || searcher == nil || len(queries) == 0 {
		return nil
	}
	timeout := opts.Timeout
	if timeout <= 0 {
		timeout = DefaultLexicalFallbackTimeout
	}
	maxHits := opts.MaxHits
	if maxHits <= 0 {
		maxHits = DefaultLexicalFallbackMaxHits
	}
	maxQueries := opts.MaxQueries
	if maxQueries <= 0 {
		maxQueries = DefaultLexicalFallbackMaxQueries
	}

	cleaned := normalizeLexicalQueries(queries, maxQueries)
	if len(cleaned) == 0 {
		return nil
	}

	runCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	seen := make(map[string]struct{}, maxHits)
	hits := make([]LexicalFallbackHit, 0, min(maxHits, 8))
	for _, q := range cleaned {
		if len(hits) >= maxHits || runCtx.Err() != nil {
			break
		}
		remaining := maxHits - len(hits)
		res, err := searcher.Search(runCtx, dcgrep.Request{
			Pattern:      q,
			FixedStrings: true,
			MaxResults:   remaining,
		})
		if err != nil || res == nil {
			continue
		}
		for _, m := range res.Matches {
			if len(hits) >= maxHits {
				break
			}
			p := strings.TrimPrefix(strings.ReplaceAll(strings.TrimSpace(m.Path), `\`, "/"), "./")
			if p == "" {
				continue
			}
			if policy.SecretPathSpelling(p) {
				// Never leak secret path names into fallback annotations.
				continue
			}
			key := q + "\x00" + p
			if _, dup := seen[key]; dup {
				continue
			}
			seen[key] = struct{}{}
			hits = append(hits, LexicalFallbackHit{
				Query:      q,
				FilePath:   p,
				LineNumber: m.LineNumber,
				Strength:   StrengthDerived,
			})
		}
	}

	sort.Slice(hits, func(i, j int) bool {
		if hits[i].FilePath != hits[j].FilePath {
			return hits[i].FilePath < hits[j].FilePath
		}
		if hits[i].Query != hits[j].Query {
			return hits[i].Query < hits[j].Query
		}
		return hits[i].LineNumber < hits[j].LineNumber
	})
	if len(hits) == 0 {
		return nil
	}
	return hits
}

func normalizeLexicalQueries(raw []string, limit int) []string {
	seen := make(map[string]struct{}, len(raw))
	out := make([]string, 0, min(len(raw), limit))
	for _, r := range raw {
		q := extractLexicalToken(r)
		if len(q) < 3 {
			continue
		}
		if _, dup := seen[q]; dup {
			continue
		}
		seen[q] = struct{}{}
		out = append(out, q)
		if len(out) >= limit {
			break
		}
	}
	return out
}

func extractLexicalToken(raw string) string {
	s := strings.TrimSpace(raw)
	if s == "" {
		return ""
	}
	if idx := strings.LastIndex(s, "::"); idx >= 0 {
		s = strings.TrimSpace(s[idx+2:])
	}
	if idx := strings.LastIndex(s, "."); idx >= 0 && !strings.Contains(s, "/") {
		tail := strings.TrimSpace(s[idx+1:])
		if len(tail) >= 3 {
			s = tail
		}
	}
	if strings.Contains(s, "/") {
		return ""
	}
	return s
}
