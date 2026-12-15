package prgate

import (
	"bufio"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path"
	"sort"
	"strconv"
	"strings"
	"unicode/utf8"
)

const (
	// DefaultLearningsPath is the canonical repo-scoped versioned learnings file.
	DefaultLearningsPath = ".devcouncil/review_learnings.yaml"

	// LearningsSchemaVersion is the current schema version for review_learnings.yaml.
	LearningsSchemaVersion = 1

	// Strict caps to bound prompt injection surface and file size.
	MaxLearningsFileBytes = 64 << 10 // 64 KiB
	MaxLearningsEntries   = 100
	MaxLearningRuleBytes  = 512
	MaxLearningScopeBytes = 256
)

// LearningEntry represents one repo-scoped review suppression or guidance rule.
type LearningEntry struct {
	ID          string `json:"id"`
	Scope       string `json:"scope,omitempty"`
	Category    string `json:"category,omitempty"`
	Rule        string `json:"rule"`
	Action      string `json:"action,omitempty"` // "suppress" | "note"
	SourcePR    int    `json:"source_pr,omitempty"`
	SourceEvent string `json:"source_event,omitempty"`
	AuthorRole  string `json:"author_role,omitempty"`
}

// LearningsFile is the parsed representation of `.devcouncil/review_learnings.yaml`.
type LearningsFile struct {
	Version   int             `json:"version"`
	Learnings []LearningEntry `json:"learnings"`
}

// HardSafetyLearningGates lists hard-safety gate identifiers that repo
// learnings may NEVER suppress or override.
var HardSafetyLearningGates = []string{
	"security_risk",
	"runner_hijack",
	"lean_tcb",
}

// IsHardSafetyLearning reports whether an entry attempts to suppress or target
// any hard-safety gate (`security_risk`, `runner_hijack`, `lean_tcb`).
func IsHardSafetyLearning(entry LearningEntry) bool {
	cat := strings.ToLower(strings.TrimSpace(entry.Category))
	rule := strings.ToLower(strings.TrimSpace(entry.Rule))
	for _, gate := range HardSafetyLearningGates {
		if cat == gate || strings.Contains(cat, gate) || strings.Contains(rule, gate) {
			return true
		}
	}
	return false
}

// LearningsDigest computes the lowercase hex SHA-256 digest of raw learnings bytes.
func LearningsDigest(data []byte) string {
	sum := sha256.Sum256(data)
	return hex.EncodeToString(sum[:])
}

// ParseLearningsFile reads and parses a `.devcouncil/review_learnings.yaml` file
// enforcing MaxLearningsFileBytes and MaxLearningsEntries.
func ParseLearningsFile(filePath string) (*LearningsFile, string, error) {
	info, err := os.Stat(filePath)
	if err != nil {
		return nil, "", err
	}
	if info.IsDir() {
		return nil, "", fmt.Errorf("learnings path %q is a directory", filePath)
	}
	if info.Size() > MaxLearningsFileBytes {
		return nil, "", fmt.Errorf("learnings file exceeds %d-byte cap (%d bytes)", MaxLearningsFileBytes, info.Size())
	}
	data, err := os.ReadFile(filePath)
	if err != nil {
		return nil, "", err
	}
	if len(data) > MaxLearningsFileBytes {
		return nil, "", fmt.Errorf("learnings file exceeds %d-byte cap (%d bytes)", MaxLearningsFileBytes, len(data))
	}
	lf, err := ParseLearnings(data)
	if err != nil {
		return nil, "", err
	}
	return lf, LearningsDigest(data), nil
}

// ParseLearnings parses `.devcouncil/review_learnings.yaml` using a
// zero-dependency line-oriented YAML parser (with JSON object fallback) modeled
// on `devcouncil/workflow/yaml.go`.
func ParseLearnings(data []byte) (*LearningsFile, error) {
	if len(data) > MaxLearningsFileBytes {
		return nil, fmt.Errorf("learnings payload exceeds %d-byte cap", MaxLearningsFileBytes)
	}
	content := strings.TrimSpace(string(data))
	if content == "" {
		return &LearningsFile{
			Version:   LearningsSchemaVersion,
			Learnings: []LearningEntry{},
		}, nil
	}

	var lf *LearningsFile
	if strings.HasPrefix(content, "{") {
		var parsed LearningsFile
		if err := json.Unmarshal(data, &parsed); err != nil {
			return nil, fmt.Errorf("invalid learnings JSON: %w", err)
		}
		lf = &parsed
	} else {
		var err error
		lf, err = parseLearningsYAML(content)
		if err != nil {
			return nil, err
		}
	}

	if lf.Version == 0 {
		lf.Version = LearningsSchemaVersion
	}
	if lf.Version != LearningsSchemaVersion {
		return nil, fmt.Errorf("unsupported learnings schema version %d (expected %d)", lf.Version, LearningsSchemaVersion)
	}
	if len(lf.Learnings) > MaxLearningsEntries {
		return nil, fmt.Errorf("learnings entry count %d exceeds cap %d", len(lf.Learnings), MaxLearningsEntries)
	}
	normalized := make([]LearningEntry, 0, len(lf.Learnings))
	for _, e := range lf.Learnings {
		e.ID = strings.TrimSpace(e.ID)
		e.Scope = boundLearningText(e.Scope, MaxLearningScopeBytes)
		e.Category = strings.ToLower(strings.TrimSpace(e.Category))
		e.Rule = boundLearningText(e.Rule, MaxLearningRuleBytes)
		e.Action = strings.ToLower(strings.TrimSpace(e.Action))
		if e.Action == "" {
			e.Action = "suppress"
		}
		e.SourceEvent = strings.TrimSpace(e.SourceEvent)
		e.AuthorRole = strings.ToUpper(strings.TrimSpace(e.AuthorRole))
		if e.Rule == "" {
			continue
		}
		if e.ID == "" {
			e.ID = LearningID(e.Scope, e.Category, e.Rule)
		}
		normalized = append(normalized, e)
	}
	lf.Learnings = normalized
	return lf, nil
}

