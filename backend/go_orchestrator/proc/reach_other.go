//go:build !unix

package proc

// fixedForUser is never sure here: who may write is in an access list, which is
// not read.
func fixedForUser(string) bool { return false }
