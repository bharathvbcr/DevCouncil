package gussetfn

import "errors"

// ErrClosed is returned after Close: the engine is shut for this process.
var ErrClosed = errors.New("gusset: engine is closed")

// ErrUnsupported is every answer in a build without the engine: on a platform
// gusset does not support, or with CGO_ENABLED=0. gusset is unix-only (its Rust
// crate refuses other targets with compile_error!) and is linked through cgo.
// The host still has to build in both cases: on Windows for dc-verify's json
// contract, and without cgo for a consumer that ships one static binary and has
// no gusset checkout.
//
// Such a host loses `devcouncil gusset-check`, which exits 2, and nothing else.
// No policy decision uses the engine; fnmatch makes them in every build.
var ErrUnsupported = errors.New("gusset: the engine needs a unix target and cgo, and is not in this build")
