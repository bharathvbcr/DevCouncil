// Command dcrelease is the release identity gate (package
// devcouncil/release). The release workflows run it before any build:
//
//	go -C backend/go_orchestrator run ./cmd/dcrelease [--tag vX.Y.Z] [--artifacts DIR] [--root DIR]
//
// A relative --artifacts is resolved against the checkout root, because
// `go -C` has already moved the working directory into the module. A path
// that leaves that root is refused: Join cleans "..", and an absolute path
// was previously used unchanged, so both could still print OK.
//
// --tag-at-head adds the one check CI structurally cannot make: that the
// tag, if it already exists, names HEAD (see release.TagNamesHead). ci:local
// passes it before a push.
//
// --generate-compat PATH writes release-compat.json for --tag from the
// checkout and the assets in --artifacts, then checks what it wrote. --compat
// PATH checks an existing one; a release-compat.json at the top of --artifacts
// is checked without the flag. Either way the manifest must name the release
// commit: --commit SHA, or HEAD. Both paths follow the --artifacts rules above.
//
// Exit codes: 0 identity holds · 1 mismatch · 2 the check could not run.
// Only a built binary carries all three: `go run` reports any non-zero exit
// as 1 (printing "exit status 2"). The workflows only need pass/fail and use
// `go run`; ci:local builds the binary so the distinction survives.
package main

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"syscall"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/release"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

const usage = "Usage: go -C backend/go_orchestrator run ./cmd/dcrelease [--tag vX.Y.Z [--tag-at-head]] [--artifacts DIR [--compat PATH | --generate-compat PATH] [--commit SHA]] [--root DIR]"

type args struct {
	tag, artifacts, root           string
	compat, generateCompat, commit string
	tagAtHead, help                bool
}

func parseArgs(argv []string) (args, error) {
	var out args
	value := func(i *int, flag string) (string, error) {
		*i++
		if *i >= len(argv) || argv[*i] == "" {
			return "", fmt.Errorf("%s needs a value", flag)
		}
		return argv[*i], nil
	}
	for i := 0; i < len(argv); i++ {
		var err error
		switch arg := argv[i]; arg {
		case "-h", "--help":
			out.help = true
		case "--tag":
			out.tag, err = value(&i, arg)
		case "--artifacts":
			out.artifacts, err = value(&i, arg)
		case "--compat":
			out.compat, err = value(&i, arg)
		case "--generate-compat":
			out.generateCompat, err = value(&i, arg)
		case "--commit":
			out.commit, err = value(&i, arg)
		case "--root":
			out.root, err = value(&i, arg)
		case "--tag-at-head":
			out.tagAtHead = true
		default:
			err = fmt.Errorf("unknown argument: %s", arg)
		}
		if err != nil {
			return args{}, err
		}
	}
	if out.tagAtHead && out.tag == "" {
		return args{}, errors.New("--tag-at-head needs --tag")
	}
	// A manifest is mostly digests. Without the assets there is nothing to hold
	// them to, and an OK would claim a check that did not run.
	for _, f := range []struct{ name, value string }{
		{"--compat", out.compat}, {"--generate-compat", out.generateCompat}, {"--commit", out.commit},
	} {
		if f.value != "" && out.artifacts == "" {
			return args{}, fmt.Errorf("%s needs --artifacts", f.name)
		}
	}
	if out.commit != "" && !release.IsCommitSHA(out.commit) {
		return args{}, fmt.Errorf("--commit must be a 40-character lowercase hex SHA, got %q", out.commit)
	}
	if out.generateCompat != "" {
		if out.tag == "" {
			return args{}, errors.New("--generate-compat needs --tag")
		}
		if out.compat != "" {
			return args{}, errors.New("--compat and --generate-compat cannot be combined; a generated manifest is always checked")
		}
		// The asset is downloaded by name, and this also keeps a mistyped path
		// from overwriting a source file.
		if filepath.Base(out.generateCompat) != release.CompatManifestName {
			return args{}, fmt.Errorf("--generate-compat must name a file called %s, got %q", release.CompatManifestName, out.generateCompat)
		}
	}
	// `go -C` has already moved the working directory into the module, so a
	// relative root names a directory the caller did not mean.
	if out.root != "" && !filepath.IsAbs(out.root) {
		return args{}, fmt.Errorf("--root must be an absolute path, got %q (under go -C the working directory is the Go module)", out.root)
	}
	return out, nil
}

// errOutside is the containment refusal for a path flag. It is a failed check
// (exit 1), not a usage error: the flag parsed, and the path it names is not
// in this checkout.
var errOutside = errors.New("is outside the checkout")