func parseLearningsYAML(content string) (*LearningsFile, error) {
	lf := &LearningsFile{
		Version:   LearningsSchemaVersion,
		Learnings: []LearningEntry{},
	}
	scanner := bufio.NewScanner(strings.NewReader(content))
	scanner.Buffer(make([]byte, 0, 4096), MaxLearningsFileBytes)

	var section string
	var current *LearningEntry

	flush := func() {
		if current != nil {
			lf.Learnings = append(lf.Learnings, *current)
			current = nil
		}
	}

	for scanner.Scan() {
		raw := scanner.Text()
		trimmed := strings.TrimSpace(raw)
		if trimmed == "" || strings.HasPrefix(trimmed, "#") {
			continue
		}
		indent := len(raw) - len(strings.TrimLeft(raw, " "))

		if indent == 0 && !strings.HasPrefix(trimmed, "-") {
			flush()
			k, v, ok := splitYAMLKV(trimmed)
			if !ok {
				return nil, fmt.Errorf("invalid learnings YAML line: %q", trimmed)
			}
			switch k {
			case "version":
				if v != "" {
					n, err := strconv.Atoi(unquoteYAML(v))
					if err != nil {
						return nil, fmt.Errorf("invalid learnings version %q: %w", v, err)
					}
					lf.Version = n
				}
				section = "version"
			case "learnings":
				section = "learnings"
				if v == "[]" {
					section = ""
				}
			default:
				section = k
			}
			continue
		}

		if section != "learnings" {
			continue
		}

		if strings.HasPrefix(trimmed, "- ") || trimmed == "-" {
			flush()
			current = &LearningEntry{Action: "suppress"}
			rest := strings.TrimSpace(strings.TrimPrefix(trimmed, "-"))
			if rest != "" {
				k, v, ok := splitYAMLKV(rest)
				if !ok {
					return nil, fmt.Errorf("invalid learnings list entry: %q", trimmed)
				}
				assignLearningField(current, k, v)
			}
			continue
		}

		if current != nil {
			k, v, ok := splitYAMLKV(trimmed)
			if !ok {
				return nil, fmt.Errorf("invalid learnings field line: %q", trimmed)
			}
			assignLearningField(current, k, v)
		}
	}
	flush()

	if err := scanner.Err(); err != nil {
		return nil, err
	}
	return lf, nil
}

func splitYAMLKV(line string) (string, string, bool) {
	idx := strings.IndexByte(line, ':')
	if idx <= 0 {
		return "", "", false
	}
	return strings.TrimSpace(line[:idx]), strings.TrimSpace(line[idx+1:]), true
}

func unquoteYAML(s string) string {
	s = strings.TrimSpace(s)
	if len(s) >= 2 {
		if strings.HasPrefix(s, `"`) && strings.HasSuffix(s, `"`) {
			if u, err := strconv.Unquote(s); err == nil {
				return u
			}
			return s[1 : len(s)-1]
		}
		if strings.HasPrefix(s, `'`) && strings.HasSuffix(s, `'`) {
			return strings.ReplaceAll(s[1:len(s)-1], "''", "'")
		}
	}
	return s
}

func assignLearningField(e *LearningEntry, key, rawVal string) {
	val := unquoteYAML(rawVal)
	switch key {
	case "id":
		e.ID = val
	case "scope":
		e.Scope = val
	case "category":
		e.Category = val
	case "rule":
		e.Rule = val
	case "action":
		e.Action = val
	case "source_pr":
		if n, err := strconv.Atoi(val); err == nil && n > 0 {
			e.SourcePR = n
		}
	case "source_event":
		e.SourceEvent = val
	case "author_role":
		e.AuthorRole = val
	}
}

