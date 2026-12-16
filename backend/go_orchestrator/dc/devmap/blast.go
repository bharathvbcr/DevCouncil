package devmap

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"math"
	"regexp"
	"sort"
	"strconv"
	"strings"
)

// maxBlastBytes bounds a blast document read from a file or a pipe. The
// subprocess path is already capped by Client.invoke; this is the same bound
// for callers that hand DecodeBlast bytes they read themselves.
const maxBlastBytes = defaultMaxOutput

// blastJSONBudget is the `--max-json-bytes` Client.Blast asks devmap for: the
// most this reader will take, less the newline devmap writes after the
// document. Without it devmap applies its CLI default of 256 KiB and cuts a
// real answer to fit (PR #381's was 443,705 bytes, and kept 1 of its 526
// changed files). An answer that still does not fit arrives marked with
// `result_truncation`, which DecodeBlast records.
const blastJSONBudget = maxBlastBytes - 1

// Blast is `devmap blast --since <rev> --json`: what a change affects.
//
// It is the forward mirror of Advanced's `affected`, and it is decoded here
// rather than passed through because its callers decide what to run from it.
// The producer's own words for incompleteness are `complete` and the
// `unavailable` list, not `walk_incomplete`, `truncated` or `degraded` (those
// belong to `affected`), so a reader written against the other shape would see
// no signal at all and read every partial answer as complete. The one
// exception is the CLI's byte-budget cut, which is recorded in Truncation.
type Blast struct {
	// Change is the producer's description of the diff, `<since>..<head sha>`
	// for a revision range.
	Change string
	// Complete is false whenever any of Unavailable or Unattributed is
	// non-empty. On a real change it is false almost always, because the
	// inbound walk stops at its depth cap.
	Complete     bool
	ChangedFiles []BlastChangedFile
	// Seeds are the symbols the change touched; the walk starts from them.
	Seeds []BlastSeed
	// Impacted is the inbound walk's reach, distance 1 being a direct caller.
	Impacted []BlastImpact
	// Files is the file-level rollup of impacted and changed symbols.
	Files []BlastImpactedFile
	// Modules is the directory-level rollup of impacted files with test_signal.
	Modules []BlastImpactedModule
	// Tests are paths only. A path may be a file under tests/ or a source file
	// that holds #[cfg(test)] code; it does not name test symbols.
	Tests []BlastTest
	// Owners are recent authors of the changed paths, name and email only.
	// Callers emitting to external/untrusted surfaces must never forward raw emails.
	Owners []BlastOwner
	// Unattributed are changed lines that landed in no symbol, each with the
	// producer's reason. A change to a module constant lives here, and has no
	// inbound edges to walk.
	Unattributed []BlastUnattributed
	// Unavailable names every way the answer is a lower bound.
	Unavailable []BlastUnavailable
	// Truncation is set when devmap cut lists out of this answer to fit its
	// JSON byte budget (`result_truncation`, or a bare top-level `truncated`).
	// It is not one of the producer's completeness words: a cut does not touch
	// `complete` or `unavailable`, so a reader that looks only at those would
	// take a list holding 1 of 526 changed files for the whole list.
	Truncation *BlastTruncation
}

// BlastTruncation is devmap's `result_truncation` marker: the budget the
// answer was cut to, its size before the cut, and the lists that lost
// elements, each keeping a prefix of `Total`.
type BlastTruncation struct {
	BudgetBytes   int64
	OriginalBytes int64
	// Arrays names cut lists one by one, at most 64 of them; ArraysTotal
	// counts all of them.
	Arrays      []BlastTruncatedArray
	ArraysTotal int
}

// BlastTruncatedArray is one cut list, named by its JSON pointer
// (`/changed_files`, `/seeds`, ...).
type BlastTruncatedArray struct {
	Pointer string
	Kept    int
	Total   int
}

// Cut reports whether the list at pointer may have lost elements. A list the
// marker names is cut when it kept fewer than it had; a list it does not name
// is whole only when the marker names every cut list. A marker that names
// none, or fewer than it counts, leaves every list suspect.
func (t *BlastTruncation) Cut(pointer string) bool {
	if t == nil {
		return false
	}
	for _, a := range t.Arrays {
		if a.Pointer == pointer {
			return a.Kept < a.Total
		}
	}
	return len(t.Arrays) == 0 || t.ArraysTotal > len(t.Arrays)
}

