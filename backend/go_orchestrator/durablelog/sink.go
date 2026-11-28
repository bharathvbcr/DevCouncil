package durablelog

import (
	"errors"
	"fmt"
	"io"
	"io/fs"
	"os"
	"path/filepath"
	"strconv"
	"time"
)

const dayLayout = "2006-01-02"

// sink owns the live file. It is used by the single writer goroutine only.
type sink struct {
	dir, stem string
	now       func() time.Time
	maxBytes  int64
	header    string // written once, before the first record, when non-empty

	f      *os.File
	size   int64
	day    string
	opened bool // the file has been opened at least once this run
}

func (s *sink) livePath() string { return filepath.Join(s.dir, s.stem+".log") }

func (s *sink) closeFile() {
	if s.f != nil {
		_ = s.f.Close()
		s.f = nil
	}
}

func (s *sink) sameFile() bool {
	li, err := os.Lstat(s.livePath())
	if err != nil {
		return false
	}
	fi, err := s.f.Stat()
	return err == nil && os.SameFile(li, fi)
}

// append writes one complete line (with its newline) to the live file,
// rotating first when the size or the day demands it.
func (s *sink) append(line string) error {
	now := s.now().UTC()
	if s.f != nil && !s.sameFile() {
		s.closeFile() // rotated or removed by another process
	}
	if s.f != nil && (now.Format(dayLayout) != s.day || (s.size > 0 && s.size+int64(len(line)) > s.maxBytes)) {
		s.closeFile()
	}
	if s.f == nil {
		if err := s.open(now, int64(len(line))); err != nil {
			return err
		}
	}
	return s.write(line, now)
}

func (s *sink) write(line string, now time.Time) error {
	n, err := io.WriteString(s.f, line)
	s.size += int64(n)
	s.day = now.Format(dayLayout)
	if err == nil && n != len(line) {
		err = io.ErrShortWrite
	}
	return err
}

func (s *sink) open(now time.Time, add int64) error {
	if err := os.MkdirAll(s.dir, 0o700); err != nil {
		return err
	}
	path := s.livePath()
	if info, err := os.Lstat(path); err == nil {
		if !info.Mode().IsRegular() {
			return fmt.Errorf("durablelog: %s is not a regular file; refusing to write to it", path)
		}
		if s.needsRotate(info, now, add) {
			s.rotate(now, add)
		}
	} else if !errors.Is(err, fs.ErrNotExist) {
		return err
	}
	f, err := openAppend(path, true)
	if err != nil {
		return err
	}
	info, err := f.Stat()
	if err != nil {
		_ = f.Close()
		return err
	}
	if !info.Mode().IsRegular() {
		_ = f.Close()
		return fmt.Errorf("durablelog: %s is not a regular file; refusing to write to it", path)
	}
	s.f, s.size, s.day = f, info.Size(), now.Format(dayLayout)
	s.opened = true
	if s.header != "" {
		h := s.header
		s.header = ""
		return s.write(h, now)
	}
	return nil
}

func (s *sink) needsRotate(info fs.FileInfo, now time.Time, add int64) bool {
	if info.Size() == 0 {
		return false
	}
	return info.Size()+add > s.maxBytes || info.ModTime().UTC().Format(dayLayout) != now.Format(dayLayout)
}

// rotate renames the live file to its archive name under the sidecar lock. A
// lock that cannot be taken, or a rename that fails, skips the rotation: the
// log keeps appending rather than losing records.
func (s *sink) rotate(now time.Time, add int64) {
	unlock, err := lockFile(s.livePath() + ".lock")
	if err != nil {
		return
	}
	defer unlock()
	// Another process may have rotated while we waited for the lock.
	info, err := os.Lstat(s.livePath())
	if err != nil || !info.Mode().IsRegular() || !s.needsRotate(info, now, add) {
		return
	}
	base := s.stem + "." + info.ModTime().UTC().Format("2006-01-02T150405Z")
	for i := 0; i < 1000; i++ {
		name := base + ".log"
		if i > 0 {
			name = base + "." + strconv.Itoa(i) + ".log"
		}
		dst := filepath.Join(s.dir, name)
		if _, err := os.Lstat(dst); err == nil {
			continue
		}
		_ = os.Rename(s.livePath(), dst)
		return
	}
}
