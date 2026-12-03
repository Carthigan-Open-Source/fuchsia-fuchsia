# Dual-stack sockets

The Netstack3 core crate exposes IPv4 and IPv6 UDP and TCP sockets to bindings,
which uses them to provide a POSIX-compatible socket API. For IPv6 sockets, that
means supporting communication with IPv6 hosts, and also IPv4 hosts via
[IPv4-mapped IPv6] addressing.

## What does "dual-stack" mean?

IETF [RFC 3493] specifies how the POSIX socket API was extended to support
IPv6 sockets. IPv6 sockets that do not have the `IPV6_V6ONLY` option enabled
have "dual-stack" behavior: they can be used to communicate with IPv4 hosts or
with IPv6 hosts.

Not all network socket protocols are capable of dual-stack behavior. Netstack3
supports dual-stack operation only for TCP and UDP, but not for ICMP or raw IP
sockets.

## How dual-stack behavior is implemented

Netstack3 core exposes socket functionality to bindings via functions that are
templated over the IP version. These are implemented internally by dispatching
to handler and context traits that are implemented generically for both IP
versions. Even though only IPv6 sockets are capable of dual-stack operation,
preserving the IP-generic implementation of socket protocol functionality is
useful for reducing code duplication.

To implement behavior generically, we move the question of whether an
`[IP version, socket type]` supports dual-stack operation into the type system.
That lets us use Rust's exhaustive enum matching to ensure that all possible
cases are handled. There are a couple techniques that make this possible:

1. Exposing the variability of dual-stack/non-dual-stack support as an enum from
   a `dual_stack_context` method provided by a context trait. This allows us to
   write IP-generic socket handler code that matches on the result of the method
   and handles both cases.

2. Provide dual-stack-specific and non-dual-stack-specific behavior behind
   traits. Instances of types that implement these traits are returned in the
   enum variants from the `dual_stack_context` method. This means that socket
   handler code has access to additional functionality in the `match` branches
   for dual-stack-capable and non-dual-stack-capable sockets.

3. Use uninstantiable types for associated types that will never be constructed.
   The `dual_stack_context` trait method from above returns a
   `MaybeDualStack<&Self::DualStackContext, &Self::NonDualStackContext>` which
   can contain a reference to one or the other associated types. For a given
   `[IP version, socket type]`, the choice is fixed and knowable at compile time
   - only one of these types is ever instantiated, so the other can be
   uninstantiable! That allows the compiler to optimize out branches in
   monomorphized code, making the abstraction free in terms of performance. It's
   also [trivial][UnreachableExt] to implement trait methods on uninstantiable
   types (assuming the trait methods take `self`, `&self` or `&mut self`).

Putting these together, we get something like the following:
```rust
trait BoundStateContext<I: IpExt> {
    type DualStackContext: DualStackBoundStateContext<I>;
    type NonDualStackContext: NonDualStackBoundStateContext<I>;
    fn dual_stack_context(
        &self,
    ) -> MaybeDualStack<&Self::DualStackContext, &Self::NonDualStackContext>;
}

trait DualStackBoundStateContext<I: IpExt> { /* ... */ }
trait NonDualStackBoundStateContext<I: IpExt> { /* ... */ }

impl<BC, L> BoundStateContext<Ipv4> for CoreCtx<'_, BC, L> {
    type DualStackContext = UninstantiableWrapper<Self>;
    type NonDualStackContext = Self;
    fn dual_stack_context(
        &self,
    ) -> MaybeDualStack<&Self::DualStackContext, &Self::NonDualStackContext> {
        MaybeDualStack::NotDualStack(self)
    }
}

impl<BC, L> BoundStateContext<Ipv6> for CoreCtx<'_, BC, L> {
    type DualStackContext = Self;
    type NonDualStackContext = UninstantiableWrapper<Self>;
    fn dual_stack_context(
        &self,
    ) -> MaybeDualStack<&Self::DualStackContext, &Self::NonDualStackContext> {
        MaybeDualStack::DualStack(self)
    }
}

// Real implementations that access state.
impl<BC, L> DualStackBoundStateContext<Ipv6> for CoreCtx<'_, BC, L> { /* ... */ }
impl<BC, L> NonDualStackBoundStateContext<Ipv4> for CoreCtx<'_, BC, L> { /* ... */ }

// Implementations on uninstantiable types with unreachable method impls.
impl<I: IpExt, P> DualStackBoundStateContext<I> for UninstantiableWrapper<P> { /* ... */ }
impl<I: IpExt, P> NonDualStackBoundStateContext<I> for UninstantiableWrapper<P> { /* ... */ }
```

## Holding and converting dual-stack state

Some socket state fields differ by IP version for dual-stack-capable protocols.
For example, a bound IPv4 listener address holds only an optional IPv4 address
(`ListenerIpAddr<Ipv4Addr, ...>`), whereas an IPv6 listener can bind to an IPv6
address, an IPv4-mapped IPv6 address, or the wildcard address on either or both
stacks (`DualStackListenerIpAddr`).

To embed version-dependent state inside IP-generic socket structs,
`DualStackBaseIpExt` in `netstack3_tcp` (and similar in `netstack3_datagram`)
defines associated types implemented differently for `Ipv4` and `Ipv6`:

```rust
struct BoundSocketState<I: DualStackBaseIpExt> {
    listener_addr: I::ListenerIpAddr,
}

trait DualStackBaseIpExt: Ip {
    type ListenerIpAddr<A, LI>;
}

impl DualStackBaseIpExt for Ipv4 {
    type ListenerIpAddr = ListenerIpAddr<Ipv4Addr, NonZeroU16>;
}
impl DualStackBaseIpExt for Ipv6 {
    type ListenerIpAddr = DualStackListenerIpAddr<Ipv6Addr, NonZeroU16>;
}
```

IP-generic code cannot directly inspect `I::ListenerIpAddr` without knowing
whether `I` is dual-stack or single-stack. To bridge from the associated type to
its concrete representation, Core uses `BidirectionalConverter<Input, Output>`,
obtained from the `MaybeDualStack` branch:

- On the **active** branch (e.g., `Ipv6` dual-stack or `Ipv4` single-stack), the
  converter is the unit type `()`, which implements
  `BidirectionalConverter<T, T>` as an infallible no-op pass-through because
  the associated type is definitionally equal to the concrete target type.
- On the **inactive** branch, the converter is `Uninstantiable`, which
  implements `BidirectionalConverter<Input, Output>` via
  `self.uninstantiable_unreachable()`.

Because a converter value can only be obtained after matching on
`MaybeDualStack`, IP-generic socket code can safely and zero-costly convert
between `I`'s associated state types and their concrete dual-stack or
single-stack forms inside the corresponding match arm.

[IPv4-mapped IPv6]: https://en.wikipedia.org/wiki/IPv6#IPv4-mapped_IPv6_addresses
[RFC 3493]: https://datatracker.ietf.org/doc/html/rfc3493
[UnreachableExt]: https://fuchsia-docs.firebaseapp.com/rust/explicit/trait.UnreachableExt.html
