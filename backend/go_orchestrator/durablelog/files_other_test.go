//go:build !unix

package durablelog

// What files_other.go promises, for the tests that would otherwise assume the
// unix behaviour on every OS.
const (
	// enforcesPOSIXModes: off unix Go maps file modes onto the read-only
	// attribute only, so Stat reports 0666/0777 whatever was asked for.
	enforcesPOSIXModes = false
	// lockSidecarPersists: lockFile takes the lock by creating the sidecar
	// exclusively and releases it by removing it, so after a rotation the
	// sidecar must be gone; one left behind would stall the next rotation
	// until it is 30 seconds old.
	lockSidecarPersists = false
)
