//go:build !windows

package prgateapp

import "syscall"

func signalProcess(pid int, sig syscall.Signal) error {
	return syscall.Kill(pid, sig)
}
