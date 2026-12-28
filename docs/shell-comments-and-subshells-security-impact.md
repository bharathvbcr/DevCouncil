# Security-impact statement: comments and `$((…) )` in the command gate

The command gate judged some commands as text, so a line it allowed ran a command
it refuses. This change makes it read them, and only adds refusals: the lines
compared with the gate before it got the same answer or a stronger one, but for the
exceptions listed at the end. The code is `backend/go_orchestrator/policy` (`command_comments.go`,
`matchParens` and `scanDollarParen` in `command.go`).

## What was open

Each line below was allowed in every posture, with and without a task, and bash
runs the command it hides (`⏎` is a new line).

| Line | What the gate read |
| --- | --- |
| `echo $((cat .env) )` | Arithmetic. It is a subshell in a command substitution, because the two closing brackets do not stand together. |
| `echo "$((echo a);(cat .env))"` | Arithmetic. The last bracket does not close the first. |
| `echo a # it's⏎cat .env` | One `echo`: the quote in the comment opened a text that never ended. |
| ``echo `echo it's`; cat .env`` | One `echo`: a quote left open in a backtick span went on behind it. |
| `echo "$(echo a⏎cat .env)"` | One `echo` in the substitution: its new lines had been turned into spaces. |
| ``echo `echo \`cat .env\`` `` | One `echo`: the escapes in a backtick span, which the shell undoes before it reads the span, were left in. |
| `echo \>& cat .env` | One `echo` with a redirection. The `>` is text, and the `&` ends the command. |
| `echo $\⏎(cat .env)` | One `echo`: the `$` and the bracket stood on two lines, which the shell joins first. |

zsh runs more of them, because it closes `$((` only when every bracket in it
balances, round or square, in quotes or not, and it begins a span at a backtick in
quotes. So `echo $((cat .env ] ))` and ``echo $((cat .env '`' ))`` run `cat` there.
Both are refused now, and so are the same shapes behind `((`. `{{` begins
two lists in zsh, and what is in brackets behind it is judged as well.

## What the gate does now

- **One function says what a `$(` opens** (`scanDollarParen`). It is arithmetic only
  when the two brackets at its end close the two at its beginning. Everything else
  is a command, judged like one with nothing around it. The splitter, the
  substitution, heredoc and redirection scanners share it.
- **A line with a comment is judged more than once** (`commentReadings`): as it is
  written, as before, and as bash, zsh, and an interactive zsh without comments
  read it. The most important refusal is the answer, and the files written are the
  union. Bash and zsh disagree about some comments, so no single reading is right.
- **Continued lines are joined** (`joinLines`) before the comments are looked for, as
  the shell does, except in single quotes and in comments.
- **New lines in a substitution are kept** when its commands are judged. The
  collapsed form is still judged as well.
- **A backtick span is read as written and with its escapes undone.** Either
  reading can refuse it.
- **What another worktree is told to write is judged** even when the line writes more
  files than are listed (`RedirectWritesInRoot`). It was not looked at before.
- **A substitution that is cut in two is judged whole** (`judgeCutSubstitutions`). The
  gate splits a line at `;` and `|`, also within `$(a; b)`, and refuses the pieces as
  unreadable. A host may soften that (`policy.unreadable_only`) when the line is
  refused for a `cd` or a function as well, so `f(){ :; }; echo $(cat .env; ls)` could
  get by. It is now refused for the `cat .env`. `cd src && x=$(ls | head -1)` holds
  nothing of the kind and keeps the marker.
- **A redirection without a file in a substitution** (`echo $(cat >)`) makes the files of
  the line unknown and no longer ends in an error, so the rest of it is still judged.

## What gets stricter for ordinary lines

- An entry of the allowed commands has to match the command without its comment.
  With the entry `make test *`, `make test # note` was allowed and is now refused,
  because the shell runs `make test`, which that entry does not match. The same
  holds for `npm publish # --dry-run` and an entry that asks for `--dry-run`.
- `$((…))` that holds an escaped bracket, or brackets that do not balance, is judged
  as a command. `echo $((x['(']))` was allowed and is now refused softly in strict.
  `echo $(( ${x%%]*} + 1 ))` is arithmetic and is refused as well, in a way a host may
  soften: the bracket of the pattern in `${…}` has no partner.
- `cp a /etc/x # note` is now refused: the gate took `note` for the destination.
- A refusal that a host may soften cannot be softened any more when a comment or
  `$((…) )` hid a write that is refused as well: `cd ..; echo $((rm -r src) )` is now
  treated as `cd ..; rm -r src` always was.
- `echo $((1) >)` was allowed, as arithmetic, and is refused: bash runs what is in it.
- A comment that is itself refused as text (`ls # .env`) still is.

Apart from these, comments, `$((1+2))`, `#` in a word, quoted `#` and heredocs keep
their verdict (`TestCommentsAndArithmeticKeepTheirVerdict`).

