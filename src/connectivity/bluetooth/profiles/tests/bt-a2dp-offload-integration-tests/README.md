# A2DP Offload Integration Tests

Hermetic integration tests exercising `bt-a2dp` configured with `SourceType = "offload"` against
the real `audio_device_registry` component and a mock `fuchsia.bluetooth.bredr.Profile` server.

## Build Configuration

Include the tests in your `fx set`:

`--with-test //src/connectivity/bluetooth/profiles/tests/bt-a2dp-offload-integration-tests:tests`

## Running the Tests

```
fx test -o //src/connectivity/bluetooth/profiles/tests/bt-a2dp-offload-integration-tests:bt-a2dp-offload-integration-tests
```
