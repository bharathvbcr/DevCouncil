# Security-impact statement: drive paths and `type` inside `cmd /C`

Issue #71, approved by the owner on 2026-12-27. It changes what the command gate
admits when a line hands cmd.exe a command string (`cmd [/S] [/D] /C '<string>'`,
the shape GitPulse runs hooks and setup commands in on Windows). The model is
`backend/go_orchestrator/policy/command_cmdexe.go`. Nothing outside a
`cmd /C` string is judged differently.

## What is newly admitted

Until now a string holding `:` or `\` was refused whatever it named, and so was
`type`. Two things are admitted now.

**`type <file>`**, with exactly one file, as a read of that file. It needs an
allowlist entry of its own (`type *`); an entry for `cat` does not admit it.
`type nul > f` writes exactly `f`: `nul`, in lower case, may be the whole operand.

**A drive path**: a whole word that begins `X:\` or `X:/` and holds no other `:`,
read as an absolute path, in three places and no other:

1. as the file of a redirection (`>`, `>>`, `N>`, `<`) of any command the model
   admits, git's included, except `find`, `xargs`, and one with `-exec`,
   `-execdir`, `-ok` or `-okdir` among its words;
2. as the operand of `type`;
3. as a file operand of `cat`, `head`, `tail`, `wc`, `grep`, `rm`, `touch` or
   `tee`, beside one-letter options from a short list for each
   (`cmdDriveFilePrograms`).

A write to a drive path is admitted only where the host running the gate has
drives. Elsewhere it is refused, hard, in every posture ("What bounds it").

In every other place a drive path is refused, hard, in every posture, for one of two
reasons.

- *The gate does not know it there for a file its path rules judge.* That covers every
  other program (git, rsync, curl, wget, install, ln, patch, sed, dd, find, xargs, rg,
  jq, ls, diff, and echo, whose operands are words), the value of an option
  (`grep -f C:\x`), a drive path beside an option not on the program's list, grep's
  pattern, and the program to run. The code that reads arguments is shared with `sh`
  and tells a path from a host, a revision or a word by its leading `/`, which `C:/x`
  has not, so `rsync a.txt C:\repo\f` and `git checkout C:\repo\f` would write a file
  the gate had not named.
- *The command would reach files the line does not name.* `cp C:\x\AGENTS.md src`
  writes `src/AGENTS.md`, `cp -r C:\x .` and `mv C:\x .` write whatever `C:\x` holds,
  and the gate would judge the names `src` and `.`. So no operand of `cp` or `mv` may
  be a drive path, and `rm` takes one only without `-r`.

### In yolo

With the hard rules off, the outside-root and credential rules do not run, for a
drive path as for `/x`. (The refusal of a write on a host without drives is not one of
the hard rules, and stands.) Yolo therefore newly admits, for any file on any drive,
credentials included:

- `type` of a file, drive path or not, alone or beside other commands;
- a redirection from a drive path, and on a host with drives one to it, under rule 1
  above. What the command itself does was admitted there before: `git bisect run
  mytool` was, so `git bisect run mytool > C:\x\log` now is;
- `cat`, `head`, `tail`, `wc` and `grep` reading a drive path, and, on a host with
  drives, `touch` and `tee` writing one and `rm` removing one, as a file operand.

It admits nothing else that was refused before. In particular no drive path is run
as a program, given to git as an argument, or copied or moved. Still refused there: a
line that names, for a write, a file with a runnable extension or a prompt input
inside the repository, and every form under "What stays refused".

## What bounds it

- **The path rules judge a drive path as an absolute one.** On a host with drives a
  write that points back into the repository meets the rules its relative spelling
  meets, the organisation's and the task's forbidden files included. With the hard
  rules on, a write outside it is `path.outside_root` there, and a credential read is
  `command.secret_read` on every host.
- **A host without drives cannot place a drive path, so a write to one is refused
  there**, as `path.outside_root`, in every posture, yolo included. `C:/repo/f` may be
  in a repository whose root is spelled `C:/repo`, or in the one the host knows as
  `/mnt/c/repo`. Read as a relative path it would be a file in a directory named `C:`,
  and the forbidden lists would be asked of that name instead of the file's own.
- **A write the gate cannot name is refused.** When `rm`, `touch` or `tee` is handed a
  drive path, the model checks that the shared reader named that very file as written.
  If it did not, the line is refused. This does not depend on the host.
- **Tests are built from the list itself.** Each program, in each place and with each
  option its entry allows, must name the same files and be refused wherever, and as
  hard as, the same command on a POSIX path. Every other program the model admits
  must refuse a drive path in each position.
- **Reading the string the Windows way only adds refusals.** The string is judged
  with trailing dots dropped and as written, and the more important refusal stands.
  `\` becomes `/` before any code that reads sh's grammar sees the string.
- **A write the line names of a program is still refused**: a file with a runnable
  extension, a write before or beside a program lookup, a program planted in the root,
  and a file named like the whole string when `/S` is absent, drive paths included.
  A copy into a directory by relative or POSIX path is an older gap ("Residual risk").
- **A file's name ends where cmd.exe ends it.** `type .env>f` is a credential read,
  and `type nul>a>.env` writes `a` and `.env`. The text as written is judged too, so
  a planned file with a redirection written against it can meet a scope refusal.
- **`type`'s operand may end at any `/` the line writes**, because a built-in of
  cmd.exe takes `/x` for a switch. The text before each one is judged as a file, so
  `type .env/x` and `type C:\x\.env/y` are credential reads. A `\` is no such cut.
  An operand of more than 64 separators is refused.

## What stays refused

Each form below, and each kind of place above where a drive path is refused, has a
test under its own reason in `policy/command_cmdexe_drive_test.go`, and one in all
three postures in `gate/cmd_exe_drive_test.go`. The tests hold samples of each form,
not every spelling of it. A host is not given the marker it may soften a refusal on.

- Drive-relative paths: `C:foo`, `C:`, `C:..\x`.
- Alternate data streams: `f:s`, `C:\x\f:s`, `::$DATA`; and a drive inside a word
  (`-oC:\x`).
- UNC and device paths: two separators together, in any mix, anywhere in a word.
- Device names in any segment of any word, whatever the case, extension or
  trailing dots: `con`, `prn`, `aux`, `nul`, `com0`-`com9`, `lpt0`-`lpt9`, the
  superscript-digit ports, `conin$`, `conout$`, `clock$`. `nul` has two exceptions:
  the operand of `type`, above, and the whole file an output redirection names, in
  any case. `echo x > nul` is judged exactly as before this change, as a write of a
  file named `nul`.
- `\` outside a drive path, or as its last character, which is where a
  metacharacter or a quote would follow it.
- `~` (8.3 short names), `^`, `%`, `!`, quotes, globs, `,`, `=`, and runs of three
  dots in a drive path.
- `type` with no file, with more than one, or with a switch; every other built-in
  that was refused before.

## What this change also closes

Inside `cmd /C`, these are refused now, hard, in every posture:

- `cat //server/share/x`, `cat //./PhysicalDrive0`, and the other forward-slash UNC and
  device spellings that hold no `:`, which were admitted. (One with a `:`, as
  `//?/C:/x`, was refused already.) On Windows such a read connects to the server it
  names.
