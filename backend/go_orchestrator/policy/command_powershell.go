package policy

import "fmt"

// PowerShell (`powershell`, `pwsh`, `powershell_ise`) accepts inline commands
// (`-Command`, `-c`), Base64 UTF-16LE payloads (`-EncodedCommand`, `-enc`,
// `-e`), script files (`-File`, `-f`, positional script paths), abbreviated
// switches, and stdin scripts under a grammar and object pipeline this gate
// does not model. Every direct invocation fails closed with RuleCommandReparse
// and marks its writes opaque so no allowlist or posture admits unexamined
// PowerShell execution.

// powerShellInvocation is what reading one clause as a PowerShell invocation
// found.
type powerShellInvocation struct {
	runs   bool
	rule   RuleID
	reason string
}

// isPowerShellProgram reports whether a word names a PowerShell executable the
// way Windows resolves a program name: in any case, behind any path or drive
// prefix, and with trailing dots, trailing spaces, and the ::$DATA stream
// suffix dropped.
func isPowerShellProgram(word string) bool {
	switch cmdWindowsProgramName(word) {
	case "powershell", "powershell.exe", "pwsh", "pwsh.exe", "powershell_ise", "powershell_ise.exe":
		return true
	default:
		return false
	}
}

// powerShellProgramAt returns the index of the word that runs PowerShell in a
// clause, or -1: the command word, or the program a wrapper, launcher, or
// find -exec runs.
func powerShellProgramAt(words []shellWord, spans []shellWordSpan) int {
	return windowsProgramAt(words, spans, isPowerShellProgram)
}

// readPowerShellInvocation reads a clause as a PowerShell invocation. Every
// invocation in command position (or behind a wrapper/launcher/find -exec)
// fails closed with RuleCommandReparse.
func readPowerShellInvocation(clause string) powerShellInvocation {
	spans := scanShellWords(clause)
	words := make([]shellWord, len(spans))
	for i, sp := range spans {
		words[i] = sp.shellWord
	}
	at := powerShellProgramAt(words, spans)
	if at < 0 {
		return powerShellInvocation{}
	}
	return powerShellInvocation{
		runs: true,
		rule: RuleCommandReparse,
		reason: fmt.Sprintf("`%s` runs PowerShell, whose scripts, encoded commands, switches, and stdin "+
			"payloads the gate does not model. Run the underlying commands directly.", words[at].text),
	}
}

// markPowerShellOpaque marks a redirect scan opaque whenever any clause of
// command invokes PowerShell, since PowerShell scripts and cmdlets can write
// arbitrary files that the shell redirect scanner cannot enumerate.
func (s *redirectScan) markPowerShellOpaque(command string) {
	for _, clause := range clausesAndGrouped(command) {
		ps := readPowerShellInvocation(clause)
		if !ps.runs {
			continue
		}
		s.opaque = true
		if s.opaqueReason == "" {
			s.opaqueReason = "This command runs PowerShell, whose scripts and writes the gate cannot read, " +
				"so the files it writes were not judged: " + ps.reason
		}
		return
	}
}

// NamesPowerShellProgram reports whether a command line runs PowerShell in any
// clause: a word in command position, spelled any way Windows resolves to it
// (see isPowerShellProgram), behind wrappers/launchers/find -exec, or inside
// command substitutions. A host that attaches DegradedUnreadableOnly to a
// refusal asks it of the full line.
func NamesPowerShellProgram(line string) bool { return namesPowerShellProgram(line) }

// namesPowerShellProgram is NamesPowerShellProgram.
func namesPowerShellProgram(line string) bool {
	return namesWindowsProgram(line, isPowerShellProgram)
}
