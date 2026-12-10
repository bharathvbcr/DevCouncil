package flagreg

import (
	"bufio"
	"fmt"
	"io"
	"os"
	"sort"
	"strings"
)

// DefaultConfigFile is the default config file name inside a state directory.
const DefaultConfigFile = "config.yaml"

// LoadConfigFile applies path as the config layer, reporting whether a file was
// there at all.
//
// The file is read at repository scope, so it may tighten a Safety flag and may
// not loosen one. A host that reads an operator's own file outside the
// repository parses it with ParseConfigLayer and passes it to LoadLayer
// labelled ScopeOperator.
func LoadConfigFile(r *Registry, path string) (bool, error) {
	if strings.TrimSpace(path) == "" {
		return false, nil
	}
	// OpenRegular refuses a FIFO, a live symlink, and every other non-regular
	// file before the read. A missing path is still "no file". A dangling
	// symlink's error does not unwrap to a missing path.
	f, err := OpenRegular(path)
	if err != nil {
		if os.IsNotExist(err) {
			return false, nil
		}
		return false, fmt.Errorf("flags: reading %s: %w", path, err)
	}
	defer func() { _ = f.Close() }()

	layer, err := ParseConfigLayer(f)
	if err != nil {
		return true, fmt.Errorf("%s: %w", path, err)
	}
	layer.Scope = ScopeRepository
	if err := r.LoadLayer(layer); err != nil {
		return true, fmt.Errorf("%s: %w", path, err)
	}
	return true, nil
}

// Scope is whose authority a config layer carries.
type Scope string

const (
	// ScopeRepository is a file inside the repository being worked on. It may
	// tighten a Safety flag and may not loosen one. A layer that names no scope
	// is held to this rule.
	ScopeRepository Scope = "repository"
	// ScopeOperator is a value the operator supplied from outside the
	// repository: a user-level config file, or settings handed over in code. It
	// may set a Safety flag to any legal value, as the environment may.
	ScopeOperator Scope = "operator"
)

type indentEntry struct {
	indent int
	key    string
	// line is where this key was written, so a key that turns out to hold
	// nothing can be reported at the line an operator has to go and fix.
	line int
	// hadContent records whether anything was nested under this key: a deeper
	// key, a value, or a list item. A key with nothing under it was never a
	// section — it is a setting whose value is missing, and closeSection is
	// where that is finally decided.
	hadContent bool
}

// fullKeyOf joins the open sections with a leaf to make the dotted key the
// registry is addressed by.
func fullKeyOf(stack []indentEntry, leaf string) string {
	if len(stack) == 0 {
		return leaf
	}
	keys := make([]string, 0, len(stack)+1)
	for _, e := range stack {
		keys = append(keys, e.key)
	}
	return strings.Join(append(keys, leaf), ".")
}

// reserve claims a key for one line and refuses a second claim on it.
//
// It is called at the point a key is claimed rather than at the point its
// value is stored so repeated keys cannot bypass duplicate detection via
// multi-line quoted scalars.
func reserve(seen map[string]int, key string, line int) error {
	if first, dup := seen[key]; dup {
		return fmt.Errorf("line %d: %q is already set on line %d", line, key, first)
	}
	seen[key] = line
	return nil
}

// closeSection pops the innermost open key and records it as a valueless
// setting when nothing was ever nested under it.
func closeSection(stack []indentEntry, values map[string]string, seen map[string]int) ([]indentEntry, error) {
	top := stack[len(stack)-1]
	stack = stack[:len(stack)-1]
	if top.hadContent {
		return stack, nil
	}
	key := fullKeyOf(stack, top.key)
	if err := reserve(seen, key, top.line); err != nil {
		return nil, err
	}
	values[key] = ""
	return stack, nil
}

// ConfigLayer is a parsed config file together with where each key was
// written. Values is what ParseConfig returns; Lines and Lists let the
// registry refuse a key at the line an operator has to go and fix, and refuse
// a block list written under a scalar setting, which the flat map cannot
// represent.
type ConfigLayer struct {
	Values map[string]string
	// Lines maps each key to the line that claimed it.
	Lines map[string]int
	// Lists maps each key that has a block list under it to the line of its
	// first item.
	Lists map[string]int
	// Scope is whose authority the layer carries. ParseConfigLayer leaves it
	// empty, because a parser cannot know where the file came from, and
	// LoadLayer treats empty as ScopeRepository: an unlabelled layer gets the
	// stricter rule, never the looser one.
	Scope Scope
}

