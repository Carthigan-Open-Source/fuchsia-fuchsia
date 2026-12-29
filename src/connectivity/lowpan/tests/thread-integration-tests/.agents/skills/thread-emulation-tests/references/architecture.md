# Thread emulation: architecture

Reference for `thread-emulation-tests`, explaining how the driver, emulated
RCP, and emulated medium fit together. For workflows, see `SKILL.md`.

Path prefixes (from the checkout root):

- `$TESTS` = `src/connectivity/lowpan/tests/thread-integration-tests`
- `$EMUL` = `src/connectivity/openthread/tests`

For protocol details, read the `.fidl` files in
`$EMUL/rf_medium_dispatcher/fidl/test.lowpan.rfsim/`. For suites and known
limitations, read `$TESTS/README.md`.

## 1. System view

```text
test process (Rust, #[fuchsia::test])
  ThreadTestNetwork fixture (crate thread_testing_common)
    |-- drives each lowpan-ot-driver over fuchsia.lowpan.* FIDL
    `-- test.lowpan.rfsim.Monitor --> rf-medium-dispatcher

netemul realm "<node name>" (one per Thread node)
  lowpan-ot-driver     OpenThread host, RadioSpinel
    |  fuchsia.lowpan.spinel.Service
    v
  ot-rcp-fuchsia       OpenThread RCP + emulated radio
    |  test.lowpan.rfsim.Medium
    v
  test-services        mock child served by the test; forwards the channel
    |
    v
netemul realm "rf-medium" (one per test)
  rf-medium-dispatcher
```

- Everything above the Spinel boundary is production code (`lowpan-ot-driver`,
  `lowpanservice`, `netstack3`, and `mdns`).
- `ot-rcp-fuchsia` runs OpenThread's real RCP firmware on an emulated platform
  and radio.
- `rf-medium-dispatcher` lives in its own realm because node realms cannot
  route capabilities directly to each other. Each node's `test-services` mock
  child forwards the `Medium` channel its RCP opens (`MediumConnector` in
  `$TESTS/common/src/medium.rs`).
- Wi-Fi nodes and the WLAN router are plain netstack realms without an RCP or
  medium connection.

## 2. ot-rcp-fuchsia

One process, one `async::Loop`, under `$EMUL/ot-rcp-fuchsia/rcp/`.

```text
Spinel host (lowpan-ot-driver, or MockSpinelHost in unit tests)
   ^  SendFrame / OnReceiveFrame (fuchsia.lowpan.spinel.Device)
   v
SpinelDeviceServer    FIDL server, credit flow control
   |
   v
RcpInstance           owns otInstance, NcpAdapter, and Platform
   |-- NcpAdapter     OpenThread NcpBase (RCP core)
   `-- Platform       tasklets, alarm, time, identity; otPlat* entry points
         `-- Radio    emulated IEEE 802.15.4 radio state machine
               ^  RadioMedium::Transmit / RadioReceiver::HandleReceivedFrame
               v
RfsimClient           MediumTransmitter client + NodeReceiver server
   ^  Transmit / Deliver (test.lowpan.rfsim)
   v
