# Core and Bindings

This document describes and motivates the design of the netstack into separate
"core" and "bindings" components.

## Architecture

The Netstack3 codebase is split into two logical components: "core" (under
`src/connectivity/network/netstack3/core/`) and "bindings" (the top-level
`netstack3` binary crate under `src/connectivity/network/netstack3/src/`).

Core is `#![no_std]` and platform-agnostic, containing the protocol logic and
state machines of the networking stack. Core is organized into a top-level
integration crate (`netstack3_core`) backed by domain and support crates (e.g.
`netstack3_base`, `netstack3_device`, `netstack3_ip`, `netstack3_tcp`, etc.).

Any client of the core which produces a binary is known as "bindings" because
they bind the core to a particular platform. Currently, `netstack3` crate, which
provides bindings to Fuchsia, is the only bindings crate in existence.

Bindings interacts with Core through `CoreApi` and implements the
`BindingsTypes` and `BindingsContext` traits to supply platform capabilities to
Core.

## Benefits

This section explores some of the major benefits of the core/bindings split.

### "Functional core/imperative shell"

The core/bindings split naturally implements a [functional core/imperative
shell](https://www.destroyallsoftware.com/screencasts/catalog/functional-core-imperative-shell)
design pattern. In this pattern, the bulk of the application logic lives in a
"functional core" which concerns itself with the high-level tasks of the
application. Ideally, the functional core can be unaware of "real world" details
like execution order, communication with the outside world, input validation,
etc. The "imperative shell", on the other hand, concerns itself with all of the
real world details that the functional core ignores.

*NOTE: In the original "functional core/imperative shell" concept, the
functional core is functional in the sense of not having any mutable state. Our
core is not functional in this sense, but our architecture still shares many
properties with that design, so the comparison still makes sense.*

This architecture provides us with a number of benefits:
- High-level testing of Core is easy. Since, to Core, the outside world simply
  looks like trait implementations (`BindingsTypes` and `BindingsContext`, or
  narrower per-crate `*BindingsContext` traits), faking out the entire external
  environment is simply a matter of implementing those traits. Test utilities
  such as `FakeBindingsCtx`, `FakeCoreCtx`, and `FakeCtx` (in
  `netstack3_core::testutil` and `netstack3_base::testutil`) allow tests to
  construct a complete deterministic execution environment.
- The core can be largely infallible. It can provide types and methods whose
  signatures force the bindings to perform any input validation ahead of time
  before calling into the core. This both simplifies the core, and also forces
  the best practice of validating external input as early as possible.
- While Core enables concurrent execution across threads via fine-grained
  internal synchronization (`netstack3_sync` and compile-time `lock_order`
  checks on `StackState`), Core itself contains no `async` code or executor
  assumptions. It simply exposes synchronous operations on `CoreApi` and leaves
  task and thread scheduling up to Bindings.

### Platform-agnosticism

With the core being platform-agnostic, it should be possible to port the
netstack to other platforms with relative ease.