- Device names. `cat aux` and `cat < nul` were admitted in every posture; `echo x > prn`
  was in dev and yolo, and met only the task's scope in strict.
- A redirection whose file name is the next one's descriptor (`echo x > 2>.env`), and
  a doubled separator inside a relative path (`src//main.go`).

A redirection written against a word hid the word from the rules. It does not now, so
these meet the rule their spelling with a blank meets, and no more than that:

- `cat .env>f`, `cat x<.env` and `echo x>a>.env` are refused hard in strict and dev,
  as credential access. In yolo that rule does not run, and they are admitted as they
  were.
- `tee AGENTS.md<b` and `tee git.cmd<b` are refused hard in every posture.
- `xargs git<b push origin main` is `command.remote_push`: refused in strict, reported
  and not blocked in dev, admitted in yolo.

A `cmd /C` in a subshell is now read like one outside it. In `(cmd /C '...')` the first
word is `(cmd`, so the files the string writes were not named: `(cmd /C 'echo x >
AGENTS.md')`, or the same into a file the organisation forbids, was admitted in yolo, and
in strict and dev a refusal of the string carried the marker a host may soften on. The
brackets of a subshell change neither now (`TestCmdInASubshellIsJudgedAsItIsAlone`).
Other shell forms still do ("Residual risk"). A `case` pattern `(cmd)`, or a heredoc body
that holds `(cmd /C x)`, is read as a run of cmd, so a refusal of such a line that a host
could soften loses the marker.

