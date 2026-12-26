package prgate

import (
	"encoding/xml"
	"errors"
	"io"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"testing"
)

var (
	assetURLRE   = regexp.MustCompile(`(?i)https?://|//|data:|javascript:|file:`)
	assetCSSRE   = regexp.MustCompile(`(?i)@import|url\(\s*["']?[^#"')\s]`)
	assetMotion  = regexp.MustCompile(`@media\s*\(\s*prefers-reduced-motion\s*:\s*reduce\s*\)`)
	assetEscapes = regexp.MustCompile(`\\[0-9A-Fa-f]`)
)

// TestProgressAssets checks the drawings a progress comment links to. GitHub
// shows them as images, so they must be complete in themselves and inert.
func TestProgressAssets(t *testing.T) {
	dir := filepath.Join("..", "..", "..", "..", "docs", "assets", "pr-review", "v1")
	for _, name := range []string{
		"gate-working-dark.svg", "gate-working-light.svg",
		"agent-working-dark.svg", "agent-working-light.svg",
	} {
		t.Run(name, func(t *testing.T) {
			raw, err := os.ReadFile(filepath.Join(dir, name))
			if err != nil {
				t.Fatalf("a progress comment links to this file: %v", err)
			}
			for _, problem := range assetProblems(raw) {
				t.Error(problem)
			}
			// The comment picks the image by stage; make sure it can pick this one.
			current := StageMap
			if strings.HasPrefix(name, "agent") {
				current = StageAgent
			}
			s := workingState()
			s.Current = current
			if !strings.Contains(mustRenderProgress(t, s), "/docs/assets/pr-review/v1/"+name+`"`) {
				t.Error("no progress comment links to this file")
			}
		})
	}
}

func assetProblems(raw []byte) []string {
	var problems []string
	if len(raw) > 16<<10 {
		problems = append(problems, "larger than 16 KB")
	}
	if !assetMotion.Match(raw) {
		problems = append(problems, "no prefers-reduced-motion rule")
	}
	text := map[string]string{} // element name -> its first non-empty text
	depth := 0
	var stack []string
	dec := xml.NewDecoder(strings.NewReader(string(raw)))
	for {
		tok, err := dec.Token()
		if errors.Is(err, io.EOF) {
			break
		}
		if err != nil {
			return append(problems, "not well-formed XML: "+err.Error())
		}
		switch tok := tok.(type) {
		case xml.StartElement:
			name := strings.ToLower(tok.Name.Local)
			if depth == 0 && (name != "svg" || tok.Name.Space != "http://www.w3.org/2000/svg") {
				problems = append(problems, "root is not an SVG element in the SVG namespace")
			}
			switch name {
			case "script", "foreignobject", "iframe", "image", "a", "link", "audio", "video":
				problems = append(problems, "has a <"+name+"> element")
			}
			for _, attr := range tok.Attr {
				key := strings.ToLower(attr.Name.Local)
				if key == "xmlns" || strings.EqualFold(attr.Name.Space, "xmlns") {
					continue
				}
				if strings.HasPrefix(key, "on") {
					problems = append(problems, "has an event attribute "+key)
				}
				if key == "href" && !strings.HasPrefix(attr.Value, "#") {
					problems = append(problems, "has an external href")
				}
				problems = append(problems, assetTextProblems(attr.Value)...)
			}
			stack = append(stack, name)
			depth++
		case xml.EndElement:
			stack = stack[:len(stack)-1]
			depth--
		case xml.CharData:
			problems = append(problems, assetTextProblems(string(tok))...)
			if depth > 0 {
				if s := strings.TrimSpace(string(tok)); s != "" && text[stack[depth-1]] == "" {
					text[stack[depth-1]] = s
				}
			}
		case xml.Directive:
			problems = append(problems, "has a DOCTYPE or other directive")
		case xml.ProcInst:
			if tok.Target != "xml" {
				problems = append(problems, "has a processing instruction "+tok.Target)
			}
		}
	}
	if text["title"] == "" || text["desc"] == "" {
		problems = append(problems, "needs both a <title> and a <desc>")
	}
	if !strings.Contains(text["style"], "@keyframes") {
		problems = append(problems, "is not animated with CSS @keyframes")
	}
	return problems
}

func assetTextProblems(s string) []string {
	var problems []string
	if m := assetURLRE.FindString(s); m != "" {
		problems = append(problems, "refers to something outside the file: "+m)
	}
	if m := assetCSSRE.FindString(s); m != "" {
		problems = append(problems, "loads CSS or a resource: "+m)
	}
	// A CSS escape can spell any of the above so that it is not recognised.
	if assetEscapes.MatchString(s) {
		problems = append(problems, "uses a CSS escape")
	}
	return problems
}

// TestProgressAssetProblems shows that the check above can fail.
func TestProgressAssetProblems(t *testing.T) {
	const good = `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1 1"><title>T</title><desc>D</desc>` +
		`<style>@keyframes p{to{opacity:0}} @media (prefers-reduced-motion: reduce){*{animation:none}} .a{fill:url(#g)}</style><g/></svg>`
	if problems := assetProblems([]byte(good)); len(problems) != 0 {
		t.Fatalf("good asset rejected: %q", problems)
	}
	for name, edit := range map[string][2]string{
		"script":        {"<g/>", "<script>1</script>"},
		"foreignObject": {"<g/>", "<foreignObject/>"},
		"event":         {"<g/>", `<g onload="x()"/>`},
		"image":         {"<g/>", `<image href="#a"/>`},
		"external use":  {"<g/>", `<use href="x.svg#a"/>`},
		"xlink":         {"<g/>", `<use xmlns:xlink="http://www.w3.org/1999/xlink" xlink:href="https://e.x/a"/>`},
		"css url":       {"url(#g)", "url(https://e.x/a)"},
		"css file":      {"url(#g)", "url('a.png')"},
		"import":        {"@keyframes p", `@import "a.css";@keyframes p`},
		"css escape":    {"url(#g)", `u\72l(x)`},
		"style attr":    {"<g/>", `<g style="fill:url(//e.x/a)"/>`},
		"no motion":     {"prefers-reduced-motion", "prefers-color-scheme"},
		"no animation":  {"@keyframes", "@supports"},
		"no title":      {"<title>T</title>", ""},
		"empty desc":    {"<desc>D</desc>", "<desc/>"},
		"doctype":       {"<svg", "<!DOCTYPE svg><svg"},
		"malformed":     {"<g/>", "<g>"},
		"too large":     {"<g/>", "<g>" + strings.Repeat(" ", 16<<10) + "</g>"},
	} {
		if edited := strings.Replace(good, edit[0], edit[1], 1); edited == good || len(assetProblems([]byte(edited))) == 0 {
			t.Errorf("%s: not reported", name)
		}
	}
}
