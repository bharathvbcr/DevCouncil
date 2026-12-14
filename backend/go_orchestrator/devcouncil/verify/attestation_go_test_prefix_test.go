package verify

import "testing"

// go test accepts every test flag with a test. prefix (go help testflag), so
// -test.run and -test.skip select a subset of tests exactly as -run and -skip
// do. A run filtered that way must not attest the whole package.
func TestCaptureCommandAttestationTreatsTestPrefixedGoFiltersAsFilters(t *testing.T) {
	const out = "--- PASS: TestSmoke (0.00s)\nPASS\n"
	for _, cmd := range []string{
		"go test -v -test.run=TestSmoke ./pkg/a",
		"go test -v -test.run TestSmoke ./pkg/a",
		"go test -v --test.run=TestSmoke ./pkg/a",
		"go test -v -test.skip=TestSlow ./pkg/a",
		"go test -v --test.skip TestSlow ./pkg/a",
	} {
		t.Run(cmd, func(t *testing.T) {
			att := captureCommandAttestation("", "", []commandExecution{{
				Command: cmd,
				Outcome: CommandOutcome{ExitCode: 0, Stdout: out},
			}})
			if got, ok := att.TargetStatus("TestSmoke"); !ok || got.Status != TestTargetPassed {
				t.Fatalf("node TestSmoke = %+v (ok=%v), want passed", got, ok)
			}
			if got, ok := att.TargetStatus("pkg/a"); ok && got.Status == TestTargetPassed {
				t.Fatalf("%q recorded whole package pkg/a as passed: %+v", cmd, got)
			}
		})
	}

	// A test.-prefixed flag that selects nothing keeps the package evidence.
	att := captureCommandAttestation("", "", []commandExecution{{
		Command: "go test -test.v ./pkg/a",
		Outcome: CommandOutcome{ExitCode: 0, Stdout: out},
	}})
	if got, ok := att.TargetStatus("pkg/a"); !ok || got.Status != TestTargetPassed {
		t.Fatalf("unfiltered pkg/a = %+v (ok=%v), want passed", got, ok)
	}
}

// go test -list prints the names of the tests matching its pattern and runs
// none of them, yet exits 0. Such a run, in any spelling, proves nothing about
// the packages it names and must not attest them.
func TestCaptureCommandAttestationGoTestListAttestsNoPackage(t *testing.T) {
	const out = "TestSmoke\nTestSlow\nok  \texample.com/pkg/a\t0.002s\n"
	for _, cmd := range []string{
		"go test -list . ./pkg/a",
		"go test -list=. ./pkg/a",
		"go test --list . ./pkg/a",
		"go test --list=. ./pkg/a",
		"go test -test.list . ./pkg/a",
		"go test -test.list=. ./pkg/a",
		"go test --test.list=. ./pkg/a",
		"go test -v -list 'Test.*' ./pkg/a ./pkg/b",
		"go test -v -list='.' ./pkg/a",
		`go test -v "-list=." ./pkg/a`,
		"go test -v -list=' ' ./pkg/a",
		"go test -v ./pkg/a -list",
	} {
		t.Run(cmd, func(t *testing.T) {
			att := captureCommandAttestation("", "", []commandExecution{{
				Command: cmd,
				Outcome: CommandOutcome{ExitCode: 0, Stdout: out},
			}})
			for _, pkg := range []string{"pkg/a", "pkg/b", "."} {
				if got, ok := att.TargetStatus(pkg); ok && got.Status == TestTargetPassed {
					t.Fatalf("%q ran no test but recorded %s as passed: %+v", cmd, pkg, got)
				}
			}
		})
	}
}

// go test -list with an empty pattern lists nothing and runs the tests as
// usual (checked against go 1.27: `go test -v -list= .` and `-test.list=`
// print RUN and PASS lines). Such a run attests its package and the tests it
// reports, like a run without -list.
func TestCaptureCommandAttestationGoTestEmptyListPatternIsANormalRun(t *testing.T) {
	const out = "=== RUN   TestSmoke\n--- PASS: TestSmoke (0.00s)\nPASS\nok  \texample.com/pkg/a\t0.002s\n"
	for _, cmd := range []string{
		"go test -v -list= ./pkg/a",
		"go test -v -test.list= ./pkg/a",
		"go test -v --list= ./pkg/a",
		"go test -v --test.list= ./pkg/a",
		"go test -v -list='' ./pkg/a",
		"go test -v -list '' ./pkg/a",
		`go test -v -list "" ./pkg/a`,
		`go test -v "-list=" ./pkg/a`,
	} {
		t.Run(cmd, func(t *testing.T) {
			if goTestArgsList(runnerStageFields(cmd)[2:]) {
				t.Fatalf("%q has an empty -list pattern and runs its tests, but was read as listing-only", cmd)
			}
			att := captureCommandAttestation("", "", []commandExecution{{
				Command: cmd,
				Outcome: CommandOutcome{ExitCode: 0, Stdout: out},
			}})
			if got, ok := att.TargetStatus("TestSmoke"); !ok || got.Status != TestTargetPassed {
				t.Fatalf("%q node TestSmoke = %+v (ok=%v), want passed", cmd, got, ok)
			}
			if got, ok := att.TargetStatus("pkg/a"); !ok || got.Status != TestTargetPassed {
				t.Fatalf("%q package pkg/a = %+v (ok=%v), want passed", cmd, got, ok)
			}
		})
	}
}

