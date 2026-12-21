// Package durablelog is a small, app-agnostic, durable file log for the
// background modes of a command-line tool (an MCP server on stdio, an agent
// hook) whose stderr is discarded by the host that launched it. DevCouncil,
// Manvi and Jarvis share it; it depends only on the standard library and the
// stdlib-only secretredact package.
//
// # Behaviour
//
// Open returns a [Logger] whose [Logger.Handler] is an [slog.Handler]. Records
// are formatted as one plain-text line each,
//
//	<RFC3339 UTC> <LEVEL> [<target>] <msg> key=value...
//
// redacted by [Redact], and handed to one writer goroutine through a bounded
// queue. A full queue drops the record and counts it; the count is written as
// a summary line. The request path therefore never waits on the disk. stdout
// is never touched. [Logger.Close] drains the queue within the caller's
// context and writes an end marker.
//
// The live file is <Dir>/<Stem>.log (mode 0600, directory 0700, symlinks and
// non-regular files refused). It is rotated, under an advisory lock sidecar
// <Stem>.log.lock, to <Stem>.<YYYY-MM-DD>T<HHMMSS>Z.log (".1", ".2" on a name
// collision) when it would exceed MaxFileBytes or when its mtime's UTC date is
// not today. [Prune] removes archives older than RetentionDays and then the
// oldest archives until the owned archives fit MaxDirBytes; it touches only
// regular files whose stem the caller owns.
//
// # Location
//
// [DefaultDir] is ~/Library/Logs/<AppDir> on macOS, %LOCALAPPDATA%\<AppDir>\logs
// on Windows, and $XDG_STATE_HOME/<appdir>/logs (or ~/.local/state/<appdir>/logs)
// elsewhere. Options.DirEnv overrides it with an absolute directory (a relative
// one is refused, so a log can never land in a repository); Options.DisableEnv
// set to 0, false, off or no turns the log off; Options.LevelEnv set to debug,
// info, warn or error picks the threshold (default info). Under "go test" a
// logger with neither Options.Dir nor the directory variable set is disabled,
// so tests never write to the real user directory.
//
// # API
//
//	Open(Options) (*Logger, error)        // never returns a nil Logger; disabled loggers discard
//	(*Logger).Handler() slog.Handler
//	(*Logger).Slog() *slog.Logger
//	(*Logger).StderrWriter(target) io.Writer // line-splitting mirror for a process's stderr
//	(*Logger).SetOutcome(string)          // recorded in the end marker (default "ok")
//	(*Logger).Dropped() uint64
//	(*Logger).Close(ctx context.Context)  // bounded flush
//	Prune(dir, ownedStems, now, Policy) (Summary, error)
//	DefaultDir(appDir) string
//	List(dir) ([]FileInfo, error)         // newest first
//	Tail(dir, stem, n) ([]string, error)  // newest archive + live
//	Redact(string) string
//
// A caller that must leave no trace for events with nothing to report (a hook
// that is a silent no-op) sets Options.Lazy: the file, and the start marker,
// appear only with the first record. Pruning belongs to one long-lived mode
// only (Options.Prune); never enable it on a per-event process.
package durablelog
