# Netstack3's tenets and documentation for design decisions

This document enumerates tenets and design decisions for Netstack3.

The tenets below are not immutable and should be changed as needed when new
information or requirements introduces an issue with an existing tenet. In the
absence of new information, the tenets below should be followed to ensure
consistent practices/patterns across Netstack3.

## Define API boundaries with traits

Implement modules/protocols/features with a context trait that explicitly spells
out their dependencies. Examples of dependencies may be:

- Getting access to immutable or mutable state.
- Sending packets.
- Manipulating timers.
- Incrementing counters.
- Emitting events.

It helps to think about what module/protocol/component owns the state and what
work is being performed to define where API boundaries should be drawn and how
to structure traits.

### Why?

#### API separation

By defining traits to enumerate dependencies, an implementation may be written
without knowledge of how the rest of the stack is implemented.

This comes with the benefit that baked-in assumptions are more easily audited
by looking at the traits, and state access is limited to what is needed instead
of having access to everything, making the implementation easier to reason
about.

#### Testability

One of the pain points with testing in Netstack2 was that tests needed to spin
up a whole netstack to test relatively small features.

By using traits to define all of an implementation's dependencies on the rest of
the stack, a test can easily use fake implementations of context traits. This
reduces the minimum testable unit which produces more targeted tests.

### How

For each module or feature, introduce context traits separated along the
Core/Bindings boundary:
- Core context traits (`XxxContext`, implemented on `CoreCtx`) for accessing
  Core state and calling into other Core layers.
- Bindings traits (`XxxBindingsTypes` for associated types stored at rest, and
  `XxxBindingsContext` for imperative capabilities, implemented on
  `BindingsCtx`).

When shaping these traits:
- Prefer making the introduced context trait a supertrait of predefined context
  traits like `RngContext`, `TimerContext` and `InstantContext`.
- If some methods for a module only require a subset of trait type parameters,
  prefer splitting into multiple traits (e.g. `XxxContext` and
  `BufferXxxContext<B: BufferMut>`) and reference the narrowest trait as a bound
  in functions.
- Prefer traits that may be generalized with type parameters where possible,
  using type-specific traits as needed (e.g. `IpDeviceContext<I: Ip>` and
  `Ipv6DeviceContext`).

#### Example

See [`DadContext`] (and `DadBindingsContext`) for an example of a protocol
module defining its Core and Bindings dependencies through traits with narrowly
scoped unit tests.

## Do not assume exclusive access to state

[Originally in Netstack3], a single structure was passed around to hold the
state for all of the netstack. Every operation would receive an immutable or
mutable reference to the state to get or update state as everything was
implemented assuming a single threaded environment so there was no need for
locking/shared state.

Today, Netstack3 runs in a multi-threaded environment where `StackState` is
shared across threads via `Arc`, and state is protected through interior
mutability (`netstack3_sync::{Mutex, RwLock}` and reference-counted resources
`PrimaryRc`, `StrongRc`, and `WeakRc`).

### How

Use the `with_*` callback pattern: context trait methods lock the relevant state
(updating the compile-time lock level on `CoreCtx<'a, BT, L>`) and pass the
guarded mutable reference, along with a restricted inner context, into a
caller-supplied closure:

```rust
trait StateContext {
    type InnerCoreCtx<'a>;

    // Do NOT return bare `&mut State` from context traits, as that assumes
    // exclusive ownership outside a lock guard:
    // fn get_state_mut(&mut self) -> &mut State;

    // DO accept a callback so the implementation can acquire the lock guard,
    // advance the lock-ordering level for nested accesses, and release the
    // guard when the callback returns:
    fn with_state_mut<O, F: FnOnce(&mut State, &mut Self::InnerCoreCtx<'_>) -> O>(
        &mut self,
        cb: F,
    ) -> O;
}
```

## Expose state deltas through events dispatched from Core

Changes to stack state are exposed through atomic events, which are issued as
close to the internal state change as possible. Events are descriptive enough
that reconstruction of state is possible from observing all events and to
support FIDL APIs such as [`fuchsia.net.interfaces/Watcher`].

No other side effects besides state-keeping are allowed in event handlers -
those are not meant as callbacks. The API is named in a way to discourage usage
as callbacks: `EventContext<T>::on_event(&mut self, event: T)`.

Core calls event handlers through context traits from within critical sections
to guarantee ordering. Bindings will typically write these events into
order-preserving channels and can reconstruct up-to-date state in order to serve
it over FIDL at a later time, while no longer holding locks. Justifying the
decision to use this pattern:

* Bindings can keep track of state to serve over FIDL without having to
  acquire locks to read it.
* All exposed state goes through a single API as opposed to a split hypothetical
  *getter* vs *observer* APIs to satisfy out-of-stack watchers and hanging-gets.