// The shell reads each word once: single quotes are literal, double quotes
// keep their backslash rules, a backslash outside quotes escapes the next
// character, and adjacent parts concatenate. A quote character that survives
// that reading is a literal pattern character, so the pattern is not empty and
// go only lists. Every row records what go 1.27 did when the command was run
// through /bin/sh -c in a module with two tests ("ran": RUN and PASS lines;
// "listed": test names or only the ok line, no test run).
func TestGoTestArgsListReadsEachWordOnceLikeTheShell(t *testing.T) {
	for _, tc := range []struct {
		cmd      string
		wantList bool
	}{
		// Real go: listed (pattern is two apostrophes; only the ok line).
		{`go test -v "-list=''" ./pkg/a`, true},
		{`go test -v '-list=""' ./pkg/a`, true},
		{`go test -v -list='""' ./pkg/a`, true},
		{`go test -v -list="''" ./pkg/a`, true},
		{`go test -v -list=\"\" ./pkg/a`, true},
		{`go test -v -list=\'\' ./pkg/a`, true},
		{`go test -v -list '""' ./pkg/a`, true},
		{`go test -v -list "''" ./pkg/a`, true},
		{`go test -v -list \"\" ./pkg/a`, true},
		{`go test -v -list="\"\"" ./pkg/a`, true},
		// Real go: listed (a one-space pattern); the word was cut at the space.
		{`go test -v "-list= " ./pkg/a`, true},
		{`go test -v -list=\  ./pkg/a`, true},
		// Real go: ran (with X unset), but an expansion is not a reading this
		// check can bound, so it is taken as listing.
		{`go test -v -list=$X ./pkg/a`, true},
		{`go test -v -list="$X" ./pkg/a`, true},
		{"go test -v -list=`true` ./pkg/a", true},
		{`go test -v -list=$(true) ./pkg/a`, true},
		{`go test -v -l$X ./pkg/a`, true},
		// Unterminated or cut quotes are not bounded either.
		{`go test -v "-list=`, true},
		{`go test -v -li"st= x" ./pkg/a`, true},
		// Real go: ran (the reading is an empty pattern).
		{`go test -v -list= ./pkg/a`, false},
		{`go test -v -list='' ./pkg/a`, false},
		{`go test -v -list="" ./pkg/a`, false},
		{`go test -v -list=''"" ./pkg/a`, false},
		{`go test -v -list='''' ./pkg/a`, false},
		{`go test -v "-list=" ./pkg/a`, false},
		{`go test -v -l''ist= ./pkg/a`, false},
		{`go test -v -li"st"= ./pkg/a`, false},
		{`go test -v -li"st=" ./pkg/a`, false},
		{`go test -v '-list'= ./pkg/a`, false},
		{`go test -v -list '' ./pkg/a`, false},
		{`go test -v -list "" ./pkg/a`, false},
		// No -list at all, with an expansion elsewhere: not a listing run.
		{`go test -v -count=$N ./pkg/a`, false},
	} {
		if got := goTestArgsList(runnerStageFields(tc.cmd)[2:]); got != tc.wantList {
			t.Errorf("goTestArgsList(%q) = %v, want %v", tc.cmd, got, tc.wantList)
		}
	}
}

