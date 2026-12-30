package repomap

import (
	"cmp"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/safefile"
)

// The manifest (repo_map.json) declares subsystems coarser than the code
// graph's one-directory areas, so overlaying it can only widen what the write
// gate's neighbour rung allows. That is why a manifest is either shown to be
// DevMap's current account of the tree it is applied to, from the same build as
// the graph beside it, or not used at all: a map built without it answers
// exactly as it would had the file never existed.

const (
	// StatusTimeout bounds the one `devmap status` a load runs when its caller
	// sets no deadline. The answer takes under a second on a tree of four thousand
	// files. An MCP host waits for it before it answers `initialize`, and what
	// starts that host gives up after 30 seconds (startup_timeout_sec in
	// integrate.rs), so giving up early costs the declared subsystems and giving up
	// late costs every tool.
	StatusTimeout = 5 * time.Second
	// maxStatusBytes bounds its reply, which `--summary` keeps to a few KiB.
	maxStatusBytes = 1 << 20
	// minStatusSchema is the store schema a devmap must speak for its answer to
	// count. Couplings also come from files no index hashes, such as an ignored
	// tsconfig that another one extends, and a devmap of schema 45 calls the index
	// current after one of them is gone. The status names no build that can be
	// ordered, so the schema stands in for it: every main build of schema 48 or
	// later compares those files.
	minStatusSchema = 48
)

// readUnaliased reads one of DevMap's files whole, and only as a regular file
// with one name.
//
// A symbolic link is refused rather than followed: the write gate protects the
// state directory by path, and a link would let a file outside it, one an agent
// may write, decide what the gate allows. A second hard link does the same under
// a name no rule can see through, so a file with one is refused as well. The
// non-blocking open keeps a FIFO from hanging a session start.
func readUnaliased(path string, max int64) (raw []byte, err error) {
	dir, err := os.OpenRoot(filepath.Dir(path))
	if err != nil {
		return nil, fmt.Errorf("repomap: reading %s: %w", path, err)
	}
	defer func() { err = errors.Join(err, dir.Close()) }()

	name := filepath.Base(path)
	info, err := dir.Lstat(name)
	if err != nil {
		return nil, fmt.Errorf("repomap: reading %s: %w", path, err)
	}
	if safefile.IsReparsePoint(info) {
		return nil, fmt.Errorf("repomap: %s is a symbolic link; it is read only as a regular file under its own name", path)
	}
	if !info.Mode().IsRegular() {
		return nil, fmt.Errorf("repomap: %s is not a regular file", path)
	}
	f, err := safefile.OpenNoFollow(dir, name, os.O_RDONLY, 0)
	if err != nil {
		return nil, fmt.Errorf("repomap: reading %s: %w", path, err)
	}
	defer func() { err = errors.Join(err, f.Close()) }()
	// Asked again of the handle: the name can change type between the two.
	if opened, statErr := f.Stat(); statErr != nil {
		return nil, fmt.Errorf("repomap: reading %s: %w", path, statErr)
	} else if !opened.Mode().IsRegular() {
		return nil, fmt.Errorf("repomap: %s is not a regular file", path)
	}
	if links, linkErr := safefile.LinkCount(f); linkErr != nil {
		return nil, fmt.Errorf("repomap: counting the names of %s: %w", path, linkErr)
	} else if links != 1 {
		return nil, fmt.Errorf("repomap: %s has %d names (hard links), and one of them may be where an agent can write", path, links)
	}
	raw, err = readBounded(f, max)
	if err != nil {
		return nil, fmt.Errorf("repomap: reading %s: %w", path, err)
	}
	return raw, nil
}

