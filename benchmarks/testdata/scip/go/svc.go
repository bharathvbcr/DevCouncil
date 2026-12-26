// Package fixture is indexed by a real scip-go for the SCIP decoder tests.
package fixture

type Handler interface{ Handle() int }

type Impl struct{ value int }

func (i Impl) Handle() int { return leaf() }

func leaf() int { return 1 }

func Entry(h Handler) int {
	return h.Handle() + leaf()
}
