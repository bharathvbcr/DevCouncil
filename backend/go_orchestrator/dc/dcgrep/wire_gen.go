// Code generated from backend/contracts/dcgrep.schema.json by dc/dcgrep/gen; DO NOT EDIT.

package dcgrep

// SchemaVersion must match dcgrep's. A mismatch is refused rather than decoded
// through the wrong shape.
const SchemaVersion = 1

// ErrorResponse: The error envelope emitted on stdout when a command fails (exit code 2).
type ErrorResponse struct {
	Error string `json:"error"`
	OK    bool   `json:"ok"`
}

// HealthCapabilities: Optional request flags supported by this `dcgrep` binary.
type HealthCapabilities struct {
	ExcludePaths       bool `json:"exclude_paths"`
	FixedStrings       bool `json:"fixed_strings"`
	IgnoreDotIgnore    bool `json:"ignore_dot_ignore"`
	IncludeDevcouncil  bool `json:"include_devcouncil"`
	IncludeGitTracked  bool `json:"include_git_tracked"`
	IncludeHidden      bool `json:"include_hidden"`
	IncludeOversized   bool `json:"include_oversized"`
	IncludeSymlinks    bool `json:"include_symlinks"`
	PrecomposeUnicode  bool `json:"precompose_unicode"`
	PreserveWhitespace bool `json:"preserve_whitespace"`
}

// HealthLimits: Ceilings reported by `dcgrep health` so clients do not hard-code stale copies.
type HealthLimits struct {
	MaxListResults int `json:"max_list_results"`
	MaxResults     int `json:"max_results"`
}

// HealthResult: The answer to `dcgrep health`.
type HealthResult struct {
	Capabilities       HealthCapabilities `json:"capabilities"`
	Component          string             `json:"component"`
	Engine             string             `json:"engine"`
	ID                 string             `json:"id"`
	IndexEngine        string             `json:"index_engine"`
	Limits             HealthLimits       `json:"limits"`
	OK                 bool               `json:"ok"`
	Error              string             `json:"error,omitempty"`
	RankedEngines      []string           `json:"ranked_engines"`
	RankedVocabularies []string           `json:"ranked_vocabularies"`
	SchemaVersion      int                `json:"schema_version"`
	Searcher           string             `json:"searcher"`
	Version            string             `json:"version"`
}

// Match: One matching line.
type Match struct {
	Line          string `json:"line"`
	LineNumber    int    `json:"line_number"`
	LineTruncated bool   `json:"line_truncated,omitempty"`
	Path          string `json:"path"`
}

// IndexRequest is generated from $defs.IndexRequest.
type IndexRequest struct {
	MaxCacheFileBytes   int    `json:"max_cache_file_bytes,omitempty"`
	MaxDurationSecs     int    `json:"max_duration_secs,omitempty"`
	MaxFileBytes        uint64 `json:"max_file_bytes,omitempty"`
	MaxFiles            int    `json:"max_files,omitempty"`
	MaxInputBytes       int    `json:"max_input_bytes,omitempty"`
	MaxTermsPerDocument int    `json:"max_terms_per_document,omitempty"`
	Root                string `json:"root"`
	Sparse              string `json:"sparse,omitempty"`
}

// IndexResult is generated from $defs.IndexResponse.
type IndexResult struct {
	CacheWarning            string             `json:"cache_warning"`
	Engine                  string             `json:"engine"`
	FilesIndexed            int                `json:"files_indexed"`
	FilesReused             int                `json:"files_reused"`
	FilesSeen               int                `json:"files_seen"`
	FilesUnindexed          int                `json:"files_unindexed"`
	InputBytes              int64              `json:"input_bytes"`
	LexicalFiles            int                `json:"lexical_files"`
	LexicalLimitReason      string             `json:"lexical_limit_reason"`
	LexicalModel            string             `json:"lexical_model"`
	LexicalPostings         int                `json:"lexical_postings"`
	LexicalUnindexed        int                `json:"lexical_unindexed"`
	LexicalUnindexedByClass map[string]LeftOut `json:"lexical_unindexed_by_class"`
	LexicalUnmatched        int                `json:"lexical_unmatched"`
	LexicalVocabulary       string             `json:"lexical_vocabulary"`
	LexicalWindowedFiles    int                `json:"lexical_windowed_files"`
	LimitReason             string             `json:"limit_reason"`
	OK                      bool               `json:"ok"`
	Error                   string             `json:"error,omitempty"`
	Postings                int                `json:"postings"`
	SchemaVersion           int                `json:"schema_version"`
	Segments                int                `json:"segments"`
	TraversalComplete       bool               `json:"traversal_complete"`
	WalkErrors              int                `json:"walk_errors"`
}

// LeftOut is generated from $defs.LeftOut.
type LeftOut struct {
	Count  int      `json:"count"`
	Sample []string `json:"sample"`
}

// ListRequest: One file listing, as the Go execution plane asked for it.
type ListRequest struct {
	IgnoreDotIgnore   bool   `json:"ignore_dot_ignore,omitempty"`
	IncludeDevcouncil bool   `json:"include_devcouncil,omitempty"`
	IncludeHidden     bool   `json:"include_hidden,omitempty"`
	IncludeIgnored    bool   `json:"include_ignored,omitempty"`
	IncludeOversized  bool   `json:"include_oversized,omitempty"`
	IncludeSymlinks   bool   `json:"include_symlinks,omitempty"`
	MaxFileBytes      uint64 `json:"max_file_bytes,omitempty"`
	MaxResults        int    `json:"max_results,omitempty"`
	Path              string `json:"path,omitempty"`
	PrecomposeUnicode bool   `json:"precompose_unicode,omitempty"`
	Root              string `json:"root"`
}