// readRepoMapManifest reads a manifest and its freshness stamp from one set of
// bytes, so the stamp that is checked is the stamp of the subsystems used.
func readRepoMapManifest(repoMapPath string, max int64) (*repoMapManifest, *RepoMapStamp, error) {
	raw, err := readUnaliased(repoMapPath, max)
	if err != nil {
		return nil, nil, err
	}
	var m repoMapManifest
	if err := json.Unmarshal(raw, &m); err != nil {
		return nil, nil, fmt.Errorf("repomap: %s is not a valid repo_map manifest: %w", repoMapPath, err)
	}
	stamp, err := decodeRepoMapStamp(raw, repoMapPath)
	if err != nil {
		return nil, nil, err
	}
	return &m, stamp, nil
}

// manifestMismatch says why a manifest does not go with g, or returns nil when it
// does: its stamp must name g's build, and it must say which area each of g's
// files is in.
//
// `devmap build --manifest` writes both files from one generation, but a
// refresh rewrites repo_map.json alone, so the two disagreeing is ordinary and
// neither order is safe: subsystems from one tree laid over the couplings of
// another describe no build that ever ran. The generation is not enough on its
// own, because a store rebuilt from nothing counts from one again; the digests
// are what tell those apart.
//
// graph_degraded is deliberately not a reason. It says the analysis was
// partial, which the code graph of the same generation carries too and is used
// with; it is reported instead (see overlayManifest).
func manifestMismatch(manifest *repoMapManifest, stamp *RepoMapStamp, g graph) []string {
	reasons := stamp.unfresh(0)
	switch mine, graphs := stamp.Freshness.GenerationID, g.Meta.DevmapRust.GenerationID; {
	case mine <= 0 || graphs <= 0:
		reasons = append(reasons, fmt.Sprintf("the repo map names generation %d and the code graph %d, and "+
			"without a generation in each nothing shows they came from one build", mine, graphs))
	case mine != graphs:
		reasons = append(reasons, fmt.Sprintf("the repo map was written from generation %d and the code graph from %d", mine, graphs))
	}
	if stamp.IndexedHash != g.IndexedHash {
		reasons = append(reasons, fmt.Sprintf("repo map indexed_hash %q is not the code graph's %q", stamp.IndexedHash, g.IndexedHash))
	}
	if stamp.ContentFingerprint != g.ContentFingerprint {
		reasons = append(reasons, fmt.Sprintf("repo map content_fingerprint %q is not the code graph's %q",
			stamp.ContentFingerprint, g.ContentFingerprint))
	}
	placed := make(map[string]bool, len(manifest.Files))
	for _, f := range manifest.Files {
		placed[normalize(f.Path)] = normalize(f.Area) != ""
	}
	missing, first := 0, ""
	for _, n := range g.Nodes {
		if p := normalize(n.Path); n.Kind == "file" && p != "" && !placed[p] {
			if missing++; first == "" || p < first {
				first = p
			}
		}
	}
	if missing > 0 {
		reasons = append(reasons, fmt.Sprintf("the repo map does not say which area %d of the code graph's files are in (%s is one)", missing, first))
	}
	return reasons
}

// pair is the two files a map is loaded from, as they were before either was read.
type pair struct {
	graph, manifest fs.FileInfo
	generation      int
}

// currentFor returns nil when p is what the store of root's state directory last
// wrote and that store describes root's files as they are now. s is what DevMap says
// of that store.
//
// Nothing inside the two files can show it. Both come from any store the caller
// of `devmap manifest --db` names, with any digests its flags supply, and the
// commit in them is the one checked out when they were exported and not when the
// tree was read. So it is asked in two parts:
//
//   - `devmap status` on that store must say that the files it wrote are
//     unchanged, that they are from its latest generation, and that the
//     generation matches the tree. It reads the tree to answer, so an edit, a new
//     file and a commit all count, and a commit that changes no file does not;
//   - the store must be root's own and have written these two files; see
//     [indexStatus.wrote].
func (s *indexStatus) currentFor(root string, p pair, agentMayWrite func(path string) bool) error {
	switch {
	case !s.IsFresh || !s.SourceFresh:
		reason := s.DegradedReason
		if reason == "" {
			reason = "no reason given"
		}
		return fmt.Errorf("devmap status does not call the index current: %s", reason)
	case !s.Artifacts.Current || !s.Artifacts.Outputs.RepoMap || !s.Artifacts.Outputs.CodeGraph:
		return fmt.Errorf("devmap status does not call the files current: %s", s.Artifacts.Reason)
	case s.SpeaksSchema < minStatusSchema:
		return fmt.Errorf("the devmap that was asked speaks store schema %d, and one older than %d can call an index "+
			"current after a file its couplings came from has changed; install a newer devmap", s.SpeaksSchema, minStatusSchema)
	case s.GenerationID != p.generation:
		return fmt.Errorf("the store is at generation %d and the files are from %d", s.GenerationID, p.generation)
	}
	return s.wrote(root, map[string]fs.FileInfo{"repo_map": p.manifest, "code_graph": p.graph}, agentMayWrite)
}