// ParseConfig reads YAML configuration files in either flat dotted form
// (service.endpoint.host: ...) or hierarchical nested form
// (service:\n  endpoint:\n    host: ...), supporting lists, flow collections,
// multiline quoted values, numbers, booleans, nulls, and comments.
func ParseConfig(src io.Reader) (map[string]string, error) {
	layer, err := ParseConfigLayer(src)
	if err != nil {
		return nil, err
	}
	return layer.Values, nil
}

// ParseConfigLayer is ParseConfig that also reports key positions and lists.
func ParseConfigLayer(src io.Reader) (ConfigLayer, error) {
	values := map[string]string{}
	seen := map[string]int{}
	lists := map[string]int{}

	scanner := bufio.NewScanner(src)
	scanner.Buffer(make([]byte, 0, 4096), 1<<20)

	var (
		stack              []indentEntry
		inMultiline        bool
		multilineKey       string
		multilineQuote     byte
		multilineStartLine int
		multilineIndent    int
		multilineBuf       strings.Builder
	)

	for line := 1; scanner.Scan(); line++ {
		raw := scanner.Text()
		if line == 1 {
			raw = strings.TrimPrefix(raw, "\ufeff")
		}

		// ScanLines already dropped a CR that ends a CRLF line, so one left
		// inside the line is a bare CR: a CR-only file would otherwise be read
		// as one giant line, its settings swallowed by the first comment.
		if strings.IndexByte(raw, '\r') >= 0 {
			return ConfigLayer{}, fmt.Errorf("line %d: a carriage return that is not part of a CRLF line ending; CR-only files are not supported, convert them to LF", line)
		}

		if inMultiline {
			// A continuation of a quoted scalar is indented deeper than the key
			// that owns it, so a line at or left of the key that reads `key:`
			// before any quote is the next setting, and the quote that was
			// meant to end the value is missing.
			if before, _, _ := strings.Cut(raw, string(multilineQuote)); leadingIndent(raw) <= multilineIndent && strings.Contains(before, ":") {
				return ConfigLayer{}, fmt.Errorf("line %d: the %q quote opened on line %d is never closed; this line is a new setting", line, string(multilineQuote), multilineStartLine)
			}
			idx := strings.IndexByte(raw, multilineQuote)
			if idx >= 0 {
				if tail := strings.TrimSpace(raw[idx+1:]); tail != "" && !strings.HasPrefix(tail, "#") {
					return ConfigLayer{}, fmt.Errorf("line %d: unexpected %q after the closing quote", line, tail)
				}
				multilineBuf.WriteString(" ")
				multilineBuf.WriteString(strings.TrimSpace(raw[:idx]))
				inMultiline = false
				values[multilineKey] = multilineBuf.String()
				multilineBuf.Reset()
				continue
			}
			multilineBuf.WriteString(" ")
			multilineBuf.WriteString(strings.TrimSpace(raw))
			continue
		}

		// Calculate indentation
		indent := 0
		trimmedLeft := strings.TrimLeftFunc(raw, func(r rune) bool {
			if r == ' ' {
				indent++
				return true
			}
			if r == '\t' {
				indent += 2
				return true
			}
			return false
		})

		trimmed := strings.TrimRight(trimmedLeft, " \t\r\n")
		if trimmed == "" || strings.HasPrefix(trimmed, "#") {
			continue
		}
		if trimmed == "---" || trimmed == "..." {
			continue
		}

		// A block list item is content belonging to the key above it, and it is
		// marked before the stack is unwound because YAML lets it sit at the
		// same indentation as that key.
		if strings.HasPrefix(trimmed, "- ") || trimmed == "-" {
			if len(stack) > 0 {
				top := stack[len(stack)-1]
				stack[len(stack)-1].hadContent = true
				if _, dup := lists[fullKeyOf(stack[:len(stack)-1], top.key)]; !dup {
					lists[fullKeyOf(stack[:len(stack)-1], top.key)] = line
				}
			}
			continue
		}

		// Adjust stack based on indentation
		for len(stack) > 0 && indent <= stack[len(stack)-1].indent {
			var err error
			if stack, err = closeSection(stack, values, seen); err != nil {
				return ConfigLayer{}, err
			}
		}
		if len(stack) > 0 {
			stack[len(stack)-1].hadContent = true
		}

		keyPart, rest, ok := strings.Cut(trimmed, ":")
		if !ok {
			return ConfigLayer{}, fmt.Errorf("line %d: no \":\" found; every line is a setting written as key: value", line)
		}
		keyPart = strings.TrimSpace(keyPart)
		if keyPart == "" {
			return ConfigLayer{}, fmt.Errorf("line %d: the key is empty", line)
		}
		if len(keyPart) >= 2 && ((strings.HasPrefix(keyPart, `"`) && strings.HasSuffix(keyPart, `"`)) ||
			(strings.HasPrefix(keyPart, `'`) && strings.HasSuffix(keyPart, `'`))) {
			keyPart = keyPart[1 : len(keyPart)-1]
		}

		rest = strings.TrimSpace(rest)

		// Nothing after the colon: push onto the stack and let closeSection
		// decide whether anything was nested under it.
		if rest == "" || strings.HasPrefix(rest, "#") {
			stack = append(stack, indentEntry{indent: indent, key: keyPart, line: line})
			continue
		}

		fullKey := fullKeyOf(stack, keyPart)

		val, isMulti, quoteByte, err := parseYAMLValue(rest)
		if err != nil {
			return ConfigLayer{}, fmt.Errorf("line %d: %w", line, err)
		}

		if err := reserve(seen, fullKey, line); err != nil {
			return ConfigLayer{}, err
		}

		if isMulti {
			inMultiline = true
			multilineKey = fullKey
			multilineQuote = quoteByte
			multilineStartLine = line
			multilineIndent = indent
			multilineBuf.Reset()
			multilineBuf.WriteString(val)
			continue
		}

		values[fullKey] = val
	}

	if inMultiline {
		return ConfigLayer{}, fmt.Errorf("line %d: the %q quote is never closed", multilineStartLine, string(multilineQuote))
	}

	if err := scanner.Err(); err != nil {
		return ConfigLayer{}, err
	}

	for len(stack) > 0 {
		var err error
		if stack, err = closeSection(stack, values, seen); err != nil {
			return ConfigLayer{}, err
		}
	}
	return ConfigLayer{Values: values, Lines: seen, Lists: lists}, nil
}

