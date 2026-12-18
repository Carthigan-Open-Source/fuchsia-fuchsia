This directory contains hand-crafted standalone textual SELinux policies (`.conf`)
used by unit tests.

Each policy is compiled at build time into a binary policy using prebuilt
`checkpolicy` via the `sepolicy_binary` targets in `../BUILD.gn` and
`../BUILD.bazel`, and exposed to Rust tests through the `selinux_test_policies`
crate.
