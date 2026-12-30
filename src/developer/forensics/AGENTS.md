# Forensics

This directory contains source code for the feedback.cm and exceptions.cm components.

## Testing

When a change is ready:
- You MUST run `fx test //src/developer/forensics` to verify that there are no unintended breakages
  (once `BUILD.gn` is retired, use `fx test //src/developer/forensics/...` instead).
- If the contents of a Fuchsia snapshot are expected to change because of your modifications, you
  MUST include the `verify-snapshot` skill in your Verification Plan and use it during the
  execution phase to verify that the contents of the snapshot match the code changes being made.

## Bazel visibility

- For exported targets in `//src/developer/forensics` intended for use within Forensics, use
  `visibility = ["//src/developer/forensics:__subpackages__"]` rather than enumerating individual
  subdirectories under `//src/developer/forensics`. Keep `test_suite` aggregation visibility and
  any external consumers scoped appropriately.

## Shutdown reasons

- Follow [add-shutdown-reason](.agents/skills/add-shutdown-reason/SKILL.md) when adding or reviewing
  a new shutdown or reboot reason.
