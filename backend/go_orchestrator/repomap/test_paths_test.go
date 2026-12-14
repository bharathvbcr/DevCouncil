package repomap

import (
	"encoding/json"
	"os"
	"path/filepath"
	"runtime"
	"testing"
)

func TestIsTestPathHoldsTheSharedFixture(t *testing.T) {
	_, file, _, _ := runtime.Caller(0)
	raw, err := os.ReadFile(filepath.Join(filepath.Dir(file), "..", "..", "..", "protocols", "test-paths", "v1.json"))
	if err != nil {
		t.Fatal(err)
	}
	var fixture struct {
		Rows []struct {
			Path string `json:"path"`
			Test bool   `json:"test"`
		} `json:"rows"`
	}
	if err := json.Unmarshal(raw, &fixture); err != nil {
		t.Fatal(err)
	}
	if len(fixture.Rows) < 29 {
		t.Fatalf("only %d rows loaded", len(fixture.Rows))
	}
	for _, row := range fixture.Rows {
		if got := isTestPath(row.Path); got != row.Test {
			t.Errorf("isTestPath(%q) = %v, fixture says %v", row.Path, got, row.Test)
		}
	}
}
