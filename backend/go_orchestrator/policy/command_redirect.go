package policy

import (
	"cmp"
	"errors"
	"fmt"
	"path"
	"strings"
)

// RedirectTargets returns every file this command line would write that the
// gate can find in its text: the targets of output redirections (>, >>, >|,
// &>, >& and their fd-prefixed forms), and the files the line's commands write
// through their arguments — sed -i, tee, cp and mv; see argumentWriteTargets.
// Input redirections (<) are reads, which this ladder does not gate, and a
// heredoc introducer (<<) is not a path at all; neither is returned.
//
// The name predates the argument half. Both halves answer one question — which
// files does this line change — and they share one dedupe, one stream-device
// exemption and one bound, because the caller judges the combined list as one
// set of writes.
//
// The second return value reports whether a target could not be resolved to a
// literal path — it carries an expansion ($HOME, ${VAR}, ~, a substitution)
// whose value only the shell knows, or it sits inside a construct this scanner
// could not read to its end. A target the gate cannot name is a write it
// cannot judge, so the caller must treat that as a refusal rather than skip
// the check.
//
// Matching strips trailing redirections so patterns like "dev map *" stay
// single-clause, which is exactly why the executed form has to be re-read
// here: the string that matched is not the string that runs.
//
// Command substitutions are descended into rather than skipped. Their contents
// are recursed through the policy ladder, and that ladder has no redirect rung
// of its own — the rung lives above it, in the caller of this function — so a
// substitution the scanner stepped over was a write nothing ever judged:
// `echo $(git diff > ~/.ssh/authorized_keys)` was allowed while the same
// redirect on its own was a hard denial. Backticks and <( … ) happened to be
// caught before, by the scanner not recognising them at all and stumbling onto
// the `>` inside; they are now found the same principled way as $( … ), so the
// three cannot diverge again.
func RedirectTargets(command string) ([]string, bool, error) {
	set, err := RedirectWrites(command)
	return set.Targets, set.Opaque, err
}

// RedirectSet is everything RedirectTargets knows about a command line's
// writes.
type RedirectSet struct {
	// Targets are the distinct files written, bounded by maxRedirectTargets.
	Targets []string
	// Opaque reports a write this scan could not name or enumerate.
	Opaque bool
	// OpaqueReason says why, when it is not a name only the shell can spell
	// (a line past the binding caps); empty for the common case.
	OpaqueReason string
	// Unjudgeable are the written words (redirection targets and file operands)
	// whose expansion can steer the path out of the repository or onto a
	// protected path: an unset $zz that a later ".." cancels, ANSI-C quoting, a
	// parameter operator. They are not in Targets, since judging their text is
	// the lexical resolution that is wrong, and the caller refuses them hard.
	// Opaque is set beside them for a caller that reads only Targets and Opaque.
	Unjudgeable []string
	// Deletes are the Targets that are only removed — rm, rmdir, unlink, shred
	// -u, git rm, git clean — and never also written, so a caller that tells
	// the operations apart can judge them as dc.OpDelete. They stay in Targets,
	// so a caller that does not is judging them as writes, as before.
	Deletes []string
	// Unjudged, when set, says why the line writes files its text does not
	// name (git apply, patch with no file operand, xargs or find running a
	// writer). It is not Opaque: with no task scope there is no fence for such
	// a write to get past, so only a caller that has a scope bound refuses.
	Unjudged string
	// SiblingWrites holds writes performed against registered sibling worktrees
	// (`git -C <sibling>`), attributed to each sibling's canonical root rather
	// than the caller's root.
	SiblingWrites []SiblingWrite
}

// SiblingWrite groups argument writes that target a registered sibling worktree.
type SiblingWrite struct {
	Root     string
	Targets  []string
	Deletes  []string
	Unjudged string
}

// RedirectWrites is RedirectTargets with the scope-dependent half reported
// beside the targets, so the one caller that knows whether a scope is bound
// can decide what Unjudged means.
//
// Every reading of the line (lineReadings) is scanned, and the writes are their
// union: a file one reading writes is a file the line may write.
func RedirectWrites(command string) (RedirectSet, error) {
	return RedirectWritesInRoot(command, "")
}

