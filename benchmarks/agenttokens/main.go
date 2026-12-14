// Command agenttokens measures coding agent effectiveness, verdict
// calibration, wall time, tokens, and cost across paired arms on real
// multi-language repositories using only shipped native Go and Rust binaries.
//
// Supported study modes:
//
//   - Paired A/B/C effectiveness (-arms A,B,C -reps 3):
//     Arm A: raw agent with terse prompt (baseline, no DevCouncil).
//     Arm B: native devmap + devcouncil verify + dcverify loop.
//     Arm C: raw agent with elaborated prompt control (no DevCouncil).
//
//   - Paired token study (-arms V,D,P / V,E,F):
//     Arm V: vanilla Claude Code; Arms D/P/E/F: DevMap quickstart/plugin builds.
//
//     agenttokens prepare  [-tasks ids] [-force]
//     agenttokens smoke    -model claude-haiku-5-5
//     agenttokens validate [-tasks ids] [-times 3]
//     agenttokens run      -tag NAME [-tasks ids] [-reps 3] [-cap-usd 75]
//     agenttokens analyze  -tag NAME
//     agenttokens launch   SPEC.json        (internal: exec claude in a clean env)
package main

import (
	"flag"
	"fmt"
	"os"
	"strings"
)

func main() {
	if len(os.Args) < 2 {
		fmt.Fprintln(os.Stderr, "usage: agenttokens prepare|smoke|validate|run|analyze|launch ...")
		os.Exit(2)
	}
	cmd, args := os.Args[1], os.Args[2:]
	var err error
	switch cmd {
	case "launch":
		if len(args) != 1 {
			err = fmt.Errorf("usage: agenttokens launch SPEC.json")
			break
		}
		err = launch(args[0])
	case "prepare", "smoke", "validate", "run", "analyze":
		fs := flag.NewFlagSet(cmd, flag.ExitOnError)
		c := defaultConfig()
		c.bind(fs)
		tasks := fs.String("tasks", "", "comma-separated task ids (default: all)")
		_ = fs.Parse(args)
		c.only = splitList(*tasks)
		switch cmd {
		case "prepare":
			err = cmdPrepare(c)
		case "smoke":
			err = cmdSmoke(c)
		case "validate":
			err = cmdValidate(c)
		case "run":
			err = cmdRun(c)
		case "analyze":
			err = cmdAnalyze(c)
		}
	default:
		err = fmt.Errorf("unknown command %q", cmd)
	}
	if err != nil {
		fmt.Fprintln(os.Stderr, "agenttokens:", err)
		os.Exit(1)
	}
}

func splitList(s string) []string {
	var out []string
	for _, p := range strings.Split(s, ",") {
		if p = strings.TrimSpace(p); p != "" {
			out = append(out, p)
		}
	}
	return out
}
