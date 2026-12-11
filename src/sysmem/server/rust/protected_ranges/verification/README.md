# Formal Verification of `sysmem_protected_ranges_core`

This directory contains the Lean 4 formal specification (`spec/`) and
machine-checked correctness proofs (`proof/`) for
`//src/sysmem/server/rust/protected_ranges/core`.

See [`//build/testing/formal_verification/README.md`](/build/testing/formal_verification/README.md)
and [`//build/testing/formal_verification/TOOLCHAIN_SETUP.md`](/build/testing/formal_verification/TOOLCHAIN_SETUP.md)
for architecture and local toolchain setup.

## Running the Verification Test

```bash
fx test --host --timeout 900 //src/sysmem/server/rust/protected_ranges/verification:protected_ranges_verification_test
```
