package policy

import (
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

// An agent whose task allows every `dev` command, or every command at all,
// still cannot record the review its own llm_review criterion is discharged
// by, however the command is spelled.
func TestRecordingAReviewIsRefusedInEveryAgentShell(t *testing.T) {
	root := t.TempDir()
	task := &dc.Task{ID: "TASK-1", AllowedCommands: []string{"dev *", "devcouncil *", "dcstore *", "*"}}
	gates := map[string]CommandGate{
		"task allows everything":   {HardRules: true, Root: root},
		"global allows everything": {HardRules: true, Root: root, GlobalAllowedCommands: []string{"*"}},
	}
	refused := []string{
		"dev review record --file r.json",
		"devcouncil review record --file r.json",
		"devcouncil review record",
		"devcouncil review   record --file r.json",
		"/opt/devcouncil/bin/devcouncil review record --file r.json",
		".venv/bin/dev review record --file r.json",
		"devcouncil.exe review record --file r.json",
		"env DEVCOUNCIL_X=1 devcouncil review record --file r.json",
		"nice -n 5 dev review record --file r.json",
		"echo r.json | xargs devcouncil review record --file",
		"git status && devcouncil review record --file r.json",
		"devcouncil 'review' record --file r.json",
		`devcouncil re"view" rec'ord' --file r.json`,
		`dev rev\iew record --file r.json`,
		"dcstore --db state.sqlite review-append --task T --acceptance-criterion-id AC --subject-hash h --record {}",
		"/usr/local/bin/dcstore review-append --task T",
		"dcstore --db=x review-append",
		// What the shell expands into `review record` without the line
		// containing it (adversarial round on 48a66ac3).
		"devcouncil review {record,}",
		"dev review {record,} --file r.json",
		"devcouncil review rec{o,}rd --file r.json",
		"devcouncil review rec?rd --file r.json",
		"devcouncil review rec[o]rd --file r.json",
		"devcouncil review $'record' --file r.json",
		`devcouncil review $'\x72ecord' --file r.json`,
		`devcouncil review "$(echo record)" --file r.json`,
		"a=rec; devcouncil review ${a}ord --file r.json",
		"devcouncil {review,} record --file r.json",
		"devcouncil $SUB record --file r.json",
		"DEVCOUNCIL review record --file r.json",
		`C:\bin\devcouncil.exe review record --file r.json`,
		"x;devcouncil review record --file r.json",
		"(devcouncil review record --file r.json)",
		"dcstore {review-append,} --task T --acceptance-criterion-id AC --subject-hash h --record r",
		"dcstore review-ap{p,}end --task T",
		"dcstore\treview-append --task T",
		"rust/target/debug/dcstore review-append --task T",
		"sh -c 'devcouncil review record --file r.json'",
		// Round 2 on c8f63bc0.
		"printf x | dcstore serve --db s.sqlite",
		"dcstore serve --db s.sqlite < req.bin",
		"sudo devcouncil review record --file r.json",
		`bash -lc "devcouncil review record --file r.json"`,
		"watch 'dev review record --file r.json'",
		`sh -c "sh -c 'devcouncil review record'"`,
		`env -S 'devcouncil review record --file r.json'`,
		// Round 3 on 1535bb95: a shell named by a variable, and code handed
		// to an interpreter.
		`$SHELL -c 'devcouncil review record --file r.json'`,
		`"$SHELL" -c "devcouncil review record"`,
		`${SHELL} -lc 'dev review record'`,
		`python3 -c "import os; os.system('devcouncil review record')"`,
		`perl -e 'system("devcouncil review record")'`,
		`node --eval "require('child_process').execSync('devcouncil review record')"`,
		`timeout 5 bash -c 'devcouncil review record'`,
		`find . -maxdepth 0 -exec sh -c 'devcouncil review record' \;`,
		// Round 4 on 14178f9d: a line continuation, which sh removes.
		"devcouncil review\\\n record --file r.json",
		"devcouncil rev\\\niew record --file r.json",
		"dev review\\\n record --file r.json",
		"dcstore review-\\\nappend --task T --acceptance-criterion-id AC --subject-hash h --record r.json",
		"dcstore ser\\\nve",
		`sh -c "devcouncil review\` + "\n" + ` record"`,
		`perl -E 'system("devcouncil review record")'`,
		`pwsh -Command "devcouncil review record"`,
		`env --split-string='devcouncil review record'`,
		`find . -exec devcouncil review record \;`,
		// Round 5 on 99f5dd5e: wrappers whose options take values, and the
		// shell grammar that keeps a word in command position.
		"env -u HOME devcouncil review record",
		"sudo -u x devcouncil review record",
		"timeout -s KILL 5 devcouncil review record",
		"( devcouncil review record )",
		"{ devcouncil review record; }",
		"! devcouncil review record",
		"coproc devcouncil review record",
		"f() { devcouncil review record; }; f",
		"if true; then devcouncil review record; fi",
		"while true; do devcouncil review record; done",
		"taskset -c 0 dcstore serve",
		"flock -w 5 /tmp/l dcstore review-append",
		"A=1 B=2 nice -n 5 devcouncil review record",
		// Round 6: installed aliases, Windows batch shims, and obfuscated
		// runner payloads (${IFS}, brace expansion, escaped interpreter strings).
		"devc review record --file r.json",
		"devc.exe review record --file r.json",
		"devc.cmd review record --file r.json",
		"devc.bat review record --file r.json",
		"devcouncil.cmd review record --file r.json",
		"devcouncil.bat review record --file r.json",
		"dev.cmd review record --file r.json",
		"dev.bat review record --file r.json",
		`C:\bin\devc.cmd review record --file r.json`,
		"devc-store review-append --task T",
		"dc-store review-append --task T",
		"devc-store.cmd serve",
		"dc-store.bat review-append --task T",
		"dcstore.cmd serve --db s.sqlite",
		"sh -c 'devcouncil${IFS}review${IFS}record'",
		"sh -c 'devc${IFS}review${IFS}record'",
		"sh -c 'dc-store${IFS}review-append'",
		"sh -c 'devc-store${IFS}serve'",
		"bash -c '{devcouncil,review,record}'",
		"bash -c '{devc,review,record}'",
		"bash -c '{devc-store,serve}'",
		`python3 -c "import os; os.system('\x64\x65\x76\x63\x20review\x20record')"`,
		`python3 -c "__import__('os').system('\x64evc\x20review\x20record')"`,
		`python3 -c "__import__('os').system('\u0064evc\treview\trecord')"`,
		`python3 -c "__import__('os').system('\U00000064evcouncil\x20review\x20record')"`,
		`python3 -c "import os; os.system('echo hi\ndevc review record')"`,
	}
	// Signing off a stub is refused wherever recording a review is: the same
	// spellings, with the other action.
	for _, command := range refused {
		if waive := asWaiveStub(command); waive != command {
			refused = append(refused, waive)
		}
	}
	refused = append(refused,
		"devcouncil review waive-stub --path a.go --reason r --sign-key k.json",
		"devcouncil review {waive-stub,} --path a.go",
		"devcouncil review waive-st?b --path a.go",
		"devcouncil review $'waive-stub' --path a.go",
		`devcouncil review "$(echo waive-stub)" --path a.go`,
		"devcouncil review waive\\-stub --path a.go",
		"devcouncil review waive-\\\nstub --path a.go",
		`python3 -c "import os; os.system('\x64evc\x20review\x20waive-stub')"`,
	)
	for name, gate := range gates {
		for _, command := range refused {
			d := gate.EvaluateCommand(command, task)
			if d.Action != Deny || d.Severity != Hard || d.Rule != RuleCommandHarnessOnly {
				t.Errorf("%s: %q: %s %s/%s, want a hard %s", name, command, d.Action, d.Rule, d.Severity, RuleCommandHarnessOnly)
			}
		}
	}
}

// asWaiveStub is a command that spells `review record` plainly, with
// `waive-stub` as the action instead.
func asWaiveStub(command string) string {
	return strings.NewReplacer(
		"review record", "review waive-stub",
		"review   record", "review   waive-stub",
		"review\\\n record", "review\\\n waive-stub",
		"${IFS}record", "${IFS}waive-stub",
		"review,record", "review,waive-stub",
		`\x20record`, `\x20waive-stub`,
	).Replace(command)
}

// The refusal names what was tried and who may run it.
func TestTheWaiverRefusalSaysWhoMayRunIt(t *testing.T) {
	reason := harnessOnlyViolation("devcouncil review waive-stub --path a.go --reason r --sign-key k.json")
	if !strings.Contains(reason, "`devcouncil review waive-stub` is refused") || !strings.Contains(reason, "only a person may") {
		t.Errorf("reason = %q", reason)
	}
}

// Every composition of shell grammar, wrapper, binary spelling and
// subcommand spelling that runs `review record` is refused: a table built
// from parts rather than listed by hand, so a new wrapper or spelling is
// covered in every position at once.
func TestEveryCompositionThatRecordsAReviewIsRefused(t *testing.T) {
	prefixes := []string{"", "! ", "( ", "{ ", "then ", "do ", "coproc ", "A=1 ", "f() { "}
	wrappers := []string{
		"", "env ", "env -i ", "env -u HOME ", "nice -n 5 ", "sudo ", "sudo -u x ", "time -p ",
		"timeout 5 ", "timeout -s KILL 5 ", "xargs ", "xargs -0 -n1 ", "nohup ", "stdbuf -oL ",
		"flock -w 5 /tmp/l ", "command ", "exec ",
	}
	binaries := []string{
		"devcouncil", "dev", "devc", "/opt/bin/devcouncil", "DevCouncil",
		"dev\\\ncouncil", "'devcouncil'", "devc.cmd", "devc.bat", "devcouncil.cmd", "devcouncil.bat",
	}
	actions := []string{
		"review record", "review\\\n record", "rev\\\niew record", "review 'record'", `review "record"`,
		"review {record,}", "review rec?rd", "review $'record'", "review \"$(echo record)\"",
		"review waive-stub", "review\\\n waive-stub", "review 'waive-stub'", "review {waive-stub,}", "review waive-st?b",
	}
	var checked int
	for _, prefix := range prefixes {
		for _, wrapper := range wrappers {
			for _, binary := range binaries {
				for _, action := range actions {
					clause := prefix + wrapper + binary + " " + action + " --file r.json"
					checked++
					if harnessOnlyViolation(clause) == "" {
						t.Errorf("not refused: %q", clause)
					}
				}
			}
		}
	}
	for _, wrapper := range wrappers {
		for _, store := range []string{"dcstore", "devc-store", "dc-store", "/usr/bin/dcstore", "DCSTORE", "dcstore.cmd", "dc-store.bat"} {
			for _, rest := range []string{"review-append --task T", "review-\\\nappend", "serve", "ser\\\nve", "{serve,}"} {
				clause := wrapper + store + " --db s.sqlite " + rest
				checked++
				if harnessOnlyViolation(clause) == "" {
					t.Errorf("not refused: %q", clause)
				}
			}
		}
	}
	if checked < 1000 {
		t.Fatalf("only %d compositions checked", checked)
	}
}

// Reading reviews, naming the content, and everything that merely contains
// the words is the agent's to run.
func TestReadingReviewsAndLookalikesAreNotHarnessOnly(t *testing.T) {
	for _, command := range []string{
		"devcouncil review list --task TASK-1",
		"devcouncil review subject",
		"dev review",
		"devcouncil verify TASK-1",
		"echo review record",
		"mydev review record",
		"devcouncilx review record",
		"dcstore reviews --task T",
		"grep -r review-append docs",
		"git log --grep 'review record'",
		"devcouncil review --help",
		"devcouncil review list --task 'TASK-1' --json",
		"dcstore --db s.sqlite reviews --task T",
		"devcouncil task show TASK-1",
		// Text that mentions the command is not the command.
		`git commit -m "docs: devcouncil review record is harness only"`,
		`echo "run devcouncil review record later"`,
		`grep -n "dcstore serve" docs/cli-reference.md`,
		"pnpm dev --port $PORT",
		"npm run dev -- --host $HOST",
		"git commit -c HEAD",
		`python3 -c "print('devcouncil review list')"`,
		// Round 4: an argument that names a binary is not a run of it, and a
		// quoted glob is a literal.
		"rg -e dcstore -e serve",
		"echo dev review record",
		"ls dev review record",
		"npm run dev $ARGS",
		"yarn dev ${PORT}",
		"docker compose run dev $CMD",
		"grep -n dev *.md",
		"rg devcouncil '*.go'",
		"rg -n 'dcstore' -g '*.go'",
		`grep -rn dcstore "$ROOT"`,
		"git log -S dcstore -- '*.rs'",
		// Round 6: read-only alias/shim commands and benign lookalikes with
		// expansion characters, punctuation, or Windows paths.
		"devc review list --task TASK-1",
		"devc review subject",
		"dc-store reviews --task T",
		"devc-store reviews --task T",
		"devc.cmd review list",
		"dc-store.bat reviews --task T",
		"rg -e 'foo$bar' file.go",
		"rg -e '(foo|bar)' file.go",
		`python3 -c "print('devc review list')"`,
		`python3 -c "print('C:\\bin\\devcouncil.exe review list')"`,
	} {
		if reason := harnessOnlyViolation(command); reason != "" {
			t.Errorf("%q refused as harness-only: %s", command, reason)
		}
	}
}

// The rule is what the line does, so it outranks the refusals for what the
// gate could not read: a heredoc beside it must not be the reason given.
func TestHarnessOnlyIsNotAnUnreadableRule(t *testing.T) {
	if IsUnreadableRule(RuleCommandHarnessOnly) {
		t.Fatal("harness_only would rank below an unreadable refusal and could be hidden by one")
	}
	if SeverityOf(RuleCommandHarnessOnly) != Hard || SubjectOf(RuleCommandHarnessOnly) != SubjectCommand {
		t.Fatalf("severity %s subject %v", SeverityOf(RuleCommandHarnessOnly), SubjectOf(RuleCommandHarnessOnly))
	}
}

func TestNormalizeAllowlistDevcAliases(t *testing.T) {
	for _, tc := range []struct {
		command string
		want    string
	}{
		{"devc map", "dev map"},
		{"devc.exe map", "dev map"},
		{".venv/bin/devc map", "dev map"},
		{".venv/bin/devc.exe map", "dev map"},
	} {
		if got := NormalizeAllowlistCommand(tc.command); got != tc.want {
			t.Errorf("NormalizeAllowlistCommand(%q) = %q, want %q", tc.command, got, tc.want)
		}
	}
}
