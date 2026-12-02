//go:build unix

package durablelog

// What files_unix.go promises, for the tests that would otherwise assume it
// on every OS.
const (
	// enforcesPOSIXModes: openAppend creates the live file 0600 and the
	// directory is made 0700, and Stat reports those bits back.
	enforcesPOSIXModes = true
	// lockSidecarPersists: lockFile flocks <stem>.log.lock and only closes it,
	// so after a rotation the sidecar is still on disk.
	lockSidecarPersists = true
)
