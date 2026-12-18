<!-- Copyright 2026 The Fuchsia Authors. All rights reserved. -->
<!-- Use of this source code is governed by a BSD-style license that can be -->
<!-- found in the LICENSE file. -->

# FFX Testing Guidelines

This guide covers unit test macros, `#[cfg(test)]` organization, fake FDomain proxy testing, isolated config, GN test wiring, Python test helper scripts, and end-to-end emulator tests for `ffx`.

## Use `#[fuchsia::test]` for All Unit Tests

* **Always annotate unit tests with `#[fuchsia::test]`**: Use `#[fuchsia::test]` for both synchronous and `async` unit tests across `ffx` libraries and subtools.
* **Do not use legacy or runtime-specific test macros**: Avoid `#[fuchsia_async::run_singlethreaded(test)]` (or `#[fasync::run_singlethreaded(test)]`), `#[tokio::test]`, and bare `#[test]`. `#[fuchsia::test]` automatically configures the single-threaded `fuchsia_async` executor for `async fn` tests and initializes test logging consistently.

## Keep `#[cfg(test)]` Confined to the `test` / `tests` Module

* **Avoid scattering `#[cfg(test)]` in production code**: Do not place `#[cfg(test)]` attributes on individual functions, methods, struct fields, imports, or `impl` blocks inside non-test modules.
* **Place all test helpers, utilities, and test-only methods inside the `test` module**:
  * In Rust, a child `#[cfg(test)] mod test` (or `mod tests`) module has full visibility into the private fields and items of its parent module. Define test-only constructors, mock setup helpers, and `impl` blocks for parent types directly inside the `test` module rather than annotating items in the main module.
  * When test utilities are shared across multiple modules within a crate, consolidate them into a single `#[cfg(test)] mod test_utils` (or a dedicated `testonly = true` crate if shared across crates) instead of sprinkling `#[cfg(test)]` throughout production code.
  * Keeping non-test modules free of `#[cfg(test)]` prevents struct layouts or control flow from diverging between test and production builds and avoids conditional unused-import or dead-code warnings.

## Unit Testing Subtools

Use `fdomain_local::local_client_empty()`, `target_holders::fake_proxy` (or `fake_async_proxy`), and `TestBuffers` to verify both `Some(Format::Json)` (including schema validation) and `None` (human-readable output) without an emulator or network connection:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use ffx_writer::{Format, TestBuffers};

    fn setup_fake_proxy() -> NameProviderProxy {
        let client = fdomain_local::local_client_empty();
        target_holders::fake_proxy::<NameProviderProxy>(client, move |req| match req {
            fdomain_fuchsia_device::NameProviderRequest::GetDeviceName { responder } => {
                responder.send(Ok("fuchsia-test-node")).unwrap();
            }
        })
    }

    #[fuchsia::test]
    async fn test_example_json_output() {
        let tool = ExampleTool { cmd: ExampleCommand {}, proxy: setup_fake_proxy() };
        let buffers = TestBuffers::default();
        let writer = VerifiedMachineWriter::<ExampleOutput>::new_test(Some(Format::Json), &buffers);
        tool.main(writer).await.expect("tool should succeed");
        let output = buffers.into_stdout_str();
        VerifiedMachineWriter::<ExampleOutput>::verify_schema(&serde_json::from_str(&output).unwrap())
            .expect("output must match schema");
    }

    #[fuchsia::test]
    async fn test_example_human_output() {
        let tool = ExampleTool { cmd: ExampleCommand {}, proxy: setup_fake_proxy() };
        let buffers = TestBuffers::default();
        let writer = VerifiedMachineWriter::<ExampleOutput>::new_test(None, &buffers);
        tool.main(writer).await.expect("tool should succeed");
        assert_eq!(buffers.into_stdout_str(), "Device: fuchsia-test-node\n");
    }
}
```

## Isolated Config in Tests

When testing code that reads or writes `ffx_config`, initialize an isolated test environment with:

```rust
let test_env = ffx_config::test_init().expect("test env");
```

Pass `&test_env.context` explicitly to the code under test.

## Registering Host Tests in `BUILD.gn`

Always include a `tests` group in the subtool/library `BUILD.gn` and ensure it is wired into the parent `tests` group (e.g., `//src/developer/ffx/tools/BUILD.gn`):

```gn
group("tests") {
  testonly = true
  deps = [ ":lib_test($host_toolchain)" ]
}
```

## End-to-End Tests (`ffx_e2e_emu`)

When an integration test against a real Fuchsia system is necessary, use `//src/developer/ffx/lib/e2e_emu` (`IsolatedEmulator`) and `//src/developer/ffx/lib/isolate` so the test runs in a sandboxed isolate directory without polluting the developer's host environment.

## Python Test Helper Scripts

When a test requires a helper or mock executable written in Python (e.g., a mock driver or fake `ssh` binary), do **not** construct the Python script as an inline string literal (`r#"..."#` or `format!(...)`) inside the Rust test. Instead:

1. Place the standalone script in `test_data/<script>.py` (e.g., `test_data/mock_driver.py`), and start the file with:

   ```python
   #!/usr/bin/env python3
   # allow-non-vendored-python
   ```

   In Infra test environments, an in-tree vendored Python interpreter is not necessarily available; using `/usr/bin/env python3` alongside `# allow-non-vendored-python` ensures the script runs reliably both in Infra and on a developer's machine while passing presubmit shebang checks. Pass any dynamic per-test parameters via CLI flags or environment variables rather than interpolating values into Python source code.

2. Declare the script in the target's `inputs` list in `BUILD.gn` so GN tracks it for incremental rebuilds:

   ```gn
   inputs = [ "test_data/mock_driver.py" ]
   ```

3. Embed the script in the Rust test using `include_str!("../test_data/mock_driver.py")`, write it to the test's `TempDir`, and set its permissions to `0o755` before invoking it.