## Residual risk

- **A drive letter may be a network drive.** `X:\f` can be a mapped share or a
  `subst`, which no reading of the text shows. A link or junction on a drive is
  followed only when the gate runs on that Windows host.
- **On a host without drives nothing on the drive is looked up.** A reader's credential
  check goes by the name alone.
- **The temporary-directory allowance is the host's.** The line in the issue
  (`type nul > C:\...\Temp\...\hook-ran`) is admitted only on a host with drives, and
  with the hard rules on only where Windows's allowance for the user's temporary
  directory holds, or where the file is in the repository and the task may write it.
- **`EvaluateRedirects` alone is not enough on a host without drives.** It takes
  `C:/x` for a file in a directory named `C:`. The ladder is what refuses the write
  there; a caller must run both, as `gate.Gate` does.
- **Nothing was run on Windows.** The model of cmd.exe is from its documentation
  and known behaviour; what the real `type` does with a `/` after a file's name was
  not observed, and the gate assumes the worse reading. The branch the model takes
  on a host with drives was run on macOS with that one question forced. That shows
  what the model admits there and which files it names. It does not show the
  verdict on those files, because Go's `filepath` functions, which the path rules
  call, cannot be made to answer as Windows's do. So that a drive path into the
  repository meets the forbidden lists there is known from reading the code; its test
  (`TestCmdDrivePathIntoADriveRootMeetsItsTwinsRule`) runs only on Windows and has not
  run. That, and the line in the issue, need a Windows CI run.
- **Some shell forms around a command still hide what it writes.** They are older than
  this change and most hide the writes of `tee AGENTS.md` too: the body of a function or
  a `for ((…))`, an arm of `case`, `$((…) )`, and a quote or bracket in a comment with a
  command on the line after it. In yolo `cmd /C 'echo x > AGENTS.md'` is admitted in
  each. The last two also hide a command from the rules of strict and dev.
- **A directory is judged by its own name.** `grep -r x C:\d` is admitted in every
  posture, as it is for `/d`, whatever credential files lie beneath.
- **Gaps older than this change stand.** Inside `cmd /C`: `xargs mytool` and
  `xargs /evil/run`; `cp x/AGENTS.md src`, `cp /x/run.bat src` and `mv d src`, which
  name the directory and not the files that land in it, so that dev and yolo admit
  them and strict asks the task's scope of `src` alone; AutoRun; a program planted in a
  `PATH` directory; and what a batch script does with its arguments. Outside it: the
  same copies and moves, and `cat .env>f`, where the shared shell-word reader takes the
  redirection into the word.

## Who must act

The gate is linked or vendored by other repositories, which keep the old refusal
until their pins move. The owner re-pins them, after review of this change:
Manvi (its DevCouncil module pin), then Jarvis (`upstream.lock.json` and
`go.mod`), then Waylode, formerly GitPulse (`MANVI_REV`). Waylode also documents
the plain-word subset and has a test that pins the refusal; both change with its
pin. This change bumps no pin.