// vouchesForGraph returns nil when the code graph that was read is the one the store
// of root's state directory wrote, unchanged since, and that store's index was made
// from root's files.
//
// How old it is does not matter: the couplings of an earlier generation were real
// ones, and a build that writes no files, a refresh of repo_map.json alone and every
// edit leave the graph behind. Whose it is does, because `dev map *` needs no lease
// and can put the graph of any store in this one's place, or any store in place of
// this one.
func (s *indexStatus) vouchesForGraph(root string, was fs.FileInfo, agentMayWrite func(path string) bool) error {
	if !s.Artifacts.Outputs.CodeGraph {
		return fmt.Errorf("the store of this checkout does not say that it wrote the file as it is now (%s)",
			cmp.Or(s.Artifacts.Reason, "devmap status gives no reason"))
	}
	return s.wrote(root, map[string]fs.FileInfo{"code_graph": was}, agentMayWrite)
}

// wrote returns nil when the store's index was made from root's files (see
// [indexOrigin.vouchedFor]) and the stamp beside the store records the given files,
// named by role, as the ones it wrote.
//
// The stamp must also say that the tree is root, because `devmap status` answers
// about whichever tree the store was built from. An export from another store leaves
// its record beside that store, and one that sent the real store's output elsewhere
// names other files.
//
// The files are compared after DevMap has answered with what they were before they
// were read: DevMap replaces a file and never writes into one, so a file swapped in
// between is not the one that was checked. Size and time are compared too, because a
// file system may give the number of a file that is gone to the next one.
func (s *indexStatus) wrote(root string, files map[string]fs.FileInfo, agentMayWrite func(path string) bool) error {
	if err := s.IndexOrigin.vouchedFor(root, agentMayWrite); err != nil {
		return err
	}
	stampPath := ArtifactStampPath(root)
	raw, err := readUnaliased(stampPath, MaxStampBytes)
	if err != nil {
		return err
	}
	stamp, err := decodeArtifactStamp(raw, stampPath)
	if err != nil {
		return err
	}
	if stamp.Version != ArtifactStampVersion {
		return fmt.Errorf("%s is version %d, expected %d", stampPath, stamp.Version, ArtifactStampVersion)
	}
	// A relative root would name whichever repository this process was started in.
	if of, _, issue := stringInput(stamp.Inputs, "repo_root"); issue != "" || !filepath.IsAbs(of) || !sameFile(of, root) {
		return fmt.Errorf("%s is about the files of %q, not of %s", stampPath, of, root)
	}
	for role, was := range files {
		i := slices.IndexFunc(stamp.Outputs, func(r ArtifactRecord) bool { return r.Role == role })
		if i < 0 {
			return fmt.Errorf("%s does not record a %s", stampPath, role)
		}
		record := stamp.Outputs[i]
		written, err := os.Stat(record.Path)
		if err != nil {
			return fmt.Errorf("the %s that %s records: %w", role, stampPath, err)
		}
		if was == nil || !os.SameFile(written, was) || uint64(was.Size()) != record.Len || was.ModTime().UnixNano() != record.MtimeNs {
			return fmt.Errorf("%s records %s as the %s, which is not the file read", stampPath, record.Path, role)
		}
	}
	return nil
}

