package verify

import (
	"encoding/json"
	"os"
	"path/filepath"
	"reflect"
	"runtime"
	"testing"
)

func TestIsCodeOrPthPathHoldsTheSharedFixture(t *testing.T) {
	_, file, _, _ := runtime.Caller(0)
	raw, err := os.ReadFile(filepath.Join(filepath.Dir(file), "..", "..", "..", "..", "protocols", "code-extensions", "v1.json"))
	if err != nil {
		t.Fatal(err)
	}
	var fixture struct {
		Extensions []string `json:"extensions"`
		Rows       []struct {
			Path      string `json:"path"`
			CodeOrPth bool   `json:"code_or_pth"`
		} `json:"rows"`
	}
	if err := json.Unmarshal(raw, &fixture); err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(codeOrPthExtensions, fixture.Extensions) {
		t.Fatalf("Go codeOrPthExtensions diverged from protocols/code-extensions/v1.json:\ngot:  %v\nwant: %v", codeOrPthExtensions, fixture.Extensions)
	}
	if len(fixture.Rows) < 30 {
		t.Fatalf("only %d rows loaded", len(fixture.Rows))
	}
	for _, row := range fixture.Rows {
		if got := IsCodeOrPthPath(row.Path); got != row.CodeOrPth {
			t.Errorf("IsCodeOrPthPath(%q) = %v, fixture says %v", row.Path, got, row.CodeOrPth)
		}
	}
}