// RedirectWritesInRoot is RedirectWrites with caller working tree attribution,
// separating writes made via `git -C <registered sibling>` into SiblingWrites.
func RedirectWritesInRoot(command, root string) (RedirectSet, error) {
	var found redirectFindings
	memo := scanMemo{}
	readings, asPrograms, truncated := lineReadings(command, nil)
	finish := func(set RedirectSet) RedirectSet {
		// A word whose expansion can steer the path (see escapingPathWord) is
		// reported beside the targets, bounded like them, and makes the set
		// opaque for a caller that reads only Targets and Opaque.
		if len(found.unjudgeable) > 0 {
			set.Unjudgeable = dedupeStrings(found.unjudgeable, maxRedirectTargets)
			set.Opaque = true
		}
		return set
	}
	if truncated {
		// Readings past the caps were never scanned, so the line fails closed
		// as opaque. The line as written and every reading that fit are still
		// scanned, so a target a hard rule refuses is reported as itself and the
		// opacity ranks below it (see unreadableRules).
		finish = func(set RedirectSet) RedirectSet {
			set.Opaque = true
			set.OpaqueReason = "A loop or variable in this command takes more values than the gate judges (at most " +
				fmt.Sprint(maxBindingValues) + " values per name and " + fmt.Sprint(maxBindingVariants) +
				" combinations), or it nests more brackets than the gate reads, so the files it writes were not all examined. Split it into smaller loops or name the files."
			return set
		}
	}
	// A reading that cannot be scanned to its end does not hide the files the
	// others name: the caller judges those, and the line is opaque beside them.
	// It is an error when there is no other.
	var unread error
	scanned := 0
	for _, reading := range readings {
		one, err := redirectTargetsMemo(reading, root, 0, memo)
		if err != nil {
			unread = cmp.Or(unread, err)
			continue
		}
		found.mergeFrom(one)
		scanned++
	}
	for _, reading := range asPrograms {
		one, err := redirectTargetsMemo(reading, root, 0, memo)
		if err != nil {
			unread = cmp.Or(unread, err)
			continue
		}
		// Only what such a reading cannot read is new in it: the program is
		// unknown there, so every file it names is named above.
		found.mergeFrom(redirectFindings{
			opaque:       one.opaque,
			opaqueReason: strings.ReplaceAll(one.opaqueReason, unpeeledMark, ""),
			unjudged:     strings.ReplaceAll(one.unjudged, unpeeledMark, ""),
		})
	}
	if unread != nil && scanned == 0 {
		return RedirectSet{}, unread
	}
	found.opaque = found.opaque || unread != nil
	distinct, deletes, overflow := dedupeWriteTargets(found.targets, found.deleted, maxRedirectTargets)
	// What another worktree is told to write is judged there, whether or not
	// the files named here were too many to list.
	room := maxRedirectTargets
	var siblingWrites []SiblingWrite
	for _, sib := range found.siblings {
		sibDistinct, sibDeletes, sibOverflow := dedupeWriteTargets(sib.targets, sib.deleted, room)
		room -= len(sibDistinct)
		overflow = overflow || sibOverflow
		if len(sibDistinct) > 0 || sib.unjudged != "" {
			siblingWrites = append(siblingWrites, SiblingWrite{
				Root:     sib.root,
				Targets:  sibDistinct,
				Deletes:  sibDeletes,
				Unjudged: sib.unjudged,
			})
		}
	}
	set := RedirectSet{
		Targets:       distinct,
		Deletes:       deletes,
		Opaque:        found.opaque || overflow,
		Unjudged:      found.unjudged,
		SiblingWrites: siblingWrites,
	}
	if found.opaque && !overflow {
		set.OpaqueReason = found.opaqueReason
	}
	return finish(set), nil
}

// dedupeStrings returns the distinct strings of in, first-seen order, at most
// limit of them.
func dedupeStrings(in []string, limit int) []string {
	seen := make(map[string]struct{}, len(in))
	out := make([]string, 0, len(in))
	for _, s := range in {
		if _, dup := seen[s]; dup || len(out) >= limit {
			continue
		}
		seen[s] = struct{}{}
		out = append(out, s)
	}
	return out
}

