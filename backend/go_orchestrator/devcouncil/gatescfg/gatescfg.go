// Package gatescfg loads and updates DevCouncil verification-gate settings.
//
// `gates.mode` in `.devcouncil/config.yaml` is not a harness flag, so
// flags.LoadConfig skips it. Assist docs say verification is opt-in and
// defaults to off; this package is the owner that actually reads the key.
package gatescfg

import (
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"sync"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/flags"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/safefile"
)

const (
	ModeOff      = "off"
	ModeAdvisory = "advisory"
	ModeEnforce  = "enforce"

	OriginDefault = "default"
	OriginConfig  = "config"
	OriginInvalid = "invalid"
)

// Snapshot is what `devcouncil gate status` reports.
type Snapshot struct {
	VerificationMode   string `json:"verification_mode"`
	VerificationOrigin string `json:"verification_origin"`
	ConfigPath         string `json:"config_path"`
	ConfigPresent      bool   `json:"config_present"`
	// Error says why the origin is invalid; empty otherwise.
	Error string `json:"error,omitempty"`
}

// Normalize maps config spellings onto off|advisory|enforce.
// Empty, false, 0, none, and off are off. An unknown spelling is a bad config,
// and a bad config fails closed: it resolves to enforce with origin invalid, so
// a typo such as `enforced` cannot switch the gate off.
func Normalize(raw string) (mode, origin string) {
	s := strings.TrimSpace(strings.ToLower(raw))
	switch s {
	case "":
		return ModeOff, OriginDefault
	case "off", "false", "0", "no", "none":
		return ModeOff, OriginConfig
	case "advisory", "warn":
		return ModeAdvisory, OriginConfig
	case "enforce", "true", "1", "yes":
		return ModeEnforce, OriginConfig
	default:
		return ModeEnforce, OriginInvalid
	}
}

// ParseMode accepts only the three canonical names (plus documented aliases).
func ParseMode(raw string) (string, error) {
	s := strings.TrimSpace(strings.ToLower(raw))
	switch s {
	case ModeOff, "false", "0", "no", "none":
		return ModeOff, nil
	case ModeAdvisory, "warn":
		return ModeAdvisory, nil
	case ModeEnforce, "true", "1", "yes":
		return ModeEnforce, nil
	default:
		return "", fmt.Errorf("unknown gate mode %q (want off, advisory, or enforce)", raw)
	}
}

// failClosed marks snap as a bad config: enforce, with the reason.
func failClosed(snap Snapshot, reason string) Snapshot {
	snap.VerificationMode = ModeEnforce
	snap.VerificationOrigin = OriginInvalid
	snap.Error = reason
	return snap
}

// retiredEnforcementKeys are legacy execution.* and verification.* keys that
// used to be shipped in .devcouncil/config.yaml but are not read or enforced
// by the Go host. Setting any of them to an active value fails closed with an
// actionable migration message instead of silently passing.
//
// Inactive values (false, off, 0, 0.0, no, none, empty) are tolerated so shared
// configs that explicitly disable them do not break during migration.
var retiredEnforcementKeys = map[string]string{
	"execution.command_timeout":                           "not read by the Go host; remove this key",
	"execution.default_executor":                          "not read by the Go host; remove this key",
	"execution.enforce_file_scope_pre_verify":             "not read by the Go host; use gates.mode: enforce and policy.file.mode instead",
	"verification.diff_coverage.enforce":                  "not wired in the Go host (diff_not_exercised is non-blocking in verify/rigor.go); remove this key",
	"verification.diff_coverage.measure":                  "not read by the Go host; diff coverage runs automatically when dcverify is present",
	"verification.diff_coverage.min_ratio":                "not wired in the Go host; remove this key",
	"verification.rigor.acceptance_samples_on_hard":       "not read by the Go host; remove this key",
	"verification.rigor.coarse_acceptance_proof":          "not read by the Go host; remove this key",
	"verification.rigor.effort_heuristics":                "not read by the Go host; rigor checks run automatically via dcverify",
	"verification.rigor.enabled":                          "not read by the Go host; rigor checks run automatically whenever dcverify is present",
	"verification.rigor.enforce_coverage_on_hard":         "not wired in the Go host; remove this key",
	"verification.rigor.extra_repair_attempts_on_hard":    "not read by the Go host; remove this key",
	"verification.rigor.min_added_lines_per_planned_file": "not read by the Go host; remove this key",
	"verification.rigor.reviewer_required_on_hard":        "not read by the Go host; remove this key",
	"verification.rigor.stub_detection":                   "not read by the Go host; stub detection runs automatically via dcverify",
}