// BlastChangedFile is one file of the diff. Status is the producer's kind:
// modified, added, deleted, binary or unreadable.
type BlastChangedFile struct {
	Path        string
	Status      string
	RenamedFrom string
}

// BlastSeed is one changed symbol.
type BlastSeed struct {
	FilePath      string `json:"file_path"`
	QualifiedName string `json:"qualified_name"`
	StartLine     int    `json:"start_line"`
	EndLine       int    `json:"end_line"`
	ChangedLines  int    `json:"changed_lines"`
	DeletionOnly  bool   `json:"deletion_only"`
}

// BlastImpact is one symbol the walk reached.
type BlastImpact struct {
	Distance      int    `json:"distance"`
	FilePath      string `json:"file_path"`
	QualifiedName string `json:"qualified_name"`
	// Confidence is the resolution confidence of the inbound path reaching this
	// symbol, in [0, 1]. Legacy host-contract-v2 producers that omit the field
	// decode as 1.0.
	Confidence float64 `json:"confidence"`
}

// BlastFile and BlastModule are the names the pr-gate egress code uses for the
// same rollup rows.
type (
	BlastFile   = BlastImpactedFile
	BlastModule = BlastImpactedModule
)

// BlastImpactedFile is one file the walk reached, rolled up from its symbols.
type BlastImpactedFile struct {
	Path            string `json:"path"`
	Symbols         int    `json:"symbols"`
	NearestDistance int    `json:"nearest_distance"`
	Changed         bool   `json:"changed"`
}

// BlastImpactedModule is one directory the walk reached, rolled up from its
// files, with the producer's test_signal (`changed`, `stale`, `none`, `na`,
// or `unavailable`).
type BlastImpactedModule struct {
	Path            string `json:"path"`
	Files           int    `json:"files"`
	Symbols         int    `json:"symbols"`
	NearestDistance int    `json:"nearest_distance"`
	Changed         bool   `json:"changed"`
	TestSignal      string `json:"test_signal"`
}

// BlastOwner is a recent author of a changed path.
type BlastOwner struct {
	Name  string `json:"name"`
	Email string `json:"email"`
}

// BlastTest is one test-bearing file the walk reached.
type BlastTest struct {
	Distance int    `json:"distance"`
	Path     string `json:"path"`
}

// BlastUnattributed is a changed range with no symbol to start a walk from.
type BlastUnattributed struct {
	Path string
	// Reason is the producer's kind: outside_every_symbol, file_not_indexed,
	// no_post_image_lines, file_renamed, basis_mismatch, beyond_end_of_file or
	// content_unavailable. Unknown kinds are kept, not rejected.
	Reason string
	// NearestSymbol is set only for outside_every_symbol.
	NearestSymbol string
	// Status is set only for no_post_image_lines (e.g. "deleted" or "binary").
	Status string
	// From is set only for file_renamed: the pre-image path before the rename.
	From string
}

// BlastUnavailable is one declared limit on the answer.
//
// Kind is kept as the producer spelled it, and an unknown kind decodes: a
// reader that refused a new kind would fail the whole run on a producer
// upgrade, and a reader that ignored it would treat a new way of being partial
// as none. Raw carries the whole entry for a log line.
type BlastUnavailable struct {
	Kind string
	// Depth and Reached are set for impact_incomplete: the cap the walk
	// stopped at and the symbols it had reached.
	Depth   *int
	Reached *int
	// Lines and Ranges are set for change_unattributed.
	Lines  *uint64
	Ranges *int
	Raw    json.RawMessage
}

