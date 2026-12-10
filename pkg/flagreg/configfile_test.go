package flagreg

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestParseConfigFlatAndNested(t *testing.T) {
	doc := `
# comment
---
gate:
  mode: strict # inline comment
  max_ttl: "5m"
worker.concurrency: 8
ui.theme: 'dark'
foreign:
  items:
    - one
    - two
  empty_list: []
  empty_map: {}
  nil_val: null
...
`
	layer, err := ParseConfigLayer(strings.NewReader(doc))
	if err != nil {
		t.Fatalf("ParseConfigLayer: %v", err)
	}
	want := map[string]string{
		"gate.mode":          "strict",
		"gate.max_ttl":       "5m",
		"worker.concurrency": "8",
		"ui.theme":           "dark",
		"foreign.empty_list": "",
		"foreign.empty_map":  "",
		"foreign.nil_val":    "",
	}
	for k, w := range want {
		if got := layer.Values[k]; got != w {
			t.Errorf("Values[%q] = %q, want %q", k, got, w)
		}
	}
	if _, ok := layer.Lists["foreign.items"]; !ok {
		t.Errorf("expected foreign.items in Lists, got %+v", layer.Lists)
	}
}

func TestParseConfigErrors(t *testing.T) {
	cases := []struct {
		name string
		doc  string
		want string
	}{
		{"duplicate key", "a.b: 1\na.b: 2\n", "already set"},
		{"duplicate multiline", "a.b: 1\na.b: \"2\n  3\"\n", "already set"},
		{"unclosed quote before next key", "a.b: \"hello\nc.d: \"world\"\n", "line 2"},
		{"unclosed quote at EOF", "a.b: \"never closed\n", "line 1"},
		{"trailing junk after quote", "a.b: \"first\n  second\" junk\n", "line 2"},
		{"cr-only line endings", "a.b: 1\rc.d: 2\r", "line 1"},
		{"missing colon", "just a bare word\n", "no \":\" found"},
		{"empty key", ": value\n", "key is empty"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			_, err := ParseConfigLayer(strings.NewReader(tc.doc))
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("got %v, want substring %q", err, tc.want)
			}
		})
	}
}

func TestFlowMappingAndBlockListUnderOwnedNamespaceRefused(t *testing.T) {
	loadDoc := func(doc string) error {
		r := newTestRegistry(t)
		p := filepath.Join(t.TempDir(), "config.yaml")
		if err := os.WriteFile(p, []byte(doc), 0o644); err != nil {
			t.Fatal(err)
		}
		_, err := LoadConfigFile(r, p)
		return err
	}

	if err := loadDoc("gate: {mode: off}\n"); err == nil || !strings.Contains(err.Error(), "(line 1)") {
		t.Fatalf("flow mapping under owned namespace must be refused with line, got %v", err)
	}
	if err := loadDoc("ui:\n  theme:\n    - a\n    - b\n"); err == nil || !strings.Contains(err.Error(), "line 3") {
		t.Fatalf("block list under scalar flag must be refused with line, got %v", err)
	}
	if err := loadDoc("gate: {}\nforeign:\n  - a\n  - b\n"); err != nil {
		t.Fatalf("empty owned section and foreign list must be allowed, got %v", err)
	}
}

func TestLoadConfigFileMissingReturnsFalseNil(t *testing.T) {
	r := newTestRegistry(t)
	present, err := LoadConfigFile(r, filepath.Join(t.TempDir(), "does-not-exist.yaml"))
	if present || err != nil {
		t.Fatalf("missing file: present=%v err=%v, want false, nil", present, err)
	}
	present, err = LoadConfigFile(r, "")
	if present || err != nil {
		t.Fatalf("empty path: present=%v err=%v, want false, nil", present, err)
	}
}

func FuzzParseConfig(f *testing.F) {
	for _, seed := range []string{
		"gate:\n  mode: strict\n",
		"a.b: \"unclosed\nc.d: 1\n",
		"a: 1\rb: 2\r",
		"gate: {mode: off}\n",
		"k:\n  - a\n",
		"\ufeffa: 1\n",
	} {
		f.Add(seed)
	}
	f.Fuzz(func(t *testing.T, doc string) {
		layer, err := ParseConfigLayer(strings.NewReader(doc))
		if err != nil {
			return
		}
		for k, v := range layer.Values {
			if strings.ContainsRune(v, '\r') || strings.ContainsRune(k, '\r') {
				t.Fatalf("accepted a bare CR in %q=%q", k, v)
			}
			if _, ok := layer.Lines[k]; !ok {
				t.Fatalf("key %q has no line", k)
			}
		}
	})
}
