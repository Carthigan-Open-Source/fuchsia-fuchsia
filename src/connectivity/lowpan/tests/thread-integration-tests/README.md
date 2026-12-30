# thread-integration-tests

Hermetic multi-node Thread integration tests.

* `common/`: the fixture, crate `thread_testing_common`. It runs Thread nodes in netemul realms on
  a simulated radio medium; see the crate documentation in `common/src/lib.rs` for the topology.
  Its fake `fuchsia.net.masquerade.Factory` installs the masquerade rule netcfg would, so that
  replies to a Thread Border Router's NAT64 traffic come back. Its optional WLAN router configures
  the WLAN as a home Wi-Fi router does and stands for the internet; see `common/src/wlan_router.rs`.
  The fixture's own tests are in the package `thread-testing-common-test`.
* Every other directory is a suite of tests using the fixture, grouping behaviors that are close
  together, in a package of its own:
  * `baseline/`: the baseline test cases, which establish what works before the Thread test plan's
    manual tests are ported: forming a Thread network, and IP reachability between Thread nodes
    and other hosts. The manual tests go to suites of their own, in other directories.
  * `nat64/`: NAT64 tests, where Thread nodes reach IPv4 hosts through a Thread Border Router's
    NAT64 translator.
  * `srp/`: Service Registration Protocol (SRP) tests.

```
fx test //src/connectivity/lowpan/tests/thread-integration-tests
```

## Adding a suite

Add a directory with a `rustc_test` depending on `common:thread_testing_common` and a
`fuchsia_unittest_package` whose `subpackages` is `thread_test_subpackages` from
`common/thread_test_package.gni` (`expect_includes` adds `common/client.shard.cml` to the generated
manifest automatically). See `baseline/BUILD.gn`. List it in `BUILD.gn`.

## Limitations

* `ot-rcp-fuchsia` acknowledges only IEEE 802.15.4-2003/2006 frames: IEEE 802.15.4-2015 frames
  (CSL, Enh-Ack probing) are not acknowledged ([fxbug.dev/569784945](https://fxbug.dev/569784945)).
  Sleepy end devices are untested.
* Some capabilities lowpan-ot-driver uses are left unrouted; see `DRIVER_PROTOCOLS_FROM_NETSTACK`
  in `common/src/node.rs`.
* `lowpan-ot-driver` does not install the network data's off-mesh routes in the netstack, so the
  fixture gives every Thread-only node a default route through its LoWPAN interface
  ([fxbug.dev/581061782](https://fxbug.dev/581061782)): see `ThreadNodeKind::ThreadOnly`.
