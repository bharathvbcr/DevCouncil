package svc

import (
	"os/exec"

	"example.com/app/store"
)

// S1: field access through a range loop variable.
func rangeFieldCaller(items []*store.Tagged) int {
	total := 0
	for _, it := range items {
		total += len(it.Tag)
	}
	return total
}

// S2: field access through a type-switch local.
func typeSwitchFieldCaller(v any) int {
	switch x := v.(type) {
	case *store.Tagged:
		return len(x.Tag)
	}
	return 0
}

// S3: field access through a method return value.
type fieldLeaf struct {
	Label string
}

type fieldHolder struct{}

func (h *fieldHolder) fetchLeaf() *fieldLeaf {
	return &fieldLeaf{Label: "ok"}
}

func methodReturnFieldCaller(h *fieldHolder) int {
	got := h.fetchLeaf()
	return len(got.Label)
}

// S4: promoted field access on an embedded struct.
type embedBase struct {
	PromotedVal int
}

type embedOuter struct {
	embedBase
}

func embeddedFieldCaller(o *embedOuter) int {
	return o.PromotedVal
}

// S5: field access through a qualified pointer parameter.
func qualifiedParamFieldCaller(t *store.Tagged) int {
	return len(t.Tag)
}

// S6: in-repo namesake of os/exec.Command; cmd.Env on exec.Command must never
// bind here and must classify as External os/exec.
type Command struct {
	Env []string
}

func execCommandEnvProbe() {
	cmd := exec.Command("true")
	cmd.Env = []string{"A=1"}
	_ = cmd
}

// S7: err.Error() on an error parameter classifies as External error.
func errorMethodProbe(err error) string {
	if err == nil {
		return ""
	}
	return err.Error()
}

// Probes5 keeps every probe reachable.
func Probes5() int {
	execCommandEnvProbe()
	_ = Command{Env: nil}
	return rangeFieldCaller(nil) +
		typeSwitchFieldCaller(nil) +
		methodReturnFieldCaller(&fieldHolder{}) +
		embeddedFieldCaller(&embedOuter{}) +
		qualifiedParamFieldCaller(&store.Tagged{}) +
		len(errorMethodProbe(nil))
}
