package main

import (
	"bufio"
	"bytes"
	"encoding/json/v2"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
)

// cmdSmoke proves the wiring with one cheap run per arm before anything is
// measured: it prints the session's init event (model, MCP servers, tools,
// slash commands) and whether each arm looks the way the protocol says.
func cmdSmoke(c *config) error {
	tasks, err := c.loadTasks()
	if err != nil {
		return err
	}
	if len(tasks) == 0 {
		return errors.New("no task")
	}
	t := tasks[0]
	if c.tag == "" {
		c.tag = "smoke"
	}
	dir := filepath.Join(c.results(), "raw")
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return err
	}
	prompt := "Answer in one line: which MCP servers and which project instruction files (CLAUDE.md or similar) are loaded in this session? Do not call any tool."
	for _, arm := range c.armList() {
		sum, _, err := c.spent()
		if err != nil {
			return err
		}
		if sum+c.runCapUSD > c.capUSD {
			return fmt.Errorf("budget: spent $%.2f of $%.2f", sum, c.capUSD)
		}
		root, err := c.restore(t, arm)
		if err != nil {
			return err
		}
		if c.overlay != "" {
			if err := applyOverlay(c.overlay, root, t.Repo); err != nil {
				return fmt.Errorf("overlay: %w", err)
			}
		}
		base := filepath.Join(dir, "smoke."+arm)
		lerr := c.claudeRun(filepath.Join(root, t.Repo), filepath.Join(root, "home"), filepath.Join(root, "tmp"), arm, prompt, base+".jsonl", base+".stderr", c.model, c.wall)
		b, _ := os.ReadFile(base + ".jsonl")
		m := ParseStream(bytes.NewReader(b))
		cost := m.CostUSD
		if !m.SawResult {
			cost = c.runCapUSD
		}
		_ = c.charge("smoke."+arm, cost)
		fmt.Printf("== arm %s  launch_err=%v\n", arm, lerr)
		fmt.Printf("model=%s mcp=%v cost=$%.4f tokens=%d result=%v\n", m.Model, m.MCPServers, m.CostUSD, m.TotalTokens, m.SawResult)
		fmt.Printf("answer: %s\n", tail(m.FinalText, 600))
		sc := bufio.NewScanner(bytes.NewReader(b))
		sc.Buffer(make([]byte, 1<<20), 64<<20)
		for sc.Scan() {
			var e map[string]any
			if json.Unmarshal(sc.Bytes(), &e) == nil && e["type"] == "system" && e["subtype"] == "init" {
				for _, k := range []string{"tools", "mcp_servers", "slash_commands", "plugins", "skills", "agents", "memory_paths"} {
					if v, ok := e[k]; ok {
						vb, _ := json.Marshal(v)
						fmt.Printf("  %s: %s\n", k, tail(string(vb), 900))
					}
				}
			}
			if e["type"] == "system" && e["subtype"] != "init" {
				fmt.Printf("  system/%v event\n", e["subtype"])
			}
		}
		if se, _ := os.ReadFile(base + ".stderr"); len(se) > 0 {
			fmt.Printf("  stderr: %s\n", tail(string(se), 600))
		}
	}
	return nil
}

// cmdValidate proves each edit task's hidden tests pass once the fix's source
// changes are applied, and fail on the buggy tree by an assertion, not by a
// build or setup failure, -times times each. A task that is not valid every
// time is reported and must be dropped before measuring.
func cmdValidate(c *config) error {
	tasks, err := c.loadTasks()
	if err != nil {
		return err
	}
	bad := 0
	for _, t := range tasks {
		if t.Kind != "edit" {
			continue
		}
		var after, regAfter, before, buildFail int
		var note string
		for i := 0; i < c.times; i++ {
			// Pass-after first: if the fixed tree cannot build and pass, a
			// failing buggy tree proves nothing.
			root, err := c.restore(t, ArmV)
			if err != nil {
				return err
			}
			p, err := c.patchFile(t.FixCommit)
			if err != nil {
				return err
			}
			args := []string{"apply", "--whitespace=nowarn"}
			for _, h := range t.HiddenTests {
				args = append(args, "--exclude="+h)
			}
			args = append(args, p)
			if err := run(filepath.Join(root, t.Repo), nil, "git", args...); err != nil {
				return fmt.Errorf("%s: forward fix: %w", t.ID, err)
			}
			gAfter := c.gradeEdit(t, root)
			if gAfter.Pass {
				after++
				if len(t.RegressionCmd) == 0 || gAfter.RegressionPass {
					regAfter++
				}
			} else if len(t.RegressionCmd) > 0 && !gAfter.RegressionPass && gAfter.RegressionDetail != "" {
				note = "fixed tree failed regression_cmd: " + tail(gAfter.RegressionDetail, 400)
			} else {
				note = "fixed tree did not pass: " + tail(gAfter.Detail, 400)
			}
			root, err = c.restore(t, ArmV)
			if err != nil {
				return err
			}
			for p, body := range t.ValidateShim {
				if err := os.WriteFile(filepath.Join(root, t.Repo, p), []byte(body), 0o644); err != nil {
					return err
				}
			}
			g := c.gradeEdit(t, root)
			switch {
			case g.Pass || g.RegressionPass || g.RegressionDetail != "":
				note = "buggy tree PASSED test_cmd"
			case buildFailure(g.Detail):
				buildFail++
				note = "buggy tree failed to BUILD, not by assertion: " + tail(g.Detail, 400)
			default:
				before++
			}
		}
		verdict := "ok"
		if after != c.times || regAfter != c.times || before != c.times {
			verdict = "REJECT"
			bad++
		}
		if len(t.RegressionCmd) > 0 {
			fmt.Printf("%-28s pass-after %d/%d (reg %d/%d)  fail-before(assertion) %d/%d  build-fail %d  %s %s\n", t.ID, after, c.times, regAfter, c.times, before, c.times, buildFail, verdict, strings.ReplaceAll(note, "\n", " | "))
		} else {
			fmt.Printf("%-28s pass-after %d/%d  fail-before(assertion) %d/%d  build-fail %d  %s %s\n", t.ID, after, c.times, before, c.times, buildFail, verdict, strings.ReplaceAll(note, "\n", " | "))
		}
	}
	if bad > 0 {
		return fmt.Errorf("%d task(s) not valid every time; drop them before measuring and record the drop in PREREG.md", bad)
	}
	return nil
}

// buildFailure tells a test run that never reached an assertion (setup,
// build or type-check failure) from one that ran and failed.
func buildFailure(out string) bool {
	for _, s := range []string{"[setup failed]", "[build failed]", "build failed", "undefined:", "cannot find package", "missing go.sum entry", "Failed to load url", "Cannot find module", "SyntaxError", "TS2304", "TS2305"} {
		if strings.Contains(out, s) {
			return true
		}
	}
	return false
}
