//go:build windows

package safefile

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"testing"
)

func createJunction(t *testing.T, link, target string) {
	t.Helper()
	out, err := exec.Command("cmd", "/c", "mklink", "/J", link, target).CombinedOutput()
	if err != nil {
		t.Skipf("mklink /J unavailable: %v: %s", err, out)
	}
}

func TestWindowsJunctionResolveAndDetect(t *testing.T) {
	base := t.TempDir()
	repo := filepath.Join(base, "repo")
	outside := filepath.Join(base, "outside")
	if err := os.MkdirAll(repo, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(outside, 0o755); err != nil {
		t.Fatal(err)
	}
	secret := filepath.Join(outside, "secret.txt")
	if err := os.WriteFile(secret, []byte("outside-secret"), 0o600); err != nil {
		t.Fatal(err)
	}

	junction := filepath.Join(repo, "j")
	createJunction(t, junction, outside)

	// IsReparsePoint must detect the junction even when ModeSymlink is clear.
	fi, err := os.Lstat(junction)
	if err != nil {
		t.Fatal(err)
	}
	if !IsReparsePoint(fi) {
		t.Fatalf("IsReparsePoint(junction) = false, want true (mode=%v)", fi.Mode())
	}

	// IsReparseDirEntry must detect the junction during directory enumeration.
	ents, err := os.ReadDir(repo)
	if err != nil {
		t.Fatal(err)
	}
	found := false
	for _, e := range ents {
		if e.Name() == "j" {
			found = true
			if !IsReparseDirEntry(e) {
				t.Fatalf("IsReparseDirEntry(junction) = false, want true (type=%v)", e.Type())
			}
		}
	}
	if !found {
		t.Fatalf("junction entry %q not found in ReadDir", "j")
	}

	// ResolvePath must follow the junction to outside.
	realOutside, err := ResolvePath(outside)
	if err != nil {
		t.Fatalf("ResolvePath(outside): %v", err)
	}
	resolvedJunction, err := ResolvePath(junction)
	if err != nil {
		t.Fatalf("ResolvePath(junction): %v", err)
	}
	if !strings.EqualFold(resolvedJunction, realOutside) {
		t.Errorf("ResolvePath(junction) = %q, want %q", resolvedJunction, realOutside)
	}
	resolvedFile, err := ResolvePath(filepath.Join(junction, "secret.txt"))
	if err != nil {
		t.Fatalf("ResolvePath(junction/secret.txt): %v", err)
	}
	wantFile := filepath.Join(realOutside, "secret.txt")
	if !strings.EqualFold(resolvedFile, wantFile) {
		t.Errorf("ResolvePath(junction/secret.txt) = %q, want %q", resolvedFile, wantFile)
	}

	// OpenNoFollow through os.Root must refuse to traverse the junction.
	root, err := os.OpenRoot(repo)
	if err != nil {
		t.Fatal(err)
	}
	defer root.Close()
	if f, err := OpenNoFollow(root, filepath.Join("j", "secret.txt"), os.O_RDONLY, 0); err == nil {
		_ = f.Close()
		t.Fatalf("OpenNoFollow followed a Windows junction out of root")
	}
}

// TestWindowsOpenNoFollowJunctionSwapRace swaps a real directory for an external
// directory junction concurrently while OpenNoFollow opens a file beneath it.
// Every open must either read the legitimate in-repo file or fail closed — it
// must never read the external junction target.
func TestWindowsOpenNoFollowJunctionSwapRace(t *testing.T) {
	base := t.TempDir()
	repo := filepath.Join(base, "repo")
	outside := filepath.Join(base, "outside")
	sub := filepath.Join(repo, "sub")
	backup := filepath.Join(base, "sub_backup")
	if err := os.MkdirAll(sub, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(outside, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(sub, "data.txt"), []byte("inside"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(outside, "data.txt"), []byte("OUTSIDE_SECRET"), 0o600); err != nil {
		t.Fatal(err)
	}

	// Probe mklink /J availability before starting the race.
	probe := filepath.Join(base, "probe_j")
	createJunction(t, probe, outside)
	_ = os.Remove(probe)

	root, err := os.OpenRoot(repo)
	if err != nil {
		t.Fatal(err)
	}
	defer root.Close()

	done := make(chan struct{})
	var wg sync.WaitGroup
	wg.Add(1)
	go func() {
		defer wg.Done()
		for {
			select {
			case <-done:
				return
			default:
			}
			if err := os.Rename(sub, backup); err == nil {
				_ = exec.Command("cmd", "/c", "mklink", "/J", sub, outside).Run()
				_ = os.Remove(sub)
				_ = os.Rename(backup, sub)
			}
		}
	}()

	for i := 0; i < 200; i++ {
		f, err := OpenNoFollow(root, filepath.Join("sub", "data.txt"), os.O_RDONLY, 0)
		if err != nil {
			continue
		}
		buf := make([]byte, 64)
		n, _ := f.Read(buf)
		_ = f.Close()
		if string(buf[:n]) == "OUTSIDE_SECRET" {
			close(done)
			wg.Wait()
			t.Fatalf("OpenNoFollow read external junction target during concurrent swap")
		}
	}
	close(done)
	wg.Wait()
}