func dedupeWriteTargets(targets []string, delMap map[string]int, limit int) (distinct, deletes []string, overflow bool) {
	named := make(map[string]int, len(delMap))
	for _, target := range targets {
		if delMap[target] > 0 {
			named[target]++
		}
	}
	seen := make(map[string]struct{}, len(targets))
	distinct = make([]string, 0, len(targets))
	for _, target := range targets {
		if _, dup := seen[target]; dup {
			continue
		}
		if IsStreamDevice(target) {
			continue
		}
		if len(distinct) >= limit {
			return distinct, deletes, true
		}
		seen[target] = struct{}{}
		distinct = append(distinct, target)
		if delMap[target] > 0 && delMap[target] == named[target] {
			deletes = append(deletes, target)
		}
	}
	return distinct, deletes, false
}

// streamDevices are the device paths a redirection writes to without creating
// or changing any file: a sink that keeps nothing, or a stream the command
// already owns.
var streamDevices = map[string]bool{
	"/dev/null":   true,
	"/dev/zero":   true,
	"/dev/stdout": true,
	"/dev/stderr": true,
	"/dev/tty":    true,
}

// IsStreamDevice reports whether a redirection target is a stream rather than a
// file, so that it is not a write for the write gate to judge.
//
// It used to be judged as one, and refused as path.outside_root — a hard,
// ungrantable denial for `ls 2>/dev/null` and `cmd >/dev/null 2>&1`, which
// appear in nearly every shell line an agent writes, while the same command
// without the redirect ran. A redirect into /dev/fd/N writes to a descriptor
// that is either inherited from the caller or was opened by an earlier
// redirection on the same line, and that earlier redirection is itself a target
// judged here.
//
// The match is exact after cleaning, which is how the kernel resolves the path
// too: `/dev//null` is the sink, while `/dev/null.txt`, `/dev/fd/2x` and
// `/dev/fd/../../etc/passwd` are ordinary paths and are judged as the writes
// they are.
func IsStreamDevice(target string) bool {
	if !strings.HasPrefix(target, "/dev/") {
		return false
	}
	cleaned := path.Clean(target)
	if streamDevices[cleaned] {
		return true
	}
	fd, ok := strings.CutPrefix(cleaned, "/dev/fd/")
	if !ok || fd == "" || len(fd) > 4 {
		return false
	}
	for _, r := range fd {
		if r < '0' || r > '9' {
			return false
		}
	}
	return true
}

// maxRedirectTargets bounds how many distinct files one command line may be
// judged to write.
//
// It is a backstop rather than a tuning knob. A real command redirects into a
// handful of files; a line naming more than this is not a command someone
// wrote, and enumerating it without limit hands an unbounded amount of gate
// work to whoever composed the string. Exceeding it is reported as an
// incomplete enumeration, so the caller fails closed instead of judging the
// first sixty-four writes and ignoring the rest.
const maxRedirectTargets = 64

// redirectFindings is what scanning one command line found.
type redirectFindings struct {
	targets     []string
	unjudgeable []string
	// deleted counts, per target, the commands in the line that remove it. A
	// deleted target is also in targets, once per command that names it; it is
	// a delete only when every one of those is a removal.
	deleted map[string]int
	opaque  bool
	// opaqueReason says why, when the scan knows better than the generic
	// "a substitution chooses it" (a cmd /C string it cannot read).
	opaqueReason string
	unjudged     string
	siblings     []siblingRedirectFindings
}

type siblingRedirectFindings struct {
	root     string
	targets  []string
	deleted  map[string]int
	unjudged string
}

func (f *redirectFindings) mergeFrom(o redirectFindings) {
	f.targets = append(f.targets, o.targets...)
	f.unjudgeable = append(f.unjudgeable, o.unjudgeable...)
	f.opaque = f.opaque || o.opaque
	if f.opaqueReason == "" {
		f.opaqueReason = o.opaqueReason
	}
	if f.unjudged == "" {
		f.unjudged = o.unjudged
	}
	if len(o.deleted) > 0 && f.deleted == nil {
		f.deleted = make(map[string]int, len(o.deleted))
	}
	for target, count := range o.deleted {
		f.deleted[target] += count
	}
	for _, sib := range o.siblings {
		f.mergeSibling(sib.root, sib.targets, sib.deleted, sib.unjudged)
	}
}

func (f *redirectFindings) mergeSibling(root string, targets []string, delMap map[string]int, unjudged string) {
	appendSiblingRedirectFindings(&f.siblings, root, targets, delMap, unjudged)
}

