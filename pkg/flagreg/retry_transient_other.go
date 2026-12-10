//go:build !windows

package flagreg

func isTransientOpenError(error) bool { return false }
