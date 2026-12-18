# Docs

This directory contains documentation of various aspects of the netstack. Briefly:
- [`CONTROL_FLOW.md`](./CONTROL_FLOW.md) describes and motivates how our control flow works
- [`CORE_BINDINGS.md`](./CORE_BINDINGS.md) describes and motivates the split of
  our codebase into two separate "core" and "bindings" components
- [`CORE_EXPORTS.md`](./CORE_EXPORTS.md) describes how visibility and re-exports
  work across Netstack3 Core's multi-crate architecture.
- [`DUAL_STACK_SOCKETS.md`](./DUAL_STACK_SOCKETS.md) describes how dual-stack
sockets are implemented with type safety.
- [`HOST_MODEL.md`](./HOST_MODEL.md) explains the netstack's host model.
- [`IP_TYPES.md`](./IP_TYPES.md) describes our use of types and traits to represent IP versions and
  addresses
- [`PARSING_SERIALIZATION.md`](./PARSING_SERIALIZATION.md) describes how we
  parse and serialize packets, and how we manage packet buffers
- [`POSIX_COMPATIBILITY.md`](./POSIX_COMPATIBILITY.md) describes our strategy for
  providing POSIX-compatible semantics to applications.
- [`STATIC_TYPING.md`](./STATIC_TYPING.md) motivates our enthusiastic use of static typing
- [`TENETS_AND_DESIGN_DECISIONS.md`](./TENETS_AND_DESIGN_DECISIONS.md)
  enumerates architectural tenets and design decisions across Netstack3.

The [`project-specs/`](./project-specs/README.md) subdirectory contains point-in-time design
specifications of individual Netstack3 projects. These specifications are not kept up to date after
implementation, so they should not be referenced as a source of truth for the current state.
