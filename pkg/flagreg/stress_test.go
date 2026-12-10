package flagreg

import (
	"sync"
	"testing"
)

func TestRegistryConcurrentReadWrite(t *testing.T) {
	r := newTestRegistry(t)
	var wg sync.WaitGroup
	wg.Add(1)
	go func() {
		defer wg.Done()
		modes := []string{"strict", "warn", "off"}
		for i := range 200 {
			if err := r.Set(Human, "gate.mode", modes[i%len(modes)]); err != nil {
				t.Errorf("Set: %v", err)
				return
			}
		}
	}()
	for range 4 {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for range 200 {
				v, err := r.Lookup("gate.mode")
				if err != nil {
					t.Errorf("Lookup: %v", err)
					return
				}
				if v.Raw != "strict" && v.Raw != "warn" && v.Raw != "off" {
					t.Errorf("unexpected value %q", v.Raw)
					return
				}
				_ = r.Weakened()
				_ = r.Keys()
			}
		}()
	}
	wg.Wait()
}
