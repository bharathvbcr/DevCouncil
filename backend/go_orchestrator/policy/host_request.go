package policy

import (
	"io/fs"
	"os"
	pathpkg "path"
	"path/filepath"
	"slices"
	"strings"
	"time"
	"unicode/utf8"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/fnmatch"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/safefile"
)

// hostRequestTimeout bounds the check of one host command, however many paths
// it names. A host waits a little longer than this for its answer.
var hostRequestTimeout = 10 * time.Second

const hostRequestTooSlow = "Checking everything this command names took longer than allowed, so it is refused. " +
	"Name fewer paths, or a smaller folder."

// hostRequest is one host command being judged: its time limit, and what has
// been read for it, so that a folder many of its paths are in is read once.
type hostRequest struct {
	root     string
	deadline time.Time
	// links and followed are what is at a path, a link as itself or followed.
	links, followed map[string]statAnswer
	git, bare       map[string]bool
	lists           map[string]*hostList
}

type statAnswer struct {
	info fs.FileInfo
	err  error
}

func newHostRequest(root string) *hostRequest {
	return &hostRequest{
		root:     root,
		deadline: time.Now().Add(hostRequestTimeout),
		links:    map[string]statAnswer{},
		followed: map[string]statAnswer{},
		git:      map[string]bool{},
		bare:     map[string]bool{},
		lists:    map[string]*hostList{},
	}
}

// requestFor is the request path belongs to. One judged on its own is a request
// of its own.
func (g FileGate) requestFor(path HostPath) *hostRequest {
	if path.request != nil && path.request.root == g.Root {
		return path.request
	}
	return newHostRequest(g.Root)
}

func (r *hostRequest) expired() bool { return !time.Now().Before(r.deadline) }

// once is the answer kept for key, asked for the first time it is needed.
func once[V any](kept map[string]V, key string, ask func(string) V) V {
	answer, found := kept[key]
	if !found {
		answer = ask(key)
		kept[key] = answer
	}
	return answer
}

func (r *hostRequest) lstat(path string) (fs.FileInfo, error) {
	at := once(r.links, path, func(path string) statAnswer {
		info, err := os.Lstat(path)
		return statAnswer{info, err}
	})
	return at.info, at.err
}

func (r *hostRequest) stat(path string) (fs.FileInfo, error) {
	// What is no link is the same followed.
	if at, found := r.links[path]; found && (at.err != nil || !safefile.IsReparsePoint(at.info)) {
		return at.info, at.err
	}
	at := once(r.followed, path, func(path string) statAnswer {
		info, err := os.Stat(path)
		return statAnswer{info, err}
	})
	return at.info, at.err
}

// withoutDots is path without its ".." components, taken as the system takes
// them: "x/.." is the folder above the one x leads to, which its text does not
// tell when x is a link. asWritten is whether the text alone gives the same
// place. ok is false when what comes before the last ".." is not there.
func withoutDots(path string) (place string, asWritten, ok bool) {
	at := strings.LastIndex("/"+filepath.ToSlash(path)+"/", "/../")
	if at < 0 {
		return filepath.Clean(path), true, true
	}
	head, tail := path[:at+len("..")], path[at+len(".."):]
	place, err := safefile.ResolvePath(head)
	if err != nil {
		return "", false, false
	}
	written, err := safefile.ResolvePath(filepath.Clean(head))
	return filepath.Join(place, tail), err == nil && written == place, true
}

// linkTarget is where link leads, one step on. It is the only reading of a
// link's text; asWritten and ok are withoutDots's.
func linkTarget(link string) (target string, asWritten, ok bool) {
	target, err := os.Readlink(link)
	if err != nil {
		return "", false, false
	}
	if !filepath.IsAbs(target) {
		// Not joined: that would take the dots by their text.
		target = filepath.Dir(link) + string(filepath.Separator) + target
	}
	return withoutDots(target)
}

// hostList is a forbidden list made ready for the paths of one request: where
// its entries lead is read, and its patterns are taken apart, once.
type hostList struct {
	relative, absolute []hostEntry
	// spelled are the folders the entries spell out that are there: by the
	// checkout relative entries start from, and under "" for absolute ones.
	spelled map[string][]spelledFolder
}

type spelledFolder struct {
	name string
	info fs.FileInfo
}

// listFor makes list ready for paths that are in checkouts.
func (r *hostRequest) listFor(list, checkouts []string) *hostList {
	key := strings.Join(list, "\x00") + "\x00\x00" + strings.Join(checkouts, "\x00")
	return once(r.lists, key, func(string) *hostList {
		relative, absolute := splitHostList(list)
		ready := &hostList{relative: hostEntries(relative), spelled: map[string][]spelledFolder{}}
		// An entry that names a link also names where it leads.
		for _, checkout := range checkouts {
			ready.spelled[checkout] = r.spelledBy(checkout, relative)
			for _, entry := range relative {
				if led, ok := ledTo(checkout, entry); ok {
					absolute = append(absolute, led)
				}
			}
		}
		for _, entry := range absolute {
			if led, ok := ledTo("", entry); ok {
				absolute = append(absolute, led)
			}
		}
		absolute = unique(absolute)
		ready.absolute, ready.spelled[""] = hostEntries(absolute), r.spelledBy("", absolute)
		return ready
	})
}

