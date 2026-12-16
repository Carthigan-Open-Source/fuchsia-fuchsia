# Minimal UndefinedBehaviorSanitizer for custom embedded uses

This is a small header-only library that makes it simple to define the runtime
required by (UndefinedBehaviorSanitizer)[ubsan].  The runtime implementations
in LLVM's compiler-rt, even the "minimal" one, cannot fit into custom build
situations such as kernel or embedded code, for a variety of reasons.

**TODO(https://fxbug.dev/334165273):**
This may be upstreamed into LLVM in the future, removing the need
for this separate header library.

[ubsan]: https://clang.llvm.org/docs/UndefinedBehaviorSanitizer.html

## Embedder API

The `<lib/ubsan-custom/report.h>` header file describes the few functions
that the embedder must define.  These have to take care of printing messages
via a `printf`-style API; and whatever it should look to prepare for a problem
report or panic before printing details and to panic afterwards.

### Rust embedders

An embedder written in Rust defines the same few functions by implementing the
`ubsan_custom::Runtime` trait (see `src/lib.rs`) and registering that
implementation with the `ubsan_custom::runtime!` macro, exactly once.  The
crate brings along the source file that includes
`<lib/ubsan-custom/handlers.h>`, so the embedder does not write its own.