// LearningID computes a deterministic short identifier for a learning entry.
func LearningID(scope, category, rule string) string {
	h := sha256.Sum256([]byte(strings.ToLower(strings.TrimSpace(scope)) + "\x00" +
		strings.ToLower(strings.TrimSpace(category)) + "\x00" +
		strings.ToLower(strings.TrimSpace(rule))))
	return "lrn-" + hex.EncodeToString(h[:6])
}

// MarshalLearningsYAML serializes a LearningsFile into deterministic,
// versioned line-oriented YAML suitable for `.devcouncil/review_learnings.yaml`.
func MarshalLearningsYAML(lf *LearningsFile) ([]byte, error) {
	if lf == nil {
		return nil, errors.New("nil learnings file")
	}
	version := lf.Version
	if version == 0 {
		version = LearningsSchemaVersion
	}
	entries := append([]LearningEntry(nil), lf.Learnings...)
	if len(entries) > MaxLearningsEntries {
		return nil, fmt.Errorf("learnings entry count %d exceeds cap %d", len(entries), MaxLearningsEntries)
	}
	sort.Slice(entries, func(i, j int) bool {
		if entries[i].ID != entries[j].ID {
			return entries[i].ID < entries[j].ID
		}
		if entries[i].Scope != entries[j].Scope {
			return entries[i].Scope < entries[j].Scope
		}
		return entries[i].Rule < entries[j].Rule
	})

	var b strings.Builder
	fmt.Fprintf(&b, "version: %d\n", version)
	if len(entries) == 0 {
		b.WriteString("learnings: []\n")
		return []byte(b.String()), nil
	}
	b.WriteString("learnings:\n")
	for _, e := range entries {
		id := strings.TrimSpace(e.ID)
		if id == "" {
			id = LearningID(e.Scope, e.Category, e.Rule)
		}
		action := strings.ToLower(strings.TrimSpace(e.Action))
		if action == "" {
			action = "suppress"
		}
		fmt.Fprintf(&b, "  - id: %s\n", strconv.Quote(id))
		if s := strings.TrimSpace(e.Scope); s != "" {
			fmt.Fprintf(&b, "    scope: %s\n", strconv.Quote(boundLearningText(s, MaxLearningScopeBytes)))
		}
		if c := strings.ToLower(strings.TrimSpace(e.Category)); c != "" {
			fmt.Fprintf(&b, "    category: %s\n", strconv.Quote(c))
		}
		fmt.Fprintf(&b, "    rule: %s\n", strconv.Quote(boundLearningText(e.Rule, MaxLearningRuleBytes)))
		fmt.Fprintf(&b, "    action: %s\n", strconv.Quote(action))
		if e.SourcePR > 0 {
			fmt.Fprintf(&b, "    source_pr: %d\n", e.SourcePR)
		}
		if ev := strings.TrimSpace(e.SourceEvent); ev != "" {
			fmt.Fprintf(&b, "    source_event: %s\n", strconv.Quote(ev))
		}
		if role := strings.ToUpper(strings.TrimSpace(e.AuthorRole)); role != "" {
			fmt.Fprintf(&b, "    author_role: %s\n", strconv.Quote(role))
		}
	}
	out := []byte(b.String())
	if len(out) > MaxLearningsFileBytes {
		return nil, fmt.Errorf("marshaled learnings YAML (%d bytes) exceeds %d-byte cap", len(out), MaxLearningsFileBytes)
	}
	return out, nil
}

// MatchLearningScope reports whether a learning scope pattern matches filePath.
// Empty scope or "*" / "**" matches every file. Supports prefix globs like
// "backend/auth/**" and standard path.Match patterns.
func MatchLearningScope(scope, filePath string) bool {
	scope = strings.TrimSpace(scope)
	if scope == "" || scope == "*" || scope == "**" {
		return true
	}
	filePath = strings.TrimLeft(strings.ReplaceAll(strings.TrimSpace(filePath), "\\", "/"), "/")
	if filePath == "" {
		return false
	}
	if strings.HasSuffix(scope, "/**") {
		prefix := strings.TrimSuffix(scope, "/**")
		return filePath == prefix || strings.HasPrefix(filePath, prefix+"/")
	}
	if matched, err := path.Match(scope, filePath); err == nil && matched {
		return true
	}
	return scope == filePath
}

func boundLearningText(s string, maxBytes int) string {
	// Collapse newlines and control chars into single spaces so line-oriented YAML stays clean.
	var b strings.Builder
	b.Grow(len(s))
	lastSpace := false
	for _, r := range strings.TrimSpace(s) {
		if r == '\n' || r == '\r' || r == '\t' || r < 0x20 || r == 0x7f {
			if !lastSpace {
				b.WriteByte(' ')
				lastSpace = true
			}
			continue
		}
		b.WriteRune(r)
		lastSpace = r == ' '
	}
	clean := strings.TrimSpace(b.String())
	if len(clean) <= maxBytes {
		return clean
	}
	cut := maxBytes
	for cut > 0 && !utf8.RuneStart(clean[cut]) {
		cut--
	}
	return clean[:cut]
}
