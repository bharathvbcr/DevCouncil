// Command devcouncil search routes queries across devmap and dcgrep.
package main

import (
	"context"
	"errors"
	"fmt"
	"os/exec"
	"regexp"
	"strconv"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/console"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcgrep"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
)

// UnifiedMatch represents a single search match across symbol, ast, or text engines.
type UnifiedMatch struct {
	Path       string  `json:"path"`
	LineNumber int     `json:"line_number,omitempty"`
	Line       string  `json:"line,omitempty"`
	SymbolName string  `json:"symbol_name,omitempty"`
	Kind       string  `json:"kind,omitempty"`
	Score      float64 `json:"score,omitempty"`
	SpanStart  int     `json:"span_start,omitempty"`
	SpanEnd    int     `json:"span_end,omitempty"`
}

// UnifiedSearchResult represents the canonical search response envelope.
type UnifiedSearchResult struct {
	OK          bool           `json:"ok"`
	Query       string         `json:"query"`
	RoutingType string         `json:"routing_type"`
	EngineUsed  string         `json:"engine_used"`
	Total       int            `json:"total"`
	Shown       int            `json:"shown"`
	Truncated   bool           `json:"truncated"`
	Matches     []UnifiedMatch `json:"matches"`
	Error       string         `json:"error,omitempty"`
	// Stale, Degraded and Note carry devmap's qualifications of a symbol
	// answer (see devmap.Result). Without them a stale or partial index answer
	// reads as a clean one. The other routes do not set them.
	Stale    bool     `json:"stale,omitempty"`
	Degraded []string `json:"degraded,omitempty"`
	Note     string   `json:"note,omitempty"`
}

var identRegex = regexp.MustCompile(`^[A-Za-z_][A-Za-z0-9_]*$`)
var regexChars = regexp.MustCompile(`[.*+?^${}()|[\]\\]`)

// runSearch routes incoming searches to dcgrep or devmap according to type and heuristics.
func runSearch(args []string) int {
	query := ""
	searchType := ""
	searchPath := ""
	maxResults := 50
	root := ""
	jsonOut := false

	for i := 0; i < len(args); i++ {
		switch args[i] {
		case "--json":
			jsonOut = true
		case "--type":
			i++
			if i >= len(args) {
				console.Errorln("--type requires an argument (symbol|structural|ast|literal|regex)")
				return 2
			}
			searchType = strings.ToLower(args[i])
		case "--path":
			i++
			if i >= len(args) {
				console.Errorln("--path requires a directory")
				return 2
			}
			searchPath = args[i]
		case "--max", "--max-results":
			i++
			if i >= len(args) {
				console.Errorln("--max requires a positive integer")
				return 2
			}
			n, err := strconv.Atoi(args[i])
			if err != nil || n < 1 {
				console.Errorf("--max requires a positive integer, got %q\n", args[i])
				return 2
			}
			maxResults = n
		case "--project-root":
			i++
			r, ok := projectRootFlag(args, i)
			if !ok {
				return 2
			}
			root = r
		case "-h", "--help":
			console.Errorln("usage: devcouncil search QUERY [--type symbol|structural|ast|literal|regex] [--path DIR] [--max N] [--json]")
			return 0
		case "--":
			i++
			for ; i < len(args); i++ {
				if query == "" {
					query = args[i]
				} else {
					console.Errorf("unexpected argument: %s\n", args[i])
					return 2
				}
			}
		default:
			if strings.HasPrefix(args[i], "-") {
				console.Errorf("unknown flag: %s\n", args[i])
				return 2
			}
			if query == "" {
				query = args[i]
			} else {
				console.Errorf("unexpected argument: %s\n", args[i])
				return 2
			}
		}
	}

	if query == "" {
		console.Errorln("search requires QUERY")
		return 2
	}

	resolvedRoot, err := resolveRoot(root)
	if err != nil {
		console.Errorf("search root: %v\n", err)
		return 2
	}

	// Determine routing type
	routing := searchType
	if routing == "" {
		if regexChars.MatchString(query) {
			routing = "regex"
		} else if identRegex.MatchString(query) {
			routing = "symbol"
		} else {
			routing = "literal"
		}
	}

	ctx := console.Context()

	switch routing {
	case "symbol":
		// Route to devmap search
		res, devmapErr := routeDevmapSymbol(ctx, resolvedRoot, query, searchPath, maxResults)
		if devmapErr == nil && len(res.Matches) > 0 {
			return outputSearchResult(res, jsonOut)
		}
		// If explicit symbol was requested, report devmap error/empty
		if searchType == "symbol" {
			if devmapErr != nil {
				console.Errorf("devmap symbol search: %v\n", devmapErr)
				return 1
			}
			return outputSearchResult(res, jsonOut)
		}
		// In auto mode, fallback to literal search
		routing = "literal"
		fallthrough

	case "literal", "regex":
		isRegex := (routing == "regex")
		res, grepErr := routeDcgreg(ctx, resolvedRoot, query, searchPath, maxResults, isRegex)
		if grepErr != nil {
			if errors.Is(grepErr, exec.ErrNotFound) || errors.Is(grepErr, dcgrep.ErrNoBinary) {
				console.Errorln(grepMissingBinary)
			} else {
				console.Errorf("dcgrep search: %v\n", grepErr)
			}
			return 1
		}
		res.RoutingType = routing
		return outputSearchResult(res, jsonOut)

	case "structural", "ast":
		res, astErr := routeDevmapAst(ctx, resolvedRoot, query, searchPath, maxResults)
		if astErr != nil {
			console.Errorf("devmap structural search: %v\n", astErr)
			return 1
		}
		return outputSearchResult(res, jsonOut)

	default:
		console.Errorf("unsupported search type: %q (expected symbol, structural, ast, literal, regex)\n", routing)
		return 2
	}
}

