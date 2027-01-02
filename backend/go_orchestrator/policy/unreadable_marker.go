package policy

// DegradedUnreadableOnly is the Degraded entry on a hard refusal whose line was
// refused for nothing but unreadable constructs: every clause was judged, no
// other hard rule fired, and the redirection targets were judged and passed.
//
// It is the promise an embedding host needs before it may treat "the gate could
// not read this" differently from "the gate forbids this", and the rule ID alone
// cannot make it. It is added only by the layers that also judge redirects —
// gate.Gate and the serve plane — never by the ladder, which does not.
const DegradedUnreadableOnly = "policy.unreadable_only"

// degradedRefusedTwice is the Degraded entry on a refusal for an unreadable construct
// in a line that a soft rule refuses too, such as a push that needs approval.
const degradedRefusedTwice = "policy.refused_twice"

// WithUnreadableOnly returns d carrying DegradedUnreadableOnly, once — unless
// its target names the cmd or PowerShell program anywhere. The cmd model
// refuses every run of cmd it cannot read and makes its writes opaque, and
// PowerShell invocations are never modelled; a line that names either and was
// refused another way may still run it where the model did not see a run
// (a launcher or wrapper it does not know), so it is never vouched for.
//
// Nor is a line that was refused softly as well (degradedRefusedTwice).
func WithUnreadableOnly(d Decision) Decision {
	if namesCmdProgram(d.Target) || namesPowerShellProgram(d.Target) {
		return d
	}
	for _, have := range d.Degraded {
		if have == DegradedUnreadableOnly || have == degradedRefusedTwice {
			return d
		}
	}
	d.Degraded = append(append([]string(nil), d.Degraded...), DegradedUnreadableOnly)
	return d
}