// withinCheckout resolves the path given to flag against root. An empty value
// stays empty. A relative path is joined to the checkout. Root and candidate
// are then resolved through symlinks (as far as they exist) and compared, so
// a link inside the checkout that points out, a dangling link (its target's
// directory part is resolved, its missing tail is kept), and a root that is
// itself a link are all judged by where they really lead. A missing
// path that resolves inside is not a containment failure.
func withinCheckout(root, flag, path string) (string, error) {
	if path == "" {
		return "", nil
	}
	candidate := filepath.Clean(path)
	if !filepath.IsAbs(candidate) {
		candidate = filepath.Join(root, candidate)
	}
	rootResolved, err := resolveExisting(root)
	if err != nil {
		return "", fmt.Errorf("%s: %w", flag, err)
	}
	resolved, err := resolveExisting(candidate)
	if err != nil {
		return "", fmt.Errorf("%s: %w", flag, err)
	}
	if !pathInside(rootResolved, resolved) {
		return "", fmt.Errorf("%s %w", flag, errOutside)
	}
	return candidate, nil
}

// pathInside reports whether path is root or a directory under it. A sibling
// such as root+"-evil" is outside, and so is another volume.
func pathInside(root, path string) bool {
	if filepath.VolumeName(root) != filepath.VolumeName(path) {
		return false
	}
	rel, err := filepath.Rel(root, path)
	if err != nil {
		return false
	}
	return rel != ".." && !strings.HasPrefix(rel, ".."+string(filepath.Separator))
}

// resolveExisting follows symlinks as far as the path exists, then reattaches
// the missing tail. EvalSymlinks fails on a path that is not there, and it
// also fails on a dangling symlink; peeling that link and keeping its name
// would call an outside target contained. A chain that does not finish is an
// error, not a path.
func resolveExisting(p string) (string, error) {
	abs, err := filepath.Abs(p)
	if err != nil {
		return "", err
	}
	cur := abs
	rest := ""
	for steps := 0; steps < 256; steps++ {
		if resolved, err := filepath.EvalSymlinks(cur); err == nil {
			if rest == "" {
				return resolved, nil
			}
			return filepath.Join(resolved, rest), nil
		}
		fi, lerr := os.Lstat(cur)
		if lerr != nil && !os.IsNotExist(lerr) {
			return "", lerr
		}
		if lerr == nil && fi.Mode()&os.ModeSymlink != 0 {
			target, rerr := os.Readlink(cur)
			if rerr != nil {
				return "", rerr
			}
			if !filepath.IsAbs(target) {
				// Concatenated, not Joined: Join would clean ".." lexically.
				target = filepath.Dir(cur) + string(filepath.Separator) + target
			}
			// The target's directory part may itself be a link, so ".." in it
			// is taken from its real location. A directory that cannot be
			// resolved is an error, never a lexical guess.
			dirPart, base := target, ""
			if i := strings.LastIndex(target, string(filepath.Separator)); i >= 0 {
				dirPart, base = target[:i+1], target[i+1:]
			}
			if base == "" || base == "." || base == ".." {
				dirPart, base = target, ""
			}
			dir, derr := filepath.EvalSymlinks(dirPart)
			if derr != nil {
				return "", derr
			}
			cur = filepath.Join(dir, base)
			continue
		}
		if lerr == nil {
			// Present, not a symlink, and EvalSymlinks still failed.
			return "", fmt.Errorf("resolve %s", cur)
		}
		parent := filepath.Dir(cur)
		if parent == cur {
			return abs, nil
		}
		rest = filepath.Join(filepath.Base(cur), rest)
		cur = parent
	}
	return "", errors.New("symlink resolution did not converge")
}

// revParse resolves rev to a commit sha, or "" when no such rev exists. A git
// that cannot run is an error, never an empty answer.
//
// The command comes from proc.GitCommand, so the git that answers is found
// outside the repository and carries the host's guards: a git the checkout
// carries on PATH could otherwise name any commit as HEAD, and would run with
// the releaser's authority. --end-of-options keeps rev a revision.
func revParse(root, rev string) (string, error) {
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	cmd, err := proc.GitCommand(ctx, root, "rev-parse", "-q", "--verify", "--end-of-options", rev+"^{commit}")
	if err != nil {
		return "", fmt.Errorf("git rev-parse %s: %w", rev, err)
	}
	cmd.WaitDelay = 2 * time.Second
	var out bytes.Buffer
	cmd.Stdout = &out
	err, timedOut := proc.RunBounded(ctx, cmd.Run)
	if timedOut {
		return "", fmt.Errorf("git rev-parse %s timed out after 30s", rev)
	}
	sha := strings.TrimSpace(out.String())
	var exit *exec.ExitError
	if err != nil && !(errors.As(err, &exit) && exit.ExitCode() == 1 && sha == "") {
		return "", fmt.Errorf("git rev-parse %s: %w", rev, err)
	}
	return sha, nil
}