// sameFile reports whether two paths name one existing file or directory.
func sameFile(a, b string) bool {
	infoA, err := os.Stat(a)
	if err != nil {
		return false
	}
	infoB, err := os.Stat(b)
	return err == nil && os.SameFile(infoA, infoB)
}

// indexStatus is the part of `devmap status --json` that says whether a store and
// the files written from it are current. A key that is absent or null decodes as
// false, which reads as not current.
type indexStatus struct {
	IsFresh        bool   `json:"is_fresh"`
	SourceFresh    bool   `json:"source_freshness_verified"`
	GenerationID   int    `json:"generation_id"`
	SpeaksSchema   int    `json:"expected_schema_version"`
	DegradedReason string `json:"degraded_reason"`
	// IndexOrigin has no kind when the devmap is too old to know.
	IndexOrigin indexOrigin `json:"index_origin"`
	Artifacts   struct {
		Current bool   `json:"current"`
		Reason  string `json:"reason"`
		Outputs struct {
			RepoMap   bool `json:"repo_map"`
			CodeGraph bool `json:"code_graph"`
		} `json:"outputs"`
	} `json:"artifacts"`
}

// indexOrigin is DevMap's record of where a store's index was made. Importing
// replaces the record, whatever the imported index said of itself, and only a full
// build into a new store makes one that says "built".
type indexOrigin struct {
	Kind     string `json:"kind"`
	RepoRoot string `json:"repo_root"`
	Donor    string `json:"donor"`
}

// The kinds of reason not to believe a file that differ in what mends them; see remedyFor.
var (
	// errMadeElsewhere: only `devmap build --full` makes the index anew.
	errMadeElsewhere = errors.New("only an index made from this checkout's own files is believed")
	// errInReach: the state directory is where the judged agent could write.
	errInReach = errors.New("only files out of its reach are believed")
)

// unanswered is a question DevMap did not answer. Building again does not mend it.
type unanswered struct{ error }

func (u unanswered) Unwrap() error { return u.error }

// vouchedFor returns nil when the index was made from root's files, or began as a
// copy of the main checkout's own index in a store agentMayWrite does not reach.
//
// Every other check compares the store with the files by hashes the store holds, so
// whoever made it chose the answer: an index can carry the hashes of these files
// and couplings they do not have. `dev map *` needs no lease and can import one.
func (o indexOrigin) vouchedFor(root string, agentMayWrite func(path string) bool) error {
	switch o.Kind {
	case "":
		return unanswered{errors.New("the devmap that was asked does not say where the index was made; install a newer devmap")}
	case "built":
	case "seeded":
		if o.Donor == "" {
			return fmt.Errorf("the index was seeded and names no store it was copied from: %w", errMadeElsewhere)
		}
		if agentMayWrite != nil && agentMayWrite(o.Donor) {
			return fmt.Errorf("the agent this gate judges could write the store this index was copied from, %s: %w", o.Donor, errMadeElsewhere)
		}
	case "unrecorded":
		return fmt.Errorf("the store does not say where its index was made: %w", errMadeElsewhere)
	default:
		return fmt.Errorf("the index was %s: %w", o.Kind, errMadeElsewhere)
	}
	if !filepath.IsAbs(o.RepoRoot) || !sameFile(o.RepoRoot, root) {
		return fmt.Errorf("the index is of the files of %q, not of %s: %w", o.RepoRoot, root, errMadeElsewhere)
	}
	return nil
}

