package durablelog

import (
	"errors"
	"io"
	"io/fs"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"time"
)

// FileInfo describes one log file in a log directory.
type FileInfo struct {
	Name     string    `json:"name"`
	Path     string    `json:"path"`
	Stem     string    `json:"stem"`
	Live     bool      `json:"live"`
	Bytes    int64     `json:"bytes"`
	Modified time.Time `json:"modified"`
}

func parseName(name string) (stem string, live, ok bool) {
	if m := archiveRE().FindStringSubmatch(name); m != nil {
		return m[1], false, true
	}
	if strings.HasSuffix(name, ".log") && len(name) > len(".log") {
		return strings.TrimSuffix(name, ".log"), true, true
	}
	return "", false, false
}

// List returns the regular *.log files of dir (live and archived, every stem,
// lock sidecars excluded), newest first. A missing dir yields none.
func List(dir string) ([]FileInfo, error) {
	entries, err := os.ReadDir(dir)
	if err != nil {
		if errors.Is(err, fs.ErrNotExist) {
			return nil, nil
		}
		return nil, err
	}
	var out []FileInfo
	for _, e := range entries {
		if !e.Type().IsRegular() {
			continue
		}
		stem, live, ok := parseName(e.Name())
		if !ok {
			continue
		}
		info, err := e.Info()
		if err != nil || !info.Mode().IsRegular() {
			continue
		}
		out = append(out, FileInfo{Name: e.Name(), Path: filepath.Join(dir, e.Name()), Stem: stem, Live: live, Bytes: info.Size(), Modified: info.ModTime().UTC()})
	}
	sort.Slice(out, func(i, j int) bool {
		if !out[i].Modified.Equal(out[j].Modified) {
			return out[i].Modified.After(out[j].Modified)
		}
		return out[i].Name > out[j].Name
	})
	return out, nil
}

const maxTailBytes = 1 << 20

// Tail returns the last n lines of stem's log across its newest archive and
// its live file, oldest first. Each file is read from its last MiB at most.
func Tail(dir, stem string, n int) ([]string, error) {
	if n <= 0 {
		return nil, nil
	}
	files, err := List(dir)
	if err != nil {
		return nil, err
	}
	var live, newest *FileInfo
	for i := range files {
		f := &files[i]
		if f.Stem != stem {
			continue
		}
		if f.Live && live == nil {
			live = f
		} else if !f.Live && newest == nil {
			newest = f
		}
	}
	var lines []string
	for _, f := range []*FileInfo{newest, live} {
		if f == nil {
			continue
		}
		ls, err := readTailLines(f.Path, n)
		if err != nil {
			return nil, err
		}
		lines = append(lines, ls...)
	}
	if len(lines) > n {
		lines = lines[len(lines)-n:]
	}
	return lines, nil
}

func readTailLines(path string, n int) ([]string, error) {
	f, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	defer f.Close()
	info, err := f.Stat()
	if err != nil || !info.Mode().IsRegular() {
		return nil, err
	}
	off := int64(0)
	if info.Size() > maxTailBytes {
		off = info.Size() - maxTailBytes
	}
	buf := make([]byte, info.Size()-off)
	if _, err := f.ReadAt(buf, off); err != nil && !errors.Is(err, io.EOF) {
		return nil, err
	}
	text := string(buf)
	if off > 0 { // the first line is cut
		if i := strings.IndexByte(text, '\n'); i >= 0 {
			text = text[i+1:]
		}
	}
	text = strings.TrimRight(text, "\n")
	if text == "" {
		return nil, nil
	}
	ls := strings.Split(text, "\n")
	if len(ls) > n {
		ls = ls[len(ls)-n:]
	}
	return ls, nil
}
