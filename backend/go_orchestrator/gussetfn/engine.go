//go:build unix && cgo

package gussetfn

/*
#cgo noescape devcouncil_gusset_init
#cgo nocallback devcouncil_gusset_init
int devcouncil_gusset_init(void);
*/
import "C"

import "fmt"

// register installs the dc-glob engine. The symbol lives in the umbrella
// archive (rust/gusset-engine), which is the only libgusset.a this binary
// may link. The linker finds it only through CGO_LDFLAGS, which
// rust/gusset-engine/cgo-env.sh prints and which ci-local's "gusset engine"
// step, .github/actions/setup-gusset and scripts/lane-env.mjs set the same way:
//
//	eval "$(../../rust/gusset-engine/cgo-env.sh --export)"
//
// from backend/go_orchestrator. There is no #cgo -L here on purpose. Go
// 1.26.11 and 1.27.4 (GO-2026-6853) walk every -L directory a #cgo line names
// that is local to the build (under the go command's working directory,
// GOMODCACHE or TMPDIR) and refuse any library in it that carries LLVM
// bitcode. Every Rust staticlib does (the prebuilt std objects embed it, so no
// profile setting removes it), and cargo's target/release also holds
// intermediate archives. A directive naming target/release therefore failed
// with "disallowed LTO section __LLVM,__bitcode" whenever go ran from above
// this checkout: a go.work at the repository root, or a consumer that keeps
// DevCouncil under its own tree. A -L from CGO_LDFLAGS is not walked.
// cgo_directives_test.go keeps it that way. Gusset's own -L paths are a
// fallback for its tests; if they win, this symbol is missing and the link
// fails closed.
//
// The umbrella answers how many of its opcodes failed to register. One that
// did not would reach the global handler, which reads its frame as a
// single-pattern match — a different question — so a failure here refuses
// every handle rather than answering with the wrong decoder.
func register() error {
	if n := C.devcouncil_gusset_init(); n != 0 {
		return fmt.Errorf("gusset: %d of the engine's opcodes failed to register", int(n))
	}
	return nil
}
