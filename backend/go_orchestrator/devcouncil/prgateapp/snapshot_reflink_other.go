//go:build !linux

package prgateapp

import "os"

func tryReflinkFile(_, _ string, _ os.FileMode) (bool, error) {
	return false, nil
}