// devmapStatus asks the installed devmap about the store in root's state
// directory, unless agentMayWrite says the judged agent could write that program.
// It runs the binary itself rather than through dc/devmap, whose own tests import
// this package. --no-daemon has the answer come from the store and the tree and
// not from a resident process's memory of them.
func devmapStatus(ctx context.Context, root string, agentMayWrite func(path string) bool) (*indexStatus, error) {
	abs, err := filepath.Abs(root)
	if err != nil {
		return nil, fmt.Errorf("asking devmap about %s: %w", root, err)
	}
	bin, err := proc.ResolveComponent("devmap", abs, proc.EnvOverride("DEVMAP_BIN"))
	if err != nil {
		return nil, fmt.Errorf("devmap could not be asked whether the map is current: %w", err)
	}
	if agentMayWrite != nil && agentMayWrite(bin) {
		return nil, fmt.Errorf("the agent this gate judges could write the devmap that would be asked, %s; "+
			"put one outside the repository and the temp directories first on PATH, or name it in DEVMAP_BIN", bin)
	}
	if _, bounded := ctx.Deadline(); !bounded {
		var cancel context.CancelFunc
		ctx, cancel = context.WithTimeout(ctx, StatusTimeout)
		defer cancel()
	}
	started := time.Now()
	cmd := exec.CommandContext(ctx, bin, "status", "--json", "--summary", "--no-daemon", "--db", StorePath(abs))
	proc.ConfigureGroup(cmd)
	cmd.Dir = abs
	cmd.WaitDelay = time.Second
	stdout, stderr := &proc.CappedBuffer{Limit: maxStatusBytes}, &proc.CappedBuffer{Limit: maxStatusBytes}
	cmd.Stdout, cmd.Stderr = stdout, stderr
	runErr, timedOut := proc.RunBoundedWithCleanup(ctx, cmd.Run)
	if timedOut || ctx.Err() != nil {
		// The buffers may still have a writer.
		return nil, fmt.Errorf("devmap status had not answered after %s: %w", time.Since(started).Round(100*time.Millisecond), context.Cause(ctx))
	}
	if runErr != nil {
		detail, _, _ := strings.Cut(strings.TrimSpace(stderr.String()), "; DevMap context:")
		return nil, fmt.Errorf("devmap status: %w: %s", runErr, detail)
	}
	if stdout.Overflowed() {
		return nil, fmt.Errorf("devmap status answered with more than %d bytes", maxStatusBytes)
	}
	var status indexStatus
	if err := json.Unmarshal(stdout.Bytes(), &status); err != nil {
		return nil, fmt.Errorf("devmap status did not answer in the expected form: %w", err)
	}
	return &status, nil
}

// checks are the questions loadForRoot asks about the files it has read. Each gets
// what the files were before that.
type checks struct {
	// graph, when set, must return nil for the code graph to be used at all.
	graph func(p pair) error
	// manifest must return nil for the declared subsystems to be applied.
	manifest func(p pair) error
}

// checksFor asks the devmap this host finds about the store of root's state directory,
// once however many questions there are. The code graph is asked about only when the
// map is to judge an agent, which agentMayWrite being set says.
func checksFor(ctx context.Context, root string, agentMayWrite func(path string) bool) checks {
	status := sync.OnceValues(func() (*indexStatus, error) {
		s, err := devmapStatus(ctx, root, agentMayWrite)
		if err != nil {
			return nil, unanswered{err}
		}
		return s, nil
	})
	// Nothing vouches for a file by a record the agent could have written with it.
	reachable := func(paths ...string) error {
		if agentMayWrite != nil {
			if i := slices.IndexFunc(paths, agentMayWrite); i >= 0 {
				return fmt.Errorf("%s is not a protected path, so the agent this gate judges could edit it to widen its own scope: %w",
					paths[i], errInReach)
			}
		}
		return nil
	}
	c := checks{manifest: func(p pair) error {
		if err := reachable(RepoMapPath(root), ArtifactStampPath(root), StorePath(root)); err != nil {
			return err
		}
		s, err := status()
		if err != nil {
			return err
		}
		return s.currentFor(root, p, agentMayWrite)
	}}
	if agentMayWrite != nil {
		c.graph = func(p pair) error {
			if err := reachable(CodeGraphPath(root), ArtifactStampPath(root), StorePath(root)); err != nil {
				return err
			}
			s, err := status()
			if err != nil {
				return err
			}
			return s.vouchesForGraph(root, p.graph, agentMayWrite)
		}
	}
	return c
}

