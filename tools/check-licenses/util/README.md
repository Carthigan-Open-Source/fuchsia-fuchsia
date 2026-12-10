# `util/` - GN & Git Helper Package Guide

`go.fuchsia.dev/fuchsia/tools/check-licenses/util` (target
`//tools/check-licenses/util`) provides standalone helpers for invoking GN,
loading and walking `project.json` target graphs, and normalizing Git remote
URLs, along with two helper host binaries under `util/cmd/gn/`.

## Package Structure & Dependencies

No dependencies on `pipeline`, `config`, or `stages/*`. (`BUILD.bazel` lists
`//tools/lib/logger` and `github.com/google/go-cmp/cmp`.)

-   **`gen.go`**: `Gen{Targets, IsCleaned}`, `LoadGen(path)`, internal
    `(*Gen).clean()`, and `(*Gen).GetTransitiveFiles(rootTarget, fuchsiaDir)`
    (BFS over `Deps` collecting `//`-prefixed `Sources` and `Inputs` as
    absolute paths).
-   **`gn.go`**: `Gn`, `NewGn(gnPath, buildDir)`, and
    `(*Gn).GenerateProjectFile(ctx)` running `gn gen <outDir> --all --ide=json`.
-   **`target.go`**: `Target` struct and `Clean(re)` helpers normalizing GN
    labels, stripping Rust crate `-vX_Y_Z` version suffixes, and expanding
    `golibs`/`rust_crates` subdirectory candidates.
-   **`git.go`**: `Git` / `GitInterface` (`GetURL`, `GetCommitHash`, rewriting
    `sso://`/`rpc://` remotes to `https://`). Currently unreferenced by the
    pipeline.
-   **`init.go`**: Unused legacy global `AllTargets map[string]*Target`.
-   **`cmd/util.go`**: Shared CLI utilities (`Exit`, `MakeDirs`, `SaveFile`,
    `CopyFile`).
-   **`cmd/gn/generate_intermediate_json/`**: Host tool (`--gen_input`,
    `--gen_output`) loading `project.json` via `util.LoadGen` and writing
    cleaned indented JSON. (Does not accept legacy `--gen_filter_target`.)
-   **`cmd/gn/generate_project_json/`**: Host tool (`--gn_path`, `--build_dir`,
    `--gen_output`, `--stamp_output`, `--always_run_gn_desc` default `true`)
    invoking `gn.GenerateProjectFile`, copying `project.json`, and writing a
    stamp file. (Note: `shouldRegenerateProjectJson`'s timestamp check is
    inverted relative to its comment, alongside a 1-hour staleness TTL.)
-   **`gn_test.go` & `testdata/`**: Unit tests using `testutil.DumpTestData`
    with embedded `testdata/empty/` and `testdata/example/` fixtures.

## Component Internals & Concerns

-   **Used by `generate`**: `cmd/generate.go` uses `util.Gn` and
    `util.LoadGen(...).GetTransitiveFiles(...)` when `-output_license_file=true`
    to populate `stages/prune.Pruner.ValidFiles`.
-   **Non-hermetic GN execution**: Generating `project.json` invokes `gn gen`
    against the build directory; callers must pass explicit `gnPath` and
    `buildDir`.

## Which Concerns Live Here vs. Elsewhere

-   **GN `project.json` loading, label cleaning, and BFS traversal live here**.
-   **Project pruning against `ValidFiles` lives in `stages/prune/`**.
-   **Build-time GN `applicable_licenses` metadata collection lives in
    `//build/licenses/`**, not here.

## Testing

```bash
fx bazel test --config=host //tools/check-licenses/util:util_test
```
