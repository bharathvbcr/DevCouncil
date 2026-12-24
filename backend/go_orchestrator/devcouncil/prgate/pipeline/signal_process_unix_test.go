//go:build !windows

package pipeline

import "syscall"

func signalProcess(pid int, sig syscall.Signal) error {
	return syscall.Kill(pid, sig)
}