// spelledBy are the folders entries spell out that are there.
func (r *hostRequest) spelledBy(base string, entries []string) []spelledFolder {
	var spelled []spelledFolder
	for _, entry := range entries {
		literal, _ := cutAtPattern(entry)
		if literal == "" || hasDotComponent(literal) ||
			slices.ContainsFunc(spelled, func(s spelledFolder) bool { return s.name == literal }) {
			continue
		}
		if info, err := r.stat(filepath.Join(base, filepath.FromSlash(literal))); err == nil {
			spelled = append(spelled, spelledFolder{literal, info})
		}
	}
	return spelled
}

// unique is list without repeats, in its order.
func unique(list []string) []string {
	seen := make(map[string]bool, len(list))
	return slices.DeleteFunc(slices.Clone(list), func(s string) bool {
		again := seen[s]
		seen[s] = true
		return again
	})
}

// hostEntry is one entry of a list and every pattern it is asked as.
type hostEntry struct {
	whole hostPattern
	// holds are its beginnings that name a folder it certainly names something
	// in, and mayHold the ones that match a folder it could.
	holds, mayHold []hostPattern
	// plain is the entry without accents, nil when it is ASCII.
	plain  *hostEntry
	marked bool
}

func hostEntries(entries []string) []hostEntry {
	ready := make([]hostEntry, len(entries))
	for i, entry := range entries {
		ready[i] = newHostEntry(entry)
		if !isASCII(entry) {
			plain := newHostEntry(withoutAccents(entry))
			ready[i].plain, ready[i].marked = &plain, hasMark(entry)
		}
	}
	return ready
}

func newHostEntry(entry string) hostEntry {
	ready := hostEntry{whole: newHostPattern(entry)}
	for at := range len(entry) {
		if entry[at] == '*' || entry[at] == '/' {
			ready.mayHold = append(ready.mayHold, newHostPattern(entry[:at+1]))
		}
		if entry[at] != '/' || at == 0 {
			continue
		}
		// Up to this slash it is the folder; the component before the slash is
		// spelled out, or everything after it is.
		last := entry[strings.LastIndexByte(entry[:at], '/')+1 : at]
		if !strings.ContainsAny(last, "*?[") || strings.Trim(entry[at+1:], "*/") == "" {
			ready.holds = append(ready.holds, newHostPattern(entry[:at]))
		}
	}
	return ready
}

// hostPattern is a pattern and the text every name it matches begins with, ends
// with and contains. Those only rule names out; the matcher decides.
type hostPattern struct {
	pattern                 string
	prefix, suffix, longest string
	undecided               bool
}

func newHostPattern(pattern string) hostPattern {
	ready := hostPattern{pattern: pattern, undecided: fnmatch.Oversized(pattern)}
	folded := foldedText(pattern)
	first := strings.IndexAny(folded, "*?[")
	if first < 0 {
		first = len(folded)
	}
	ready.prefix = folded[:first]
	if strings.Contains(folded, "[") {
		// What follows a bracket may be in it.
		return ready
	}
	ready.suffix = folded[strings.LastIndexAny(folded, "*?")+1:]
	for part := range strings.FieldsFuncSeq(folded, func(r rune) bool { return r == '*' || r == '?' }) {
		if len(part) > len(ready.longest) {
			ready.longest = part
		}
	}
	return ready
}

func (p hostPattern) matches(mt matching, name hostName) bool {
	if !p.undecided && !name.undecided && (!strings.HasPrefix(name.folded, p.prefix) ||
		!strings.HasSuffix(name.folded, p.suffix) || !strings.Contains(name.folded, p.longest)) {
		return false
	}
	return mt.anyFold([]string{p.pattern}, name.text)
}

// hostName is a name made ready to be asked about.
type hostName struct {
	text, folded string
	undecided    bool
	// plain is the name without accents, nil when it is ASCII.
	plain  *hostName
	marked bool
}

func newHostName(name string) hostName {
	ready := hostName{text: name, folded: foldedText(name), undecided: fnmatch.Oversized(name)}
	if !isASCII(name) {
		plain := newHostName(withoutAccents(name))
		ready.plain, ready.marked = &plain, hasMark(name)
	}
	return ready
}

// foldedText is s as the matcher compares it, a byte that is no letter included.
func foldedText(s string) string {
	s = fnmatch.Fold(s)
	if !utf8.ValidString(s) {
		s = string([]rune(s))
	}
	return s
}

// aliases are the names a path below above has when a folder it is in is
// spelled as an entry spells it: with other case, or by another way to it.
func aliases(spelled []spelledFolder, above []placedDir) []string {
	var names []string
	for _, folder := range spelled {
		for _, dir := range above {
			if os.SameFile(folder.info, dir.info) {
				names = append(names, pathpkg.Join(folder.name, dir.tail))
			}
		}
	}
	return names
}
