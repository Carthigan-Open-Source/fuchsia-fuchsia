# `assets/` - Public Compliance Assets

`//tools/check-licenses/assets/` holds the open-source declarative compliance
data used by `check-licenses`:

-   **`configs/`**: Unified `ConfigFile` JSON files for `allowed_licenses/`,
    `policy_exceptions/`, `barriers/`, `skips/`, `target_extensions/`, and
    `copyright_extensions/`.
-   **`patterns/`**: Plain-text license classifier snippets grouped under
    `<MatchType>/<SPDXID>/<variant>.txt`.
-   **`readmes/`**: Out-of-tree Virtual `README.fuchsia` files for projects that
    cannot store metadata in-place.
-   **`sdk/`**: Pre-generated `NOTICE.fuchsia` packaged by `//sdk/BUILD.gn`.

## Where to Go Next

-   [Patterns, Allowlists & Policy Configs (`../docs/extending/patterns_and_policies.md`)](../docs/extending/patterns_and_policies.md):
    Schemas, CLI mutation commands, and OSRB approval requirements for adding
    patterns, allowlists, policy exceptions, barriers, and skip rules.
-   [Vendor & Repository Overlays (`../docs/extending/overlays.md`)](../docs/extending/overlays.md):
    Overlay discovery, merge precedence, and `AssetRootFor` routing for
    private or companion `assets/` trees outside public `fuchsia.git`.
-   [Engineering & OSRB Gate (`../AGENTS.md`)](../AGENTS.md): Non-negotiable
    OSRB review rules before editing `allowed_licenses/`, license-waiving
    `policy_exceptions/`, or default-approved `patterns/`.