func parseYAMLValue(rest string) (val string, isMultiline bool, quoteByte byte, err error) {
	rest = strings.TrimSpace(rest)
	if rest == "" {
		return "", false, 0, nil
	}

	if rest[0] == '\'' || rest[0] == '"' {
		quote := rest[0]
		end := strings.IndexByte(rest[1:], quote)
		if end < 0 {
			return rest[1:], true, quote, nil
		}
		body := rest[1 : 1+end]
		tail := strings.TrimSpace(rest[2+end:])
		if tail != "" && !strings.HasPrefix(tail, "#") {
			return "", false, 0, fmt.Errorf("unexpected %q after the closing quote", tail)
		}
		return body, false, 0, nil
	}

	if rest == "[]" || rest == "{}" || rest == "null" || rest == "~" || rest == "None" {
		return "", false, 0, nil
	}

	if i := indexInlineComment(rest); i >= 0 {
		rest = rest[:i]
	}
	return strings.TrimRight(rest, " \t"), false, 0, nil
}

func indexInlineComment(s string) int {
	for i := 1; i < len(s); i++ {
		if s[i] == '#' && (s[i-1] == ' ' || s[i-1] == '\t') {
			return i
		}
	}
	return -1
}

// ConfiguredKeys lists the keys currently supplied by the config layer, sorted.
func (r *Registry) ConfiguredKeys() []string {
	r.mu.RLock()
	defer r.mu.RUnlock()
	out := make([]string, 0, len(r.config))
	for k := range r.config {
		out = append(out, k)
	}
	sort.Strings(out)
	return out
}

// leadingIndent measures indentation the way the parser does: a space is one
// column and a tab two.
func leadingIndent(raw string) int {
	indent := 0
	for _, r := range raw {
		switch r {
		case ' ':
			indent++
		case '\t':
			indent += 2
		default:
			return indent
		}
	}
	return indent
}
