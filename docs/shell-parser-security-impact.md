# Security-impact statement: a shell parser beside the command gate

The command gate finds the commands of a line with scanners of its own. A form they
misread hides a command, and each fix so far left another form. The gate now also reads
the line with a shell parser, `mvdan.cc/sh/v3` v3.15.0, and judges what the parser finds.
This closes many forms and not all of them: see "What is still open". The code is
`policy/command_parsed.go`, and `EvaluateRedirectsOpsInRootWithOptions` in `gate/gate.go`
for the files a line writes.

## What it can and cannot change

The scanners judge the line first, as before. Then:

- A line they refuse for what it does is answered at once.
- Every simple command the parser finds is judged as a line of its own, behind the values
  that its variables take anywhere in the line. One the scanners judged in the same words counts
  once, by their own record.
- A command that is refused hard for what it does refuses the line. A hard refusal for
  what cannot be known takes the place of a soft one or of an allow. A soft one takes the
  place of an allow only.
- The files each command writes are judged as well, always and by themselves.
- A line that cannot be read is refused as `command.operand.unverifiable`. That is one
  neither bash nor zsh can parse. One that only zsh can parse counts as read when every
  `$(`, backtick, `<(`, `>(` and `=(` in it is one the parser took for a substitution,
  arithmetic or an array, because it takes some of zsh's own forms for text.
  Pieces of a compound command alone (`done`, `for x in a; do`) run nothing and stay
  allowed.
- Where such a refusal takes the place of a soft one, it carries `policy.refused_twice`
  and never `policy.unreadable_only`, so that no host softens it. A soft refusal may stand
  for an approval that is missing.

It grants nothing: there is no path on which its reading allows a line. A panic in the
parser counts as a line it cannot read.

## Why both

Neither reader is enough. On 6,036 lines written to defeat the parser, each run in a real
shell, the parser alone let 246 through and the gate before this change 129. The parser
reads some heredocs wrongly, and quotes inside `${…}`; the scanners read those rightly and
others not.

## What gets stricter

- Lines that cannot be read, as defined above, are refused when they were allowed. A
  documentation snippet with `<placeholder>` or `...` in it is the usual case. The parser
  also fails on a few lines that a shell reads: `echo "${x:-it's}"`, an operator in a
  variable (`$((a $op b))`), a comment after `let` (`let i++ # next`), and zsh's `cmd &; cmd` and `if [[ a ]] cmd`. A pattern only
  zsh reads beside a quoted `$(` or backtick (``rg '`x`' **/*.md(.N)``) is refused too.
- A command in a function or a `case` branch is refused as it is alone, where the line was
  allowed or refused softly before: `f() { git merge-tree a b; }`. That includes a function
  that writes to its argument, `f() { mkdir -p "$1"; }; f src/x`, which yolo allowed and
  refuses now, as it does `mkdir -p "$1"`.
- A line after a comment with an apostrophe in it is judged as it is alone. Such a comment
  hid the lines after it, so a script with one can be refused where it was allowed.
- An operator against a word no longer hides a file: `cat .env;`, `cat .env>/dev/null`.
- A line whose commands refer to more than 1 MiB of values is refused. Where names have
  more than 16 combinations of values, each value is judged and not each combination.
- A redirection to a name with an empty value (`f() { x=; echo a > $x; }`) is refused as
  one to an unknown file.
- In strict, a line that writes files it does not name, such as `git apply p.patch` or
  `rm -rf *`, is refused hard even when it also writes a file outside the task's scope. The
  soft refusal for that file, which an agent may lift for itself, came first before. Dev
  refused these lines hard already.

## What is still open

The gate before this change allows all of these too. Each was found by a review that ran
lines in real shells, and none of the lists is complete.

- Commands that only exist when the line runs: aliases, `eval` of a value, the string of a
  `trap`, a command word that comes from an array or an argument (`x=(cat .env);
  "${x[@]}"`, `set -- …; "$@"`), and strings for `awk`, `python -c` and other interpreters.
- A string that a shell reads again as a number or a name. `[[ 'a[$(cmd)]' -eq 1 ]]` is
  found in this spelling only: not with a nested subscript, one put together from several
  parts or a variable, or one with escapes.
- Text in quoted arithmetic that both readers cut short, such as a heredoc or `<(cmd)`
  within `$(('$(…)'))`.
- zsh's `=(cmd)` in an operand or a pattern, as in `${x:-=(cmd)}`, its `e:` qualifier
  without quotes, and `repeat 1 if [[ a ]] cmd` in the yolo posture.
- Values that a line sets in other ways than a plain assignment, a loop or `export` and its
  like: `+=`, an array element, a name that refers to another, `read`, `printf -v`, `IFS`,
  and the arguments of a function. In front of a command (`x=.env cmd`) a value counts for
  others only when the command may run some of the line: a function of it, `eval` and its
  like, or a name that is not plain.
- Combinations of values, where names have more than 16.
- A command in the string of a `sh -c` is read by the scanners only.
- ``echo `true \"'`; cmd #'` ``, which bash 3.2 runs.
- An unset variable written against a file. `echo x > .env$x` writes `.env`, and dev allows
  it, alone and in every form.
- bash 4 and 5 were not available to compare with.

## The dependency

It is the first third-party Go module of this repository: BSD 3-Clause, no other module
compiled in, and already used by Manvi in the same version. `NOTICE` carries its licence,
and the standalone release archives now carry `NOTICE`. A new version can change what it
accepts, so an update has to pass the tests below.

## How it was checked

- `TestACommandInAnyShellFormIsRefusedAsItIsAlone` puts nine commands in every form that is
  meant to be closed, in three postures, and `TestAValueTheParserFindsCounts` does so for
  values.
- `TestTheParserReplacesNoRefusalWithAWeakerOne`, `TestTheParserHidesNoRefusalForAFile`,
  `TestAHardFindingIsNotHiddenByASoftRefusal` and `TestParsedWritesAreTheOnesNotKnown` hold
  it to adding refusals.
- `TestWhatTheScannersJudgedCountsOnce`: a command is left out only when the scanners'
  record has it, and never one that refers to a value.
- `TestOrdinaryLinesWithCommentsAndArithmeticStayAllowed` holds everyday lines, those only
  bash or only zsh reads included.
- `TestParseLineIsBounded` bounds the text made of a line.
- Three independent reviews compared the gate with the one before it on generated lines, by
  rule, marker and target as well as by severity, and ran lines in bash 3.2, zsh 5.9 and
  dash.
