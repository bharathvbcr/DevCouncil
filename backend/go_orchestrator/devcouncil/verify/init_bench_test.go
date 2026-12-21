package verify_test

import (
	"bytes"
	"fmt"
	"os"
	"os/exec"
	"strconv"
	"strings"
	"testing"

	// Blank imports ensure the compiled test binary initializes all seven
	// packages whose eager package-level regexes were replaced with ASCII
	// helpers or sync.OnceValue lazy compilation.
	_ "github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	_ "github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	_ "github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	_ "github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/lappi"
	_ "github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	_ "github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/durablelog"
	_ "github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
	_ "github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/secretredact"
)

var optimizedInitPackages = map[string]bool{
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap":            true,
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact": true,
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev":    true,
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/lappi":     true,
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify":    true,
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/durablelog":           true,
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy":               true,
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/secretredact":         true,
}

type pkgInitCost struct {
	pkg     string
	clockMS float64
	bytes   int64
	allocs  int64
}

type initTraceSummary struct {
	totalClockMS float64
	totalBytes   int64
	totalAllocs  int64
	packages     []pkgInitCost
}

func measureOptimizedPackagesInit(tb testing.TB) initTraceSummary {
	tb.Helper()
	exe, err := os.Executable()
	if err != nil {
		tb.Fatalf("os.Executable: %v", err)
	}

	cmd := exec.Command(exe, "-test.run=^$")
	cmd.Env = append(os.Environ(), "GODEBUG=inittrace=1")
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	if err := cmd.Run(); err != nil {
		tb.Fatalf("re-exec with GODEBUG=inittrace=1 failed: %v\n%s", err, stderr.String())
	}

	var sum initTraceSummary
	for _, line := range strings.Split(stderr.String(), "\n") {
		if !strings.HasPrefix(line, "init ") {
			continue
		}
		// Format: init <pkg> @<start> ms, <clock> ms clock, <bytes> bytes, <allocs> allocs
		fields := strings.Fields(line)
		if len(fields) < 10 {
			continue
		}
		pkg := fields[1]
		if !optimizedInitPackages[pkg] {
			continue
		}
		clockMS, err := strconv.ParseFloat(fields[4], 64)
		if err != nil {
			tb.Fatalf("parse clock ms in %q: %v", line, err)
		}
		nBytes, err := strconv.ParseInt(fields[7], 10, 64)
		if err != nil {
			tb.Fatalf("parse bytes in %q: %v", line, err)
		}
		nAllocs, err := strconv.ParseInt(fields[9], 10, 64)
		if err != nil {
			tb.Fatalf("parse allocs in %q: %v", line, err)
		}
		sum.totalClockMS += clockMS
		sum.totalBytes += nBytes
		sum.totalAllocs += nAllocs
		sum.packages = append(sum.packages, pkgInitCost{
			pkg:     pkg,
			clockMS: clockMS,
			bytes:   nBytes,
			allocs:  nAllocs,
		})
	}
	return sum
}

// TestOptimizedPackagesInitTrace verifies that none of the seven packages
// regresses back to eager package-level regexp compilation during init().
// Prior to this change, these packages incurred ~7,553 init allocations
// (~855 KiB, ~3.0 ms clock) before main() ran.
func TestOptimizedPackagesInitTrace(t *testing.T) {
	sum := measureOptimizedPackagesInit(t)
	for _, p := range sum.packages {
		t.Logf("init %s: %.3f ms, %d bytes, %d allocs", p.pkg, p.clockMS, p.bytes, p.allocs)
	}
	t.Logf("total across %d optimized packages: %.3f ms, %d bytes, %d allocs",
		len(optimizedInitPackages), sum.totalClockMS, sum.totalBytes, sum.totalAllocs)

	// Baseline before replacing eager regexes was ~7,553 allocs (~855 KiB, ~3.0 ms).
	// Post-change total across all seven packages is ~127 allocs (~17.6 KiB, <0.2 ms),
	// coming from small static maps/slices in policy and sync.OnceValue closures.
	const (
		maxInitAllocs = 250
		maxInitBytes  = 64 << 10
	)
	if sum.totalAllocs > maxInitAllocs || sum.totalBytes > maxInitBytes {
		t.Errorf("optimized packages init = %d allocs, %d bytes (clock=%.3f ms); want <= %d allocs and <= %d bytes",
			sum.totalAllocs, sum.totalBytes, sum.totalClockMS, maxInitAllocs, maxInitBytes)
	}
}

// BenchmarkOptimizedPackagesInit measures subprocess startup and reports
// GODEBUG=inittrace=1 allocations, bytes, and init clock time across the seven
// modified packages so startup claims can be reproduced via `go test -bench`.
func BenchmarkOptimizedPackagesInit(b *testing.B) {
	var totalAllocs, totalBytes int64
	var totalClockMS float64

	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		sum := measureOptimizedPackagesInit(b)
		totalAllocs += sum.totalAllocs
		totalBytes += sum.totalBytes
		totalClockMS += sum.totalClockMS
	}
	b.StopTimer()

	n := float64(b.N)
	b.ReportMetric(float64(totalAllocs)/n, "init-allocs/run")
	b.ReportMetric(float64(totalBytes)/n, "init-bytes/run")
	b.ReportMetric(totalClockMS/n, "init-ms/run")
	if testing.Verbose() {
		b.Log(fmt.Sprintf("avg init across 7 packages: %.1f allocs, %.0f bytes, %.3f ms",
			float64(totalAllocs)/n, float64(totalBytes)/n, totalClockMS/n))
	}
}
