package pkg_test

import (
	"testing"

	"example.com/pkg"
)

func TestExternalHandle(t *testing.T) {
	h, err := pkg.Open()
	if err != nil {
		t.Fatal(err)
	}
	defer h.Close()
	_, _ = h.NewBuffer(64)
}

func UseExternalHandle(h *pkg.Handle) {
	_, _ = h.NewBuffer(16)
}