func appendSiblingRedirectFindings(siblings *[]siblingRedirectFindings, root string, targets []string, delMap map[string]int, unjudged string) {
	if len(targets) == 0 && len(delMap) == 0 && unjudged == "" {
		return
	}
	for i := range *siblings {
		sib := &(*siblings)[i]
		if sameWorktreePath(sib.root, root) {
			sib.targets = append(sib.targets, targets...)
			if sib.unjudged == "" {
				sib.unjudged = unjudged
			}
			if len(delMap) > 0 && sib.deleted == nil {
				sib.deleted = make(map[string]int, len(delMap))
			}
			for target, count := range delMap {
				sib.deleted[target] += count
			}
			return
		}
	}
	var copiedDel map[string]int
	if len(delMap) > 0 {
		copiedDel = make(map[string]int, len(delMap))
		for k, v := range delMap {
			copiedDel[k] = v
		}
	}
	*siblings = append(*siblings, siblingRedirectFindings{
		root:     root,
		targets:  append([]string(nil), targets...),
		deleted:  copiedDel,
		unjudged: unjudged,
	})
}

// scanMemo remembers what one RedirectWrites call has already found for a span
// at a depth. descend and reconcileWithSubstitutions both scan every
// substitution span, so without it each level scanned its span twice and a
// line nested n deep cost 2^n scans of the remainder — bounded by
// maxSubstitutionDepth, but a factor of 256 on every nested command.
type scanMemo map[memoKey]redirectFindings

type memoKey struct {
	text  string
	root  string
	depth int
}

func redirectTargets(command string, depth int) (redirectFindings, error) {
	return redirectTargetsMemo(command, "", depth, scanMemo{})
}

func redirectTargetsMemo(command, root string, depth int, memo scanMemo) (redirectFindings, error) {
	key := memoKey{command, root, depth}
	if found, ok := memo[key]; ok {
		return found, nil
	}
	// Exhausting the bound reports opacity, not an error. Both mean "there may
	// be a write in here that I did not resolve", but they travel differently:
	// opacity becomes a recorded command.substitution denial the run log counts
	// and Report() can account for, while an error unwinds past the decision
	// entirely and is refused by whoever catches it, if anyone does. It is also
	// the answer this function already gives for the other unresolvable target
	// — `> $VAR` — and one predicate should not have two spellings of "I could
	// not look". What must never happen is the third answer: an unsearched span
	// reported as "no targets", which is how "approved" comes to mean
	// "unexamined".
	if depth > maxSubstitutionDepth {
		return redirectFindings{opaque: true}, nil
	}
	s := redirectScan{runes: []rune(command), root: root, depth: depth, memo: memo}
	if err := s.scanOperators(); err != nil {
		return redirectFindings{}, err
	}
	s.addArgumentWrites()
	if err := s.descendCmdStrings(command); err != nil {
		return redirectFindings{}, err
	}
	s.markPowerShellOpaque(command)
	s.reconcileWithSubstitutions(command)
	found := redirectFindings{
		targets:      s.targets,
		unjudgeable:  s.unjudgeable,
		deleted:      s.deleted,
		opaque:       s.opaque,
		opaqueReason: s.opaqueReason,
		unjudged:     s.unjudged,
		siblings:     s.siblings,
	}
	memo[key] = found
	return found, nil
}

// redirectScan is one command line's walk in redirectTargets: the line, the
// recursion depth it was reached at, and what the walk has found so far.
type redirectScan struct {
	runes []rune
	root  string
	depth int
	memo  scanMemo

	targets      []string
	unjudgeable  []string
	deleted      map[string]int
	opaque       bool
	opaqueReason string
	unjudged     string
	siblings     []siblingRedirectFindings

	// masked is this command line as the argument scan reads it: every
	// substitution span scanOperators descends into is replaced by
	// substitutionPlaceholder (processSubstitutionPlaceholder for <( … ) and
	// >( … )), every output redirection it reads is replaced by a space, and
	// every unquoted ( or ) — subshell syntax, never part of a word — becomes a
	// space. What is left is the line's own words, split into clauses by the
	// same splitter the ladder uses, with nothing in it that scanOperators has
	// already accounted for. The spans themselves are scanned by descend, which
	// runs all of redirectTargets, argument scan included, on their text.
	masked strings.Builder
}

