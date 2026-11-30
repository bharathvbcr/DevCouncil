package pitfalls_test

import (
	"testing"

	"example.com/pkg"
)

func TestPitfalls(t *testing.T) {
	h, err := pkg.Open()
	if err != nil {
		t.Fatal(err)
	}
	defer h.Close()
	_, _ = h.NewBuffer(64)
}

func UseHandle(h *pkg.Handle) {
	_, _ = h.NewBuffer(16)
}