// loadForRoot is LoadForRoot with the size bound and the checks as arguments.
func loadForRoot(root string, max int64, ask checks) (*Map, error) {
	graphPath, repoMapPath := CodeGraphPath(root), RepoMapPath(root)
	files := pair{}
	var err error
	if files.graph, err = os.Stat(graphPath); err != nil {
		if !errors.Is(err, fs.ErrNotExist) {
			return nil, fmt.Errorf("repomap: reading %s: %w", graphPath, err)
		}
		if _, err := os.Lstat(repoMapPath); err == nil {
			return nil, fmt.Errorf("%w at %s, though %s exists: a manifest declares subsystems and not "+
				"which of them are coupled, so no map is built from it alone", ErrNotBuilt, graphPath, repoMapPath)
		}
		return nil, nil
	}
	// Not an error yet: what is wrong with the name is said by the read below.
	files.manifest, _ = os.Lstat(repoMapPath)

	var g graph
	if ask.graph == nil {
		g, err = readGraph(graphPath, max)
	} else {
		var raw []byte
		if raw, err = readUnaliased(graphPath, max); err == nil {
			g, err = parseGraph(raw, graphPath)
		}
	}
	if err != nil {
		return nil, err
	}
	if ask.graph != nil {
		if err := ask.graph(files); err != nil {
			return nil, fmt.Errorf("%w: %s: %w — %s", ErrUnvouched, graphPath, err, remedyFor(err))
		}
	}
	manifest, stamp, err := readRepoMapManifest(repoMapPath, max)
	switch {
	case errors.Is(err, fs.ErrNotExist):
		return withholdManifest(g, fmt.Sprintf("there is no manifest at %s", repoMapPath), rewriteBoth), nil
	case err != nil:
		return withholdManifest(g, err.Error(), rewriteBoth), nil
	}
	reasons, remedy := manifestMismatch(manifest, stamp, g), rewriteBoth
	if len(reasons) == 0 {
		files.generation = stamp.Freshness.GenerationID
		if err := ask.manifest(files); err != nil {
			reasons, remedy = append(reasons, err.Error()), remedyFor(err)
		}
	}
	if len(reasons) > 0 {
		return withholdManifest(g, fmt.Sprintf("%s is stale or unverified: %s", repoMapPath, strings.Join(reasons, "; ")), remedy), nil
	}
	return overlayManifest(g, manifest, stamp), nil
}

// remedyFor is what to do about a file that was not believed because of err.
func remedyFor(err error) string {
	switch {
	case errors.Is(err, errMadeElsewhere):
		return "`devmap build --full --manifest` makes the index and both files anew"
	case errors.Is(err, errInReach):
		return "keep DevMap's state in .devmap or .devcouncil, or outside the repository and the temp directories"
	case errors.As(err, new(unanswered)):
		return "the question is asked again each time the map is loaded"
	}
	return rewriteBoth
}

// rewriteBoth is the remedy for a pair that is only out of date.
const rewriteBoth = "`devmap build --manifest` rewrites both files"

// withholdManifest builds the map the graph alone gives and records why the
// declared subsystems are not in it, and what would put them there.
func withholdManifest(g graph, reason, remedy string) *Map {
	m := build(g)
	m.manifestDegraded = append(m.manifestDegraded, fmt.Sprintf(
		"the declared subsystems were not applied and every area here is a single directory from the "+
			"code graph: %s — %s", reason, remedy))
	return m
}

// overlayManifest builds the map with the manifest's subsystems applied, and
// carries the producer's own report of a partial analysis into Degraded.
func overlayManifest(g graph, manifest *repoMapManifest, stamp *RepoMapStamp) *Map {
	m := buildWithManifest(g, manifest)
	if stamp.GraphDegraded {
		m.manifestDegraded = append(m.manifestDegraded, stamp.degradedReason())
	}
	return m
}