// scanOperators is the first stage: one pass over the line that descends into
// every substitution span, reads every output redirection's target, and builds
// masked for the argument stage.
func (s *redirectScan) scanOperators() error {
	runes := s.runes
	n := len(runes)
	quote := rune(0)
	i := 0
	for i < n {
		if next, nq, handled := shellQuoteStep(runes, i, quote); handled {
			s.masked.WriteString(string(runes[i:next]))
			quote = nq
			i = next
			continue
		}
		r := runes[i]
		var (
			next int
			err  error
		)
		switch {
		case r == '`':
			next, err = s.backtickSubstitution(i, quote != 0)
		case r == '$' && i+1 < n && runes[i+1] == '(':
			next, err = s.dollarParen(i)
		case quote == 0 && (r == '<' || r == '>') && i+1 < n && runes[i+1] == '(':
			next, err = s.processSubstitution(i)
		case quote != 0:
			// Only the "…" state reaches here. The substitutions above still
			// execute inside it; a bare > does not — it is literal text.
			s.masked.WriteRune(r)
			next = i + 1
		case r == '<' && i+1 < n && runes[i+1] == '<':
			// Heredoc introducer or herestring; not an output path.
			s.masked.WriteString("<<")
			next = i + 2
		case r == '>' || (r >= '0' && r <= '9' && i+1 < n && runes[i+1] == '>'):
			next, err = s.outputRedirection(i)
		case r == '(' || r == ')':
			// Unquoted, a parenthesis is subshell or grouping syntax and
			// never part of a word: `(tee f)` runs tee on f, not on "f)".
			s.masked.WriteRune(' ')
			next = i + 1
		default:
			s.masked.WriteRune(r)
			next = i + 1
		}
		if err != nil {
			return err
		}
		i = next
	}
	return nil
}

// descend judges the redirections inside a substitution as the writes they
// are. Its findings merge into this command's, because sh performs them
// whether or not the surrounding line has a redirect of its own.
func (s *redirectScan) descend(inner string) error {
	inside, err := redirectTargetsMemo(inner, s.root, s.depth+1, s.memo)
	if err != nil {
		return err
	}
	s.targets = append(s.targets, inside.targets...)
	s.unjudgeable = append(s.unjudgeable, inside.unjudgeable...)
	s.noteDeleted(inside.deleted)
	s.opaque = s.opaque || inside.opaque
	if s.opaqueReason == "" {
		s.opaqueReason = inside.opaqueReason
	}
	s.noteUnjudged(inside.unjudged)
	for _, sib := range inside.siblings {
		appendSiblingRedirectFindings(&s.siblings, sib.root, sib.targets, sib.deleted, sib.unjudged)
	}
	return nil
}

// backtickSubstitution handles a legacy `…` substitution opening at i.
func (s *redirectScan) backtickSubstitution(i int, inDouble bool) (int, error) {
	text, next, err := scanBacktickSpan(s.runes, i)
	if err != nil {
		return 0, err
	}
	if err := s.descend(text); err != nil {
		return 0, err
	}
	if line := unescapeBacktick(text, inDouble); line != text && s.descend(line) != nil {
		s.opaque = true // beside the files found in the text as it is written
	}
	s.masked.WriteString(substitutionPlaceholder)
	return next, nil
}

// dollarParen handles a $( … ) or $(( … )) opening at i.
func (s *redirectScan) dollarParen(i int) (int, error) {
	opened, err := scanDollarParen(s.runes, i)
	if err != nil {
		return 0, err
	}
	if !opened.arithmetic {
		if s.descend(opened.inner) != nil {
			s.opaque = true // beside the files the rest of the line names
		}
		s.masked.WriteString(substitutionPlaceholder)
		return opened.next, nil
	}
	// The inner text is NOT scanned as a redirect context. Inside
	// arithmetic `>` and `<` are comparison operators: `echo $((3 > 2))`
	// writes no file, and reading that `>` as a redirection invents a
	// write to a file named 2. What is real in here is a nested command
	// substitution — an ordinary command, whose redirections write
	// ordinary files — so those are extracted and descended into, and
	// nothing else is.
	nested, err := liveSubstitutions(opened.inner)
	if errors.Is(err, errNestedTooDeep) {
		s.opaque = true
		s.masked.WriteString(substitutionPlaceholder)
		return opened.next, nil
	}
	if err != nil {
		return 0, err
	}
	for _, span := range nested {
		if err := s.descend(span); err != nil {
			return 0, err
		}
	}
	s.masked.WriteString(substitutionPlaceholder)
	return opened.next, nil
}

