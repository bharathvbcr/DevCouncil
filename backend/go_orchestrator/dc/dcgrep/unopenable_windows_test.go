package dcgrep

import (
	"syscall"
	"testing"
)

// makeUnopenable keeps every other process from opening path until the test
// ends. A Windows file has no mode that does it, so the test holds the file
// open without sharing it.
func makeUnopenable(t *testing.T, path string) {
	t.Helper()
	name, err := syscall.UTF16PtrFromString(path)
	if err != nil {
		t.Fatal(err)
	}
	handle, err := syscall.CreateFile(
		name, syscall.GENERIC_READ, 0, nil, syscall.OPEN_EXISTING, syscall.FILE_ATTRIBUTE_NORMAL, 0)
	if err != nil {
		t.Fatalf("open %s without sharing it: %v", path, err)
	}
	t.Cleanup(func() { _ = syscall.CloseHandle(handle) })
}
