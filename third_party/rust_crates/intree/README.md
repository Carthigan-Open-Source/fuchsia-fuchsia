# External Rust crates that are published from in-tree source

This directory contains crates which are published to `crates.io` from source
located within the Fuchsia tree. We always want to use the in-tree versions of
these crates instead of vendoring a copy of them. This directory should contain
symlinks to the directories within the Fuchsia tree that contain the sources for
these crates.

## bluetooth

`bluetooth/` is an exception to the above. Its crates are not published to
`crates.io`, and it is a real directory of links into the pinned checkout at
`//third_party/bluetooth/src` rather than a single symlink. See
[`bluetooth/README.fuchsia`](bluetooth/README.fuchsia) for the layout and
[`//third_party/bluetooth/README.fuchsia`](/third_party/bluetooth/README.fuchsia)
for how to roll the pin.