* Exposing events from within the critical sections guarantees the state is
  always constructible if written to an ordering-guaranteeing channel. The
  alternative of issuing all events from Bindings is not really viable because:
  * To guarantee linearity, Bindings would always have to call into Core with
    locks held or within the same thread to avoid invalid state being observed
    from the event handler's perspective; those are undesirable.
  * Core can't really be entirely side-effect free from a state-keeping
    perspective. We *do* want to reduce side effects, but things like DAD or,
    notably, neighbor reachability states - both of which are observable over
    FIDL - belong in Core.

This pattern backs several state-watching notification streams (e.g.
[`fuchsia.net.interfaces/Watcher`]), and action streams (e.g. Core-initiated
NDP route discovery).

## Core crate organization and public API

Core is split into multiple domain crates (`netstack3_device`, `netstack3_ip`,
`netstack3_tcp`, etc.) and support crates (`netstack3_base`, `netstack3_sync`,
etc.), unified by the top-level `netstack3_core` integration crate. See
[`CORE_EXPORTS.md`](./CORE_EXPORTS.md) for details on build visibility, `pub`
vs. `pub(crate)`, and re-export conventions across Core crates.

### `CoreApi`

Imperative operations exposed to Bindings are accessed through `CoreApi`
(obtained from `StackState::api`), rather than scattered module-level free
functions. `CoreApi` pairs an `Unlocked` `CoreCtx` with a `BindingsContext`
provider and vends per-domain API handles defined in their respective sub-crates
(e.g. `CoreApi::udp`, `CoreApi::tcp`, `CoreApi::device`, `CoreApi::routes`,
etc.). This gives Bindings a single, discoverable entry point into Core and
guarantees every external call starts at the `Unlocked` lock-ordering level.

## Lock ordering

Netstack3 statically enforces a global lock acquisition hierarchy at compile
time using the [`lock_order`] crate (`core/lock-order/`) and the lock graph
defined in `core/src/lock_ordering.rs`. Any attempt to acquire locks out of
order fails to compile.

Because encoding lock levels in the type system incurs significant code
generation costs, compile-time lock ordering is gated behind
`cfg(no_lock_order)` and disabled in release builds (see
[`lock_order::wrap::disable`] and `WrapLockLevel` in `core/src/context.rs`).
Core integration modules should import `crate::context::prelude::*` (rather than
importing `LockedWrapperApi` directly from `lock_order`) so that lock ordering
is automatically enabled or disabled on their behalf.

When accessing synchronized (locked) state, prefer locking the state that is
less contended before locking state that is more contended. This allows accesses
on the more contended state to be deferred for as long as possible, ideally being
prevented when they are not needed.

Note that "contended" here refers to attempting to acquire a lock that is held
exclusively. This guidance does not consider a lock to be heavily
contended as long as the lock is acquired as shared (e.g. read lock), regardless
how often it is acquired in that mode.

### Coarse vs. Fine-grained locks

Note that this guidance does not prescribe acquiring fine-grained locks before
coarse-grained locks. It is perfectly fine to acquire coarse-grained locks
before fine-grained locks as long as the fine-grained locks are more contended.

#### Example

As an example, the IP device configuration lock is considered more coarse-
grained than the IP device addresses or groups lock because it guards more state.
However, when modifying addresses or groups, the IP device configuration is
always acquired before the addresses/groups lock. This is because, the IP
device configuration lock is not expected to be highly contended since IP device
configuration changes are expected to happen very infrequently. Addresses
and groups locks will be more contended as addresses and groups are queried in
the "fast path" and may be modified at anytime (e.g. receiving RA messages,
joining/leaving multicast groups on a socket, etc.).

### Case Study: IPv6 Route Discovery

An implementation of IPv6 route discovery may require the ability to add/remove
routes in response to discovery/invalidation events. If the route table (write)
lock is acquired before the IPv6 route discovery state lock, this will prevent
concurrent route lookups during the route discovery operation. In cases where
route discovery only needs to update timers for a discovered route, without
needing to update the route table, the route table lock is unnecessarily held.

Alternatively, if the IPv6 route discovery lock is acquired first and route
discovery specific logic is performed before taking the route table lock, the
implementation can avoid acquiring the route table lock at all in the above
situation.

[`DadContext`]: https://fuchsia-docs.firebaseapp.com/rust/netstack3_ip/device/trait.DadContext.html
[`fuchsia.net.interfaces/Watcher`]: https://fuchsia.dev/reference/fidl/fuchsia.net.interfaces?hl=en#Watcher
[`lock_order`]: https://fuchsia-docs.firebaseapp.com/rust/lock_order/index.html
[`lock_order::wrap::disable`]: https://fuchsia-docs.firebaseapp.com/rust/lock_order/wrap/disable/index.html
[Originally in Netstack3]: https://cs.opensource.google/fuchsia/fuchsia/+/07b825aab40438237b2c47239786aae08c179139:src/connectivity/network/netstack3/
