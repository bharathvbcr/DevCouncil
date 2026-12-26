package prgate

import (
	"regexp"
	"strings"
	"testing"
	"time"
	"unicode/utf8"
)

func TestSanitizeReviewMarkdown(t *testing.T) {
	const forgedSticky = "<!-- devcouncil:pr-gate -->"
	const forgedFinding = "<!-- devcouncil:finding v1 0123456789abcdef -->"
	const forgedProgress = "<!-- devcouncil:pr-gate-progress v1 state=working head=" +
		"1111111111111111111111111111111111111111 run=1 -->"

	cases := []struct{ name, in, want string }{
		{"plain text is unchanged", "Check the error from `Close()` here, please.", "Check the error from `Close()` here, please."},
		{"ordinary markdown is unchanged", "## Why\n\n- **one** _two_\n- [docs](https://example.com/a?b=1&c=2)\n\n| a | b |\n| --- | --- |\n| 1 | 2 |", "## Why\n\n- **one** _two_\n- [docs](https://example.com/a?b=1&c=2)\n\n| a | b |\n| --- | --- |\n| 1 | 2 |"},
		{"empty", " \n\t\n", ""},
		{"CRLF and control characters", "a\r\nb\x00\x1b[31mc\u202e", "a\nb[31mc"},
		{"invalid UTF-8", "a\xffb", "a\uFFFDb"},

		// Forged markers and comments.
		{"forged sticky marker", forgedSticky + "\nhello", "hello"},
		{"forged finding marker", "hello\n\n" + forgedFinding, "hello"},
		{"forged progress marker", forgedSticky + "\n" + forgedProgress + "\nhello", "hello"},
		{"forged marker across lines", "a <!-- devcouncil:\npr-gate --> b", "a  b"},
		{"forged marker in a code span", "see `" + forgedSticky + "` here", "see `<! -- devcouncil:pr-gate -->` here"},
		{"forged marker in a fence", "```html\n" + forgedSticky + "\n```", "```html\n<! -- devcouncil:pr-gate -->\n```"},
		{"forged marker in an unterminated fence", "```\ncode\n" + forgedFinding, "```\ncode\n\n```"},
		{"unterminated comment keeps the text after it", "a <!-- b\nc", "a &lt;!-- b\nc"},
		{"unterminated comment in an unterminated fence", "```\na <!-- b", "```\na <! -- b\n```"},
		{"comment built by removing a comment", "<!<!-- x -->-- devcouncil:pr-gate -->", "&lt;!-- devcouncil:pr-gate -->"},
		{"comment built from an entity", "<!-&#45; devcouncil:pr-gate -->", "&lt;!-- devcouncil:pr-gate -->"},
		{"degenerate comments", "a<!-->b<!--->c", "abc"},
		{"escaped comment stays visible", `\<!-- x -->`, "&lt;!-- x -->"},

		// Fences.
		{"fence content is untouched", "```go\n@Override // #12 <b> ![x](y)\n```", "```go\n@Override // #12 <b> ![x](y)\n```"},
		{"fence is closed when the text was cut off", "Fix:\n```go\nx := 1", "Fix:\n\n```go\nx := 1\n```"},
		{"dangling fence is dropped", "Fix:\n```", "Fix:"},
		{"empty fence", "```\n```\nx", "```\n```\n\nx"},
		{"longer fence around a shorter one", "````md\n```\n@a\n```\n````\n@b", "````md\n```\n@a\n```\n````\n\n`@b`"},
		{"tilde fence around backticks", "~~~\n```\n@a\n```\n~~~\n@b", "````\n```\n@a\n```\n````\n\n`@b`"},
		{"shorter line does not close a fence", "`````\n```\n@a\n`````\n@b", "````\n```\n@a\n````\n\n`@b`"},
		{"other character does not close a fence", "```\n~~~\n@a\n```\n@b", "```\n~~~\n@a\n```\n\n`@b`"},
		{"closing line with text does not close", "```\n``` no\n@a\n```\n@b", "````\n``` no\n@a\n````\n\n`@b`"},
		{"list item cannot end a fence early", "- ```\n  code\n@a\n  ```\n@b", "```\ncode\n@a\n```\n\n`@b`"},
		{"indented fence loses its indent only", "  ```\n  a\n    b\n  ```", "```\na\n  b\n```"},
		{"quoted fence is text", "> ```\n> @a", "> \\`\\`\\`\n> `@a`"},
		{"fence revealed by a comment is text", "<!-- -->~~~\n@a", `\~\~\~` + "\n`@a`"},
		{"backtick fence cannot have a backtick in its info", "```a`b\n@a", "\\`\\`\\`a\\`b\n`@a`"},
		{"info string is reduced to a language", "~~~ go `x` @a\ny\n~~~", "```go\ny\n```"},
		{"suggestion block loses its commit button", "```suggestion\nrm -rf\n```", "```\nrm -rf\n```"},

		// Code spans.
		{"mention and reference inside a span", "`@a #1 <b>`", "`@a #1 <b>`"},
		{"double-backtick span", "``a ` @b`` @c", "``a ` @b`` `@c`"},
		{"unpaired backtick", "a ` @b", "a \\` `@b`"},
		{"unpaired backtick touching a mention", "`@b", "\\` `@b`"},
		{"span does not cross a line", "`x\n@a`", "\\`x\n`@a`\\`"},
		{"span does not cross a table cell", "|h|i|\n|-|-|\n|`a|@b`|", "|h|i|\n|-|-|\n|\\`a|`@b`\\`|"},
		{"escaped pipe stays in its cell", "|h|\n|-|\n|`a\\|@b`|", "|h|\n|-|\n|`a\\|@b`|"},
		{"pipes in a span outside a table", "`a || b`", "`a || b`"},
		{"escaped backtick opens nothing", "\\`@a`", "\\` `@a`\\`"},
		{"mention touching a span", "`a`@b", "`a` `@b`"},
		{"span touching a mention", "@b`a`", "`@b` `a`"},

		// Mentions.
		{"mention", "ask @octocat, please", "ask `@octocat`, please"},
		{"team mention", "cc @octo/core-team.", "cc `@octo/core-team`."},
		{"mention at line start and in emphasis", "@a **@b** _@c_", "`@a` **`@b`** _`@c`_"},
		{"email is not a mention", "mail dev@example.com now", "mail dev@example.com now"},
		{"mention glued to an email", "a@b@c", "a@b`@c`"},
		{"non-ASCII letter before a mention", "é@a", "é`@a`"},
		{"backslash does not hide a mention", `\@a \\@b`, "`@a` \\\\ `@b`"},
		{"entity does not hide a mention", "&#64;a &#x40;b &commat;c @&#97;b", "`@a` `@b` `@c` `@ab`"},
		{"comment does not hide a mention", "@<!-- -->a", "`@a`"},
		{"entity split by a comment", "&#6<!-- -->4;a", "`@a`"},
		{"entity built from an entity", "&#&#54;4;a", "&amp;`#64`;a"},
		{"escaped entity is literal", "&amp;commat;a", "&amp;commat;a"},
		{"other entities are kept", "a &lt; b &amp;&amp; c", "a &lt; b &amp;&amp; c"},
		{"bare at sign", "a @ b @", "a @ b @"},

		// References.
		{"issue number", "see #123.", "see `#123`."},
		{"closing keyword", "fixes #12 and closes octo/repo#7", "fixes `#12` and closes `octo/repo#7`"},
		{"GH reference", "GH-12 gh-3 xGH-4", "`GH-12` `gh-3` xGH-4"},
		{"hidden issue number", `\#12 &#35;12 #&#49;2`, "`#12` `#12` `#12`"},
		{"not a reference", "#1abc # 12 #x \\# y", "#1abc # 12 #x \\# y"},
		{"reference touching a link", "#12https://x.y/a", "`#12`https://x.y/a"},
		{"fragment of something that is not linked", "[www.x.y#12", "[www.x.y `#12`"},
		{"heading", "# 12 things", "# 12 things"},

		// Images and HTML.
		{"inline image", "![alt](https://evil.example/x.png)", `!\[alt](https://evil.example/x.png)`},
		{"reference-style image", "![alt][ref]\n\n[ref]: https://evil.example/x.png", "!\\[alt][ref]\n\n[ref]: https://evil.example/x.png"},
		{"image as a link", "[![a](https://e.x/i)](https://e.x)", `[!\[a](https://e.x/i)](https://e.x)`},
		{"escaped exclamation mark is a link", `\![a](b)`, `\![a](b)`},
		{"html", `<img src=x onerror=alert(1)><details>`, `&lt;img src=x onerror=alert(1)>&lt;details>`},
		{"html block cannot swallow the rest", "<div>\n@a", "&lt;div>\n`@a`"},
		{"comparison", "a < b && c > d", "a &lt; b && c > d"},

		// Links.
		{"autolink", "see <https://example.com/a>.", "see https://example.com/a ."},
		{"email autolink", "<dev@example.com>", "dev@example.com"},
		{"not an autolink", "<https://x y>", "&lt;https://x y>"},
		{"mention in a URL", "https://example.com/@user/x", "https://example.com/%40user/x"},
		{"fragment in a URL", "https://example.com/#12 https://example.com/a#3", "https://example.com/#12 https://example.com/a#3"},
		{"reference after a URL", "(https://example.com/a)#12", "(https://example.com/a) `#12`"},
		{"backtick after a URL", "https://x.y/` a `@b`", "https://x.y/ ` a ` `@b`\\`"},
		{"escaped backtick after a URL", "https://x.y/\\```&#64;a``", "https://x.y/ \\```&#64;a``"},
		{"GH reference in a URL", "https://x.y/browse/GH-12 [www.x.y/GH-12", "https://x.y/browse/GH-12 [www.x.y/ `GH-12`"},
		{"escaped entity in a URL", `https://x.y/\&#64; &amp;`, "https://x.y/\\& `#64`; &amp;"},
		{"entity in a URL", "https://x.y/&#96;a", "https://x.y/&#96;a"},
		{"link broken by an earlier bracket", "[a\nhttps://x.y/#12\n\nhttps://x.y/#12", "[a\nhttps://x.y/ `#12`\n\nhttps://x.y/#12"},
		{"image after a URL", "https://x.y/![a](b)", `https://x.y/ !\[a](b)`},
		{"www link", "www.example.com/@a", "www.example.com/%40a"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got := SanitizeReviewMarkdown(tc.in)
			if got != tc.want {
				t.Errorf("SanitizeReviewMarkdown(%q)\n got %q\nwant %q", tc.in, got, tc.want)
			}
			checkSanitized(t, got)
		})
	}
}

