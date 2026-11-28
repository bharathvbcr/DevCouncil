# Logs: finding out why a background process failed

`devmap mcp`, `devmap serve` and `devmap hook` run where nobody reads stderr:
the host that spawned them usually discards it. So each of them also appends to
a per-user log file that is kept for seven days. When something fails, the
answer is in that file, and `devmap logs` is how to get it.

The Go `devcouncil` binary does the same in the same directory, as
`devcouncil.log` and `devcouncil-hook.log`; see [LOGS-devcouncil.md](LOGS-devcouncil.md).
These are two documents, one per binary, kept consistent: same location,
line format, markers, rotation (2 MiB or UTC day change, archive named from
the rolled file's own last-write time), 7-day and 64 MiB retention. Each binary
prunes only archives of its own stems and never touches the other's.

## Where

A per-user directory, never inside a repository:

| Platform | Directory |
|---|---|
| macOS | `~/Library/Logs/DevCouncil` |
| Windows | `%LOCALAPPDATA%\DevCouncil\logs` |
| Linux and others | `$XDG_STATE_HOME/devcouncil/logs`, else `~/.local/state/devcouncil/logs` |

| File | Written by |
|---|---|
| `devmap.log` | `devmap mcp` and `devmap serve` |
| `devmap-hook.log` | `devmap hook` |
| `devmap.<UTC date>T<HHMMSS>Z.log` (and `devmap-hook.…`) | rotated archives |

The directory is created `0700` and the files `0600` (Unix). A file that is a
symbolic link, is not a regular file, or has a second hard link is refused
rather than written through.

## Format

One line per event, no colour codes:

```
2026-11-28T10:00:00.123Z INFO [devmap_serve] index opened root="/work/repo"
```

That is `<ISO-8601 UTC> <LEVEL> [<target>] <message> <field=value …>`.
Control characters in a message or field are written escaped, so one event is
always one line. Each process brackets its lines:

```
--- devmap mcp start pid 4121 at 2026-11-28T10:00:00Z (v0.2.5, macos aarch64) ---
…
--- devmap mcp end pid 4121 at 2026-11-28T10:41:07Z (exit 0) ---
```

A start marker with no end marker means the process was killed rather than
ending (a signal, a crash, the host closing it hard). A hook writes its markers
only when it has a line to write, so a hook that ran quietly leaves nothing.

Credentials (tokens, API keys, `Authorization` values) are redacted before a
line is written, using the same table as `dcredact`. A line over 8 KiB is cut
and says how many bytes were cut.

## Level

`INFO` and above by default. `--verbose` or `DEVMAP_LOG=debug` adds `DEBUG`.
`DEVMAP_LOG` accepts any `tracing` filter directive (`debug`,
`devmap_serve=trace`). The file's level is independent of stderr's, which is
unchanged: `INFO`, or `DEBUG` under `--verbose`.

## Environment

| Variable | Effect |
|---|---|
| `DEVMAP_LOG_DIR` | Use this absolute directory instead of the default. A relative path is refused, because it would resolve against the repository. |
| `DEVMAP_FILE_LOG=0` | Turn the file log off (`0`, `false`, `off`, `no`). |
| `DEVMAP_LOG` | The file's level filter, as above. |

## Rotation and retention

- The live file rotates when it grows past **2 MiB**, or when its last write
  was on an earlier UTC day. The archive is named for that last write.
- Archives older than **7 days** (by modification time) are removed, then the
  oldest archives until `devmap` files together fit **64 MiB**.
- Pruning runs once, when `devmap mcp` or `devmap serve` starts. A hook never
  prunes: hooks are frequent and short.
- Pruning only touches our exact names (`devmap.<stamp>.log`,
  `devmap-hook.<stamp>.log`), never follows a symbolic link, never removes a
  directory, and leaves `devcouncil*` files and anything else alone.
- Several `devmap mcp` processes can run at once. They append whole lines, and
  rotation is serialised by an advisory lock file (`devmap.log.lock`).

A log write never blocks a request. Lines go through a bounded queue to one
writer thread; if the queue is full the line is dropped and counted, and the
count is written as one `WARN [devmap::filelog]` line.

## Reading it: `devmap logs`

```
devmap logs                 # directory, files (newest first), retention
devmap logs --tail 100      # last 100 lines: live file, then the newest archive
devmap logs --tail 100 --hook   # the hook log instead
devmap logs --path          # just the directory
devmap logs --json          # the same, as one JSON object
```

`--json` carries `log_dir`, `log_dir_exists`, `file_log.enabled` (and a
`reason` when it is off), `retention`, `files[]` (`name`, `path`, `stem`,
`kind` of `live` or `archive`, `size_bytes`, `modified`) and, with `--tail`,
`tail.lines`. It only reads; it creates nothing.

## Handing logs to an issue or an agent

```
devmap logs --tail 200 > devmap-log.txt
devmap logs --json --tail 200      # for an agent: one parseable object
```

Look for the last `--- … start …` marker and read from there; an `ERROR` or
`WARN` line just before a missing end marker is usually the cause. Lines are
already redacted, but read the file before attaching it: paths and repository
names are not secrets and are not removed.

## Running tests

The integration tests spawn the real `devmap`, so `.cargo/config.toml` sets
`DEVMAP_FILE_LOG=0` for cargo-run processes and no test writes into your own
log directory. A value already in your shell wins, so
`DEVMAP_FILE_LOG=1 DEVMAP_LOG_DIR=/tmp/devmap-logs cargo run -p devmap-cli -- mcp`
still logs.
