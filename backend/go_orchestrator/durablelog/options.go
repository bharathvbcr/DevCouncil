package durablelog

import (
	"fmt"
	"log/slog"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"time"
)

// Defaults for the zero values of the corresponding Options fields.
const (
	DefaultMaxFileBytes  int64 = 2 << 20
	DefaultRetentionDays       = 7
	DefaultMaxDirBytes   int64 = 64 << 20
	defaultQueue               = 1024
	maxLineBytes               = 16 << 10
)

// Options configures Open. Only Stem is required for an enabled logger.
type Options struct {
	// AppDir is the per-OS folder name ("DevCouncil"; lowercased on XDG).
	AppDir string
	// Stem names the live file: <Stem>.log.
	Stem string
	// OwnedStems are the only stems Prune may touch; it defaults to {Stem}.
	OwnedStems []string
	// DirEnv, DisableEnv and LevelEnv name the environment variables that
	// override the directory, disable the log and set the level.
	DirEnv, DisableEnv, LevelEnv string
	// Dir, when set, is used as is and wins over DirEnv and the default.
	Dir string
	// Product and Mode label the session markers ("devcouncil", "mcp").
	// Product defaults to Stem.
	Product, Mode string
	// Version appears in the start marker.
	Version string
	// Clock is the time source; nil means time.Now.
	Clock func() time.Time
	// MaxFileBytes, RetentionDays and MaxDirBytes default to 2 MiB, 7 days and
	// 64 MiB. A negative value is replaced by the default as well.
	MaxFileBytes  int64
	RetentionDays int
	MaxDirBytes   int64
	// Prune runs Prune once in a goroutine at Open. Long-lived modes only.
	Prune bool
	// Lazy defers creating the file and the start marker to the first record.
	Lazy bool
	// QueueSize bounds the queue between callers and the writer (default 1024).
	QueueSize int
	// OnError receives the first write failure of a run, from the writer
	// goroutine. It must not log through this Logger.
	OnError func(error)
	// Getenv replaces os.Getenv (tests).
	Getenv func(string) string
}

func (o *Options) getenv(k string) string {
	if k == "" {
		return ""
	}
	if o.Getenv != nil {
		return o.Getenv(k)
	}
	return os.Getenv(k)
}

func (o *Options) now() time.Time {
	if o.Clock != nil {
		return o.Clock()
	}
	return time.Now()
}

func (o *Options) policy() Policy {
	p := Policy{RetentionDays: o.RetentionDays, MaxDirBytes: o.MaxDirBytes}
	if p.RetentionDays <= 0 {
		p.RetentionDays = DefaultRetentionDays
	}
	if p.MaxDirBytes <= 0 {
		p.MaxDirBytes = DefaultMaxDirBytes
	}
	return p
}

func (o *Options) maxFile() int64 {
	if o.MaxFileBytes <= 0 {
		return DefaultMaxFileBytes
	}
	return o.MaxFileBytes
}

func disabledValue(v string) bool {
	switch strings.ToLower(strings.TrimSpace(v)) {
	case "0", "false", "off", "no":
		return true
	}
	return false
}

func parseLevel(v string) slog.Level {
	switch strings.ToLower(strings.TrimSpace(v)) {
	case "debug":
		return slog.LevelDebug
	case "warn", "warning":
		return slog.LevelWarn
	case "error":
		return slog.LevelError
	}
	return slog.LevelInfo
}

// DefaultDir is the per-user log directory for appDir on this OS, or "" when
// no home directory can be found.
func DefaultDir(appDir string) string {
	return defaultDir(runtime.GOOS, os.Getenv, os.UserHomeDir, appDir)
}

func defaultDir(goos string, getenv func(string) string, home func() (string, error), appDir string) string {
	switch goos {
	case "windows":
		if base := getenv("LOCALAPPDATA"); base != "" {
			return filepath.Join(base, appDir, "logs")
		}
		h, err := home()
		if err != nil || h == "" {
			return ""
		}
		return filepath.Join(h, "AppData", "Local", appDir, "logs")
	case "darwin":
		h, err := home()
		if err != nil || h == "" {
			return ""
		}
		return filepath.Join(h, "Library", "Logs", appDir)
	}
	if base := getenv("XDG_STATE_HOME"); filepath.IsAbs(base) {
		return filepath.Join(base, strings.ToLower(appDir), "logs")
	}
	h, err := home()
	if err != nil || h == "" {
		return ""
	}
	return filepath.Join(h, ".local", "state", strings.ToLower(appDir), "logs")
}

// ResolveDir is the directory Options selects: Dir, else the absolute path in
// DirEnv, else DefaultDir(AppDir). A relative DirEnv value is an error (it
// could land inside a repository), as is a missing home directory.
func ResolveDir(opts Options) (string, error) {
	if opts.Dir != "" {
		return opts.Dir, nil
	}
	if env := opts.getenv(opts.DirEnv); env != "" {
		if !isAbs(env) {
			return "", fmt.Errorf("durablelog: %s=%q is not an absolute path; file logging is off", opts.DirEnv, env)
		}
		return env, nil
	}
	var dir string
	if opts.Getenv != nil {
		dir = defaultDir(runtime.GOOS, opts.Getenv, os.UserHomeDir, opts.AppDir)
	} else {
		dir = DefaultDir(opts.AppDir)
	}
	if dir == "" {
		return "", fmt.Errorf("durablelog: no home directory; file logging is off")
	}
	return dir, nil
}

// Disabled reports whether DisableEnv turns file logging off.
func Disabled(opts Options) bool { return disabledValue(opts.getenv(opts.DisableEnv)) }