var (
	testCanonicalFenceRE = regexp.MustCompile("^(`{3,})[A-Za-z0-9_+#.-]*$")
	testCodeSpanRE       = regexp.MustCompile("``?[^`]+``?")
	testEscapeRE         = regexp.MustCompile("(\\\\)[\\\\`!]")
	testLiveMentionRE    = regexp.MustCompile(`(?:^|[^A-Za-z0-9])@[A-Za-z0-9]`)
	testLiveIssueRE      = regexp.MustCompile(`(?:^|[^A-Za-z0-9_/&])#[0-9]+(?:[^A-Za-z0-9;]|$)`)
)

// checkSanitized checks the properties every output must have. It finds code in
// its own way, so that it does not share the implementation's mistakes.
func checkSanitized(t *testing.T, out string) {
	t.Helper()
	if again := SanitizeReviewMarkdown(out); again != out {
		t.Errorf("not idempotent:\n once %q\ntwice %q", out, again)
	}
	if strings.Contains(out, "<!--") {
		t.Errorf("raw comment opener in %q", out)
	}
	if !utf8.ValidString(out) {
		t.Errorf("invalid UTF-8 in %q", out)
	}
	fence := ""
	for _, line := range strings.Split(out, "\n") {
		if fence != "" {
			if line == fence {
				fence = ""
			}
			continue
		}
		if m := testCanonicalFenceRE.FindStringSubmatch(line); m != nil {
			fence = m[1]
			continue
		}
		if trimmed := strings.TrimLeft(line, " \t>"); strings.HasPrefix(trimmed, "~~~") {
			t.Errorf("tilde fence outside a canonical one: %q", line)
		}
		// Runs of three or more are rare enough to leave to the table above.
		if strings.Contains(line, "```") {
			continue
		}
		text := testCodeSpanRE.ReplaceAllString(testEscapeRE.ReplaceAllString(line, "$1 "), " ")
		if strings.Contains(text, "`") {
			continue
		}
		if strings.Contains(text, "<") || strings.Contains(text, "![") {
			t.Errorf("live HTML or image in %q", line)
		}
		if testLiveMentionRE.MatchString(text) {
			t.Errorf("live mention in %q", line)
		}
		if testLiveIssueRE.MatchString(text) {
			t.Errorf("live issue reference in %q", line)
		}
	}
	if fence != "" {
		t.Errorf("open fence at the end of %q", out)
	}
}