Reading a line several times costs more, so a command that is in several readings is
judged once (`CommandGate.judged`). With that, the 32 shell scripts of this repository
that were tried took less time than before: 6.5 s for all, six verdicts each, against
13.9 s (best of three interleaved runs on a busy machine). A line still gets the time it
had (`LineAllowance`), and one that uses it up is refused. Two hostile shapes still take longer than the allowance,
because the scanners do not ask for the time: 24,000 nested `"$(` in double quotes gave
no answer in 75 s (nor did 6,000 before this change), and 96 KB of unclosed
`$(( '['` took 27 s (13 s before).

## What is still open

These are older than this change. The first is allowed in every posture.

- `echo "${x:-"it's"}"⏎cat .env`: a quote within `${…}` within quotes.
- `((1')); cat .env`: to zsh a quote in `((…))` is no quote, so the brackets close there
  and the next command runs. Allowed in dev and yolo, refused softly in strict. Bash
  cannot read the line at all.
- `echo "$(case a in a) cat .env;; esac)"`: the bracket of a `case` pattern ends the
  substitution for the gate. Allowed in dev and yolo, refused softly in strict.
- `if [[ a == a ]] { cat .env }`, which only zsh reads. The same verdicts.
- `cat .env;`, `cat .env&`, `cat .env>&2` and `cat .env>/dev/null`, with an operator
  written against the name: allowed in strict with a task that allows `*`. Found by the
  session on `fix/github-alerts-triage`, and to be fixed there.
- `cat <<EOF⏎it's⏎EOF⏎cat .env`: a quote in a heredoc's body. Refused, but a host may
  soften it.
- `echo a # it's⏎touch f⏎git apply p.patch # it's`, with a task that does not allow
  `touch`: refused softly for `touch` in strict, which hides the hard refusal for the
  files `git apply` does not name. Without the comment the gate always did that. To be
  fixed in `gate/gate.go` on `fix/github-alerts-triage`.
- `(cmd /c x)` and `f() { cmd /c x; }; f`: refused, but a host may soften it, which it may
  not for `cmd /c x`.
- `f() { tee AGENTS.md; }; f`, `case a in a) tee AGENTS.md;; esac` and
  `for ((…)) { tee AGENTS.md; }`: the file is not named among the writes. Strict and
  dev refuse them in a way a host may soften, and yolo lets them pass.
- Lines typed into an interactive zsh. After a syntax error it drops that line and
  reads the next as new, so a quote the gate sees as open may never have opened. A
  host that hands over the whole command (`zsh -c`) is not affected: the shell
  rejects all of it.

## How it was checked

- `TestAHiddenCommandIsRefusedAsItIsAlone` compares each hidden command with the
  same command alone, in the strict, dev and yolo postures, with and without a task.
- `TestNoCommentHidesACommandFromTheGate` runs generated lines in the installed bash
  and zsh and fails when one that the gate allowed ran what it hides.
- `TestACutSubstitutionIsRefusedForGood` and `TestACommentAdmitsNothing` hold the
  marker and the allowed commands to what the shell reads.
- `TestAnUnreadableSubstitutionHidesNoWrite` and `TestACutSubstitutionIsJudgedWhole` hold
  the error and the marker to what they were.
- `TestCommentReadingsAreLinear` bounds the cost of a hostile line, and
  `TestACommandIsJudgedOnce` that of a long one.
- `TestAnEscapedRedirectionIsStillReadAsOne` holds what the gate refused before the
  shell's own reading was added.
- `TestManyOpenSubstitutionsHideNone`, `TestManyFilesHideNoSiblingWrite` and
  `TestBracketsAreNoWords` hold lines that repeat something many times.
- The gates before and after were compared on 139,294 generated lines. An error where the
  gate decided before, a file that is no longer named, and a refusal that a host may or
  may no longer soften all counted as differences. No error and no lost file was found,
  and no refused line became allowed. 205 lines differ in one of these ways:
  - Nearly all can no longer be softened, because a write, `cmd` or a file pattern that
    was hidden is seen, or a redirection has no file.
  - Two are the `git apply` case above.
  - A few can be softened and could not before. The gate gave up on them, on
    `$((case …` or `$(( '(' ))`, and now reads them; or they hold `$((cd ..) )` in front of
    a substitution that is cut, and are refused for the `cd`, as `cd ..; x=$(a | b)`
    always was.
- 7,718 more generated lines were run in bash 3.2 and zsh 5.9. 5,184 ran the command
  they hide: the gate before missed 545 of those. This one missed 5 and refused 1 in a
  way a host may soften: five are lines typed into zsh, one is the `case` above.
- 6,731 lines with brackets and quotes at random in `$((…))` or `((…))`: 941 ran the
  command, and none was missed.
