# Starnix Agent Guide

This guide captures Starnix-specific invariants and pitfalls on top of the
repository-wide rules in [`//AGENTS.md`](../../AGENTS.md). See subdirectory
`AGENTS.md` files (such as `modules/binderfs/AGENTS.md`) for module-specific
notes.

## Synchronization & `LockGuarded` (`starnix_sync`)

- **Always use `LockDep` locks**: Use `starnix_sync::{LockDepMutex,
  LockDepRwLock}` (or `DynamicLockDepMutex` / `DynamicLockDepRwLock` when the
  lock level is chosen dynamically at runtime) instead of `fuchsia_sync`,
  `parking_lot`, `std::sync`, or raw `starnix_sync::{Mutex, RwLock}`.
  Production Starnix targets enforce this via `-Wclippy::disallowed_types` and
  `src/starnix/config/clippy.toml` (`starnix_clippy_lints` in
  `src/starnix/config/BUILD.gn`).
- **Wrap lock-updated, lock-free-read fields in `LockGuarded<T, S>`**: When an
  atomic or RCU primitive (`AtomicBool`, `AtomicUsize`,
  `AtomicMonotonicInstant`, `RcuArc`, `RcuArray`, `RcuBox`, `RcuDroppableArc`,
  `RcuOptionArc`, `RcuOptionBox`, `RcuWeak`, etc.) is mutated under an external
  lock guarding state `S` and read lock-free, wrap it in
  `starnix_sync::LockGuarded<T, S>`
  (`src/starnix/lib/starnix_sync/src/lock_guarded.rs`). Readers call lock-free
  accessors directly on `LockGuarded`, while writers must call
  `field.write(&guard)` with a guard implementing `WriteProof<S>` (such as
  `LockDepGuard<'_, S>`, `LockDepWriteGuard<'_, S>`, `RwSeqLockGuard`, or a
  mutable `mutable_state::Guard`), preventing unlocked or pre-validation stores
  at compile time.
- **Mutate `LockGuarded` fields before downgrading a `LockDepRwLock`**:
  `LockDepWriteGuard::downgrade()`
  (`src/starnix/lib/starnix_sync/src/lock_dep_mutex.rs`) consumes
  `LockDepWriteGuard<'_, S>` (which implements `WriteProof<S>`) and returns
  `LockDepReadGuard<'_, S>` (which does not). When updating a
  `LockGuarded<T, S>` field alongside `LockDepRwLock`-protected state, perform
  the `field.write(&guard)` update while still holding `LockDepWriteGuard`,
  before downgrading -- never mutate after downgrading.