// isActiveEnforcementValue reports whether raw requests active enforcement or a
// non-disabled setting for a retired key.
func isActiveEnforcementValue(raw string) bool {
	s := strings.TrimSpace(strings.ToLower(raw))
	switch s {
	case "", "off", "false", "0", "no", "none":
		return false
	}
	if f, err := strconv.ParseFloat(s, 64); err == nil && f == 0 {
		return false
	}
	return true
}

// Load reads `.devcouncil/config.yaml` under root, uncached. A path that
// lstat says does not exist is off, origin default, and is the only way to
// reach the default. A live symlink, a named pipe, a directory, a socket, or
// any other non-regular file is refused before it is opened. A symlink whose
// target is gone is opened and that open error is kept: it does not unwrap
// to a missing path. A file that cannot be parsed, or that holds a scalar
// `gates`, a block list under `gates` or `gates.mode`, an unknown `gates.*`
// key, a nested `gates.mode.*` mapping, an explicitly present empty/null
// `gates.mode`, an unknown mode, or an active retired enforcement key under
// `execution.*` or `verification.*`, is enforce with origin invalid and the
// reason in Error.
func Load(root string) Snapshot {
	path := filepath.Join(root, ".devcouncil", "config.yaml")
	snap := Snapshot{
		VerificationMode:   ModeOff,
		VerificationOrigin: OriginDefault,
		ConfigPath:         path,
	}
	f, err := flags.OpenRegular(path)
	if err != nil {
		if os.IsNotExist(err) {
			return snap
		}
		snap.ConfigPresent = true
		return failClosed(snap, err.Error())
	}
	snap.ConfigPresent = true
	defer func() { _ = f.Close() }()
	layer, err := flags.ParseConfigLayer(f)
	if err != nil {
		return failClosed(snap, fmt.Sprintf("%s: %v", path, err))
	}
	if _, scalar := layer.Values["gates"]; scalar {
		// `gates: [` and `gates: off` are scalars, not a mapping with mode.
		if line := layer.Lines["gates"]; line > 0 {
			return failClosed(snap, fmt.Sprintf("%s:%d: gates must be a mapping with a mode key, not a scalar or empty section", path, line))
		}
		return failClosed(snap, path+": gates must be a mapping with a mode key, not a scalar")
	}
	if line, listed := layer.Lists["gates"]; listed {
		return failClosed(snap, fmt.Sprintf("%s:%d: gates must be a mapping with a mode key, not a block list", path, line))
	}
	if line, listed := layer.Lists["gates.mode"]; listed {
		// ParseConfig's flat map cannot represent a list, so a missing
		// gates.mode used to fall through to the empty-string default.
		return failClosed(snap, fmt.Sprintf("%s:%d: gates.mode must be a mode, not a block list", path, line))
	}

	// Reject any unknown gates.* key or nested gates.mode.* mapping.
	var badGateKeys []string
	for k := range layer.Values {
		if strings.HasPrefix(k, "gates.") && k != "gates.mode" {
			badGateKeys = append(badGateKeys, k)
		}
	}
	for k := range layer.Lists {
		if strings.HasPrefix(k, "gates.") && k != "gates.mode" {
			badGateKeys = append(badGateKeys, k)
		}
	}
	if len(badGateKeys) > 0 {
		sort.Strings(badGateKeys)
		k := badGateKeys[0]
		line := layer.Lines[k]
		if line == 0 {
			line = layer.Lists[k]
		}
		if strings.HasPrefix(k, "gates.mode.") {
			return failClosed(snap, fmt.Sprintf("%s:%d: gates.mode must be a mode, not a nested mapping (%s)", path, line, k))
		}
		return failClosed(snap, fmt.Sprintf("%s:%d: unknown gates key %q (only gates.mode is supported)", path, line, k))
	}

	if raw, present := layer.Values["gates.mode"]; present {
		if strings.TrimSpace(raw) == "" {
			line := layer.Lines["gates.mode"]
			return failClosed(snap, fmt.Sprintf("%s:%d: gates.mode is empty or null (want off, advisory, or enforce)", path, line))
		}
		snap.VerificationMode, snap.VerificationOrigin = Normalize(raw)
		if snap.VerificationOrigin == OriginInvalid {
			line := layer.Lines["gates.mode"]
			if line > 0 {
				snap.Error = fmt.Sprintf("%s:%d: unknown gate mode %q (want off, advisory, or enforce)", path, line, raw)
			} else {
				snap.Error = fmt.Sprintf("%s: unknown gate mode %q (want off, advisory, or enforce)", path, raw)
			}
			return snap
		}
	}

	// Refuse retired unwired enforcement keys under execution.* and
	// verification.* when set to active values so operators do not believe
	// an unsupported knob is enforcing.
	var activeRetired []string
	for k, v := range layer.Values {
		if _, retired := retiredEnforcementKeys[k]; retired && isActiveEnforcementValue(v) {
			activeRetired = append(activeRetired, k)
		}
	}
	for k := range layer.Lists {
		if _, retired := retiredEnforcementKeys[k]; retired {
			activeRetired = append(activeRetired, k)
		}
	}
	if len(activeRetired) > 0 {
		sort.Strings(activeRetired)
		k := activeRetired[0]
		line := layer.Lines[k]
		if line == 0 {
			line = layer.Lists[k]
		}
		return failClosed(snap, fmt.Sprintf("%s:%d: unsupported enforcement key %q — %s", path, line, k, retiredEnforcementKeys[k]))
	}

	// Neither `execution.hook_gate.mode` nor `integrations.<host>.write_gate`
	// is read. Both named pre-tool-use containment that only DevCouncil's
	// retired lifecycle hooks ever installed, and `contain` was a mode that
	// contained nothing — a status line reading `hook_gate: contain` or
	// `write_gate: true` reported enforcement that did not exist, which is
	// worse than reporting none. Copies left in an existing config.yaml are
	// inert and need no migration.
	return snap
}