// processSubstitution handles an unquoted <( … ) or >( … ) opening at i.
func (s *redirectScan) processSubstitution(i int) (int, error) {
	// Process substitution: the code inside runs, and its redirections
	// write files, exactly like $( … ) — but only unquoted. Inside
	// double quotes it is literal text, which is why this carries the
	// same guard as its counterpart in liveSubstitutions; see the note
	// there for the measurements.
	text, next, err := scanParenSpan(s.runes, i+1)
	if err != nil {
		return 0, err
	}
	if err := s.descend(text); err != nil {
		return 0, err
	}
	// Unlike $( … ), the word this leaves behind is not computed
	// text: sh replaces it with a /dev/fd path to the pipe, which is
	// a stream rather than a file. `tee >(gzip > out.gz) f` writes
	// out.gz inside the span and f outside it, and nothing else.
	s.masked.WriteString(processSubstitutionPlaceholder)
	return next, nil
}

// outputRedirection handles an unquoted >, or a run of digits that may be the
// descriptor prefix of one, starting at i. It records the target the operator
// names, or opacity when the target cannot be named.
func (s *redirectScan) outputRedirection(i int) (int, error) {
	runes := s.runes
	n := len(runes)
	fdStart := i
	for i < n && runes[i] >= '0' && runes[i] <= '9' {
		i++
	}
	if i >= n || runes[i] != '>' {
		s.masked.WriteRune(runes[fdStart])
		return fdStart + 1, nil
	}
	// sh reads leading digits as a descriptor only when they are the
	// whole word before the operator: `tee a2>f` writes a2 and f. This
	// scan has always read the 2 as a descriptor, which is harmless
	// for the redirect target, but the argument scan must still see
	// the word a2.
	if fdStart > 0 && !strings.ContainsRune(" \t\n\r;|&()", runes[fdStart-1]) {
		s.masked.WriteString(string(runes[fdStart:i]))
	}
	s.masked.WriteRune(' ')
	i++                           // consume '>'
	if i < n && runes[i] == '>' { // append form >>
		i++
	} else if i < n && runes[i] == '|' {
		// >| is > with noclobber overridden. It names a path exactly
		// as > does; read as an unresolvable target it reported
		// opacity, which refused the command for the wrong reason and
		// — because the refusal never reached the write gate — let the
		// path itself go unjudged.
		i++
	} else if i < n && runes[i] == '&' {
		// >&N, >&-, and >&N- duplicate or close a file descriptor. Any other
		// word after >& (such as >&.env or >&1.env) redirects stdout and
		// stderr to a file in bash and zsh, so fall through to readRedirectTarget.
		i++
		if next, ok := scanDescriptorDupTarget(runes, i); ok {
			return next, nil
		}
	}
	target, raw, next, err := readRedirectTarget(runes, i)
	if err != nil {
		return 0, err
	}
	if unresolvableWord(target) {
		s.opaque = true
	} else if words := shellWords(raw); target != "" && len(words) == 1 && escapingPathWord(words[0], false) {
		s.unjudgeable = append(s.unjudgeable, target)
		s.opaque = true
	} else if target != "" {
		s.targets = append(s.targets, target)
	} else {
		s.opaque = true
	}
	return next, nil
}

// scanDescriptorDupTarget matches a full shell word after `>&` that names a
// descriptor duplication or close: digits (`1`), a dash (`-`), or digits
// followed by a dash (`1-`). Anything else (including `1.env` or `.env`)
// returns ok=false so the caller reads it as a file redirect target.
func scanDescriptorDupTarget(runes []rune, start int) (int, bool) {
	n := len(runes)
	j := start
	for j < n && (runes[j] == ' ' || runes[j] == '\t') {
		j++
	}
	if j >= n {
		return 0, false
	}
	wordStart := j
	for j < n && runes[j] >= '0' && runes[j] <= '9' {
		j++
	}
	if j < n && runes[j] == '-' {
		j++
	}
	if j == wordStart {
		return 0, false
	}
	if j < n {
		switch runes[j] {
		case ' ', '\t', '\n', '\r', ';', '|', '&', '(', ')', '<', '>', '`':
		default:
			return 0, false
		}
	}
	return j, true
}