// When -list is given more than once, go 1.27 uses the last one, in every
// spelling pair, in the '=' and the next-word form, before and after the
// package and after -args: an empty last pattern runs the tests and a
// non-empty one only lists. Rows record what go 1.27 did through /bin/sh -c.
func TestGoTestArgsListLastOccurrenceWins(t *testing.T) {
	for _, tc := range []struct {
		cmd      string
		wantList bool
	}{
		// Real go: ran.
		{`go test -v -list=. -test.list= ./pkg/a`, false},
		{`go test -v -list=. --list= ./pkg/a`, false},
		{`go test -v -list=. --test.list= ./pkg/a`, false},
		{`go test -v -list . -list '' ./pkg/a`, false},
		{`go test -v --list . --list '' ./pkg/a`, false},
		{`go test -v -test.list . -test.list '' ./pkg/a`, false},
		{`go test -v --test.list . --test.list '' ./pkg/a`, false},
		{`go test -v -list . --test.list= ./pkg/a`, false},
		{`go test -v -list=. ./pkg/a -list=`, false},
		{`go test -v ./pkg/a -list=. -list=`, false},
		{`go test -v -list=. ./pkg/a -args -test.list=`, false},
		{`go test -v -list=. ./pkg/a --args -test.list=`, false},
		{`go test -v ./pkg/a -args -test.list=. -test.list=`, false},
		{`go test -v ./pkg/a -args -test.list . -test.list ''`, false},
		{`go test -v -list=x -list= ./pkg/a`, false},
		{`go test -v -list=. -short -list= ./pkg/a`, false},
		{`go test -v -list=. -count 1 -list= ./pkg/a`, false},
		// Real go: listed.
		{`go test -v -test.list= -list=. ./pkg/a`, true},
		{`go test -v --list= -list=. ./pkg/a`, true},
		{`go test -v --test.list= --list=. ./pkg/a`, true},
		{`go test -v -list '' -list . ./pkg/a`, true},
		{`go test -v --list '' --list . ./pkg/a`, true},
		{`go test -v -test.list '' -test.list . ./pkg/a`, true},
		{`go test -v --test.list '' --test.list . ./pkg/a`, true},
		{`go test -v --test.list= -list . ./pkg/a`, true},
		{`go test -v -list= ./pkg/a -list=.`, true},
		{`go test -v ./pkg/a -list= -list=.`, true},
		{`go test -v -list= ./pkg/a -args -test.list=.`, true},
		{`go test -v ./pkg/a -args -test.list= -test.list=.`, true},
		{`go test -v ./pkg/a -args -test.list '' -test.list .`, true},
		{`go test -v -list=. -list=x ./pkg/a`, true},
		// Real go: listed. The last -list= is the value of -run, not a flag.
		{`go test -v -list=. -run -list= ./pkg/a`, true},
		// Real go: listed. The shell drops the comment, so the first -list
		// stands.
		{`go test -v -list=. ./pkg/a # -list=`, true},
		// Real go: listed. The # and the -list= sit inside quotes that the
		// split at spaces cut, so neither is what it looks like.
		{`go test -v -run 'a #b' -list=. ./pkg/a`, true},
		{`go test -v -list=. -run 'x y -list= z' ./pkg/a`, true},
		// Not bounded, so taken as listing: a later occurrence whose value is
		// an expansion, a later empty occurrence that may be the value of a
		// flag this check does not know, and an unprefixed -list after -args,
		// which the test binary rejects.
		{`go test -v -list= -list=$X ./pkg/a`, true},
		{`go test -v -list=. -list= $X ./pkg/a`, true},
		{`go test -v -list=. -custom -list= ./pkg/a`, true},
		{`go test -v ./pkg/a -args -list=`, true},
	} {
		if got := goTestArgsList(runnerStageFields(tc.cmd)[2:]); got != tc.wantList {
			t.Errorf("goTestArgsList(%q) = %v, want %v", tc.cmd, got, tc.wantList)
		}
	}
}

// go test reads no flag of its own after a "--" word, and the test binary
// reads none after "--" or after its first word that is not a flag (after
// -args), unless that word is the value of the flag before it. A later -list
// there decides nothing, so an empty one must not undo an earlier non-empty
// one. Where it cannot be told whether parsing stopped, an empty -list still
// decides nothing and a non-empty one is taken as listing. Rows record what go
// 1.27 did through /bin/sh -c.
func TestGoTestArgsListStopsWhereGoStopsReadingFlags(t *testing.T) {
	for _, tc := range []struct {
		cmd      string
		wantList bool
	}{
		// Real go: listed. The -list= after the stop is not read as a flag.
		{`go test -list=. ./pkg/a -- -list=`, true},
		{`go test -v -list=. ./pkg/a -- -test.list=`, true},
		{`go test -v -list=. ./pkg/a -- -args -test.list=`, true},
		{`go test -v -list=. ./pkg/a -args foo -test.list=`, true},
		{`go test -v -list=. ./pkg/a -args -- -test.list=`, true},
		{`go test -v -list=. ./pkg/a -args -test.v=true -- -test.list=`, true},
		// Real go: listed. The "--" is the value of -run, so the -list=. after
		// it is a flag.
		{`go test -v -run -- -list=. ./pkg/a`, true},
		// Real go: ran. -test.v is boolean, so the binary reads on.
		{`go test -v -list=. ./pkg/a -args -test.v -test.list=`, false},
		// Real go: ran. Flags after the stop do not make a listing run.
		{`go test -v -list= ./pkg/a -- -list=.`, false},
		// Not bounded, so taken as listing: "--" after a flag that is not
		// known to be boolean, which this check does not tell apart from one
		// that may take it as its value, and "--" after a word cut inside
		// quotes, where it may be quoted text. (Real go ran the -test.run row,
		// matching no test: the "--" was the -test.run pattern. Listing is
		// the safe reading, as it attests nothing.)
		{`go test -v -list=. ./pkg/a -args -test.run -- -test.list=`, true},
		{`go test -v -list=. -custom -- -list= ./pkg/a`, true},
		{`go test -v -run "a -- b" -list=. ./pkg/a`, true},
	} {
		if got := goTestArgsList(runnerStageFields(tc.cmd)[2:]); got != tc.wantList {
			t.Errorf("goTestArgsList(%q) = %v, want %v", tc.cmd, got, tc.wantList)
		}
	}
}

