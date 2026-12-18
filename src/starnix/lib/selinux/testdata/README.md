This directory contains SELinux policy sources, prebuilt reference policies, and
expectations used by SEStarnix tests.

# `policy/`

Shared base policy fragments under `policy/base/` (kernel classes, permissions,
MLS definitions, base types/roles/users, filesystem rules, and `initial_sids`)
that are merged ahead of test fragments when compiling composite policies.

# `policies/`

Composite textual test policies (`.conf`) built on top of `policy/base/`, plus
checked-in binary reference policies (`aosp_sepolicy`, `emulator`, and
`selinux_testsuite`).

# `micro_policies/`

Standalone textual unit-test policies (`.conf`) compiled directly without
`policy/base/` (see [`micro_policies/README.md`](micro_policies/README.md)).

# `expectations/`

JSON5-formatted metadata expectations associated with the checked-in binary
policies in `policies/` (such as `emulator` and `selinux_testsuite`).

# `scripts/`

Input fragments and expected merged outputs under `scripts/merge_policies/` used
to test `merge_policies.py`.
