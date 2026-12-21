//go:build !linux

package repocache

import "os"

func tryReflinkFile(_, _ string, _ os.FileMode) (bool, error) {
	return false, nil
}