// FileKey identifies one reading of the config file: a different file (inode),
// a rewrite (mtime, size) or a chmod (mode) all change it. It is taken with
// Lstat, so a config.yaml that is a symlink is its own state, and for a symlink
// it also carries the target's stat (or that the target is gone), so editing
// the target, repointing the link and dangling it are each a change. State
// separates "absent", "present" and "stat failed"; the three never share a key.
type FileKey struct {
	state  keyState
	mtime  int64
	ino    uint64
	size   int64
	mode   os.FileMode
	tstate keyState
	tmtime int64
	tino   uint64
	tsize  int64
}

type keyState uint8

const (
	keyAbsent  keyState = iota // the path does not exist
	keyPresent                 // the path was stat'ed
	keyError                   // stat failed for a reason other than absence
)

// ConfigKey is the FileKey of root's .devcouncil/config.yaml. It is the one
// answer to "has the config changed since I last read it": Resolve keys its
// cache on it, and a host that builds something from the file (the MCP write
// gate) compares it to rebuild on the same condition rather than keeping a
// second cache with its own idea of "changed".
func ConfigKey(root string) FileKey {
	path := filepath.Join(root, ".devcouncil", "config.yaml")
	info, err := os.Lstat(path)
	if err != nil {
		return FileKey{state: errState(err)}
	}
	k := FileKey{state: keyPresent, mtime: info.ModTime().UnixNano(), ino: inode(info), size: info.Size(), mode: info.Mode()}
	if info.Mode()&os.ModeSymlink != 0 {
		if t, err := os.Stat(path); err != nil {
			k.tstate = errState(err)
		} else {
			k.tstate, k.tmtime, k.tino, k.tsize = keyPresent, t.ModTime().UnixNano(), inode(t), t.Size()
		}
	}
	return k
}

func errState(err error) keyState {
	if os.IsNotExist(err) {
		return keyAbsent
	}
	return keyError
}

var (
	resolveMu    sync.Mutex
	resolveCache = map[string]resolved{}
)

type resolved struct {
	key  FileKey
	snap Snapshot
}

// Resolve is Load, read per call: it stats the file and re-reads it only when
// the file changed, so `gate set --mode enforce` reaches a host that is already
// running without a restart, and a long-lived host does not parse the file on
// every tool call. It fails closed exactly as Load does.
func Resolve(root string) Snapshot {
	path := filepath.Join(root, ".devcouncil", "config.yaml")
	key := ConfigKey(root)
	if key.state == keyError || key.tstate == keyError {
		// A stat that failed says nothing stable about the file: read it.
		return Load(root)
	}
	resolveMu.Lock()
	if hit, ok := resolveCache[path]; ok && hit.key == key {
		resolveMu.Unlock()
		return hit.snap
	}
	resolveMu.Unlock()
	snap := Load(root)
	resolveMu.Lock()
	if len(resolveCache) > 64 {
		resolveCache = map[string]resolved{}
	}
	resolveCache[path] = resolved{key: key, snap: snap}
	resolveMu.Unlock()
	return snap
}

