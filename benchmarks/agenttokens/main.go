// Command agenttokens measures the tokens and dollars a coding agent spends on
// the same task with and without DevCouncil installed.
//
// Arm V is headless Claude Code on a tree with every agent instruction file
// and DevCouncil artifact removed, an empty config dir and a PATH without any
// DevCouncil binary. Arm D is the same tree after DevCouncil's documented
// install (devmap build --manifest --guides; devmap integrate claude) under
// its own empty HOME. Nothing else differs: same Claude Code binary, model,
// prompt, flags and toolchain. See PREREG.md for the protocol.
//
//	agenttokens prepare  [-tasks ids] [-force]
//	agenttokens smoke    -model claude-haiku-5-5
//	agenttokens validate [-tasks ids] [-times 3]
//	agenttokens run      -tag NAME [-tasks ids] [-reps 3] [-cap-usd 75]
//	agenttokens analyze  -tag NAME
//	agenttokens launch   SPEC.json        (internal: exec claude in a clean env)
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
		fmt.Fprintln(os.Stderr, "agenttokens: DEPRECATED — DevMap lift evaluation has moved to bharathvbcr/Manvi (manvi/cmd/manvibench --devmap-mode=off|on); see docs/research/devmap-agent-lift.md")
		fs := flag.NewFlagSet(cmd, flag.ExitOnError)
		c := defaultConfig()
		c.bind(fs)
		tasks := fs.String("tasks", "", "comma-separated task ids (default: all)")
		_ = fs.Parse(args)
		c.only = splitList(*tasks)
		if err = c.checkArms(); err != nil {
			break
		}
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
