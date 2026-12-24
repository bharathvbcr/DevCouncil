//go:build !race

package gate

// raceSlowdown is the factor time limits get when the race detector is on.
const raceSlowdown = 1