// SetVerificationMode writes gates.mode surgically. It does not rewrite the
// rest of the file.
func SetVerificationMode(path, mode string) error {
	canonical, err := ParseMode(mode)
	if err != nil {
		return err
	}
	// safefile.ReadFile: another SetVerificationMode may be renaming over the
	// file, which Windows refuses an open for until it is done.
	data, err := safefile.ReadFile(path)
	if err != nil {
		if !os.IsNotExist(err) {
			return err
		}
		if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
			return err
		}
		// gates.mode only. This used to add `execution.hook_gate.mode: off`, a
		// key Load above names as retired and nothing reads — so every new
		// config was born carrying a setting for a gate that does not exist.
		body := "gates:\n  mode: " + canonical + "\n"
		return safefile.WriteAtomic(path, []byte(body), 0o644)
	}
	updated, err := patchYAMLKey(string(data), "gates", "mode", canonical)
	if err != nil {
		return err
	}
	return safefile.WriteAtomic(path, []byte(updated), 0o644)
}

func patchYAMLKey(src, section, key, value string) (string, error) {
	return patchNestedYAML(src, []string{section}, key, value)
}

func patchNestedYAML(src string, sections []string, key, value string) (string, error) {
	src = strings.ReplaceAll(src, "\r\n", "\n")
	src = strings.ReplaceAll(src, "\r", "\n")
	lines := strings.Split(src, "\n")
	// Dotted single-line form: gates.mode: enforce
	dotted := strings.Join(append(append([]string{}, sections...), key), ".")
	for i, line := range lines {
		trim := strings.TrimSpace(line)
		if strings.HasPrefix(trim, dotted+":") && !strings.HasPrefix(trim, "#") {
			indent := line[:len(line)-len(strings.TrimLeft(line, " \t"))]
			lines[i] = indent + dotted + ": " + value
			return strings.Join(lines, "\n"), nil
		}
	}

	depth := 0
	sectionIndent := -1
	for i, line := range lines {
		if strings.TrimSpace(line) == "" || strings.HasPrefix(strings.TrimSpace(line), "#") {
			continue
		}
		indent := leadingSpaces(line)
		trim := strings.TrimSpace(line)
		if depth < len(sections) {
			want := sections[depth] + ":"
			if trim == want || strings.HasPrefix(trim, want+" ") {
				if depth == 0 || indent > sectionIndent {
					depth++
					sectionIndent = indent
					continue
				}
			}
			if depth > 0 && indent <= sectionIndent && trim != want {
				// Left the current section without finding the key — insert before this line.
				insert := strings.Repeat(" ", sectionIndent+2) + key + ": " + value
				out := make([]string, 0, len(lines)+1)
				out = append(out, lines[:i]...)
				out = append(out, insert)
				out = append(out, lines[i:]...)
				return strings.Join(out, "\n"), nil
			}
			continue
		}
		// Inside the target section.
		wantKey := key + ":"
		if indent == sectionIndent+2 && (trim == wantKey || strings.HasPrefix(trim, wantKey+" ") || strings.HasPrefix(trim, wantKey+"\t")) {
			prefix := line[:len(line)-len(strings.TrimLeft(line, " \t"))]
			lines[i] = prefix + key + ": " + value
			return strings.Join(lines, "\n"), nil
		}
		if indent <= sectionIndent {
			insert := strings.Repeat(" ", sectionIndent+2) + key + ": " + value
			out := make([]string, 0, len(lines)+1)
			out = append(out, lines[:i]...)
			out = append(out, insert)
			out = append(out, lines[i:]...)
			return strings.Join(out, "\n"), nil
		}
	}
	if depth == len(sections) {
		insert := strings.Repeat(" ", sectionIndent+2) + key + ": " + value
		if len(lines) > 0 && lines[len(lines)-1] == "" {
			lines = append(lines[:len(lines)-1], insert, "")
			return strings.Join(lines, "\n"), nil
		}
		return strings.TrimRight(src, "\n") + "\n" + insert + "\n", nil
	}
	// Sections missing — append a nested stub.
	var b strings.Builder
	b.WriteString(strings.TrimRight(src, "\n"))
	b.WriteByte('\n')
	for i, sec := range sections {
		b.WriteString(strings.Repeat("  ", i))
		b.WriteString(sec)
		b.WriteString(":\n")
	}
	b.WriteString(strings.Repeat("  ", len(sections)))
	b.WriteString(key)
	b.WriteString(": ")
	b.WriteString(value)
	b.WriteByte('\n')
	return b.String(), nil
}

func leadingSpaces(s string) int {
	n := 0
	for _, r := range s {
		if r == ' ' {
			n++
			continue
		}
		if r == '\t' {
			n += 2
			continue
		}
		break
	}
	return n
}
