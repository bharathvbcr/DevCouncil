package policy

import "strings"

// OrgPolicy is an immutable snapshot of enterprise/organization-level policy
// rules enforced across gate evaluations.
type OrgPolicy struct {
	// ForbiddenChanges lists enterprise/org-level forbidden path patterns
	// enforced as hard rules before any task scope (including when task == nil).
	ForbiddenChanges []string
}

// HasForbiddenChanges reports whether this policy defines any non-empty
// forbidden_changes pattern.
func (p OrgPolicy) HasForbiddenChanges() bool {
	for _, entry := range p.ForbiddenChanges {
		if strings.TrimSpace(entry) != "" {
			return true
		}
	}
	return false
}

// Clone returns a defensive copy of the policy snapshot so callers cannot
// mutate an installed policy's backing slices.
func (p OrgPolicy) Clone() OrgPolicy {
	if len(p.ForbiddenChanges) == 0 {
		return OrgPolicy{}
	}
	cp := make([]string, len(p.ForbiddenChanges))
	copy(cp, p.ForbiddenChanges)
	return OrgPolicy{ForbiddenChanges: cp}
}
