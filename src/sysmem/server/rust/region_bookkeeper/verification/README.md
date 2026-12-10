# Formal Verification of `sysmem_region_bookkeeper_core`

This directory contains the Lean 4 formal specification (`spec/`) and
machine-checked correctness proofs (`proof/`) for
`//src/sysmem/server/rust/region_bookkeeper/core`.

See [`//build/testing/formal_verification/README.md`](/build/testing/formal_verification/README.md)
and [`//build/testing/formal_verification/TOOLCHAIN_SETUP.md`](/build/testing/formal_verification/TOOLCHAIN_SETUP.md)
for architecture and local toolchain setup.

## Running the Verification Test

```bash
fx test --host //src/sysmem/server/rust/region_bookkeeper/verification:region_bookkeeper_verification_test
```
