package svc

import (
	"sync"

	"example.com/app/store"
)

// R1: Go's selector rule. outerR embeds shallowR (Name at depth 1) and midR,
// which embeds deepR (Name at depth 2). The shallower Name hides the deeper
// one, so o.Name() is shallowR.Name and never deepR.Name.
type deepR struct{}

func (deepR) Name() string { return "deep" }

type midR struct{ deepR }

type shallowR struct{}

func (shallowR) Name() string { return "shallow" }

type outerR struct {
	shallowR
	midR
}

func depthCaller() string {
	var o outerR
	return o.Name()
}

// R2: Lock and Unlock are promoted from the embedded sync.Mutex. The calls go
// to the standard library: no in-repo symbol, and the ledger must say
// external, not "no namesake".
type guarded struct {
	sync.Mutex
	n int
}

func lockCaller(g *guarded) int {
	g.Lock()
	defer g.Unlock()
	return g.n
}

// R3: the only mention of store.Tagged in this function is a var declaration's
// type, so the type reference is the only edge that can join them.
func typeOnlyCaller() int {
	var t store.Tagged
	_ = t
	return 0
}

// Probes4 keeps every probe reachable.
func Probes4() int {
	return len(depthCaller()) + lockCaller(&guarded{}) + typeOnlyCaller()
}