// DecodeBlast reads a blast document and refuses one that lacks the
// completeness envelope. Go's decoder fills absent fields with zero values and
// reports nothing, and a blast with no `unavailable` key would then read as
// "nothing is missing". Every key a decision rests on must therefore be
// present and of the right type.
func DecodeBlast(raw []byte) (*Blast, error) {
	if len(raw) > maxBlastBytes {
		return nil, fmt.Errorf("devmap blast document exceeds %d bytes", maxBlastBytes)
	}
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 || trimmed[0] != '{' {
		return nil, errors.New("devmap blast did not return a JSON object")
	}
	var w struct {
		Change       *string `json:"change"`
		Complete     *bool   `json:"complete"`
		ChangedFiles *[]struct {
			Path        string `json:"path"`
			RenamedFrom string `json:"renamed_from"`
			Status      *struct {
				Kind string `json:"kind"`
			} `json:"status"`
		} `json:"changed_files"`
		Seeds    *[]BlastSeed `json:"seeds"`
		Impacted *[]struct {
			Distance      int             `json:"distance"`
			FilePath      string          `json:"file_path"`
			QualifiedName string          `json:"qualified_name"`
			Confidence    json.RawMessage `json:"confidence"`
		} `json:"impacted"`
		Files        []BlastImpactedFile   `json:"files"`
		Modules      []BlastImpactedModule `json:"modules"`
		Tests        *[]BlastTest          `json:"tests"`
		Owners       []BlastOwner          `json:"owners"`
		Unattributed *[]struct {
			Path   string `json:"path"`
			Reason *struct {
				Kind          string `json:"kind"`
				NearestSymbol string `json:"nearest_symbol"`
				Status        string `json:"status"`
				From          string `json:"from"`
			} `json:"reason"`
		} `json:"unattributed"`
		Unavailable *[]json.RawMessage `json:"unavailable"`
		// Read raw so that a marker of the wrong shape is refused rather
		// than decoded as absent.
		Truncated        json.RawMessage `json:"truncated"`
		ResultTruncation json.RawMessage `json:"result_truncation"`
	}
	if err := json.Unmarshal(trimmed, &w); err != nil {
		return nil, fmt.Errorf("devmap blast returned unparseable output: %w", err)
	}
	var missing []string
	for name, present := range map[string]bool{
		"change": w.Change != nil, "complete": w.Complete != nil,
		"changed_files": w.ChangedFiles != nil, "seeds": w.Seeds != nil,
		"impacted": w.Impacted != nil, "tests": w.Tests != nil,
		"unattributed": w.Unattributed != nil, "unavailable": w.Unavailable != nil,
	} {
		if !present {
			missing = append(missing, name)
		}
	}
	if len(missing) > 0 {
		// Map iteration order is random; a message that changes between runs
		// cannot be compared or grepped.
		sort.Strings(missing)
		return nil, fmt.Errorf("devmap blast lacks required field(s) %s; its completeness cannot be qualified", strings.Join(missing, ", "))
	}

	b := &Blast{
		Change:   *w.Change,
		Complete: *w.Complete,
		Seeds:    *w.Seeds,
		Impacted: make([]BlastImpact, 0, len(*w.Impacted)),
		Files:    w.Files,
		Modules:  w.Modules,
		Tests:    *w.Tests,
		Owners:   w.Owners,
	}
	for i, imp := range *w.Impacted {
		if err := checkRepoPath(imp.FilePath); err != nil || imp.QualifiedName == "" || imp.Distance < 0 {
			return nil, fmt.Errorf("devmap blast impacted[%d] is not an identified symbol: %+v", i, imp)
		}
		// Backward-compatible with host-contract-v2 producers that omit
		// per-row confidence: default omitted values to 1.0, while rejecting
		// explicit null, non-numeric, or out-of-range values.
		c := 1.0
		if rawConf := bytes.TrimSpace(imp.Confidence); len(rawConf) > 0 {
			if bytes.Equal(rawConf, []byte("null")) {
				return nil, fmt.Errorf("devmap blast impacted[%d] (%s) confidence must be a number in [0, 1], got null", i, imp.QualifiedName)
			}
			if err := json.Unmarshal(rawConf, &c); err != nil {
				return nil, fmt.Errorf("devmap blast impacted[%d] (%s) has invalid confidence: %w", i, imp.QualifiedName, err)
			}
			if math.IsNaN(c) || math.IsInf(c, 0) || c < 0 || c > 1 {
				return nil, fmt.Errorf("devmap blast impacted[%d] (%s) confidence %v is outside [0, 1]", i, imp.QualifiedName, c)
			}
		}
		b.Impacted = append(b.Impacted, BlastImpact{
			Distance:      imp.Distance,
			FilePath:      imp.FilePath,
			QualifiedName: imp.QualifiedName,
			Confidence:    c,
		})
	}
	for i, f := range *w.ChangedFiles {
		if err := checkRepoPath(f.Path); err != nil {
			return nil, fmt.Errorf("devmap blast changed_files[%d]: %w", i, err)
		}
		if f.Status == nil || f.Status.Kind == "" {
			return nil, fmt.Errorf("devmap blast changed_files[%d] (%s) has no status kind", i, f.Path)
		}
		b.ChangedFiles = append(b.ChangedFiles, BlastChangedFile{Path: f.Path, Status: f.Status.Kind, RenamedFrom: f.RenamedFrom})
	}
	for i, s := range b.Seeds {
		if err := checkRepoPath(s.FilePath); err != nil || s.QualifiedName == "" || s.ChangedLines < 0 {
			return nil, fmt.Errorf("devmap blast seeds[%d] is not an identified symbol: %+v", i, s)
		}
	}
	for i, f := range b.Files {
		if err := checkRepoPath(f.Path); err != nil || f.Symbols < 0 || f.NearestDistance < 0 {
			return nil, fmt.Errorf("devmap blast files[%d] is not a usable repository path: %+v", i, f)
		}
	}
	for i, m := range b.Modules {
		if err := checkModulePath(m.Path); err != nil {
			return nil, fmt.Errorf("devmap blast modules[%d]: %w", i, err)
		}
		if m.Files < 0 || m.Symbols < 0 || m.NearestDistance < 0 || m.TestSignal == "" {
			return nil, fmt.Errorf("devmap blast modules[%d] is not a usable module rollup: %+v", i, m)
		}
	}
	for i, t := range b.Tests {
		if err := checkRepoPath(t.Path); err != nil || t.Distance < 0 {
			return nil, fmt.Errorf("devmap blast tests[%d] is not a usable repository path: %+v", i, t)
		}
	}
	for i, u := range *w.Unattributed {
		if err := checkRepoPath(u.Path); err != nil {
			return nil, fmt.Errorf("devmap blast unattributed[%d]: %w", i, err)
		}
		if u.Reason == nil || u.Reason.Kind == "" {
			return nil, fmt.Errorf("devmap blast unattributed[%d] (%s) has no reason kind", i, u.Path)
		}
		if u.Reason.From != "" {
			if err := checkRepoPath(u.Reason.From); err != nil {
				return nil, fmt.Errorf("devmap blast unattributed[%d] from: %w", i, err)
			}
		}
		b.Unattributed = append(b.Unattributed, BlastUnattributed{
			Path:          u.Path,
			Reason:        u.Reason.Kind,
			NearestSymbol: u.Reason.NearestSymbol,
			Status:        u.Reason.Status,
			From:          u.Reason.From,
		})
	}
	for i, entry := range *w.Unavailable {
		var u struct {
			Kind    string  `json:"kind"`
			Depth   *int    `json:"depth"`
			Reached *int    `json:"reached"`
			Lines   *uint64 `json:"lines"`
			Ranges  *int    `json:"ranges"`
		}
		if err := json.Unmarshal(entry, &u); err != nil || u.Kind == "" {
			return nil, fmt.Errorf("devmap blast unavailable[%d] carries no kind: %s", i, entry)
		}
		b.Unavailable = append(b.Unavailable, BlastUnavailable{
			Kind: u.Kind, Depth: u.Depth, Reached: u.Reached, Lines: u.Lines, Ranges: u.Ranges, Raw: entry,
		})
	}
	tr, err := decodeBlastTruncation(w.Truncated, w.ResultTruncation)
	if err != nil {
		return nil, err
	}
	b.Truncation = tr
	return b, nil
}

