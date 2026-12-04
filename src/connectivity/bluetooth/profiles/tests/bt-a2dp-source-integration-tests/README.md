# A2DP Source Integration Tests

## Build Configuration

Include in your build args via `fx set` or `fx args`:

`//src/connectivity/bluetooth:bazel_tests`

To run the integration tests:

- `fx test bt-a2dp-source-integration-tests`
- `fx test bt-a2dp-source-offload-integration-tests` (hermetic A2DP offload + `audio_device_registry` tests)