rf-medium-dispatcher
```

- `main.cc`: publishes `fuchsia.lowpan.spinel.Service` inside the
  `RfsimClient::Attach` callback, so it appears only after the node is attached
  to the medium.
- `spinel_device_server.h`: `SpinelDeviceServer`. Binds one `Device` channel at
  a time; `Open` resets the RCP.
- `rcp_instance.h`: `RcpInstance`. Creates a fresh `Platform` on every reset
  (returning radio and alarms to power-on state) and borrows the long-lived
  `RadioMedium`.
- `ncp_fidl.h`: `NcpAdapter`, a subclass of OpenThread's `NcpBase`.
- `platform/platform.h`: `Platform`. At most one exists at a time; context-free
  `otPlat*` functions reach it via `Platform::Get()`. Derives EUI-64 and log
  tag from `node_id`.
- `platform/radio.h`: `Radio`, plus the `RadioMedium` and `RadioReceiver`
  interfaces.
- `rfsim_client.h`: `RfsimClient`, the `RadioMedium` backed by the medium.
  Sends queued frames one at a time and leaves its `NodeReceiver` server end
  unbound until a radio is set as receiver, so early deliveries wait in the
  channel.

Manifest: `$EMUL/ot-rcp-fuchsia/rcp/meta/ot-rcp-fuchsia.cml` (requires
`test.lowpan.rfsim.Medium` and a `node_id` config value from its parent).

## 3. rf-medium-dispatcher

Single-threaded Rust, under `$EMUL/rf_medium_dispatcher/src/`.

- `main.rs`: serves `Medium` and `Monitor` from one `ServiceFs`.
- `lib.rs`:
  - `MediumDispatcher`: owns the task scope; dropping it aborts all connection
    tasks.
  - `Shared`: `attach`, `detach`, `transmit`, `publish_node_event`.
  - `State`: attached nodes by ID, `Topology`, and registered watchers.
  - `Topology::hears`: sole check for whether one node hears another.
  - `Registration`: unregisters a watcher whenever its serving task exits.
- One task serves each `Medium`, `MediumTransmitter`, `Monitor`, and watcher
  connection. Closing `MediumTransmitter` detaches the node.

## 4. What is emulated and what is omitted

- Acknowledgments are synthesized from `NodeReceiver.Deliver` replies and the
  `Transmit` `acks` count; no acknowledgment frame crosses the medium.
  Acknowledgment eligibility lives in `ShouldAck`
  (`$EMUL/ot-rcp-fuchsia/rcp/platform/radio.cc`).
- The medium does not track a radio's channel or state. It delivers every frame
  allowed by `Topology::hears`, and each radio drops frames it would not hear.
- Every delivery reports the same ideal RSSI and LQI.
- There is no airtime, collision, or energy model.

## 5. Sequences

### 5.1 RCP startup

1.  `main()` calls `RfsimClient::Attach(node_id)`.
2.  `RfsimClient` calls `Medium.Attach(node_id, transmitter, receiver)`.
3.  On OK, `RfsimClient` runs the attach callback, and `main()` constructs
    `SpinelDeviceServer` and publishes `fuchsia.lowpan.spinel.Service`.
4.  The host calls `DeviceSetup.SetChannel(Device)`, then `Device.Open()`.
5.  The server resets `RcpInstance` (fresh `Platform`, `Radio`, `otInstance`,
    and `NcpAdapter`) and grants initial credit so the host can send Spinel
    frames.

### 5.2 Transmitted frame and acknowledgment

Node A sends node B a unicast frame requesting an acknowledgment:

1.  OpenThread on A calls `otPlatRadioTransmit` -> `RadioMedium::Transmit` ->
    `MediumTransmitter.Transmit`.
2.  The medium calls `NodeReceiver.Deliver` on B -> `HandleReceivedFrame` on
    radio B.
3.  Radio B hands the frame to OpenThread and returns whether it acknowledges
    it; `RfsimClient` B replies to `Deliver`.
4.  The medium records the transmission for every `TransmissionWatcher` and
    replies to A's `Transmit` with the acknowledgment count.
5.  Radio A reports `otPlatRadioTxDone` with a synthesized acknowledgment.

### 5.3 Fixture `build()` setup

1.  Start `rf-medium-dispatcher` in its own realm (`MediumRealm::new` in
    `$TESTS/common/src/medium.rs`).
2.  For each Thread node (assigning node IDs in add order):
    1.  Serve a `test-services` mock directory for the node.
    2.  Create the node realm (`realm_children` in `$TESTS/common/src/node.rs`):
        `test-services`, netstack, `mdns`, `lowpanservice`, RCP, and driver.
    3.  Start the RCP with its `node_id` and `Medium` routed from
        `test-services`; it attaches to the medium.
    4.  For a Border Router, attach it to the WLAN.
    5.  Start `lowpan-ot-driver` last so it picks up its backbone interface at
        startup, then connects to the RCP's Spinel service.

## 6. Fixture calls to emulation

- `ThreadTestNetwork::builder()...build()`: one medium and one RCP per Thread
  node.
- `Node::wait_for_lowpan_device`: returns once the RCP has attached and served
  Spinel (and `lowpanservice` registers the device).
- `Node::form_network`, `join_network`, `wait_for_role`: MLE frames travel
  RCP -> medium -> RCP.
- Pings and UDP between nodes: data frames cross the medium; acknowledgments
  appear in `destinations[].acked`.
- `ThreadTestNetwork::watch_transmissions`: `TransmissionWatcher` on the
  medium.
- `ThreadTestNetwork::attached_node_ids`: `NodeEventWatcher` snapshot.
- `ThreadTestNetwork::monitor`: raw `Monitor` proxy for operations the fixture
  does not wrap.
