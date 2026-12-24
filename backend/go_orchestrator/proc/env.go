package proc

import (
	"runtime"
	"slices"
	"strings"
)

// baseEnvAllow names the host variables a child DevCouncil starts from code it
// does not own (a repository's verification command, another app's script)
// may inherit. Everything else is dropped. The list is what the common
// toolchains need to find themselves and their caches (PATH, HOME, the Go,
// Cargo, Rustup, Node, Python and JVM roots) and to behave like a
// terminal-less CI run. No variable on it holds a credential, but HOME, and
// what stands for it on Windows, name folders in which other tools keep theirs.
// A caller that needs more names them in ScrubEnv's extra.
//
// DevCouncil owns this list. It is not shared with any host that embeds
// DevCouncil: the embedder is downstream and decides its own.
var baseEnvAllow = map[string]struct{}{
	"PATH": {}, "HOME": {}, "USER": {}, "LOGNAME": {}, "SHELL": {},
	"TMPDIR": {}, "TMP": {}, "TEMP": {}, "TZ": {}, "TERM": {}, "COLORTERM": {}, "NO_COLOR": {}, "CI": {},
	"LANG": {}, "LANGUAGE": {},
	"GOCACHE": {}, "GOMODCACHE": {}, "GOPATH": {}, "GOROOT": {}, "GOFLAGS": {}, "GOTOOLCHAIN": {}, "GOENV": {},
	"CARGO_HOME": {}, "CARGO_TARGET_DIR": {}, "RUSTUP_HOME": {}, "RUSTUP_TOOLCHAIN": {},
	"NVM_DIR": {}, "NODE_PATH": {}, "PYENV_ROOT": {}, "VIRTUAL_ENV": {}, "JAVA_HOME": {},
	"XDG_CACHE_HOME": {}, "XDG_CONFIG_HOME": {}, "XDG_DATA_HOME": {}, "XDG_RUNTIME_DIR": {},
	"DEVELOPER_DIR": {}, "SDKROOT": {},
}

// windowsEnvAllow is what HOME stands for on Windows: without LOCALAPPDATA the
// Go command has no build cache and refuses to run, and without USERPROFILE it
// and Cargo have no home.
var windowsEnvAllow = map[string]struct{}{"LOCALAPPDATA": {}, "USERPROFILE": {}}

// baseEnvAllowPrefixes admits families: LC_ALL, LC_CTYPE and the rest.
var baseEnvAllowPrefixes = []string{"LC_"}

// envName is name as goos compares it: exactly, or without regard to case on
// Windows, where the search path is usually spelled Path.
func envName(goos, name string) string {
	if goos == "windows" {
		return strings.ToUpper(name)
	}
	return name
}

// baseEnvAllowed reports whether name, as [envName] returns it, is on goos's
// base allowlist.
func baseEnvAllowed(goos, name string) bool {
	if _, ok := baseEnvAllow[name]; ok {
		return true
	}
	if goos == "windows" {
		if _, ok := windowsEnvAllow[name]; ok {
			return true
		}
	}
	for _, prefix := range baseEnvAllowPrefixes {
		if strings.HasPrefix(name, prefix) {
			return true
		}
	}
	return false
}

// ScrubEnv filters environ (KEY=VALUE entries, as os.Environ returns them)
// down to the base allowlist plus the names in extra. It always returns a
// non-nil slice: a nil Cmd.Env means "inherit everything", which is exactly
// what this exists to prevent.
func ScrubEnv(environ []string, extra ...string) []string {
	return scrubEnv(runtime.GOOS, environ, extra)
}

func scrubEnv(goos string, environ, extra []string) []string {
	out := make([]string, 0, len(environ))
	kept := map[string]int{} // where a name's entry is in out
	for _, kv := range environ {
		name, _, ok := strings.Cut(kv, "=")
		if !ok {
			continue
		}
		name = envName(goos, name)
		named := func(e string) bool { return envName(goos, e) == name }
		if baseEnvAllowed(goos, name) || slices.ContainsFunc(extra, named) {
			// Spellings of one Windows name are one variable; the last one
			// counts, as in os/exec.
			if at, again := kept[name]; again && goos == "windows" {
				out[at] = kv
				continue
			}
			kept[name] = len(out)
			out = append(out, kv)
		}
	}
	return out
}
