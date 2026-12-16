# IP types

To leverage Rust's type system across IPv4 and IPv6, Netstack3 builds on the IP
traits and types in the [`net_types`] crate. Following
`net_types`'s naming convention, **traits** use full names while **concrete
types and enums** use abbreviated names:

- **`Ip`** (trait): Represents an IP protocol version at the type level,
  implemented by the zero-sized marker types **`Ipv4`** and **`Ipv6`**. It
  exposes protocol-level constants and associated types such as `Addr`
  (`Ipv4Addr` or `Ipv6Addr`), `LOOPBACK_ADDRESS`, `LOOPBACK_SUBNET`, and
  `UNSPECIFIED_ADDRESS`.
- **`IpAddress`** (trait): Represents a concrete IP address, implemented by
  **`Ipv4Addr`** and **`Ipv6Addr`**, linked back to its protocol version via
  `IpAddress::Version`.
- **`IpVersion`** and **`IpAddr`** (enums): Runtime enums (`IpVersion::V4` /
  `IpVersion::V6` and `IpAddr::V4` / `IpAddr::V6`) used at boundaries where the
  IP version is only known at runtime (such as FIDL conversions or wire-format
  dispatch).

When practical, IP-version-aware code in Netstack3 Core is parameterized over
`I: Ip` (referencing addresses via `I::Addr`) rather than duplicating logic for
IPv4 and IPv6 or erasing the version into runtime enums. For example,
`CoreApi::device_ip<I: Ip>()` exposes IP-generic device address and
configuration operations that enforce at compile time that IPv4 and IPv6 types
are never accidentally mixed. However, IP monomorphization may lead to bloated
generated code. For this reason, runtime enums may be used in situations that
don't impact type safety or performance.

## Specialization

Sometimes, it is necessary to execute IP version-specific logic. In these cases,
it is necessary to have Rust run different code depending on the concrete type
that a function is instantiated with. We could imagine code along the lines of:

```
/// Get the IPv4 address associated with this Ethernet device.
pub fn get_ip_addr<A: IpAddress>(state: &mut StackState, device_id: u64) -> Option<A>;

pub fn get_ip_addr<Ipv4Addr>(state: &mut StackState, device_id: u64) -> Option<Ipv4Addr> {
    get_device_state(state, device_id).ipv4_addr
}

pub fn get_ip_addr<Ipv6Addr>(state: &mut StackState, device_id: u64) -> Option<Ipv6Addr> {
    get_device_state(state, device_id).ipv6_addr
}
```

This is a feature called "bare function specialization", and it unfortunately
doesn't yet exist in Rust. It's possible to emulate this with the unstable
[`min_specialization` feature][min_specialization], but we don't use this since
it's unlikely to be stabilized soon. Instead, we rely on two patterns for
specialization: IP Extension Traits and `GenericOverIp`.

### 1. IP Extension Traits (`*IpExt`)

Domain crates define subtraits of `Ip` (by convention named `IpExt` or
`<Domain>IpExt`, such as `netstack3_base::IpExt`, `BroadcastIpExt`, `IcmpIpExt`,
`IpLayerIpExt`, `FilterIpExt`, and `DualStackIpExt`) implemented separately for
`Ipv4` and `Ipv6`. These traits attach version-specific associated types, packet
builders, constants, or helper methods to `I`:

```rust
pub trait BroadcastIpExt: Ip {
    type BroadcastMarker: Copy + Debug + Eq;
}

impl BroadcastIpExt for Ipv4 {
    type BroadcastMarker = ();
}

impl BroadcastIpExt for Ipv6 {
    // IPv6 has no broadcast addressing; `!` makes broadcast variants
    // uninstantiable for IPv6.
    type BroadcastMarker = !;
}
```

When an entire `impl` block of a context or handler trait needs separate `Ipv4`
and `Ipv6` implementations with identical structure, Core also provides the
`#[instantiate_ip_impl_block(I)]` procedural macro in `netstack3_macros`.

### 2. `GenericOverIp` and `Ip::map_ip`

When an IP-generic function `<I: Ip>` needs to branch on `I` (for example, to
select between `ipv4` and `ipv6` fields on a struct or execute different logic
for each version), both the inputs and outputs of the two branches typically
depend on `I`.

`net_types::ip` provides the `GenericOverIp` trait (commonly derived via
`#[derive(GenericOverIp)]`) together with `Ip::map_ip`, `Ip::map_ip_in`,
and `Ip::map_ip_out`. `GenericOverIp<NewIp>` describes how a type
parameterized over an IP version `I` maps to the equivalent type for `Ipv4` or
`Ipv6` (while types that do not depend on `I` can be wrapped in
`IpInvariant<T>`):

```rust
#[derive(GenericOverIp)]
#[generic_over_ip(I, Ip)]
struct AddrAndPrefix<I: Ip> {
    addr: I::Addr,
    prefix: u8,
}

fn select_device_state<I: Ip>(
    dual_stack: &DualStackState,
    input: AddrAndPrefix<I>,
) -> IpSpecificOutput<I> {
    I::map_ip(
        input,
        |v4_input: AddrAndPrefix<Ipv4>| handle_v4(&dual_stack.ipv4, v4_input),
        |v6_input: AddrAndPrefix<Ipv6>| handle_v6(&dual_stack.ipv6, v6_input),
    )
}
```

Because `Ipv4::map_ip` unconditionally invokes the first closure and
`Ipv6::map_ip` unconditionally invokes the second, monomorphization eliminates
the unused branch completely with zero runtime overhead.

[min_specialization]: https://github.com/rust-lang/rust/issues/31844
[`net_types`]: https://fuchsia-docs.firebaseapp.com/rust/net_types/index.html
