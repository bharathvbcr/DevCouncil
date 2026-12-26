package policy

import "time"

const (
	// LineAllowance is how long judging one command line may take. A host waits
	// a few seconds for the answer and starts the gate in that time too, so the
	// line gets the part of it that leaves room for a slow start.
	LineAllowance = 2 * time.Second
	// HostLineAllowance is that for a git command a host runs itself. It may
	// name many files, and the host waits as long as for any answer.
	HostLineAllowance = 10 * time.Second
)

// lineAllowance is what a line gets that comes without a LineTime.
var lineAllowance = LineAllowance

// LineTime is the one allowance of time a command line has, from the start of
// its judging, for everything in it: its commands, the files its patterns
// match, the questions to git and the files it writes. Whoever goes through a
// list of any length asks Up before each step and stops when it is, and the
// line is then refused by TimeRefusal: what was not looked at was not judged.
// A nil LineTime never ends.
type LineTime struct {
	now  func() time.Time
	ends time.Time
	slow string
}

// NewLineTime starts the allowance. now is the clock; nil is the real one.
func NewLineTime(now func() time.Time, allowance time.Duration) *LineTime {
	if now == nil {
		now = time.Now
	}
	return &LineTime{now: now, ends: now().Add(allowance)}
}

// Up reports whether the allowance is used up. doing is the step that then does
// not happen; the first one is kept for the refusal.
func (t *LineTime) Up(doing string) bool {
	if t == nil {
		return false
	}
	if t.slow == "" && !t.now().Before(t.ends) {
		t.slow = doing
	}
	return t.slow != ""
}

// stopped notes that doing was stopped for the time it took. ok is false for a
// line without an allowance, whose caller has to refuse it itself.
func (t *LineTime) stopped(doing string) (ok bool) {
	if t == nil {
		return false
	}
	if t.slow == "" {
		t.slow = doing
	}
	return true
}

// left is what remains of the allowance, and all of it for a line that has none.
func (t *LineTime) left() time.Duration {
	if t == nil {
		return LineAllowance
	}
	return t.ends.Sub(t.now())
}

// TimeRefusal is the answer for a line that was not judged to its end, given
// the one found so far: a hard refusal for what the line does stands, and
// anything else gives way to a refusal for the time. ok is false when nothing
// was left out.
//
// It is the refusal for a judgement that could not be made, not one for a line
// the gate cannot read. A host may soften the second when everything else in the
// line was judged, and here it was not.
func (t *LineTime) TimeRefusal(found Decision) (d Decision, ok bool) {
	if t == nil || t.slow == "" || refusesForWhatItDoes(found) {
		return found, false
	}
	return deny(RuleCommandEngineUnavailable,
		"Checking this command took longer than it may, so it was not checked to its end and is refused. "+
			"The check ran out of time at "+t.slow+". Use patterns that match fewer files, or split the line into shorter commands.",
		found.Target, found.TaskID), true
}

// What a step looks at, for the refusal.
const (
	slowCommands = "the commands in the line"
	slowValues   = "the values its loops and variables take"
	slowWords    = "the files the command names"
	slowAnswer   = "asking git which files the command changes"
	slowLinks    = "looking for the other names of a file"
)

func slowPattern(pattern string) string {
	return "the files the pattern `" + clipForReason(pattern) + "` matches"
}
