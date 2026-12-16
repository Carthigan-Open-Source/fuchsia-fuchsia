# Multi-repository migration and staged rollout reference

Use this reference from Section 3 of [`update-fuchsia-rust-deps`](../SKILL.md)
when a crate upgrade breaks or requires changes in another `jiri`-managed
repository such as `//vendor/google`.

## 1. Simultaneous cross-repository updates (`Depends-On`)

Prefer updating `fuchsia.git` and `vendor/google` atomically when both changes
can land together:

1.  **Create `fuchsia.git` commit:** Apply the crate upgrade,
    `Cargo.toml`/`Cargo.lock` changes, and in-tree `fuchsia.git` migrations.
2.  **Create `vendor/google` commit:** Update code and `BUILD.gn` dependencies
    in `vendor/google` to match the new crate APIs.
3.  **Link commits with `Depends-On` footers:**
    - In the **`fuchsia.git`** commit message, point to the `vendor/google`
      (`turquoise-internal`) `Change-Id`:

      ```text
      Depends-On: turquoise-internal:<Change-Id>
      ```

    - In the **`vendor/google`** commit message, point to the `fuchsia.git`
      `Change-Id`:

      ```text
      Depends-On: fuchsia:<Change-Id>
      ```

4.  **Land via Fuchsia CQ:** Gerrit and Fuchsia CQ test both CLs together in a
    single integration run and land them atomically across repositories.

## 2. Sequential staged rollout workflow (5-CL alternative)

If a simultaneous update is not possible and out-of-tree references must be
temporarily pinned:

1.  **Check sibling dependencies and transitive stacks:** Verify whether
    updating sibling crates together allows `fuchsia.git` targets to compile
    cleanly.
    - **Shared foundational crates (for example, `der`, `spki`):** When a target
      in a sub-repository depends on both an upgraded crate (for example,
      `pkcs8 0.11.0`) and sibling crates (`sec1`, `pkcs1`) sharing foundational
      types (`der`, `spki`), mixing versions causes trait-bound errors
      (`Decode`, `Encode`). Either keep the sub-repository on the legacy
      major-version group (`//third_party/rust_crates:pkcs8-0.10`) until all
      sibling crates migrate together, or upgrade all top-level foundational and
      sibling crates in `Cargo.toml` together.
2.  **Define structured GN groups before pinning sub-repositories:** Before
    updating sub-repository `BUILD.gn` files (`//vendor/...`) to pin a legacy
    version, first land a preparatory patch in `fuchsia.git` setting explicit
    `groups` under `[gn.package.<PackageName>."<Version>"]` in
    `third_party/rust_crates/Cargo.toml`. Because explicit `groups` overrides
    `cargo-gnaw`'s default group generation, list the default unversioned group,
    major-version group, and exact patch group:

    ```toml
    [gn.package.foo."0.3.2"]
    groups = [
      { name = "foo" },
      { name = "foo-0.3" },
      { name = "foo-0.3.2" }
    ]
    ```

    Always depend on the major-version group (`//third_party/rust_crates:foo-0.3`
    or `//third_party/rust_crates:pkcs8-0.10`) in sub-repositories rather than
    patch-specific targets (`:foo-0.3.2`). Do **not** depend directly on
    internal `rustc_library` targets (`:foo-v0_3_2`).
3.  **Execute the 5-CL sequence** (see also
    [`split-fuchsia-rust-dep-updates`](../../split_fuchsia_rust_dep_updates/SKILL.md)):
    - **CL 1 (`fuchsia.git`) -- Define legacy GN groups:** Add the structured
      `groups` block above for the active legacy version (`0.3.2`), run
      `./scripts/fx update-rustc-third-party`, verify with
      `./scripts/fx clippy --all`, and land CL 1.
    - **CL 2 (Sub-repository, for example `//vendor/...`) -- Pin to legacy
      major-version group:** Switch the sub-repository's `BUILD.gn` from
      `//third_party/rust_crates:foo` to `//third_party/rust_crates:foo-0.3`,
      verify with `./scripts/fx clippy --all`, commit inside the sub-repository
      (`git -C vendor/... commit`), and land CL 2:

      ```text
      [rust-3p] Pin keymint to legacy pkcs8-0.10

      Pin libkmr_common to //third_party/rust_crates:pkcs8-0.10 prior to upgrading
      pkcs8 in fuchsia.git.

      Test: ./scripts/fx clippy --all
      ```

    - **CL 3 (`fuchsia.git`) -- Upgrade crate and retain legacy alias:** Update
      `foo = "0.4.0"`, add `foo-0_3_2 = { package = "foo", version = "0.3.2" }`,
      and remove `{ name = "foo" }` from `[gn.package.foo."0.3.2"]` so `0.4.0`
      owns `//third_party/rust_crates:foo`:

      ```toml
      [gn.package.foo."0.3.2"]
      groups = [
        { name = "foo-0.3" },
        { name = "foo-0.3.2" }
      ]
      ```

      Run `./scripts/fx update-rustc-third-party` and
      `./scripts/fx clippy --all`, then commit and land CL 3.
    - **CL 4 (Sub-repository) -- Migrate to upgraded crate:** Update code to use
      `foo 0.4.0`, switch `BUILD.gn` back to `//third_party/rust_crates:foo`,
      verify with `./scripts/fx clippy --all`, commit inside the sub-repository,
      and land CL 4:

      ```text
      [rust-3p] Unpin keymint to use upgraded pkcs8

      Switch libkmr_common back to //third_party/rust_crates:pkcs8 now that
      all sibling dependencies have been upgraded.

      Test: ./scripts/fx clippy --all
      ```

    - **CL 5 (`fuchsia.git`) -- Remove legacy crate:** Remove `foo-0_3_2` and
      its `[gn.package.foo."0.3.2"]` block from
      `third_party/rust_crates/Cargo.toml`, run
      `./scripts/fx update-rustc-third-party` and `./scripts/fx clippy --all`,
      and commit CL 5.
