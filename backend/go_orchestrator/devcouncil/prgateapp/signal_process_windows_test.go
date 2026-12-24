//go:build windows

package prgateapp

import "syscall"

// The tests that call this skip on Windows before they reach it. A nil answer
// reads as "still alive", so it can not pass one of them by accident.
func signalProcess(int, syscall.Signal) error {
	return nil
}
