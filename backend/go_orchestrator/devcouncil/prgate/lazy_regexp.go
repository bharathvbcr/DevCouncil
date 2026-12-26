package prgate

import (
	"regexp"
	"sync"
)

// lazyRegexp compiles expr on first use. Every manvi and devcouncil command
// links this package, and compiling its patterns at init cost each of them
// about 3,000 allocations before main ran.
func lazyRegexp(expr string) func() *regexp.Regexp {
	return sync.OnceValue(func() *regexp.Regexp { return regexp.MustCompile(expr) })
}