func run(argv []string, stdout, stderr io.Writer) int {
	a, err := parseArgs(argv)
	if err != nil {
		fmt.Fprintf(stderr, "dcrelease: %v\n%s\n", err, usage)
		return 2
	}
	if a.help {
		fmt.Fprintln(stdout, usage)
		return 0
	}
	root := a.root
	if root == "" {
		wd, err := os.Getwd()
		if err == nil {
			root, err = release.FindRoot(wd)
		}
		if err != nil {
			fmt.Fprintf(stderr, "dcrelease: %v\n", err)
			return 2
		}
	}
	var artifacts, compat, generateCompat string
	for _, p := range []struct {
		flag, value string
		out         *string
	}{
		{"--artifacts", a.artifacts, &artifacts},
		{"--compat", a.compat, &compat},
		{"--generate-compat", a.generateCompat, &generateCompat},
	} {
		resolved, err := withinCheckout(root, p.flag, p.value)
		if err != nil {
			if errors.Is(err, errOutside) {
				fmt.Fprintf(stderr, "FAIL: %v\n", err)
				return 1
			}
			fmt.Fprintf(stderr, "dcrelease: %v\n", err)
			return 2
		}
		*p.out = resolved
	}
	if a.tagAtHead {
		head, err := revParse(root, "HEAD")
		if err == nil && head == "" {
			err = errors.New("could not resolve HEAD")
		}
		var tagSha string
		if err == nil {
			tagSha, err = revParse(root, "refs/tags/"+a.tag)
		}
		if err != nil {
			fmt.Fprintf(stderr, "dcrelease: %v\n", err)
			return 2
		}
		if reason := release.TagNamesHead(a.tag, tagSha, head); reason != "" {
			fmt.Fprintf(stderr, "FAIL: %s\n", reason)
			return 1
		}
		fmt.Fprintf(stdout, "OK: %s would publish the notes at HEAD\n", a.tag)
	}
	if compat == "" && generateCompat == "" && artifacts != "" {
		candidate := filepath.Join(artifacts, release.CompatManifestName)
		if _, err := os.Lstat(candidate); err == nil {
			compat = candidate
		} else if !errors.Is(err, fs.ErrNotExist) && !errors.Is(err, syscall.ENOTDIR) {
			fmt.Fprintf(stderr, "dcrelease: %v\n", err)
			return 2
		}
	}
	commit := a.commit
	if commit == "" && (compat != "" || generateCompat != "") {
		commit, err = revParse(root, "HEAD")
		if err == nil && commit == "" {
			err = errors.New("could not resolve HEAD")
		}
		if err != nil {
			fmt.Fprintf(stderr, "dcrelease: %v; pass --commit\n", err)
			return 2
		}
	}
	src := release.DefaultSources(root)
	opts := release.Options{Tag: a.tag, ArtifactsDir: artifacts, CompatPath: compat, Commit: commit}
	result := release.Inspect(src, opts)
	if generateCompat != "" && len(result.Errors) == 0 {
		// Written only once everything else holds, so a refused release leaves
		// no manifest behind, then read back through the same check a later
		// run makes.
		manifest, err := release.GenerateCompatManifest(src, a.tag, commit, artifacts)
		if err != nil {
			fmt.Fprintf(stderr, "FAIL: %v\n", err)
			return 1
		}
		if err := release.WriteCompatManifest(generateCompat, manifest); err != nil {
			fmt.Fprintf(stderr, "dcrelease: %v\n", err)
			return 2
		}
		opts.CompatPath = generateCompat
		result = release.Inspect(src, opts)
	}
	if len(result.Errors) > 0 {
		for _, e := range result.Errors {
			fmt.Fprintf(stderr, "FAIL: %s\n", e)
		}
		return 1
	}
	if generateCompat != "" {
		fmt.Fprintf(stdout, "OK: wrote %s for %s at %s\n", generateCompat, a.tag, commit)
	}
	fmt.Fprintf(stdout, "OK: product version %s is consistent\n", result.Version)
	return 0
}

func main() {
	os.Exit(run(os.Args[1:], os.Stdout, os.Stderr))
}
