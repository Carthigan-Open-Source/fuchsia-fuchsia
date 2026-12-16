# Lacewing framework guidelines

Before creating, modifying, or reviewing files in `//src/testing/end_to_end/`,
`//build/python/python_mobly_test.gni`, or
`//build/bazel/rules/host_tests/python_mobly_test.bzl`, read and follow:

- **Lacewing framework guidelines:**
  `//src/testing/end_to_end/.agents/skills/lacewing-framework-guidelines/SKILL.md`
- **Honeydew contributing guide:**
  `//src/testing/end_to_end/honeydew/markdowns/contributing.md` (when adding or
  updating affordances, transports, or auxiliary devices)
- **Lacewing E2E test guidelines** (for `functional_tests/` and `examples/`):
  `//src/testing/end_to_end/.agents/skills/lacewing-e2e-guidelines/SKILL.md`
- **Python style:** `//.agents/skills/fuchsia-python-best-practices/SKILL.md`

## Verification

Run the affected host unit tests (Honeydew includes `architecture_test.py`) and
formatters before uploading. Ensure the relevant GN test group
(`//src/testing/end_to_end/honeydew:unit_tests`,
`//src/testing/end_to_end/mobly_base_tests:tests`,
`//src/testing/end_to_end/mobly_controller:tests`, or
`//src/testing/end_to_end/libs:tests`) is in your `fx set --with-host` args:

```posix-terminal
# GN host unit tests (run the directory matching your edits)
fx test //src/testing/end_to_end/honeydew --host --output
fx test //src/testing/end_to_end/mobly_base_tests --host --output
fx test //src/testing/end_to_end/mobly_controller --host --output
fx test //src/testing/end_to_end/libs --host --output

# Bazel host unit tests (e.g., mobly_driver, iperf, attenuator)
fx bazel test --config=host //src/testing/end_to_end/mobly_driver/tests/unit_tests/...

fx format-code
```
