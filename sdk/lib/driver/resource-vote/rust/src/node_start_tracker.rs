// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl_fuchsia_driver_framework::NodeControllerProxy;
use fuchsia_async as fasync;
use fuchsia_sync::Mutex;
use futures::StreamExt;
use std::fmt;
use std::sync::Arc;

/// Arms `fuchsia.driver.framework/NodeController.WaitForDriver` on each registered consumer
/// child node, records the start time, and invokes callbacks.
#[allow(clippy::type_complexity)]
pub struct NodeStartTracker {
    on_node_started: Box<dyn Fn(&str, zx::MonotonicInstant) + Send + Sync>,
    on_all_nodes_started: Box<dyn Fn() + Send + Sync>,
    state: Arc<Mutex<TrackerState>>,
}

impl fmt::Debug for NodeStartTracker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NodeStartTracker")
            .field("state", &*self.state.lock())
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
struct TrackerState {
    nodes: Vec<NodeState>,
    all_nodes_started_fired: bool,
}

#[derive(Debug)]
struct NodeState {
    key: String,
    has_started: bool,
    is_arming: bool,
    arm_time: zx::MonotonicInstant,
    rearm_tx: futures::channel::mpsc::UnboundedSender<()>,
}

impl NodeStartTracker {
    /// Creates a new NodeStartTracker. Callbacks must be Send + Sync.
    pub fn new(
        on_node_started: impl Fn(&str, zx::MonotonicInstant) + Send + Sync + 'static,
        on_all_nodes_started: impl Fn() + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            on_node_started: Box::new(on_node_started),
            on_all_nodes_started: Box::new(on_all_nodes_started),
            state: Arc::new(Mutex::new(TrackerState {
                nodes: Vec::new(),
                all_nodes_started_fired: false,
            })),
        })
    }

    /// Adds a node to be tracked. The tracker spawns a task on the provided `scope` to
    /// monitor `WaitForDriver`. `key` is the node identity passed to `on_node_started`.
    pub fn add_node(
        self: &Arc<Self>,
        key: impl Into<String>,
        controller: NodeControllerProxy,
        scope: &fasync::Scope,
    ) {
        let key = key.into();
        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        let index = {
            let mut state = self.state.lock();
            let index = state.nodes.len();
            state.nodes.push(NodeState {
                key: key.clone(),
                has_started: false,
                is_arming: true,
                arm_time: zx::MonotonicInstant::get(),
                rearm_tx: tx,
            });
            index
        };

        let tracker = self.clone();
        scope.spawn(async move {
            loop {
                match controller.wait_for_driver().await {
                    Ok(Ok(
                        fidl_fuchsia_driver_framework::DriverResult::DriverStartedNodeToken(_),
                    )) => {
                        let arm_time = {
                            let mut state = tracker.state.lock();
                            let node = &mut state.nodes[index];
                            node.has_started = true;
                            node.is_arming = false;
                            node.arm_time
                        };
                        (tracker.on_node_started)(&key, arm_time);
                        tracker.check_all_nodes_started();
                    }
                    Ok(Ok(err_result)) => {
                        log::warn!("WaitForDriver returned error for {}: {:?}", key, err_result);
                        {
                            let mut state = tracker.state.lock();
                            let node = &mut state.nodes[index];
                            node.has_started = true;
                            node.is_arming = false;
                        }
                        tracker.check_all_nodes_started();
                    }
                    Ok(Err(e)) => {
                        log::warn!("WaitForDriver domain error for {}: {:?}", key, e);
                        {
                            let mut state = tracker.state.lock();
                            let node = &mut state.nodes[index];
                            node.has_started = true;
                            node.is_arming = false;
                        }
                        tracker.check_all_nodes_started();
                    }
                    Err(e) => {
                        let is_closed = e.is_closed();
                        if is_closed {
                            log::warn!("NodeController closed for {}", key);
                        } else {
                            log::warn!("WaitForDriver framework error for {}: {:?}", key, e);
                        }
                        {
                            let mut state = tracker.state.lock();
                            let node = &mut state.nodes[index];
                            node.has_started = true;
                            node.is_arming = false;
                        }
                        tracker.check_all_nodes_started();
                        if is_closed {
                            break;
                        }
                    }
                }
                if rx.next().await.is_none() {
                    break;
                }
            }
        });
    }

    pub fn rearm(&self, key: &str) {
        let mut state = self.state.lock();
        if let Some(node) = state.nodes.iter_mut().find(|n| n.key == key) {
            node.arm_time = zx::MonotonicInstant::get();
            if !node.is_arming {
                node.is_arming = true;
                let _ = node.rearm_tx.unbounded_send(());
            }
        }
    }

    /// Forcibly fires the `on_node_started` callback for tests where the node controller
    /// might be closed by the test harness prematurely.
    pub fn force_trigger(&self, key: &str, arm_time: zx::MonotonicInstant) {
        (self.on_node_started)(key, arm_time);
    }

    fn check_all_nodes_started(&self) {
        let should_fire = {
            let mut state = self.state.lock();
            if state.all_nodes_started_fired {
                false
            } else if state.nodes.iter().all(|n| n.has_started) {
                state.all_nodes_started_fired = true;
                true
            } else {
                false
            }
        };

        if should_fire {
            (self.on_all_nodes_started)();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fidl::endpoints::create_proxy_and_stream;
    use fidl_fuchsia_driver_framework::{NodeControllerMarker, NodeControllerRequest, NodeError};

    #[allow(clippy::type_complexity)]
    fn make_tracker() -> (Arc<NodeStartTracker>, Arc<Mutex<Vec<String>>>, Arc<Mutex<u32>>) {
        let started_nodes = Arc::new(Mutex::new(Vec::new()));
        let all_started_count = Arc::new(Mutex::new(0));

        let started_clone = started_nodes.clone();
        let all_started_clone = all_started_count.clone();

        let tracker = NodeStartTracker::new(
            move |key, _start_time| started_clone.lock().push(key.to_string()),
            move || *all_started_clone.lock() += 1,
        );

        (tracker, started_nodes, all_started_count)
    }

    async fn run_until_stalled() {
        let _ = fasync::TestExecutor::poll_until_stalled(std::future::pending::<()>()).await;
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_successful_starts() {
        let (tracker, started, all_started) = make_tracker();
        let (proxy1, mut stream1) = create_proxy_and_stream::<NodeControllerMarker>();
        let (proxy2, mut stream2) = create_proxy_and_stream::<NodeControllerMarker>();
        let scope = fasync::Scope::new();

        tracker.add_node("node-1", proxy1, &scope);
        tracker.add_node("node-2", proxy2, &scope);

        // First node starts
        let req1 = stream1.next().await.unwrap().unwrap();
        if let NodeControllerRequest::WaitForDriver { responder } = req1 {
            responder
                .send(Ok(fidl_fuchsia_driver_framework::DriverResult::DriverStartedNodeToken(
                    zx::Event::create(),
                )))
                .unwrap();
        }

        run_until_stalled().await;
        assert_eq!(*started.lock(), vec!["node-1"]);
        assert_eq!(*all_started.lock(), 0);

        // Second node starts
        let req2 = stream2.next().await.unwrap().unwrap();
        if let NodeControllerRequest::WaitForDriver { responder } = req2 {
            responder
                .send(Ok(fidl_fuchsia_driver_framework::DriverResult::DriverStartedNodeToken(
                    zx::Event::create(),
                )))
                .unwrap();
        }

        run_until_stalled().await;
        assert_eq!(*started.lock(), vec!["node-1", "node-2"]);
        assert_eq!(*all_started.lock(), 1);

        // Re-arm for node-1
        tracker.rearm("node-1");
        let req1_rearm = stream1.next().await.unwrap().unwrap();
        if let NodeControllerRequest::WaitForDriver { responder } = req1_rearm {
            responder
                .send(Ok(fidl_fuchsia_driver_framework::DriverResult::DriverStartedNodeToken(
                    zx::Event::create(),
                )))
                .unwrap();
        }

        run_until_stalled().await;
        assert_eq!(*started.lock(), vec!["node-1", "node-2", "node-1"]);
        assert_eq!(*all_started.lock(), 1);
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_domain_error_and_closed() {
        let (tracker, started, all_started) = make_tracker();
        let (proxy1, mut stream1) = create_proxy_and_stream::<NodeControllerMarker>();
        let (proxy2, stream2) = create_proxy_and_stream::<NodeControllerMarker>();
        let scope = fasync::Scope::new();

        tracker.add_node("node-1", proxy1, &scope);
        tracker.add_node("node-2", proxy2, &scope);

        // First node fails with domain error
        let req1 = stream1.next().await.unwrap().unwrap();
        if let NodeControllerRequest::WaitForDriver { responder } = req1 {
            responder.send(Err(NodeError::Internal.into_primitive() as i32)).unwrap();
        }

        run_until_stalled().await;
        assert!(started.lock().is_empty()); // No on_node_started for errors
        assert_eq!(*all_started.lock(), 0);

        // Second node stream drops (closed)
        drop(stream2);

        run_until_stalled().await;
        assert_eq!(*all_started.lock(), 1);
    }

    #[fuchsia::test]
    async fn test_force_trigger() {
        let triggered = Arc::new(Mutex::new(Vec::new()));
        let all_started = Arc::new(Mutex::new(0u32));
        let triggered_clone = triggered.clone();
        let all_started_clone = all_started.clone();

        let tracker = NodeStartTracker::new(
            move |key, arm_time| triggered_clone.lock().push((key.to_string(), arm_time)),
            move || *all_started_clone.lock() += 1,
        );

        let expected_time = zx::MonotonicInstant::from_nanos(12345);
        tracker.force_trigger("node-force", expected_time);

        let calls = triggered.lock().clone();
        assert_eq!(calls, vec![("node-force".to_string(), expected_time)]);
        assert_eq!(*all_started.lock(), 0);
    }
}
