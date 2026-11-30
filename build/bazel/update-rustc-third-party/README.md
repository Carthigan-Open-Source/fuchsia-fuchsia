This directory contains the standalone Bazel workspace definition used by
`fx update-rustc-third-party` to:

1. Run `crates_vendor` to generate `BUILD.bazel` targets for third-party Rust
   libraries in `//third_party/rust_crates`.
2. Build and run `//tools/cargo-gnaw:cargo-gnaw-bin` using raw `@rules_rust`
   rules and a self-contained prebuilt Clang + Linux sysroot toolchain,
   independent of the main Fuchsia Bazel workspace and in-tree toolchain
   configuration.

Always use `fx update-rustc-third-party` instead of building targets in this
directory directly. The script creates a top-level build directory containing
`workspace/`, `output_base/`, and `output_user_root/` subdirectories, generates
`workspace/bazel` as a wrapper script embedding `--nohome_rc`, `--output_base`,
and `--output_user_root` (plus `--install_base` and `--server_javabase` when the
prebuilt `install_base` is present, and `--vendor_dir` for `mod` subcommands) so
both outer invocations and inner `crates_vendor` calls share the same isolated
Bazel server without reading `~/.bazelrc`, writing to `$HOME/.cache/bazel/...`,
or re-extracting Bazel into `/tmp`. Pass `--build_dir <DIR>` to preserve
`<DIR>/workspace`, `<DIR>/output_base`, and `<DIR>/output_user_root` on exit for
debugging or incremental reuse.

This setup uses the following vendored/prebuilt tools and modules:

*   bazel
*   buildifier
*   Clang toolchain + Linux sysroot
*   Rust toolchain (rustc, cargo, etc.)
*   rules_cc, rules_license, rules_rust

Bazel will fetch other dependencies from upstream, this includes Rust crates
needed to bootstrap crates_vendor (build the cargo_bazel binary).

This only supports running on linux-x64 hosts.
