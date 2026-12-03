# Parsing and Serialization

This document describes the design of parsing and serialization in the netstack.

## Packet Buffers

The design of parsing and serialization is organized around the principle of
zero copy. Whenever a packet is parsed, the resulting packet object (such as
`packet_formats::ipv4::Ipv4Packet`) is simply a reference to the buffer it was
parsed from, and so parsing involves no copying of memory.

*Utilities for buffer management, serialization, and parsing live in the
[`packet`][packet-crate] crate, while protocol wire formats live in the
[`packet_formats`][packet-formats-crate] crate.*

### Prefix, Suffix, and Padding

When using a single buffer to serialize a packet - including any encapsulating
headers of lower layers of the stack - it is important to satisfy some
constraints:
- There must be enough space preceding and following an upper-layer body for
  lower-layer headers and footers.
- If any lower-layer protocols have minimum body length requirements, there must
  be enough space following an upper-layer body for any padding bytes needed to
  satisfy those requirements.

To coordinate this across layers, the `packet` crate provides the `Serializer`,
`PacketBuilder`, and `Nested<I, O>` abstractions:
- Each encapsulating header implements `PacketBuilder`, reporting its
  `PacketConstraints` (`header_len`, `footer_len`, `min_body_len`, and
  `max_body_len`).
- Wrapping an inner `Serializer` in outer `PacketBuilder`s (via `wrap_in` /
  `wrap_body`) produces a `Nested` `Serializer` that accumulates constraints
  from outermost layer to innermost layer.
- Once the innermost `Serializer` provides a buffer satisfying the accumulated
  `PacketConstraints`, each outer layer's `PacketBuilder::serialize` writes its
  header and footer into a `SerializeTarget` as `GrowBufferMut::serialize`
  expands the buffer's body outward layer by layer.

### Zeroing Buffers

If buffers that previously held other packets are re-used for serializing
new packets (e.g. shared netdevice buffers), then there is a risk that data from
the old packets will leak into the new packet if every byte of the new packet is
not explicitly initialized. In order to prevent this:
- Any code constructing the body of a packet is responsible for ensuring that
  all of the bytes of the body have been initialized.
- `PacketBuilder` implementations in `packet_formats` must initialize every byte
  of their serialized headers and footers (using helpers such as
  `BufferViewMut::take_obj_front_zero` / `take_obj_back_zero` backed by
  `zerocopy::FromZeros`).
- Post-body padding required by `PacketConstraints::min_body_len` (as well as
  header/footer regions exposed by `GrowBufferMut::serialize`) is explicitly
  zeroed via `GrowBufferMut::grow_back_zero` and `grow_front_zero`.

[packet-crate]: https://fuchsia-docs.firebaseapp.com/rust/packet/index.html
[packet-formats-crate]: https://fuchsia-docs.firebaseapp.com/rust/packet_formats/index.html
