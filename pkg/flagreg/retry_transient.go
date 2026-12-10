package flagreg

import "time"

const transientOpenBudget = 2 * time.Second

// retryTransient repeats op for up to transientOpenBudget while it fails with
// a transient platform open refusal (e.g. Windows sharing violation during an
// atomic rename). On platforms without such refusals, the first error is
// returned immediately.
func retryTransient(op func() error) error {
	deadline := time.Now().Add(transientOpenBudget)
	delay := time.Millisecond
	for {
		err := op()
		if err == nil || !isTransientOpenError(err) {
			return err
		}
		left := time.Until(deadline)
		if left <= 0 {
			return err
		}
		time.Sleep(min(delay, left))
		if delay < 50*time.Millisecond {
			delay *= 2
		}
	}
}
