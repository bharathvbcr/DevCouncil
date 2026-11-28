# Durable log for `devcouncil mcp` and `devcouncil hook`

The MCP server and the hook command run under agent hosts that discard stderr,
so a failure there used to leave nothing to read. Both modes now keep a
per-user log file. Other commands still write to their terminal only.

| | |
|---|---|
| Where | macOS `~/Library/Logs/DevCouncil`; Windows `%LOCALAPPDATA%\DevCouncil\logs`; otherwise `$XDG_STATE_HOME/devcouncil/logs` or `~/.local/state/devcouncil/logs`. Never inside a repository. |
| Files | `devcouncil.log` (mcp), `devcouncil-hook.log` (hook); directory mode 0700, files 0600; a symlink or non-regular file in their place is refused. |
| Override | `DEVCOUNCIL_LOG_DIR` (absolute path only), `DEVCOUNCIL_FILE_LOG=0` to turn it off, `DEVCOUNCIL_LOG_LEVEL=debug` (default `info`). |
| Rotation | At 2 MiB, or when the file's UTC date is not today, to `devcouncil.<YYYY-MM-DD>T<HHMMSS>Z.log` (`.1`, `.2` on a name collision), under the lock sidecar `devcouncil.log.lock`. Off unix the lock is a best-effort exclusive-create file. |
| Retention | 7 days by mtime, and 64 MiB for the archives of the stems DevCouncil owns, oldest first. Only the `mcp` mode prunes, once at startup. DevMap's files (`devmap*`) in the same directory are never touched. |

Each line is `<RFC3339 UTC> <LEVEL> [<target>] <message> key=value...`. A session
is bracketed by `--- devcouncil mcp start pid N at T (vX.Y.Z, os arch) ---` and an
end marker carrying the outcome (`ok`, `exit 2`). Everything the mode writes to
stderr is also kept, as `WARN [stderr]` lines. Secrets (bearer tokens,
Authorization headers, `password=`/`token=`/`api_key=` pairs, URL passwords,
JWTs, provider key shapes, PEM keys) are replaced by `[REDACTED]` before a line
is written; redaction errs on the side of removing too much.

Writes never block the MCP request path: records go through a bounded queue to
one writer goroutine. When the queue is full the record is dropped and counted,
and the count appears as a `dropped N log records` line. On shutdown the queue
is flushed for at most two seconds.

The hook is a silent no-op for retired events, and stays one: it opens the log
only when it exits non-zero (for example `hook enable`, or a failing
`hook status`) or when `DEVCOUNCIL_LOG_LEVEL=debug`.

## Reading it

```
devcouncil logs                 # directory, files newest first, retention
devcouncil logs --path          # just the directory
devcouncil logs --tail 50       # last 50 lines of the mcp log (newest archive + live)
devcouncil logs --tail 50 --hook --json
```

`--json` prints one object: `dir`, `enabled`, `retention`
(`days`, `max_dir_bytes`, `max_file_bytes`), `files` (`name`, `path`, `stem`,
`live`, `bytes`, `modified`) and, with `--tail`, `tail` (`stem`, `lines`).

The implementation is the public package
`backend/go_orchestrator/durablelog`, written to be shared by other Go
programs; its package comment documents the API.