// go test -list=. ./pkg/a -- -list= lists: go 1.27 printed the test names and
// "ok  \texample.com/m/pkg/a\t0.002s" and ran no test. That ok line must not
// attest the package.
func TestCaptureCommandAttestationListAfterDoubleDashAttestsNothing(t *testing.T) {
	for _, cmd := range []string{
		`go test -list=. ./pkg/a -- -list=`,
		`go test -v -list=. ./pkg/a -- -test.list=`,
		`go test -v -list=. ./pkg/a -args foo -test.list=`,
	} {
		att := captureCommandAttestation("", "", []commandExecution{{
			Command: cmd,
			Outcome: CommandOutcome{ExitCode: 0, Stdout: "TestAlpha\nTestBeta\nok  \texample.com/pkg/a\t0.002s\n"},
		}})
		for _, target := range []string{"pkg/a", "./pkg/a", "example.com/pkg/a", "TestAlpha"} {
			if got, ok := att.TargetStatus(target); ok && got.Status == TestTargetPassed {
				t.Fatalf("%q ran no test but recorded %s as passed: %+v", cmd, target, got)
			}
		}
	}
}

// go test -v with -list= and two apostrophes, all in double quotes, passes
// two apostrophes as the list pattern (the first row of
// TestGoTestArgsListReadsEachWordOnceLikeTheShell): go 1.27 printed only
// "ok  \texample.com/probe/a\t0.003s" and ran no test. That ok line must not
// attest the package.
func TestCaptureCommandAttestationQuotedApostropheListPatternAttestsNothing(t *testing.T) {
	const cmd = `go test -v "-list=''" ./pkg/a`
	att := captureCommandAttestation("", "", []commandExecution{{
		Command: cmd,
		Outcome: CommandOutcome{ExitCode: 0, Stdout: "ok  \texample.com/pkg/a\t0.003s\n"},
	}})
	for _, target := range []string{"pkg/a", "./pkg/a", "example.com/pkg/a", "TestSmoke"} {
		if got, ok := att.TargetStatus(target); ok && got.Status == TestTargetPassed {
			t.Fatalf("%q ran no test but recorded %s as passed: %+v", cmd, target, got)
		}
	}
}

// The separate value of -skip is a test name pattern, not a path target. -skip
// already marks the run as filtered, so a value shaped like a path is never
// attested and the package named after it is not attested whole.
func TestCaptureCommandAttestationGoTestSkipValueIsNotATarget(t *testing.T) {
	const out = "--- PASS: TestSmoke (0.00s)\nPASS\n"
	for _, cmd := range []string{
		"go test -v -skip TestSlow/sub ./pkg/a",
		"go test -v -test.skip pkg/b ./pkg/a",
	} {
		att := captureCommandAttestation("", "", []commandExecution{{
			Command: cmd,
			Outcome: CommandOutcome{ExitCode: 0, Stdout: out},
		}})
		for _, target := range []string{"pkg/a", "pkg/b", "TestSlow/sub"} {
			if got, ok := att.TargetStatus(target); ok && got.Status == TestTargetPassed {
				t.Fatalf("%q recorded %s as passed: %+v", cmd, target, got)
			}
		}
		if got, ok := att.TargetStatus("TestSmoke"); !ok || got.Status != TestTargetPassed {
			t.Fatalf("%q node TestSmoke = %+v (ok=%v), want passed", cmd, got, ok)
		}
	}
}
