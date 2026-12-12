//go:build !windows

package safefile

import (
	"errors"
	"io/fs"
	"testing"
	"time"
)

type nonStatFileInfo struct{}

func (nonStatFileInfo) Name() string       { return "fake" }
func (nonStatFileInfo) Size() int64        { return 0 }
func (nonStatFileInfo) Mode() fs.FileMode  { return 0o600 }
func (nonStatFileInfo) ModTime() time.Time { return time.Time{} }
func (nonStatFileInfo) IsDir() bool        { return false }
func (nonStatFileInfo) Sys() any           { return struct{}{} }

func TestLinkCountWrapsErrUnsupportedWhenStatUnavailable(t *testing.T) {
	n, err := linkCountFromFileInfo(nonStatFileInfo{})
	if err == nil {
		t.Fatalf("linkCountFromFileInfo returned n=%d, nil; want error wrapping errors.ErrUnsupported", n)
	}
	if !errors.Is(err, errors.ErrUnsupported) {
		t.Fatalf("linkCountFromFileInfo error = %v; want errors.ErrUnsupported", err)
	}
}