// decodeBlastTruncation reads devmap's byte-budget cut marker. Absent, the
// answer was not cut. Present, it must be readable: a marker this reader
// ignored is an answer cut to fit read as a whole one.
func decodeBlastTruncation(truncated, marker json.RawMessage) (*BlastTruncation, error) {
	cut := false
	if len(truncated) > 0 {
		if err := json.Unmarshal(truncated, &cut); err != nil || bytes.Equal(bytes.TrimSpace(truncated), []byte("null")) {
			return nil, fmt.Errorf("devmap blast truncated is not a boolean: %s", truncated)
		}
	}
	if len(marker) == 0 {
		if cut {
			// Cut, with no account of what: every list is suspect.
			return &BlastTruncation{}, nil
		}
		return nil, nil
	}
	var m struct {
		Arrays *[]struct {
			Pointer string `json:"pointer"`
			Kept    *int   `json:"kept"`
			Total   *int   `json:"total"`
		} `json:"arrays"`
		ArraysTotal   *int   `json:"arrays_total"`
		BudgetBytes   *int64 `json:"budget_bytes"`
		OriginalBytes *int64 `json:"original_bytes"`
	}
	trimmed := bytes.TrimSpace(marker)
	if len(trimmed) == 0 || trimmed[0] != '{' {
		return nil, fmt.Errorf("devmap blast result_truncation is not an object: %s", marker)
	}
	if err := json.Unmarshal(trimmed, &m); err != nil {
		return nil, fmt.Errorf("devmap blast result_truncation is unreadable: %w", err)
	}
	if m.Arrays == nil || m.ArraysTotal == nil || m.BudgetBytes == nil || m.OriginalBytes == nil {
		return nil, errors.New("devmap blast result_truncation lacks arrays, arrays_total, budget_bytes or original_bytes; what was cut cannot be qualified")
	}
	t := &BlastTruncation{BudgetBytes: *m.BudgetBytes, OriginalBytes: *m.OriginalBytes, ArraysTotal: *m.ArraysTotal}
	for i, a := range *m.Arrays {
		if a.Pointer == "" || a.Kept == nil || a.Total == nil || *a.Kept < 0 || *a.Kept > *a.Total {
			return nil, fmt.Errorf("devmap blast result_truncation.arrays[%d] is not a cut list", i)
		}
		t.Arrays = append(t.Arrays, BlastTruncatedArray{Pointer: a.Pointer, Kept: *a.Kept, Total: *a.Total})
	}
	return t, nil
}

