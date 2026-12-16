// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fuchsia_async as fasync;
use std::future::Future;
use std::time::Duration;
use zx::Status;

pub trait ConformanceAdapter {
    type Connection;

    fn connect(&self, node_key: &str) -> impl Future<Output = Self::Connection> + Send;
    fn enable(&self, conn: &Self::Connection) -> impl Future<Output = Result<(), Status>> + Send;
    fn disable(&self, conn: &Self::Connection) -> impl Future<Output = Result<(), Status>> + Send;

    fn emit_node_started(&self, node_key: &str) -> impl Future<Output = ()> + Send;
    fn hardware_state(&self) -> impl Future<Output = bool> + Send;
    fn inspect_entry_kind(&self, node_key: &str) -> impl Future<Output = String> + Send;
    fn take_hardware_transitions(&self) -> impl Future<Output = u32> + Send;
    fn take_orphan_warning_logs(&self) -> impl Future<Output = u32> + Send;
}

async fn wait_for_inspect_entry_kind<A: ConformanceAdapter>(
    adapter: &A,
    node_key: &str,
    expected: &str,
) {
    for _ in 0..200 {
        if adapter.inspect_entry_kind(node_key).await == expected {
            return;
        }
        fasync::Timer::new(Duration::from_millis(5)).await;
    }
    assert_eq!(adapter.inspect_entry_kind(node_key).await, expected);
}

pub async fn run_conformance_tests<A: ConformanceAdapter>(adapter: &A) {
    // 1. Enable, Enable, Disable on one connection -> off.
    {
        let conn = adapter.connect("node-1").await;
        assert_eq!(adapter.enable(&conn).await, Ok(()));
        assert_eq!(adapter.enable(&conn).await, Ok(()));
        adapter.take_hardware_transitions().await;
        assert_eq!(adapter.disable(&conn).await, Ok(()));
        assert!(!adapter.hardware_state().await);
    }

    // 2. Enable, close channel -> still on, inspect shows Orphaned(node).
    // 10. Orphaning emits exactly one warning log naming the resource and node.
    adapter.take_orphan_warning_logs().await;
    {
        let conn = adapter.connect("node-1").await;
        assert_eq!(adapter.enable(&conn).await, Ok(()));
    }
    wait_for_inspect_entry_kind(adapter, "node-1", "orphan").await;
    assert!(adapter.hardware_state().await);
    assert_eq!(adapter.inspect_entry_kind("node-1").await, "orphan");
    assert_eq!(adapter.take_orphan_warning_logs().await, 1);

    // 3. (2) then new connection on same instance calls Enable -> still on, no hardware write, inspect shows Live.
    adapter.take_hardware_transitions().await;
    let conn2 = adapter.connect("node-1").await;
    assert_eq!(adapter.enable(&conn2).await, Ok(()));
    assert!(adapter.hardware_state().await);
    assert_eq!(adapter.take_hardware_transitions().await, 0);

    assert_eq!(adapter.inspect_entry_kind("node-1").await, "live");
    drop(conn2); // orphan it again for step 4
    wait_for_inspect_entry_kind(adapter, "node-1", "orphan").await;

    // 4. (2) then node_started without re-Enable -> off.
    adapter.emit_node_started("node-1").await;
    assert!(!adapter.hardware_state().await);
    assert_eq!(adapter.inspect_entry_kind("node-1").await, "");

    // 5. Two nodes Enable; one crashes and rebinds without re-Enable -> still on (other node).
    let conn_other = adapter.connect("node-2").await;
    assert_eq!(adapter.enable(&conn_other).await, Ok(()));
    {
        let conn_crash = adapter.connect("node-1").await;
        assert_eq!(adapter.enable(&conn_crash).await, Ok(()));
    }
    wait_for_inspect_entry_kind(adapter, "node-1", "orphan").await;
    adapter.emit_node_started("node-1").await;
    assert!(adapter.hardware_state().await);
    assert_eq!(adapter.inspect_entry_kind("node-1").await, "");

    // 6. Disable with no vote -> ZX_OK, no hardware write.
    let conn_empty = adapter.connect("node-3").await;
    adapter.take_hardware_transitions().await;
    assert_eq!(adapter.disable(&conn_empty).await, Ok(()));
    assert_eq!(adapter.take_hardware_transitions().await, 0);

    // Clear remaining votes from steps 5 and 6 so they don't interfere with later steps.
    assert_eq!(adapter.disable(&conn_other).await, Ok(()));
    drop(conn_other);
    drop(conn_empty);
    assert!(!adapter.hardware_state().await);

    // 8. Child domain holding parent vote: child orphaned -> parent still held; child released ->
    //    parent released exactly once.
    // JUSTIFICATION: Cannot be tested generically because not all providers support hierarchical
    // resources (e.g. parent/child power domains or clocks). Providers that do support hierarchies
    // must implement this case in their own specific tests.
}