func pathSlice(searchPath string) []string {
	if searchPath == "" {
		return nil
	}
	return []string{searchPath}
}

func routeDevmapSymbol(ctx context.Context, root, query, searchPath string, maxResults int) (UnifiedSearchResult, error) {
	bin, err := resolveDevmap(root)
	if err != nil {
		return UnifiedSearchResult{}, err
	}
	client := devmap.New(bin, root)

	rawRes, err := client.SearchWithOptions(ctx, query, devmap.SearchOptions{
		Paths: pathSlice(searchPath),
	})
	if err != nil {
		return UnifiedSearchResult{}, err
	}

	total := len(rawRes.Items) + rawRes.Hidden
	items := rawRes.Items
	capped := false
	if maxResults > 0 && len(items) > maxResults {
		items = items[:maxResults]
		capped = true
	}

	matches := make([]UnifiedMatch, 0, len(items))
	for _, sym := range items {
		matches = append(matches, UnifiedMatch{
			Path:       sym.FilePath,
			SymbolName: sym.Name,
			Kind:       sym.Kind,
			Score:      sym.Score,
			Line:       sym.SourceSpan,
		})
	}

	return UnifiedSearchResult{
		OK:          true,
		Query:       query,
		RoutingType: "symbol",
		EngineUsed:  "devmap",
		Total:       total,
		Shown:       len(matches),
		Truncated:   rawRes.Hidden > 0 || capped,
		Matches:     matches,
		Stale:       rawRes.Stale,
		Degraded:    rawRes.Degraded,
		Note:        rawRes.Note,
	}, nil
}

func routeDevmapAst(ctx context.Context, root, query, searchPath string, maxResults int) (UnifiedSearchResult, error) {
	bin, err := resolveDevmap(root)
	if err != nil {
		return UnifiedSearchResult{}, err
	}
	client := devmap.New(bin, root)

	rawRes, err := client.Ast(ctx, query, devmap.AstOptions{
		Paths: pathSlice(searchPath),
		Limit: maxResults,
	})
	if err != nil {
		return UnifiedSearchResult{}, err
	}

	matches := make([]UnifiedMatch, 0, len(rawRes.Matches))
	for _, sym := range rawRes.Matches {
		span := ""
		if sym.SpanStart > 0 || sym.SpanEnd > 0 {
			span = fmt.Sprintf("%d-%d", sym.SpanStart, sym.SpanEnd)
		}
		matches = append(matches, UnifiedMatch{
			Path:       sym.Path,
			SymbolName: sym.Name,
			Kind:       sym.Kind,
			Line:       span,
			SpanStart:  sym.SpanStart,
			SpanEnd:    sym.SpanEnd,
		})
	}

	shown := rawRes.Shown
	if shown == 0 && len(matches) > 0 {
		shown = len(matches)
	}

	return UnifiedSearchResult{
		OK:          true,
		Query:       query,
		RoutingType: "structural",
		EngineUsed:  "devmap",
		Total:       rawRes.Total,
		Shown:       shown,
		Truncated:   rawRes.Truncated,
		Matches:     matches,
	}, nil
}

func routeDcgreg(ctx context.Context, root, query, searchPath string, maxResults int, isRegex bool) (UnifiedSearchResult, error) {
	client, err := grepClient(root)
	if err != nil {
		return UnifiedSearchResult{}, err
	}

	pattern := query
	if !isRegex {
		pattern = regexp.QuoteMeta(query)
	}

	req := dcgrep.Request{
		Pattern:    pattern,
		Path:       searchPath,
		MaxResults: maxResults,
	}

	rawRes, err := client.Search(ctx, req)
	if err != nil {
		return UnifiedSearchResult{}, err
	}

	matches := make([]UnifiedMatch, 0, len(rawRes.Matches))
	for _, m := range rawRes.Matches {
		matches = append(matches, UnifiedMatch{
			Path:       m.Path,
			LineNumber: m.LineNumber,
			Line:       m.Line,
		})
	}

	engine := "dcgrep"
	routingType := "literal"
	if isRegex {
		routingType = "regex"
	}

	return UnifiedSearchResult{
		OK:          true,
		Query:       query,
		RoutingType: routingType,
		EngineUsed:  engine,
		Total:       len(matches),
		Shown:       len(matches),
		Truncated:   rawRes.Truncated,
		Matches:     matches,
	}, nil
}

func outputSearchResult(res UnifiedSearchResult, jsonOut bool) int {
	if jsonOut {
		if err := console.JSON(res); err != nil {
			console.Errorln(err)
			return 1
		}
		return 0
	}

	if len(res.Matches) == 0 {
		console.Printf("No matches found for %q (engine: %s, type: %s)\n", res.Query, res.EngineUsed, res.RoutingType)
		printSearchQualifications(res)
		return 0
	}

	for _, m := range res.Matches {
		if m.SymbolName != "" {
			console.Printf("%s: [symbol:%s] %s (%s)\n", m.Path, m.Kind, m.SymbolName, m.Line)
		} else {
			console.Printf("%s:%d: %s\n", m.Path, m.LineNumber, m.Line)
		}
	}

	if res.Truncated {
		console.Errorf("truncated at %d matches\n", res.Shown)
	}
	printSearchQualifications(res)
	return 0
}

// printSearchQualifications reports, on stderr, what qualifies a text-mode
// answer, so that stdout stays one match per line.
func printSearchQualifications(res UnifiedSearchResult) {
	if res.Note != "" {
		console.Errorf("note: %s\n", res.Note)
	}
	for _, d := range res.Degraded {
		console.Errorf("degraded: %s\n", d)
	}
}