// ListResult: The answer to one `ListRequest`.
type ListResult struct {
	Count              int      `json:"count"`
	IgnoreRulesApplied bool     `json:"ignore_rules_applied"`
	Limit              int      `json:"limit"`
	OK                 bool     `json:"ok"`
	Error              string   `json:"error,omitempty"`
	Paths              []string `json:"paths"`
	SchemaVersion      int      `json:"schema_version"`
	Skipped            Skipped  `json:"skipped"`
	Truncated          bool     `json:"truncated"`
}

// RankedFile: One ranked file.
type RankedFile struct {
	Fallback     bool    `json:"fallback"`
	Path         string  `json:"path"`
	Score        float64 `json:"score"`
	Stale        bool    `json:"stale"`
	TermsPresent int     `json:"terms_present"`
	Windowed     bool    `json:"windowed"`
}

// RankedRequest: One ranked search.
type RankedRequest struct {
	FallbackMaxDurationMs int    `json:"fallback_max_duration_ms,omitempty"`
	FallbackMaxFiles      int    `json:"fallback_max_files,omitempty"`
	MaxResults            int    `json:"max_results,omitempty"`
	Path                  string `json:"path,omitempty"`
	Query                 string `json:"query"`
	Root                  string `json:"root"`
}

// RankedResult: The answer to one `RankedRequest`.
type RankedResult struct {
	Complete             bool         `json:"complete"`
	Count                int          `json:"count"`
	FallbackFilesScanned int          `json:"fallback_files_scanned"`
	FallbackFilesScored  int          `json:"fallback_files_scored"`
	FallbackHits         int          `json:"fallback_hits"`
	FallbackTruncated    bool         `json:"fallback_truncated"`
	FallbackUsed         bool         `json:"fallback_used"`
	Files                []RankedFile `json:"files"`
	FilesIndexed         int          `json:"files_indexed"`
	FilesSeen            int          `json:"files_seen"`
	IndexPostings        int          `json:"index_postings"`
	LexicalLimitReason   string       `json:"lexical_limit_reason"`
	LexicalUnindexed     int          `json:"lexical_unindexed"`
	Limit                int          `json:"limit"`
	OK                   bool         `json:"ok"`
	Error                string       `json:"error,omitempty"`
	Query                string       `json:"query"`
	SchemaVersion        int          `json:"schema_version"`
	StaleFiles           int          `json:"stale_files"`
	StaleFilesRescored   int          `json:"stale_files_rescored"`
	TermsDropped         int          `json:"terms_dropped"`
	TermsTotal           int          `json:"terms_total"`
	TermsUnknown         int          `json:"terms_unknown"`
	Truncated            bool         `json:"truncated"`
	Vocabulary           string       `json:"vocabulary"`
	WalkErrors           int          `json:"walk_errors"`
	WindowedFiles        int          `json:"windowed_files"`
}

// Request: One search, as the Go execution plane asked for it.
type Request struct {
	CaseInsensitive    bool     `json:"case_insensitive,omitempty"`
	ExcludePaths       []string `json:"exclude_paths,omitempty"`
	FixedStrings       bool     `json:"fixed_strings,omitempty"`
	IgnoreDotIgnore    bool     `json:"ignore_dot_ignore,omitempty"`
	IncludeDevcouncil  bool     `json:"include_devcouncil,omitempty"`
	IncludeGitTracked  bool     `json:"include_git_tracked,omitempty"`
	IncludeHidden      bool     `json:"include_hidden,omitempty"`
	IncludeIgnored     bool     `json:"include_ignored,omitempty"`
	MaxFileBytes       uint64   `json:"max_file_bytes,omitempty"`
	MaxLineBytes       int      `json:"max_line_bytes,omitempty"`
	MaxResults         int      `json:"max_results,omitempty"`
	Path               string   `json:"path,omitempty"`
	Pattern            string   `json:"pattern"`
	PrecomposeUnicode  bool     `json:"precompose_unicode,omitempty"`
	PreserveWhitespace bool     `json:"preserve_whitespace,omitempty"`
	Root               string   `json:"root"`
}

// Result: The answer to one `Request`.
type Result struct {
	Count              int         `json:"count"`
	FilesPruned        int         `json:"files_pruned"`
	FilesSearched      int         `json:"files_searched"`
	IgnoreRulesApplied bool        `json:"ignore_rules_applied"`
	Index              SearchIndex `json:"index"`
	Limit              int         `json:"limit"`
	Matches            []Match     `json:"matches"`
	OK                 bool        `json:"ok"`
	Error              string      `json:"error,omitempty"`
	Pattern            string      `json:"pattern"`
	SchemaVersion      int         `json:"schema_version"`
	Skipped            Skipped     `json:"skipped"`
	Truncated          bool        `json:"truncated"`
}

// SearchIndex is generated from $defs.SearchIndex.
type SearchIndex struct {
	FilesFiltered int    `json:"files_filtered"`
	FilesIndexed  int    `json:"files_indexed"`
	FilesStale    int    `json:"files_stale"`
	Reason        string `json:"reason"`
	Status        string `json:"status"`
}

// Skipped: What the walk could not look inside, counted rather than dropped.
type Skipped struct {
	Binary              int `json:"binary"`
	TooLarge            int `json:"too_large"`
	Unreadable          int `json:"unreadable"`
	UnrepresentableName int `json:"unrepresentable_name"`
}