// readRedirectTarget reads the word an output redirection names, starting at
// start (leading spaces skipped). It returns the dequoted target, the word as
// written (quotes kept, for the question of what the shell expands in it) and
// the index one past it; an empty target with no error is a dup to a descriptor (>&N,
// &N), which names no path.
func readRedirectTarget(runes []rune, start int) (target, raw string, next int, err error) {
	n := len(runes)
	j := start
	for j < n && runes[j] == ' ' {
		j++
	}
	if j >= n {
		return "", "", 0, fmt.Errorf("redirection with no target")
	}
	if runes[j] == '&' || (runes[j] >= '0' && runes[j] <= '9') && j+1 < n && runes[j+1] == '&' {
		// >&N / &N — dup to a descriptor, not a path.
		for j < n && runes[j] != ' ' {
			j++
		}
		return "", "", j, nil
	}
	wordStart := j
	var b strings.Builder
	q := rune(0)
	for j < n {
		r := runes[j]
		if q == 0 && r == '\\' && j+1 < n {
			b.WriteRune(runes[j+1])
			j += 2
			continue
		}
		if q == 0 && (r == '\'' || r == '"') {
			q = r
			j++
			continue
		}
		if q != 0 && r == q {
			q = 0
			j++
			continue
		}
		// A backtick closes a legacy substitution; it is never part of the
		// path. Without it `echo `cat > f`` yielded the target "f`", and
		// the gate then judged a filename the shell never opens — which
		// took a write to .env past the secret rung as ".env`".
		//
		// Live inside double quotes as well as unquoted, which is the half
		// this originally missed: sh expands `…` within "…", and only a
		// single quote makes a backtick literal. While it was guarded on
		// the unquoted state alone, `>"` followed by a backtick pair read
		// as a filename spelled with backticks in it, so the gate judged
		// "`>0`" while the shell ran the substitution and opened `0` — a
		// write the enumeration never reported. Found by
		// FuzzRedirectTargetsSeesInsideEverySubstitution.
		if (q == 0 || q == '"') && r == '`' {
			break
		}
		if q == 0 && (r == ' ' || r == '\n' || r == '\t' || r == ';' || r == '|' || r == '&' ||
			r == '(' || r == ')') {
			break
		}
		b.WriteRune(r)
		j++
	}
	return b.String(), string(runes[wordStart:j]), j, nil
}

// addArgumentWrites is the second stage: the files the line writes through its
// commands' arguments rather than through an operator. They are the same
// writes — `sed -i … f`, `tee f`, `cp a f` and `echo x > f` all leave f
// changed — and a rung that judged only the operator spelling refused the
// redirect and passed the other four. See argumentWriteTargets for which
// commands and why.
func (s *redirectScan) addArgumentWrites() {
	args := argumentWriteTargetsInRoot(s.masked.String(), s.root)
	s.targets = append(s.targets, args.targets...)
	for _, d := range args.deletes {
		s.noteDeleted(map[string]int{d: 1})
	}
	s.opaque = s.opaque || args.opaque
	s.unjudgeable = append(s.unjudgeable, args.unjudgeable...)
	if len(args.unjudgeable) > 0 {
		s.opaque = true
	}
	s.noteUnjudged(args.unjudged)
	for _, sib := range args.siblings {
		delMap := make(map[string]int, len(sib.writes.deletes))
		for _, d := range sib.writes.deletes {
			delMap[d]++
		}
		appendSiblingRedirectFindings(&s.siblings, sib.root, sib.writes.targets, delMap, sib.writes.unjudged)
	}
}

// noteDeleted records targets a command removes.
func (s *redirectScan) noteDeleted(more map[string]int) {
	for target, n := range more {
		if s.deleted == nil {
			s.deleted = map[string]int{}
		}
		s.deleted[target] += n
	}
}

// noteUnjudged keeps the first reason a line writes files it does not name.
func (s *redirectScan) noteUnjudged(reason string) {
	if s.unjudged == "" {
		s.unjudged = reason
	}
}

