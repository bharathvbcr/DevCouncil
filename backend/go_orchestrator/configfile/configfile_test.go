package configfile

import (
	"strings"
	"testing"
)

func TestParseConfigFlatAndNested(t *testing.T) {
	doc := `
# Comment
harness.posture: strict
policy:
  file:
    mode: advisory # inline comment
  hard_rules.enabled: true
grants:
  agent:
    max_ttl: "10m"
`
	vals, err := ParseConfig(strings.NewReader(doc))
	if err != nil {
		t.Fatalf("ParseConfig: %v", err)
	}
	want := map[string]string{
		"harness.posture":           "strict",
		"policy.file.mode":          "advisory",
		"policy.hard_rules.enabled": "true",
		"grants.agent.max_ttl":      "10m",
	}
	for k, w := range want {
		if got := vals[k]; got != w {
			t.Errorf("vals[%q] = %q, want %q", k, got, w)
		}
	}
}

func TestParseConfigRejectsDuplicateKeys(t *testing.T) {
	cases := []struct {
		name string
		doc  string
	}{
		{
			name: "flat duplicate",
			doc:  "harness.posture: strict\nharness.posture: yolo\n",
		},
		{
			name: "multiline quoted duplicate",
			doc:  "harness.posture: strict\nharness.posture: \"yolo\n\"\n",
		},
		{
			name: "nested duplicate",
			doc:  "harness:\n  posture: strict\nharness.posture: dev\n",
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if _, err := ParseConfigLayer(strings.NewReader(tc.doc)); err == nil {
				t.Fatalf("expected duplicate key error for %q", tc.doc)
			}
		})
	}
}

func TestParseConfigLayerTracksLinesAndLists(t *testing.T) {
	doc := "gates:\n  mode:\n    - enforce\npolicy.file.mode: advisory\n"
	layer, err := ParseConfigLayer(strings.NewReader(doc))
	if err != nil {
		t.Fatalf("ParseConfigLayer: %v", err)
	}
	if line := layer.Lists["gates.mode"]; line != 3 {
		t.Errorf("Lists[gates.mode] = %d, want 3", line)
	}
	if line := layer.Lines["policy.file.mode"]; line != 4 {
		t.Errorf("Lines[policy.file.mode] = %d, want 4", line)
	}
}

func TestParseConfigRejectsBareCR(t *testing.T) {
	if _, err := ParseConfigLayer(strings.NewReader("harness.posture: strict\rpolicy.file.mode: off")); err == nil {
		t.Fatal("expected bare CR error")
	}
}