// checkRepoPath accepts a slash-separated path inside the repository. A path
// that escapes it, or names an absolute location, cannot be matched against
// the tree the caller will map it onto.
func checkRepoPath(p string) error {
	switch {
	case p == "":
		return errors.New("empty path")
	case strings.ContainsRune(p, 0) || strings.Contains(p, "\\"):
		return fmt.Errorf("path %q is not slash-separated text", p)
	case strings.HasPrefix(p, "/") || (len(p) > 1 && p[1] == ':'):
		return fmt.Errorf("path %q is absolute", p)
	}
	for _, part := range strings.Split(p, "/") {
		if part == ".." || part == "" || part == "." {
			return fmt.Errorf("path %q is not a normalised repository path", p)
		}
	}
	return nil
}

// checkModulePath validates a module directory path emitted by devmap blast.
// Root-level files roll up into "." (the repository root); every other module
// must satisfy checkRepoPath.
func checkModulePath(p string) error {
	if p == "." {
		return nil
	}
	return checkRepoPath(p)
}

var fullSHA = regexp.MustCompile(`^[0-9a-f]{40}$`)

// Head is the commit the index was built at, which is the post-image of the
// change: blast always measures against it. It is the text after the last
// `..` of Change, and empty when Change carries no full commit id (an `--at`
// location, or a producer that stopped printing it). A caller that compares it
// with `git rev-parse HEAD` learns whether the index it queried is the tree it
// is about to test.
func (b *Blast) Head() string {
	at := strings.LastIndex(b.Change, "..")
	if at < 0 {
		return ""
	}
	if head := b.Change[at+2:]; fullSHA.MatchString(head) {
		return head
	}
	return ""
}

// Blast runs `devmap blast --since <since>` against the client's repository.
//
// The revision is attached with `=` and refused when it could be read as a
// flag, because it arrives from CI context and a value of `-x` would otherwise
// be parsed by clap as an option and answer for a different question.
//
// `--max-json-bytes` is a global devmap flag, accepted after the subcommand;
// it is placed there so args[0] stays the subcommand in invoke's messages. A
// devmap that predates the flag refuses the argument, and the call fails.
func (c *Client) Blast(ctx context.Context, since string) (*Blast, error) {
	if since == "" || strings.HasPrefix(since, "-") || strings.ContainsAny(since, "\x00\r\n") {
		return nil, fmt.Errorf("blast --since needs a revision, got %q", since)
	}
	out, err := c.invoke(ctx, c.Timeout, nil, "blast", "--max-json-bytes="+strconv.Itoa(blastJSONBudget), "--since="+since)
	if err != nil {
		return nil, err
	}
	if out.runErr != nil {
		err := out.failure("blast")
		if bytes.Contains(out.stderr.text, []byte("unexpected argument '--max-json-bytes")) {
			return nil, fmt.Errorf("%w; this devmap predates --max-json-bytes — install the devmap built from this release", err)
		}
		return nil, err
	}
	return DecodeBlast(out.stdout)
}