// reconcileWithSubstitutions is the last stage: the scan's targets are
// reconciled against liveSubstitutions before redirectTargets answers, because
// the two scan one string against one grammar and have never fully agreed
// about what that grammar is. Only this half knew `<<` introduces a
// heredoc; only that half knew a backtick stays live inside double quotes;
// neither had process substitution right in quotes; and they still tokenise
// a backslash differently inside a substitution span. Every one of those
// ended the same way — this half answered "these are the writes, and I am
// sure" about a line its sibling read differently — and that is the answer
// EvaluateRedirects turns straight into an allow.
//
// Four instances were found in four runs, so the instances are not the
// thing to fix. The disagreement itself is the condition: if the sibling
// scanner cannot read this line, or finds a span that resolves to a write
// this scan did not reach, the enumeration is not complete and says so.
//
// It reports opacity rather than adopting the other scanner's targets on
// purpose. When two lexers disagree about a string, which one is right is
// exactly what is not known here, and stating a target under this scan's
// authority that this scan did not derive would be a guess wearing a
// result's clothes. Opacity is already this function's word for "there may
// be a write in here that I did not resolve", and it is what the caller
// fails closed on.
//
// The direction is deliberate: this only ever *adds* opacity, and opacity
// is a denial. It also runs after the scan rather than before it, because
// containment is a claim about the targets this scan produced and there are
// none to compare against until it has finished.
func (s *redirectScan) reconcileWithSubstitutions(command string) {
	spans, subErr := liveSubstitutions(command)
	if subErr != nil {
		s.opaque = true
		return
	}
	have := make(map[string]struct{}, len(s.targets))
	for _, target := range s.targets {
		have[target] = struct{}{}
	}
	type sibTarget struct{ root, target string }
	haveSib := make(map[sibTarget]struct{})
	for _, sib := range s.siblings {
		for _, t := range sib.targets {
			haveSib[sibTarget{sib.root, t}] = struct{}{}
		}
	}
	for _, span := range spans {
		// depth+1 so this shares the recursion bound with descend rather
		// than adding a second, independent one. Past the bound the call
		// returns opacity immediately, which is both the fail-closed answer
		// and what stops this walk.
		inside, spanErr := redirectTargetsMemo(span, s.root, s.depth+1, s.memo)
		s.noteUnjudged(inside.unjudged)
		if spanErr != nil || inside.opaque {
			s.opaque = true
			return
		}
		for _, target := range inside.targets {
			if _, ok := have[target]; !ok {
				s.opaque = true
				return
			}
		}
		for _, sib := range inside.siblings {
			for _, target := range sib.targets {
				if _, ok := haveSib[sibTarget{sib.root, target}]; !ok {
					s.opaque = true
					return
				}
			}
		}
	}
}

// substitutionPlaceholder stands in for a substitution span in the text the
// argument scan reads. It carries a `$`, so an operand built from a
// substitution — `cp a $(pick)`, `tee "$(date).log"` — reads as the
// unresolvable word it is, exactly as `> $(pick)` does.
const substitutionPlaceholder = "$()"

// processSubstitutionPlaceholder stands in for a <( … ) or >( … ) span in the
// text the argument scan reads. sh replaces the span with a path to a pipe
// under /dev/fd, which IsStreamDevice exempts, so a command writing to it —
// `tee >(gzip > out.gz)` — names no file beyond what the span itself writes.
const processSubstitutionPlaceholder = "/dev/fd/63"

// unresolvableWord reports whether a write target names a path only running a
// command can compute: it carries a substitution or a substitution's
// placeholder. One predicate for redirection targets and argument operands, so
// the two cannot disagree about what is nameable.
//
// It used to be any `$` or `~`. expandBindings now rewrites the tilde, $HOME,
// $TMPDIR and every variable the line itself assigns before any rung reads the
// line, and a variable it could not bind is judged by its literal text (owner
// decision, 2026-10-24; see carriesSubstitution), so `> $OUT` and `cp a
// $W/b` are judged as the paths they spell rather than refused as opaque.
//
// A word ending in a bare `$` is one the scan stopped inside a construct it
// does not read to the end — a nested `$(…)` it cut short — and stays opaque.
func unresolvableWord(word string) bool {
	return carriesSubstitution(word) || strings.HasSuffix(word, "$")
}
