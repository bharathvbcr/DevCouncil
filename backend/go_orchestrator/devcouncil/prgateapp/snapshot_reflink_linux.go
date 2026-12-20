//go:build linux

package prgateapp

import (
	"os"
	"syscall"
)

// ficloneIoctl is Linux's FICLONE ioctl request number (`_IOW(0x94, 9, int)`).
const ficloneIoctl = 0x40049409

// tryReflinkFile attempts a zero-copy copy-on-write reflink via Linux FICLONE.
// Returns (true, nil) on success, or (false, nil) when the filesystem does not
// support reflinks so callers fall back cleanly to io.Copy.
func tryReflinkFile(srcPath, dstPath string, mode os.FileMode) (bool, error) {
	src, err := os.Open(srcPath)
	if err != nil {
		return false, err
	}
	defer src.Close()

	dst, err := os.OpenFile(dstPath, os.O_CREATE|os.O_WRONLY|os.O_TRUNC, mode)
	if err != nil {
		return false, err
	}

	_, _, errno := syscall.Syscall(syscall.SYS_IOCTL, dst.Fd(), ficloneIoctl, src.Fd())
	closeErr := dst.Close()
	if errno != 0 {
		_ = os.Remove(dstPath)
		return false, nil
	}
	if closeErr != nil {
		_ = os.Remove(dstPath)
		return false, closeErr
	}
	return true, nil
}