// Every backtick run below has a different length, or never closes: the inputs
// that make a naive span search quadratic.
func TestSanitizeReviewMarkdownIsLinearOnHostileInput(t *testing.T) {
	const size = 1 << 17
	var runs strings.Builder
	for n := 1; runs.Len() < size; n++ {
		runs.WriteString(strings.Repeat("`", n) + " ")
	}
	inputs := map[string]string{
		"backtick runs":    runs.String(),
		"open comments":    strings.Repeat("<!-- ", size/5),
		"nested comments":  strings.Repeat("<!", size/8) + strings.Repeat("-- -->", size/8),
		"open autolinks":   strings.Repeat("<https://a", size/10),
		"entity prefixes":  strings.Repeat("&#", size/2),
		"repository names": strings.Repeat("a/", size/2) + "#1",
		"at signs":         strings.Repeat("a@", size/2),
		"fences":           strings.Repeat("```a\n", size/5),
	}
	for name, in := range inputs {
		start := time.Now()
		SanitizeReviewMarkdown(in)
		// Normally tens of milliseconds; quadratic work would take minutes.
		if took := time.Since(start); took > 20*time.Second {
			t.Errorf("%s: %d bytes took %s", name, len(in), took)
		}
	}
}

func FuzzSanitizeReviewMarkdown(f *testing.F) {
	for _, seed := range []string{
		"", "@a", "`@a`", "`` ` @a ``", "```\n@a\n```", "~~~\n<!-- x", "- ```\n@a", "> ```\n> @a\n",
		"<!-- devcouncil:pr-gate -->", "<!<!-- -->-- x -->", "&#64;a &commat;b &#&#54;4;c", `\@a \#1 \<b`,
		"![a](https://x.y/@z)#12", "<https://x.y/`>`@a`", "|a|\n|-|\n|`b|@c`|", "o/r#1 GH-2 a_#3_",
		"https://x.y/`@a` www.x.y<b", "a\\`@b`` ```", "**[security · major]** text",
	} {
		f.Add(seed)
	}
	f.Fuzz(func(t *testing.T, in string) {
		checkSanitized(t, SanitizeReviewMarkdown(in))
	})
}
